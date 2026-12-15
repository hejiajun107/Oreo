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

pub(super) fn decide(mut packet: Packet) -> Packet {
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
