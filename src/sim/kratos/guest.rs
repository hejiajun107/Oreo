//! Runs the checked-in bytecode in the normal metered Wasm sandbox. This is a
//! pure decision, **not** the mod or map module: both slots remain available.
//! The pinned guest has no imports (test.mjs checks this), no static mutable
//! state and no private PRNG. Game state, including cooldowns, is in the sim.
use crate::rules::kratos_ae::abi::{ABI, Packet};
use std::cell::RefCell;
use vera20k_wasm_ext::{
    ActionParams, FindPage, Invalid, Limits, Query, SimHost, SimModule, Status,
    decide::{DECIDE_BUDGET, DecideRecord, ResultArea},
    triggers::EventRecord,
};
const CODE: &[u8] = include_bytes!("../../../wasm-ext/kratos/kratos.wasm");

thread_local! {
    // The module has no effects across calls. Reusing its compilation on the
    // simulation thread avoids a compilation per entity, match or snapshot.
    static GUEST:RefCell<Result<SimModule,String>>=RefCell::new(
        SimModule::load(CODE,Limits::MAP).map_err(|e|e.to_string()));
}

// Only memoize import-free decisions with exactly equal packets. One slot
// per common operation bounds memory even with thousands of distinct effects.
// No rule ID, entity ID, timer or RNG cursor is ever cached by reference.
type Cached = Option<(Packet, Packet)>;
thread_local! {
    static RECENT:RefCell<[Cached;7]>=const {RefCell::new([const {None};7])};
}

pub(super) fn decide(packet: Packet) -> Packet {
    use crate::rules::kratos_ae::abi::{event as ev, kind::*};
    let slot = match (packet.kind, packet.event) {
        (MANAGER, ev::LIFE) => 0,
        (CRATE_BUFF, ev::TICK) => 1,
        (IMMUNE, ev::TICK) => 2,
        (MARK, ev::TICK) => 3,
        (DESELECT, ev::TICK) => 4,
        (FREEZE, ev::TICK) => 5,
        (PAINTBALL, ev::TICK) => 6,
        _ => return invoke(packet),
    };
    RECENT.with(|recent| {
        let mut cache = recent.borrow_mut();
        if let Some((key, result)) = &cache[slot]
            && key == &packet
        {
            return result.clone();
        }
        let result = invoke(packet.clone());
        if result.op != 0 {
            cache[slot] = Some((packet, result.clone()));
        }
        result
    })
}

fn invoke(mut packet: Packet) -> Packet {
    GUEST.with(|guest| {
        let mut vm = guest.borrow_mut();
        let record = DecideRecord {
            event: EventRecord::empty(packet.event),
            native: ABI,
            previous: 0,
        };
        let mut area = ResultArea {
            cap: Packet::SIZE,
            bytes: vec![0; Packet::SIZE],
        };
        packet.encode(&mut area.bytes);
        let result = vm.as_mut().map_err(|e| e.clone()).and_then(|module| {
            module
                .decide(&record, &mut area, DECIDE_BUDGET, &mut NoImports)
                .map_err(|e| format!("{e:?}"))
        });
        match result {
            Ok((Some(ABI), _)) => Packet::decode(&area.bytes).unwrap_or_default(),
            other => {
                // The binary is part of the multiplayer build, not arbitrary
                // map input. Never fall through to an unmetered host port.
                #[cfg(test)]
                eprintln!("Kratos WASM decision failed: {other:?}");
                log::error!("Kratos WASM decision failed: {other:?}");
                packet.op = 0;
                packet
            }
        }
    })
}

struct NoImports;
impl SimHost for NoImports {
    fn frame(&mut self) -> i32 {
        0
    }
    fn random(&mut self, lo: i32, _: i32) -> i32 {
        lo
    }
    fn log(&mut self, _: &str) {}
    fn has_kind(&mut self, _: i32, _: i32) -> bool {
        false
    }
    fn lookup(&mut self, _: i32, _: &str) -> Result<(i32, Status), Invalid> {
        Ok((-1, Status::Unsupported))
    }
    fn name_of(&mut self, _: i32, _: i32) -> Result<(String, Status), Invalid> {
        Ok((String::new(), Status::Unsupported))
    }
    fn get(&mut self, _: i64, _: i32) -> Result<(i64, Status), Invalid> {
        Ok((0, Status::Unsupported))
    }
    fn set(&mut self, _: i64, _: i32, _: i64) -> Result<Status, Invalid> {
        Ok(Status::Unsupported)
    }
    fn find(&mut self, _: &Query, _: usize) -> Result<(FindPage, Status), Invalid> {
        Ok((FindPage::default(), Status::Unsupported))
    }
    fn var_get(&mut self, _: i64, _: i32) -> Result<(i64, Status), Invalid> {
        Ok((0, Status::Unsupported))
    }
    fn var_set(&mut self, _: i64, _: i32, _: i64) -> Result<Status, Invalid> {
        Ok(Status::Unsupported)
    }
    fn action(
        &mut self,
        _: i32,
        _: i64,
        _: &ActionParams,
        _: &str,
    ) -> Result<(i64, Status), Invalid> {
        Ok((0, Status::Unsupported))
    }
}

#[cfg(all(test, tests_sim_h_o))]
mod tests {
    use super::*;
    use crate::rules::kratos_ae::abi::{ONE, event, fact, kind, op};
    #[test]
    fn kratos_wasm_cache_never_reuses_a_different_packet() {
        for k in [
            kind::CRATE_BUFF,
            kind::IMMUNE,
            kind::MARK,
            kind::DESELECT,
            kind::FREEZE,
            kind::PAINTBALL,
            kind::MANAGER,
        ] {
            let mut p = Packet {
                kind: k,
                event: if k == kind::MANAGER {
                    event::LIFE
                } else {
                    event::TICK
                },
                facts: fact::READY,
                health: 1,
                strength: 1,
                ..Packet::default()
            };
            p.args[1] = ONE;
            for n in [40, 40, 10, 40, 0, 0] {
                p.args[0] = n;
                let actual = decide(p.clone());
                assert_eq!(actual, invoke(p.clone()));
                if k != kind::MANAGER {
                    let variant = invoke(Packet {
                        age: 7,
                        used: 6,
                        limit: 1,
                        roll: 42,
                        health: 0,
                        ready: 66,
                        frame: 107,
                        ..p.clone()
                    });
                    assert_eq!((variant.op, variant.out), (actual.op, actual.out));
                }
            }
        }
    }
    #[test]
    fn kratos_wasm_real_sandbox_reduces_only_incoming_damage() {
        let p = Packet {
            kind: kind::DAMAGE_REACTION,
            mode: 2,
            event: event::INCOMING,
            damage: 43,
            facts: fact::FILTER,
            limit: 1,
            chance: ONE,
            period: 15,
            args: {
                let mut a = [0; 16];
                a[0] = 5000;
                a
            },
            ..Packet::default()
        };
        let result = decide(p.clone());
        assert_eq!(
            (result.op, result.out[0], result.used, result.ready),
            (op::RECEIVE, 21, 1, 15)
        );
        assert_eq!(
            decide(Packet {
                event: event::TICK,
                ..p.clone()
            })
            .op,
            op::NONE
        );
        assert_eq!(decide(p), result);
    }
}
