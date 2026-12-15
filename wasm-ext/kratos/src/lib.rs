//! Pure, integer-only AE decisions. No imports, RNG, clock or persistent guest state.
//! The engine owns object lifetimes. Only the packet survives a call.
#![no_std]
#[path = "../../../src/rules/kratos_ae/abi.rs"]
mod abi;
use abi::{ABI, ONE, Packet, event as ev, fact as f, kind::*, op};
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

// RFC 0001 on_decide record. The chained result area is the complete AE packet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn on_decide(ptr: *mut u8, count: i32) {
    if count != 1 || ptr as usize != 65536 {
        return;
    }
    // SAFETY: build.py reserves two pages, with vera.delivery in page two.
    let record = unsafe { core::slice::from_raw_parts_mut(ptr, 160) };
    if record[120..128] != ABI.to_le_bytes()
        || record[148..152] != 65696i32.to_le_bytes()
        || record[152..156] != (Packet::SIZE as u32).to_le_bytes()
        || record[156..160] != (Packet::SIZE as u32).to_le_bytes()
    {
        return;
    }
    // SAFETY: this disjoint area immediately follows the validated record in page two.
    let bytes = unsafe { core::slice::from_raw_parts_mut(ptr.add(160), Packet::SIZE) };
    if let Some(mut p) = Packet::decode(bytes) {
        evaluate(&mut p);
        p.encode(bytes);
        record[136..144].copy_from_slice(&ABI.to_le_bytes());
        record[144] = 1;
    }
}
fn narrow(n: i64) -> i32 {
    n.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}
fn scale(n: i32, mul: i32) -> i32 {
    narrow(n as i64 * mul as i64 / ONE as i64)
}
fn lerp(a: i32, b: i32, f: i32) -> i32 {
    narrow(a as i64 + (b as i64 - a as i64) * f.clamp(0, ONE) as i64 / ONE as i64)
}
fn triangle(age: i32, period: i32) -> i32 {
    if period < 2 {
        return 0;
    }
    let t = (age.rem_euclid(period) as i64 * 4 * ONE as i64 / period as i64) as i32;
    if t < ONE {
        t
    } else if t < 3 * ONE {
        2 * ONE - t
    } else {
        t - 4 * ONE
    }
}
fn compare(lhs: i32, rhs: i32, cmp: i32) -> bool {
    match cmp {
        1 => lhs != rhs,
        2 => lhs < rhs,
        3 => lhs <= rhs,
        4 => lhs > rhs,
        5 => lhs >= rhs,
        _ => lhs == rhs,
    }
}
fn apply(value: i32, num: i32, action: i32) -> i32 {
    match action {
        1 => num,
        2 => value.saturating_sub(num),
        3 => scale(value, num),
        4 => narrow(value as i64 * ONE as i64 / num.max(1) as i64),
        5 => value.min(num),
        6 => value.max(num),
        _ => value.saturating_add(num),
    }
}

fn manager(p: &mut Packet) {
    let a = p.args;
    match p.event {
        ev::BIND => {
            // stacks of this type, stacks sharing its group, cap and refresh policy.
            if p.roll >= p.chance || p.facts & f::FILTER == 0 {
                return;
            }
            p.op = if p.stacks > 0 && a[0] == 0 {
                if a[2] != 0 { op::REFRESH } else { op::NONE }
            } else if a[1] >= 0 && p.stacks >= a[1] {
                op::NONE
            } else if p.counter > 0 {
                if a[3] != 0 { op::REPLACE } else { op::NONE }
            } else {
                op::APPLY
            };
        }
        ev::LIFE => {
            if p.facts & f::EXPIRED != 0 || (a[0] >= 0 && p.age >= a[0]) {
                p.op = op::EXPIRE;
                return;
            }
            if p.age < 0 || p.facts & f::READY == 0 || (a[3] != 0 && p.facts & f::POWERED == 0) {
                return;
            }
            let health = p.health as i64 * ONE as i64;
            let max = p.strength.max(1) as i64;
            if health <= max * a[1] as i64 && health >= max * a[2] as i64 {
                p.op = op::ACTIVATE
            }
        }
        ev::PICK => {
            // Carry the unspent ticket into the next chunk of up to 16 weights.
            let mut ticket = p.roll.max(0);
            for (ix, weight) in a.into_iter().enumerate() {
                if ticket < weight {
                    p.op = op::APPLY;
                    p.out[0] = ix as i32;
                    return;
                }
                ticket = ticket.saturating_sub(weight.max(0));
            }
            p.out[0] = ticket;
        }
        ev::SELECT => {
            // A scan may visit many objects. Distance is measured in world leptons.
            if p.facts & f::FILTER != 0
                && p.counter >= a[0]
                && (a[1] < 0 || p.counter <= a[1])
                && (a[2] < 0 || p.stacks < a[2])
                && p.roll < p.chance
            {
                p.op = op::APPLY
            }
        }
        _ => {}
    }
}

fn evaluate(p: &mut Packet) {
    p.op = op::NONE;
    p.out = [0; 10];
    if p.kind == MANAGER {
        manager(p);
        return;
    }
    let a = p.args;
    let tick = p.event == ev::TICK;
    let hit = p.event == ev::INCOMING && p.damage > 0;
    let target = p.facts & f::TARGET != 0;
    let filter = p.facts & f::FILTER != 0;
    let start = p.event == ev::START;
    let death = p.event == ev::DEATH;
    let end = p.event == ev::END;
    // Continuous state is rebuilt each tick, so detaching only removes its own contribution.
    match p.kind {
        COUNTER if hit && filter && a[5] > 0 && p.counter > 0 && a[8] > 0 => {
            // The counter is denominated in its own units. Only the amount
            // actually paid by a shield can reduce damage, even on overkill.
            let eligible = if a[6] >= 0 {
                p.damage.min(a[6])
            } else {
                p.damage
            };
            let covered = scale(eligible, a[7].clamp(0, ONE));
            let cost = scale(covered, a[8]).min(p.counter).max(0);
            if cost == 0 {
                return;
            }
            let absorbed = if a[5] == 2 {
                narrow(i64::from(cost) * i64::from(ONE) / i64::from(a[8])).min(covered)
            } else {
                0
            };
            p.out[0] = p.counter - cost;
            p.out[1] = p.damage.saturating_sub(absorbed);
            p.out[2] = i32::from(a[10] > 0 && (a[9]..=a[10]).contains(&p.out[0]));
            p.op = op::WRITE_COUNTER;
            return;
        }
        CRATE_BUFF if tick => {
            p.op = op::STATS;
            for i in 0..5 {
                p.out[i] = a[i].clamp(0, 100 * ONE)
            }
            p.out[5..9].copy_from_slice(&a[5..9]);
            return;
        }
        IMMUNE if tick => {
            p.op = op::PROTECT;
            p.out[0] = a[0];
            return;
        }
        MARK if tick => {
            p.op = op::TAG;
            return;
        }
        DESELECT if tick => {
            p.op = op::HIDE;
            p.out[0] = a[0];
            return;
        }
        DISABLE_WEAPON if tick => {
            if a[0] == 0 || target {
                p.op = op::DISARM
            }
            return;
        }
        FREEZE if tick => {
            p.op = op::STOP;
            return;
        }
        NO_MONEY_NO_TALK if tick => {
            // The balance may change after this tick, even within one
            // frame. Publish the threshold for the actual fire check.
            if a[0] != 0 {
                p.op = op::DISARM;
                p.out[0] = a[0];
            }
            return;
        }
        OVERRIDE_WEAPON if tick => {
            if p.roll < p.chance && a[0] > 0 {
                p.op = op::REPLACE_SHOT;
                p.out[0] = a[1];
                p.out[1] = if a[2] > 0 {
                    (a[2] - 1).min(a[0] - 1)
                } else {
                    scale(a[0], p.roll).clamp(0, a[0] - 1)
                }
            }
            return;
        }
        PAINTBALL if tick => {
            p.op = op::TINT;
            p.out[0] = a[0];
            p.out[1] = a[1].clamp(0, 8 * ONE);
            p.out[2] = a[2];
            return;
        }
        SPRINGY if tick => {
            let t = if a[3] > 0 {
                narrow(p.age as i64 * ONE as i64 / a[3] as i64)
            } else {
                ONE
            };
            for i in 0..3 {
                p.out[i] = lerp(ONE, a[i], t).clamp(100, 10 * ONE)
            }
            if p.mode != 0 {
                for i in 0..2 {
                    let phase = triangle(p.age.saturating_add(a[9 + i]), a[4]);
                    let factor = lerp(a[5 + i * 2], a[6 + i * 2], (phase + ONE) / 2);
                    // Width acts on the footprint, height on Z.
                    if i == 0 {
                        for axis in 0..2 {
                            p.out[axis] = scale(p.out[axis], factor).clamp(100, 10 * ONE);
                        }
                    } else {
                        p.out[2] = scale(p.out[2], factor).clamp(100, 10 * ONE);
                    }
                }
            }
            p.op = op::SCALE;
            return;
        }
        STAND if (end || death) && p.facts & f::CHILD != 0 => {
            p.op = op::DETACH;
            p.out[0] = a[4];
            return;
        }
        TRANSFORM if end => {
            p.op = op::UNDO;
            return;
        }
        ANIMATION => {
            let index = match p.event {
                ev::START => 0,
                ev::TICK => 1,
                ev::HIT => 2,
                ev::END | ev::DEATH => 3,
                _ => return,
            };
            if index == 3 && p.facts & f::CHILD != 0 && a[3] == 0 {
                p.op = op::DETACH;
                return;
            }
            if a[index] != 0 && (index != 1 || p.facts & f::CHILD == 0) {
                p.op = op::ANIM;
                p.out[0] = index as i32
            }
            return;
        }
        _ => {}
    }
    // Only real triggers consume a charge. Non-matching damage, empty targets and delayed
    // starts leave both the count and the cooldown untouched.
    if (p.limit >= 0 && p.used >= p.limit) || p.age < p.ready.max(p.delay) || p.roll >= p.chance {
        return;
    }
    match p.kind {
        ATTACK_BEACON if tick => {
            p.op = op::ATTRACT;
            p.out[0] = a[0];
            p.out[1] = a[1]
        }
        AUTO_WEAPON if tick && (a[0] == 0 || target) => {
            p.op = op::SHOOT;
            p.out[0] = if a[0] != 0 {
                1
            } else if a[2] != 0 {
                2
            } else {
                0
            };
            p.out[1] = a[1];
        }
        BROADCAST if tick => {
            p.op = op::AREA_ATTACH;
            p.out[0] = a[0];
            p.out[1] = a[1]
        }
        COUNTER | AMMO if tick && p.used == 0 => {
            let ammo = p.kind == AMMO;
            if !ammo && !filter && (a[11] != 0 || !matches!(p.mode, 0 | 1)) {
                return;
            }
            let base = if ammo { p.ammo } else { p.counter };
            let max = if ammo {
                p.capacity.max(0)
            } else if a[2] < 0 {
                i32::MAX
            } else {
                a[2]
            };
            let num = if a[4] != 0 { p.stacks } else { a[0] };
            p.out[0] = apply(base, num, p.mode).clamp(a[1].min(max), max);
            p.out[2] = i32::from(!ammo && a[10] > 0 && (a[9]..=a[10]).contains(&p.out[0]));
            p.op = if ammo {
                op::WRITE_AMMO
            } else {
                op::WRITE_COUNTER
            }
        }
        COUNT_TRIGGER | AMMO_TRIGGER if tick => {
            let value = if p.kind == AMMO_TRIGGER {
                p.ammo
            } else {
                p.counter
            };
            if (a[1] >= a[0] && !(a[0]..=a[1]).contains(&value)) || !filter {
                return;
            }
            let new = apply(if a[3] != 0 { 0 } else { value }, a[2], p.mode);
            p.out[0] = if p.kind == AMMO_TRIGGER {
                new.clamp(0, p.capacity.max(0))
            } else {
                new
            };
            p.out[1] = if p.kind == AMMO_TRIGGER { 2 } else { 1 };
            p.out[2] = a[4];
            p.op = op::CHAIN
        }
        DAMAGE_SELF if tick && a[0] != 0 => {
            p.op = op::HARM;
            p.out[0] = a[0];
            p.out[1..5].copy_from_slice(&a[1..5]);
        }
        EXTRA_FIRE if p.event == ev::FIRE && target => {
            p.out[0] = 1;
            p.out[1] = p.slot;
            p.op = op::SHOOT
        }
        FIRE_SUPER
            if p.event == ev::FIRE && (a[0] < 0 || p.slot == a[0]) && (a[1] == 0 || target) =>
        {
            p.op = op::SUPER;
            p.out[0] = a[1];
            p.out[1] = a[2];
            p.out[2] = a[3].clamp(1, 64)
        }
        HOST if tick && filter => {
            p.op = op::SPAWN;
            p.out[3] = p.mode;
            p.out[0] = a[0].clamp(0, 64)
        }
        IMMUNE if hit && filter => {
            p.op = op::RECEIVE;
            p.out[0] = 0
        }
        INFO if tick && filter => {
            p.op = op::DISPLAY;
            p.out[0] = match p.mode {
                1 => p.ammo,
                2 => p.counter,
                3 => p.stacks,
                4 => a[0].saturating_sub(p.age).max(0),
                5 => p.money,
                _ => p.health,
            }
        }
        REVENGE if hit && filter => {
            p.op = op::RETURN_HIT;
            p.out[0] = scale(p.damage, a[0]);
            p.out[1] = scale(p.damage, a[1]);
            p.out[2] = scale(p.damage, a[2]);
            p.out[3] = a[3];
        }
        STACK
            if tick
                && (if a[2] != 0 {
                    filter
                } else {
                    compare(p.stacks, a[0], a[1])
                }) =>
        {
            p.op = op::CHAIN
        }
        STAND if tick => {
            p.op = if p.facts & f::CHILD != 0 {
                op::FOLLOW
            } else {
                op::SPAWN
            };
            p.out[0] = 1;
            p.out[1..5].copy_from_slice(&a[..4]);
        }
        VECTOR if tick => {
            if a[9] != 0 {
                p.op = op::STOP;
                return;
            }
            for i in 0..3 {
                p.out[i] = a[i].saturating_add(p.age.saturating_mul(a[3 + i]))
            }
            p.out[3] = a[6].saturating_add(p.age.saturating_mul(a[7])).max(0);
            p.out[4] = a[8];
            p.op = op::MOVE
        }
        TURRET_SPIN | BODY_SPIN if tick => {
            p.out[0] = if a[1] > 0 {
                scale(a[0], triangle(p.age, a[1]))
            } else {
                a[0]
            };
            p.out[1] = (p.kind == TURRET_SPIN) as i32;
            p.op = op::TURN
        }
        VAMPIRE if p.event == ev::DEALT && p.damage > 0 => {
            p.out[0] = scale(p.damage, a[0]).min(p.strength.saturating_sub(p.health).max(0));
            if p.out[0] != 0 {
                p.op = op::HEAL
            }
        }
        COPY | TRACE if tick && filter => {
            p.op = op::TRANSFER;
            p.out[0] = (p.kind == TRACE) as i32;
            p.out[1] = a[0];
            p.out[2] = a[1];
            p.out[3] = a[2];
        }
        DAMAGE_CONTROL | DAMAGE_REACTION if hit && filter => {
            p.out[0] = match p.mode {
                1 => 0,
                2 if p.kind == DAMAGE_CONTROL => p.damage.saturating_sub(a[0]).max(0),
                2 => scale(p.damage, a[0]),
                3 if p.kind == DAMAGE_CONTROL => {
                    if !compare(p.damage, a[0], a[3]) {
                        return;
                    }
                    apply(p.damage, a[2], a[4]).max(0)
                }
                3 => {
                    if p.damage <= a[0] {
                        return;
                    }
                    a[0].max(0)
                }
                4 => {
                    if p.damage < p.health {
                        return;
                    }
                    if a[1] != 0 {
                        p.health.saturating_sub(1).max(0)
                    } else {
                        0
                    }
                }
                _ => return,
            };
            p.op = op::RECEIVE
        }
        ANTI_BULLET if tick => {
            p.op = op::INTERCEPT;
            p.out[0] = a[0];
            p.out[1] = a[1]
        }
        BLACK_HOLE if tick => {
            p.op = op::PULL;
            p.out[0] = a[0].max(1);
            p.out[1] = a[1];
            p.out[2] = a[2]
        }
        DESTROY_ANIM if death && a[0] > 0 => {
            p.op = op::ANIM;
            p.out[0] = if a[1] != 0 {
                scale(a[0], p.roll).clamp(0, a[0] - 1)
            } else {
                0
            }
        }
        DESTROY_SELF if tick => {
            p.op = op::REMOVE;
            p.out[0] = a[0]
        }
        ECM if tick => {
            p.op = op::DEFLECT;
            p.out[0] = a[0];
            p.out[1] = a[1].max(0)
        }
        GIFT_BOX if !filter => return,
        GIFT_BOX
            if (death && a[1] != 0)
                || (tick
                    && a[1] == 0
                    && (a[2] < 0
                        || p.health as i64 * ONE as i64
                            <= p.strength.max(1) as i64 * a[2] as i64)) =>
        {
            p.op = op::SPAWN;
            p.out[3] = p.mode;
            p.out[0] = a[0].clamp(0, 64);
            p.out[1] = (!death && a[3] != 0) as i32;
            p.out[2] = a[4]
        }
        PUMP if tick && p.used == 0 => {
            p.op = op::MOVE;
            p.out[0] = a[0].max(0);
            p.out[1] = a[1].max(1);
            p.out[2] = a[2];
            p.out[5] = 1;
        }
        SCATTER if tick => {
            p.op = op::FLEE;
            p.out[..4].copy_from_slice(&a[..4]);
        }
        TELEPORT if tick => {
            let impact = matches!(p.mode, 2 | 3) && p.facts & f::WARHEAD != 0;
            let moving = matches!(p.mode, 1 | 3) && (a[0] != 0 || p.facts & f::MOVING != 0);
            if !impact && !moving {
                return;
            }
            p.op = op::WARP;
            p.out[..8].copy_from_slice(&a[..8]);
            if impact {
                // Prefer the detonation over both MoveTo and a stale order.
                p.out[0] = 2;
            }
        }
        TRANSFORM if (start || tick) && p.used == 0 => p.op = op::CHANGE,
        _ => {}
    }
    if p.op != op::NONE {
        p.used = p.used.saturating_add(1);
        p.ready = p.age.saturating_add(p.period.max(0));
    }
}
