// The guest and the engine share this wire format, never pointers or Rust layouts.
// Integers are little endian. Percentages and multipliers use 10,000 = 100%.
pub const ABI: i64 = 0x4b41_4501;
pub const ONE: i32 = 10_000;

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub kind: i32,
    pub event: i32,
    pub age: i32,
    pub frame: i32,
    pub health: i32,
    pub strength: i32,
    pub ammo: i32,
    pub capacity: i32,
    pub money: i32,
    pub damage: i32,
    pub counter: i32,
    pub stacks: i32,
    pub facts: i32,
    pub roll: i32,
    pub used: i32,
    pub ready: i32,
    pub limit: i32,
    pub chance: i32,
    pub period: i32,
    pub delay: i32,
    pub mode: i32,
    pub slot: i32,
    pub args: [i32; 16],
    pub op: i32,
    pub out: [i32; 10],
}
impl Packet {
    pub const SIZE: usize = 49 * 4;
    pub fn encode(&self, buf: &mut [u8]) {
        let fields = [
            self.kind,
            self.event,
            self.age,
            self.frame,
            self.health,
            self.strength,
            self.ammo,
            self.capacity,
            self.money,
            self.damage,
            self.counter,
            self.stacks,
            self.facts,
            self.roll,
            self.used,
            self.ready,
            self.limit,
            self.chance,
            self.period,
            self.delay,
            self.mode,
            self.slot,
        ];
        for (word, val) in buf.chunks_exact_mut(4).zip(
            fields
                .into_iter()
                .chain(self.args)
                .chain([self.op])
                .chain(self.out),
        ) {
            word.copy_from_slice(&val.to_le_bytes());
        }
    }
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() != Self::SIZE {
            return None;
        }
        let mut w = buf
            .chunks_exact(4)
            .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let mut next = || w.next().unwrap_or(0);
        Some(Self {
            kind: next(),
            event: next(),
            age: next(),
            frame: next(),
            health: next(),
            strength: next(),
            ammo: next(),
            capacity: next(),
            money: next(),
            damage: next(),
            counter: next(),
            stacks: next(),
            facts: next(),
            roll: next(),
            used: next(),
            ready: next(),
            limit: next(),
            chance: next(),
            period: next(),
            delay: next(),
            mode: next(),
            slot: next(),
            args: core::array::from_fn(|_| next()),
            op: next(),
            out: core::array::from_fn(|_| next()),
        })
    }
}

// Stable effect numbers. Append new effects without renumbering existing ones.
pub mod kind {
    pub const MANAGER: i32 = 0;
    pub const ANIMATION: i32 = 1;
    pub const ATTACK_BEACON: i32 = 2;
    pub const AUTO_WEAPON: i32 = 3;
    pub const BROADCAST: i32 = 4;
    pub const CRATE_BUFF: i32 = 5;
    pub const COUNTER: i32 = 6;
    pub const COUNT_TRIGGER: i32 = 7;
    pub const AMMO: i32 = 8;
    pub const AMMO_TRIGGER: i32 = 9;
    pub const DAMAGE_SELF: i32 = 10;
    pub const EXTRA_FIRE: i32 = 11;
    pub const FIRE_SUPER: i32 = 12;
    pub const HOST: i32 = 13;
    pub const IMMUNE: i32 = 14;
    pub const INFO: i32 = 15;
    pub const MARK: i32 = 16;
    pub const REVENGE: i32 = 17;
    pub const STACK: i32 = 18;
    pub const STAND: i32 = 19;
    pub const VECTOR: i32 = 20;
    pub const TURRET_SPIN: i32 = 21;
    pub const BODY_SPIN: i32 = 22;
    pub const VAMPIRE: i32 = 23;
    pub const COPY: i32 = 24;
    pub const TRACE: i32 = 25;
    pub const DAMAGE_CONTROL: i32 = 26;
    pub const ANTI_BULLET: i32 = 27;
    pub const BLACK_HOLE: i32 = 28;
    pub const DAMAGE_REACTION: i32 = 29;
    pub const DESELECT: i32 = 30;
    pub const DESTROY_ANIM: i32 = 31;
    pub const DESTROY_SELF: i32 = 32;
    pub const DISABLE_WEAPON: i32 = 33;
    pub const ECM: i32 = 34;
    pub const FREEZE: i32 = 35;
    pub const GIFT_BOX: i32 = 36;
    pub const NO_MONEY_NO_TALK: i32 = 37;
    pub const OVERRIDE_WEAPON: i32 = 38;
    pub const PAINTBALL: i32 = 39;
    pub const PUMP: i32 = 40;
    pub const SCATTER: i32 = 41;
    pub const SPRINGY: i32 = 42;
    pub const TELEPORT: i32 = 43;
    pub const TRANSFORM: i32 = 44;
}
pub mod event {
    pub const BIND: i32 = 1;
    pub const LIFE: i32 = 2;
    pub const TICK: i32 = 3;
    pub const INCOMING: i32 = 4;
    pub const HIT: i32 = 5;
    pub const DEALT: i32 = 6;
    pub const FIRE: i32 = 7;
    pub const DEATH: i32 = 8;
    pub const END: i32 = 9;
    pub const SELECT: i32 = 10;
    pub const START: i32 = 11;
    pub const PICK: i32 = 12;
}
pub mod fact {
    pub const TARGET: i32 = 1;
    pub const MOVING: i32 = 4;
    pub const FILTER: i32 = 8;
    pub const READY: i32 = 32;
    pub const EXPIRED: i32 = 64;
    pub const CHILD: i32 = 128;
    pub const POWERED: i32 = 256;
    pub const WARHEAD: i32 = 512;
}
pub mod op {
    pub const NONE: i32 = 0;
    pub const APPLY: i32 = 1;
    pub const REFRESH: i32 = 2;
    pub const REPLACE: i32 = 3;
    pub const ACTIVATE: i32 = 4;
    pub const EXPIRE: i32 = 5;
    pub const ANIM: i32 = 6;
    pub const ATTRACT: i32 = 7;
    pub const SHOOT: i32 = 8;
    pub const AREA_ATTACH: i32 = 9;
    pub const STATS: i32 = 10;
    pub const WRITE_COUNTER: i32 = 11;
    pub const CHAIN: i32 = 12;
    pub const WRITE_AMMO: i32 = 13;
    pub const HARM: i32 = 14;
    pub const SUPER: i32 = 15;
    pub const SPAWN: i32 = 16;
    pub const PROTECT: i32 = 17;
    pub const DISPLAY: i32 = 18;
    pub const TAG: i32 = 19;
    pub const RETURN_HIT: i32 = 20;
    pub const FOLLOW: i32 = 21;
    pub const MOVE: i32 = 22;
    pub const TURN: i32 = 23;
    pub const HEAL: i32 = 24;
    pub const TRANSFER: i32 = 25;
    pub const RECEIVE: i32 = 26;
    pub const INTERCEPT: i32 = 27;
    pub const PULL: i32 = 28;
    pub const HIDE: i32 = 29;
    pub const REMOVE: i32 = 30;
    pub const DISARM: i32 = 31;
    pub const DEFLECT: i32 = 32;
    pub const STOP: i32 = 33;
    pub const REPLACE_SHOT: i32 = 34;
    pub const TINT: i32 = 35;
    pub const FLEE: i32 = 36;
    pub const SCALE: i32 = 37;
    pub const WARP: i32 = 38;
    pub const CHANGE: i32 = 39;
    pub const UNDO: i32 = 40;
    pub const DETACH: i32 = 41;
}
