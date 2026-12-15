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
pub(super) fn cell_of(
    entities: &crate::sim::entity_store::EntityStore,
    target: TargetKind,
) -> Option<(u16, u16)> {
    match target {
        TargetKind::Cell(x, y) => Some((x, y)),
        TargetKind::Entity(id) => entities.get(id).map(|e| (e.position.rx(), e.position.ry())),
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
        // A delayed acquisition must still have a live attachment and an
        // empty slot. A superseded/expired command must never create an
        // orphan stand, leave an idle anim or permanently change an object.
        let acquires = c.operation == op::CHANGE
            || c.operation == op::SPAWN && e.kind == STAND
            || c.operation == op::ANIM && e.kind == ANIMATION && c.values[0] == 1;
        if acquires
            && !self
                .ext_modules
                .kratos()
                .holders
                .get(&c.id)
                .is_some_and(|h| {
                    h.effects.iter().any(|a| {
                        a.serial == c.serial
                            && a.active
                            && !a.discard
                            && a.clocks.get(c.effect).is_some_and(|clock| clock.child == 0)
                            && (c.operation != op::CHANGE
                                || !h.transforms.iter().any(|layer| layer.serial == c.serial))
                    })
                })
        {
            return;
        }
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
        let Some(unit) = Subject::read(self.sim.kratos_inputs(), self.rules, to) else {
            return false;
        };
        let mut m = std::mem::take(self.sim.ext_modules.kratos_mut());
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
        let changed = m.attach(
            self.sim.kratos_inputs(),
            self.rules,
            unit,
            names,
            chances,
            g,
        );
        *self.sim.ext_modules.kratos_mut() = m;
        changed
    }
    fn transfer(&mut self, c: Command, e: &Effect) {
        let from = super::planner::resolve_party(c.values[1], c.id, c.source, c.initial);
        if !self
            .sim
            .entities()
            .get(from)
            .is_some_and(GameEntity::is_alive)
        {
            return;
        }
        let mut list = vec![];
        if let Some(h) = self.sim.ext_modules.kratos().holders.get(&from) {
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
                    || d.effects.iter().any(|fx| fx.kind == COPY)
                    || e.args[4] != 0
                        && !self
                            .sim
                            .entities()
                            .get(a.source)
                            .is_some_and(GameEntity::is_alive)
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
                    list.push((a.serial, d.name.clone(), a.source))
                }
            }
        }
        if list.is_empty() && (e.kind == COPY || !e.watch.is_empty() || !e.only.is_empty()) {
            return;
        }
        let targets = |which| match which {
            2 => {
                let mut sources = Vec::new();
                for &(_, _, id) in &list {
                    if !sources.contains(&id) {
                        sources.push(id);
                    }
                }
                sources
            }
            _ => vec![super::planner::resolve_party(
                which, c.id, c.source, c.initial,
            )],
        };
        let mut applied = false;
        if e.kind == TRACE {
            let origins = if e.args[3] == 2 && list.is_empty() {
                vec![c.initial]
            } else {
                targets(e.args[3])
            };
            for to in targets(c.values[2]) {
                for &origin in &origins {
                    applied |= self.attach(c, to, &e.attach, &e.chances, &[], origin, origin);
                }
            }
            if !e.remove.is_empty() {
                self.sim
                    .ext_modules
                    .kratos_mut()
                    .remove(c.id, self.rules, &e.remove);
                applied = true;
            }
        } else {
            let destinations = targets(c.values[2]);
            for (serial, name, source) in list {
                let origin = super::planner::resolve_party(e.args[3], c.id, c.source, source);
                let single = std::slice::from_ref(&name);
                let recipients: &[u64] = if c.values[2] == 4 {
                    std::slice::from_ref(&source)
                } else {
                    &destinations
                };
                let mut accepted = false;
                for &to in recipients {
                    if from != to {
                        accepted |= self.attach(c, to, single, &[], &[], origin, source);
                    }
                }
                applied |= accepted;
                // Cut only the stack that a receiver actually accepted.
                if accepted
                    && c.values[3] != 0
                    && let Some(holder) = self.sim.ext_modules.kratos_mut().holders.get_mut(&from)
                    && let Some(item) = holder.effects.iter_mut().find(|a| a.serial == serial)
                {
                    item.discard = true;
                }
            }
        }
        if applied && let Some(clock) = self.sim.ext_modules.kratos_mut().clock(c) {
            clock.used = clock.used.saturating_add(1);
        }
    }
    pub(super) fn remove(&mut self, c: Command, id: u64, peaceful: bool) {
        if self.sim.projectiles.get(id).is_some() {
            if !self.sim.object_is_pending_delete(id) {
                self.sim.projectiles.neuter(id);
                self.sim.retire_non_entity_object(
                    id,
                    crate::sim::world::UninitContext::new(self.rules).with_effects(self.effects),
                );
            }
            return;
        }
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
            if self.sim.ext_modules.kratos_mut().clock(c).is_some()
                && let Some(anim) = self.sim.kratos_hold_anim(c.id, id, self.rules)
                && let Some(clock) = self.sim.ext_modules.kratos_mut().clock(c)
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
            c.target.and_then(|t| cell_of(self.sim.entities(), t))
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
            && c.operation == op::CHANGE
            && let Some(converted) = self.sim.entities().get(c.id).map(GameEntity::type_ref)
            && let Some(h) = self.sim.ext_modules.kratos_mut().holders.get_mut(&c.id)
        {
            // An unrelated native conversion supersedes the old chain.
            if h.transforms
                .last()
                .is_some_and(|top| top.converted != current)
            {
                h.transforms.clear();
            }
            h.transforms.push(TransformLayer {
                serial: c.serial,
                original: current,
                converted,
            });
        }
    }
    fn gift_position(&self, c: Command, radius: i32, roll: u32, empty: bool) -> (u16, u16) {
        if radius == 0 {
            return c.cell;
        }
        let side = (radius * 2 + 1) as u32;
        let count = side * side;
        // Search a bounded area in deterministic order with a random start.
        // Placement still passes the normal native admission checks.
        let offset = roll % count;
        for i in 0..count {
            let ix = (offset + i) % count;
            let (x, y) = shifted(
                c.cell,
                ((ix % side) as i32 - radius) * 256,
                ((ix / side) as i32 - radius) * 256,
            );
            if !empty
                || self
                    .sim
                    .path_grid()
                    .and_then(|g| g.cell(x, y))
                    .is_some_and(|v| v.ground_walkable)
                    && self.sim.substrate.occupancy.is_empty_on_layer(
                        x,
                        y,
                        crate::sim::movement::locomotor::MovementLayer::Ground,
                    )
            {
                return (x, y);
            }
        }
        c.cell
    }
    fn spawn(&mut self, c: Command, e: &Effect) {
        if c.depth >= MAX_DEPTH
            || c.values[0] <= 0
            || self.sim.ext_modules.kratos_mut().spawn_left == 0
        {
            return;
        }
        if e.kind == STAND && self.sim.ext_modules.kratos_mut().clock(c).is_none() {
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
        let total = c.values[0]
            .min(64)
            .min(self.sim.ext_modules.kratos().spawn_left as i32);
        let parent = Subject::read(self.sim.kratos_inputs(), self.rules, c.id);
        let mut spawned = false;
        let mut selected = Vec::with_capacity(total as usize);
        if e.kind != STAND && e.args[11] != 0 {
            for i in 0..total {
                if let Some(slot) = weighted(
                    &mut self.sim.ext_modules.kratos_mut().guest,
                    types.len(),
                    &e.weights,
                    draw(c.serial, c.id, c.frame, 100 + i as u32),
                ) {
                    selected.push(slot);
                }
            }
        } else {
            for slot in 0..types.len() {
                let count = e
                    .nums
                    .get(slot)
                    .copied()
                    .unwrap_or(1)
                    .clamp(0, total - selected.len() as i32);
                selected.extend(std::iter::repeat_n(slot, count as usize));
            }
        }
        for (ix, slot) in selected.into_iter().enumerate() {
            let Some(handle) = self.rules.type_handle(&types[slot]) else {
                continue;
            };
            let roll = draw(c.serial, c.id, c.frame, (total - 1 - ix as i32) as u32);
            if (roll % ONE as u32) as i32 >= e.chances.get(slot).copied().unwrap_or(ONE) {
                continue;
            }
            let position = if e.kind == STAND {
                shifted(c.cell, e.offset[0], e.offset[1])
            } else {
                self.gift_position(c, e.args[10].clamp(0, 64), roll, c.values[3] != 0)
            };
            let place = |world: &mut Self, pos: (u16, u16)| {
                world
                    .run(
                        c,
                        act::CREATE_OBJECT,
                        cell_ref(pos.0, pos.1),
                        Params {
                            id: handle.0 as i32,
                            arg: 255,
                            ..Params::default()
                        },
                    )
                    .and_then(|n| (n > 0).then_some(n as u64))
            };
            let Some(id) = place(self, position).or_else(|| {
                // Native placement can refuse a gift on top of a vehicle
                // owned by a different house. Retry once on free ground,
                // never force placement or change the assigned house.
                if e.kind == STAND {
                    return None;
                }
                let alternative =
                    self.gift_position(c, e.args[10].clamp(1, 64), roll.rotate_left(9), true);
                if alternative == position {
                    return None;
                }
                place(self, alternative)
            }) else {
                continue;
            };
            spawned = true;
            self.sim.ext_modules.kratos_mut().spawn_left -= 1;
            self.sim
                .ext_modules
                .kratos_mut()
                .holders
                .entry(id)
                .or_default()
                .depth = c.depth + 1;
            if e.kind == STAND {
                if let Some(clock) = self.sim.ext_modules.kratos_mut().clock(c) {
                    clock.child = id
                }
            } else if let Some(unit) = Subject::read(self.sim.kratos_inputs(), self.rules, id) {
                let health = if e.args[14] != 0 && parent.is_some_and(|p| p.health > 0) {
                    parent.map_or(unit.strength, |p| p.health)
                } else if e.args[8] > 0 {
                    e.args[8]
                } else {
                    (unit.strength as i64 * e.args[7] as i64 / ONE as i64)
                        .clamp(1, unit.strength as i64) as i32
                };
                if let Some(child) = self.sim.substrate.entities.get_mut(id) {
                    child.health.set(health.clamp(1, unit.strength));
                    if e.args[15] != 0
                        && let Some(src) = parent
                        && let Some(ammo) = child.ammo_mut()
                    {
                        ammo.set_clamped(src.ammo as i64, ammo.max());
                    }
                }
            }
            if (e.kind == STAND && e.args[3] & 1 != 0 || e.kind != STAND && e.args[9] != 0)
                && let Some(target) = c.target
            {
                self.order(c, id, target, true)
            }
            let chances = if e.kind == STAND {
                &e.chances
            } else {
                &e.grants
            };
            self.attach(c, id, &e.attach, chances, &e.remove, c.id, c.initial);
        }
        if e.kind == GIFT_BOX && spawned && c.values[1] != 0 {
            self.remove(c, c.id, c.values[2] == 0)
        }
    }
}
