//! Apply the primitives selected by the guest through the simulation owners.
//! No entity reference is held over an action that can create/delete objects.
use super::*;
use crate::sim::combat::world_fire::FireVisit;
use crate::sim::ext_modules::{ActionContext, ModuleSource, actions as act, cell_ref, run_action};
use vera20k_wasm_ext::{ActionParams as Params, Status};

pub(super) struct Apply<'a, 'f> {
    pub sim: &'a mut Simulation,
    pub rules: &'a RuleSet,
    pub overlays: Option<&'a OverlayTypeRegistry>,
    pub effects: &'a mut FrameEffects<'f>,
}
pub(super) fn shifted(cell: (u16, u16), x: i32, y: i32) -> (u16, u16) {
    let coord = |n: u16, d: i32| {
        i32::from(n)
            .saturating_add((d as f64 / 256.0).round() as i32)
            .clamp(0, i16::MAX as i32) as u16
    };
    (coord(cell.0, x), coord(cell.1, y))
}
pub(super) fn cell_of(sim: &Simulation, target: TargetKind) -> Option<(u16, u16)> {
    match target {
        TargetKind::Cell(x, y) => Some((x, y)),
        TargetKind::Entity(id) => sim
            .entities()
            .get(id)
            .map(|e| (e.position.rx(), e.position.ry())),
    }
}
impl Simulation {
    pub(super) fn apply_kratos_command(
        &mut self,
        c: Command,
        rules: &RuleSet,
        overlays: Option<&OverlayTypeRegistry>,
        effects: &mut FrameEffects<'_>,
    ) {
        let Some(d) = rules.kratos_ae.definitions.get(c.definition) else {
            return;
        };
        let Some(e) = d.effects.get(c.effect) else {
            return;
        };
        let mut apply = Apply {
            sim: self,
            rules,
            overlays,
            effects,
        };
        let out = c.values;
        match c.operation {
            op::ANIM => apply.anim(c, e),
            op::HARM => apply.harm(c, e),
            op::HEAL => apply.heal(c, c.id, out[0]),
            op::REMOVE => apply.remove(c, c.id, out[0] != 0),
            op::SHOOT => apply.shoot(c, e),
            op::SUPER => apply.super_weapon(c, e),
            op::RETURN_HIT => {
                let enemy = if e.args[4] != 0 {
                    Some(c.source)
                } else {
                    c.target.and_then(TargetKind::object_id)
                };
                if let Some(enemy) = enemy
                    && enemy != c.id
                {
                    if out[1] != 0 {
                        apply.damage(c, enemy, c.id, out[1], None, false)
                    }
                    if !e.types.is_empty() || out[3] >= 0 {
                        apply.emit(c, TargetKind::Entity(enemy), &e.types, out[3]);
                    }
                    apply.attach(c, enemy, &e.attach, &e.chances, &[], c.id, c.initial);
                }
                if out[2] != 0 && c.source != c.id {
                    apply.damage(c, c.source, c.id, out[2], None, false)
                }
            }
            op::RECEIVE => {
                apply.attach(c, c.id, &e.attach, &e.chances, &[], c.source, c.initial);
                if !e.types.is_empty() {
                    apply.anim(c, e)
                }
            }
            op::CHAIN => {
                let recipient = if e.kind == STACK && e.args[4] != 0 {
                    c.source
                } else {
                    c.id
                };
                apply.attach(
                    c, recipient, &e.attach, &e.chances, &e.remove, c.source, c.initial,
                );
            }
            op::TRANSFER => apply.transfer(c, e),
            op::CHANGE | op::UNDO => apply.convert(c, e),
            op::SPAWN => apply.spawn(c, e),
            op::DETACH => {
                if c.child != 0 {
                    if e.kind == ANIMATION {
                        apply.sim.kratos_stop_anim(c.child, rules)
                    } else if c.child != c.id {
                        apply.remove(c, c.child, out[0] == 0)
                    }
                    if let Some(clock) = apply.sim.ext_modules.kratos.clock(c) {
                        clock.child = 0
                    }
                }
            }
            op::FOLLOW
            | op::ATTRACT
            | op::AREA_ATTACH
            | op::MOVE
            | op::TURN
            | op::INTERCEPT
            | op::PULL
            | op::DEFLECT
            | op::FLEE
            | op::WARP => apply.spatial(c, e),
            _ => {}
        }
    }
}

impl Apply<'_, '_> {
    pub(super) fn run(
        &mut self,
        c: Command,
        action: i32,
        target: i64,
        params: Params,
    ) -> Option<i64> {
        let result = run_action(
            self.sim,
            action,
            target,
            &params,
            ActionContext {
                rules: self.rules,
                overlay_registry: self.overlays,
                frame_effects: self.effects,
                text: "",
                trigger_house: Some(c.owner),
                source: ModuleSource::Mod,
            },
        );
        match result {
            Ok((value, Status::Ok)) => Some(value),
            _ => None,
        }
    }
    pub(super) fn attach(
        &mut self,
        c: Command,
        to: u64,
        names: &[String],
        chances: &[i32],
        remove: &[String],
        from: u64,
        initial: u64,
    ) -> bool {
        let Some(unit) = Subject::read(self.sim, self.rules, to) else {
            return false;
        };
        let mut m = std::mem::take(&mut self.sim.ext_modules.kratos);
        let owner = self
            .sim
            .entities()
            .get(from)
            .map_or(c.owner, GameEntity::owner);
        let g = Grant {
            initial,
            ..Grant::direct(from, owner)
        };
        m.remove(to, self.rules, remove);
        let changed = m.attach(self.sim, self.rules, unit, names, chances, g);
        self.sim.ext_modules.kratos = m;
        changed
    }
    fn transfer(&mut self, c: Command, e: &Effect) {
        let party =
            |which| super::planner::resolve_party(which, c.id, c.source, c.initial, c.target);
        let Some(from) = party(c.values[1]) else {
            return;
        };
        let Some(to) = party(c.values[2]) else { return };
        if e.args[4] != 0
            && !self
                .sim
                .entities()
                .get(c.initial)
                .is_some_and(GameEntity::is_alive)
        {
            return;
        }
        let origin = party(e.args[3]).unwrap_or(c.id);
        let mut list = vec![];
        if let Some(h) = self.sim.ext_modules.kratos.holders.get(&from) {
            for a in h
                .effects
                .iter()
                .filter(|a| a.serial != c.serial && a.active && !a.discard)
            {
                let Some(d) = self.rules.kratos_ae.definitions.get(a.definition) else {
                    continue;
                };
                if !e.watch.is_empty() && !e.watch.contains(&d.name)
                    || e.secondary.contains(&d.name)
                {
                    continue;
                }
                let marks = d
                    .effects
                    .iter()
                    .filter(|fx| fx.kind == MARK)
                    .flat_map(|fx| fx.types.iter());
                let mut included = e.only.is_empty();
                let mut excluded = false;
                for m in marks {
                    included |= e.only.contains(m);
                    excluded |= e.except.contains(m)
                }
                if included && !excluded {
                    list.push((a.serial, d.name.clone()))
                }
            }
        }
        if e.kind == TRACE {
            if !e.watch.is_empty() && list.is_empty() {
                return;
            }
            self.attach(c, to, &e.attach, &e.chances, &[], origin, c.initial);
            self.sim
                .ext_modules
                .kratos
                .remove(from, self.rules, &e.remove);
        } else if from != to {
            for (serial, name) in list {
                let single = std::slice::from_ref(&name);
                // Cut only the stack that the receiver actually accepted. A
                // rejected roll, filter or existing stack must not lose a buff.
                if self.attach(c, to, single, &[], &[], origin, c.initial)
                    && c.values[3] != 0
                    && let Some(holder) = self.sim.ext_modules.kratos.holders.get_mut(&from)
                    && let Some(item) = holder.effects.iter_mut().find(|a| a.serial == serial)
                {
                    item.discard = true;
                }
            }
        }
    }
    pub(super) fn remove(&mut self, c: Command, id: u64, peaceful: bool) {
        if !self
            .sim
            .entities()
            .get(id)
            .is_some_and(GameEntity::is_alive)
        {
            return;
        }
        self.run(
            c,
            if peaceful { act::REMOVE } else { act::KILL },
            id as i64,
            Params::default(),
        );
    }
    fn heal(&mut self, c: Command, id: u64, amount: i32) {
        if amount > 0 {
            self.run(
                c,
                act::HEAL,
                id as i64,
                Params {
                    value: amount as i64,
                    ..Params::default()
                },
            );
        } else if amount < 0 {
            self.damage(c, id, c.id, amount.saturating_abs(), None, false)
        }
    }
    fn harm(&mut self, c: Command, e: &Effect) {
        let mut amount = c.values[0];
        if c.values[4] != 0
            && let Some(source) = self.sim.entities().get(c.source)
        {
            amount = (f64::from(amount) * source.effect_firepower_multiplier()) as i32;
        }
        if amount > 0
            && c.values[3] != 0
            && let Some(target) = self.sim.entities().get(c.id)
            && let Some(obj) = entity_object_type(&self.sim.interner, target, self.rules)
        {
            let frame = self.sim.session.binary_frame() as i32;
            self.sim.substrate.update_cloak(c.id, |cloak| {
                cloak.start_uncloaking(
                    frame,
                    obj.cloaking_speed,
                    obj.cloaking_stages(self.rules.general.cloaking_stages),
                    false,
                )
            });
        }
        self.damage(c, c.id, c.source, amount, e.types.first(), c.values[1] != 0);
    }
    pub(super) fn damage(
        &mut self,
        c: Command,
        id: u64,
        from: u64,
        amount: i32,
        warhead: Option<&String>,
        peaceful: bool,
    ) {
        if amount < 0 {
            self.heal(c, id, amount.saturating_abs());
            return;
        }
        if amount == 0 {
            return;
        }
        let Some(unit) = self.sim.entities().get(id) else {
            return;
        };
        if peaceful && amount >= unit.health.current() {
            self.remove(c, id, true);
            return;
        }
        let index = if let Some(name) = warhead {
            self.rules.warhead_index(name)
        } else {
            self.rules
                .warhead_index(&self.rules.bridge_warheads.c4_name)
                .or_else(|| self.rules.warhead_index("SA"))
                .or_else(|| self.rules.warhead_at(0).map(|_| 0))
        };
        if let Some(index) = index {
            let source = self.sim.entities().get(from).map(|e| (from, e.owner()));
            if c.operation == op::HARM && c.values[2] != 0 {
                let Some(wh) = self.rules.warhead_at(index) else {
                    return;
                };
                let event = crate::sim::combat::EntityDamageEvent::direct_receiver(
                    id,
                    amount,
                    0,
                    source.map_or(crate::sim::combat::RAD_NO_ATTACKER, |s| s.0),
                    source.map(|s| s.1),
                    self.sim.interner.intern(&wh.id),
                    crate::sim::combat::ReceiverCallFlags {
                        ignore_defenses: true,
                        arg6: false,
                    },
                );
                self.sim.commit_direct_damage_receiver(
                    self.rules,
                    self.overlays,
                    event,
                    self.effects,
                );
                return;
            }
            self.run(
                c,
                act::DAMAGE,
                id as i64,
                Params {
                    id: index as i32,
                    value: amount as i64,
                    other: source.map_or(0, |s| s.0 as i64),
                    ..Params::default()
                },
            );
        }
    }
    fn anim(&mut self, c: Command, e: &Effect) {
        let slot = if e.kind == DAMAGE_CONTROL || e.kind == DAMAGE_REACTION {
            0
        } else {
            c.values[0] as usize
        };
        if e.kind == ANIMATION && slot == 3 && c.child != 0 {
            self.sim.kratos_stop_anim(c.child, self.rules);
            if let Some(clock) = self.sim.ext_modules.kratos.clock(c) {
                clock.child = 0
            }
        }
        let Some(name) = e.types.get(slot).filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(id) = (0..)
            .map_while(|i| self.rules.anim_type_name_by_index(i).map(|n| (i, n)))
            .find(|(_, n)| n.eq_ignore_ascii_case(name))
            .map(|(i, _)| i)
        else {
            return;
        };
        if e.kind == ANIMATION && slot == 1 {
            if self.sim.ext_modules.kratos.clock(c).is_some()
                && let Some(anim) = self.sim.kratos_hold_anim(c.id, id, self.rules)
                && let Some(clock) = self.sim.ext_modules.kratos.clock(c)
            {
                clock.child = anim
            }
            return;
        }
        let at_cell = e.kind == DESTROY_ANIM
            || slot == 3
            || !self
                .sim
                .entities()
                .get(c.id)
                .is_some_and(GameEntity::is_alive);
        let (action, target) = if at_cell {
            (act::SPAWN_ANIM, cell_ref(c.cell.0, c.cell.1))
        } else {
            (act::ATTACH_ANIM, c.id as i64)
        };
        self.run(
            c,
            action,
            target,
            Params {
                id,
                ..Params::default()
            },
        );
    }
    fn shoot(&mut self, c: Command, e: &Effect) {
        let aim = match c.values[0] {
            1 => c.target,
            2 => Some(TargetKind::Entity(c.source)),
            _ => Some(TargetKind::Cell(c.cell.0, c.cell.1)),
        };
        let Some(aim) = aim else { return };
        let names = if e.kind == EXTRA_FIRE && c.values[1] == 1 {
            &e.secondary
        } else {
            &e.types
        };
        self.emit(c, aim, names, c.values[1])
    }
    fn emit(&mut self, c: Command, aim: TargetKind, names: &[String], slot: i32) {
        if !self
            .sim
            .entities()
            .get(c.id)
            .is_some_and(|u| u.is_alive() && !u.in_limbo())
        {
            return;
        }
        let weapon_index = slot.clamp(0, 1);
        if names.is_empty() {
            if slot < 0 {
                return;
            }
            self.sim.commit_fire_visit(
                FireVisit::Direct {
                    id: c.id,
                    target: aim,
                    weapon_index,
                },
                self.rules,
                self.overlays,
                self.effects,
            );
        } else {
            for name in names.iter().take(16) {
                if let Some(weapon) = self.rules.weapon_index(name) {
                    self.sim.commit_fire_visit(
                        FireVisit::Effect {
                            id: c.id,
                            target: aim,
                            weapon_index,
                            weapon,
                        },
                        self.rules,
                        self.overlays,
                        self.effects,
                    );
                }
            }
        }
    }
    fn super_weapon(&mut self, c: Command, e: &Effect) {
        let Some(cell) = (if c.values[0] != 0 {
            c.target.and_then(|t| cell_of(self.sim, t))
        } else {
            Some(c.cell)
        }) else {
            return;
        };
        for (slot, name) in e.types.iter().enumerate() {
            let Some(index) = self.rules.super_weapon_index(name) else {
                continue;
            };
            if (draw(c.serial, c.id, c.frame, slot as u32) % ONE as u32) as i32
                >= e.chances.get(slot).copied().unwrap_or(ONE)
            {
                continue;
            }
            let Some(name) = self.rules.super_weapon_order.get(index) else {
                continue;
            };
            let key = self.sim.interner.intern(name.as_str());
            if c.values[1] != 0 {
                self.sim.fire_super_weapon(
                    self.rules,
                    c.owner,
                    key,
                    cell,
                    self.overlays,
                    self.effects,
                    false,
                );
            } else {
                self.sim.kratos_launch_effect(
                    self.rules,
                    c.owner,
                    key,
                    cell,
                    self.overlays,
                    self.effects,
                );
            }
        }
    }
    fn convert(&mut self, c: Command, e: &Effect) {
        let Some(current) = self.sim.entities().get(c.id).map(GameEntity::type_ref) else {
            return;
        };
        let name = if c.operation == op::UNDO {
            let Some(old) = c.previous else { return };
            if !e.types.first().is_some_and(|name| {
                self.sim
                    .interner
                    .resolve(current)
                    .eq_ignore_ascii_case(name)
            }) {
                return;
            }
            self.sim.interner.resolve(old)
        } else {
            let Some(name) = e.types.first() else { return };
            name
        };
        let Some(handle) = self.rules.type_handle(name) else {
            return;
        };
        if self
            .run(
                c,
                act::CONVERT,
                c.id as i64,
                Params {
                    id: handle.0 as i32,
                    ..Params::default()
                },
            )
            .is_some()
            && let Some(clock) = self.sim.ext_modules.kratos.clock(c)
        {
            clock.previous = (c.operation == op::CHANGE).then_some(current);
        }
    }
    fn spawn(&mut self, c: Command, e: &Effect) {
        if c.depth >= MAX_DEPTH || c.values[0] <= 0 || self.sim.ext_modules.kratos.spawn_left == 0 {
            return;
        }
        if e.kind == STAND && self.sim.ext_modules.kratos.clock(c).is_none() {
            return;
        }
        let mut types = e.types.clone();
        if e.kind != STAND {
            for (dynamic, id) in [(e.args[5], c.id), (e.args[6], c.source)] {
                if dynamic != 0
                    && let Some(e) = self.sim.entities().get(id)
                {
                    types.push(self.sim.interner.resolve(e.type_ref()).to_owned())
                }
            }
        }
        let mut remaining = c.values[0]
            .min(64)
            .min(self.sim.ext_modules.kratos.spawn_left as i32);
        let mut spawned = false;
        for (slot, name) in types.iter().enumerate() {
            if remaining <= 0 {
                break;
            }
            if e.kind != STAND
                && e.args[11] != 0
                && slot != draw(c.serial, c.id, c.frame, 99) as usize % types.len()
            {
                continue;
            }
            let Some(handle) = self.rules.type_handle(name) else {
                continue;
            };
            let count = if e.kind == STAND {
                1
            } else {
                e.nums.get(slot).copied().unwrap_or(1).clamp(0, remaining)
            };
            for _ in 0..count {
                remaining -= 1;
                let roll = draw(c.serial, c.id, c.frame, remaining as u32);
                if (roll % ONE as u32) as i32 >= e.chances.get(slot).copied().unwrap_or(ONE) {
                    continue;
                }
                let position = if e.kind == STAND {
                    shifted(c.cell, e.offset[0], e.offset[1])
                } else {
                    let span = (e.args[10].clamp(0, 64) * 2 + 1) as u32;
                    let delta = |n: u32| ((n % span) as i32 - (span / 2) as i32) * 256;
                    shifted(c.cell, delta(roll), delta(roll.rotate_left(16)))
                };
                let Some(id) = self
                    .run(
                        c,
                        act::CREATE_OBJECT,
                        cell_ref(position.0, position.1),
                        Params {
                            id: handle.0 as i32,
                            arg: 255,
                            ..Params::default()
                        },
                    )
                    .and_then(|n| (n > 0).then_some(n as u64))
                else {
                    continue;
                };
                spawned = true;
                self.sim.ext_modules.kratos.spawn_left -= 1;
                self.sim
                    .ext_modules
                    .kratos
                    .holders
                    .entry(id)
                    .or_default()
                    .depth = c.depth + 1;
                if e.kind == STAND {
                    if let Some(clock) = self.sim.ext_modules.kratos.clock(c) {
                        clock.child = id
                    }
                } else if let Some(unit) = Subject::read(self.sim, self.rules, id) {
                    let health = if e.args[8] > 0 {
                        e.args[8]
                    } else {
                        (unit.strength as i64 * e.args[7] as i64 / ONE as i64)
                            .clamp(1, unit.strength as i64) as i32
                    };
                    if let Some(child) = self.sim.substrate.entities.get_mut(id) {
                        child.health.set(health.clamp(1, unit.strength))
                    }
                }
                if (e.kind == STAND && e.args[3] & 1 != 0 || e.kind != STAND && e.args[9] != 0)
                    && let Some(target) = c.target
                {
                    self.order(c, id, target, true)
                }
                self.attach(c, id, &e.attach, &[], &e.remove, c.id, c.initial);
            }
        }
        if e.kind == GIFT_BOX && spawned && c.values[1] != 0 {
            self.remove(c, c.id, c.values[2] == 0)
        }
    }
}
