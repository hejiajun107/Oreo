//! Ordered planning pass, separate from applying engine writes. In particular
//! effects attached while processing a command cannot fire in that same pass.
use super::*;

#[derive(Clone, Copy, Default)]
struct Event<'a> {
    kind: i32,
    damage: i32,
    at_health_write: bool,
    slot: i32,
    warhead: &'a str,
    other: Option<TargetKind>,
}
impl Event<'_> {
    fn new(kind: i32) -> Self {
        Self {
            kind,
            ..Self::default()
        }
    }
}
fn listens(kind: i32, event: i32) -> bool {
    match event {
        ev::INCOMING => matches!(
            kind,
            COUNTER | IMMUNE | REVENGE | DAMAGE_REACTION | DAMAGE_CONTROL
        ),
        ev::HIT => kind == ANIMATION,
        ev::DEALT => kind == VAMPIRE,
        ev::FIRE => matches!(kind, EXTRA_FIRE | FIRE_SUPER),
        ev::DEATH => matches!(kind, ANIMATION | STAND | GIFT_BOX | DESTROY_ANIM),
        ev::END => matches!(kind, ANIMATION | STAND | TRANSFORM),
        ev::START => matches!(kind, ANIMATION | TRANSFORM),
        ev::TICK => !matches!(
            kind,
            EXTRA_FIRE
                | FIRE_SUPER
                | REVENGE
                | VAMPIRE
                | DAMAGE_CONTROL
                | DAMAGE_REACTION
                | DESTROY_ANIM
        ),
        _ => false,
    }
}
fn multiply(left: i32, right: i32) -> i32 {
    (left as i64 * right as i64 / ONE as i64).clamp(0, 100 * ONE as i64) as i32
}
fn matches_warhead(e: &Effect, warhead: &str) -> bool {
    if e.kind == IMMUNE {
        listed(&e.only, warhead) || !e.except.is_empty() && !listed(&e.except, warhead)
    } else {
        (e.only.is_empty() || listed(&e.only, warhead)) && !listed(&e.except, warhead)
    }
}
fn active_count(catalog: &Catalog, items: &[Instance], key: &str) -> i32 {
    let Some(index) = catalog.id(key) else {
        return 0;
    };
    items
        .iter()
        .filter(|a| a.definition == index && a.active && !a.discard)
        .count() as i32
}

struct Plan<'a> {
    guest: &'a mut Guest,
    sim: Inputs<'a>,
    rules: &'a RuleSet,
    unit: Subject,
    commands: &'a mut VecDeque<Command>,
    releases: &'a mut VecDeque<Command>,
    terms: Terms,
    event: Event<'a>,
    reacting: bool,
}
impl Plan<'_> {
    fn invoke(&mut self, h: &mut Holder, index: usize, effect_index: usize) {
        let unit = self.unit;
        let catalog = &self.rules.kratos_ae;
        let item = &h.effects[index];
        let Some(d) = catalog.definitions.get(item.definition) else {
            return;
        };
        let Some(e) = d.effects.get(effect_index) else {
            return;
        };
        let event = self.event.kind;
        // PREVENT tests the final HP loss. Replaying earlier effects here
        // would charge shields and reductions twice for the same hit.
        if event == ev::INCOMING
            && self.event.at_health_write
                != (matches!(e.kind, DAMAGE_REACTION | DAMAGE_CONTROL) && e.mode == 4)
        {
            return;
        }
        if !listens(e.kind, event)
            || e.powered
                && !unit.powered
                && !(matches!(event, ev::END | ev::DEATH)
                    && matches!(e.kind, ANIMATION | STAND | TRANSFORM))
            || self.reacting && matches!(e.kind, REVENGE | EXTRA_FIRE | FIRE_SUPER)
        {
            return;
        }
        let Some(clock) = item.clocks.get(effect_index) else {
            return;
        };
        // Constant effects read only their own arguments on TICK. Omit the
        // changing frame inputs so equal descriptors can reuse a guest decision.
        let constant = event == ev::TICK
            && matches!(
                e.kind,
                CRATE_BUFF | IMMUNE | MARK | DESELECT | FREEZE | PAINTBALL
            );
        let age = unit.frame.saturating_sub(item.start).min(i32::MAX as u32) as i32;
        let impact = if e.kind == TELEPORT && matches!(e.mode, 2 | 3) {
            clock.warp_target.map(|(x, y)| TargetKind::Cell(x, y))
        } else {
            None
        };
        let target = impact.or(self.event.other).or(unit.target);
        let watch = e.watch.first().map_or("", String::as_str);
        let counter = h.counters.get(watch).copied();
        let mut matched = match e.kind {
            IMMUNE | DAMAGE_CONTROL | DAMAGE_REACTION | REVENGE => {
                matches_warhead(e, self.event.warhead)
            }
            COUNTER if event == ev::INCOMING => {
                if e.args[5] == 0 || counter.is_none() {
                    return;
                }
                matches_warhead(e, self.event.warhead)
            }
            HOST | GIFT_BOX => e.watch.is_empty() || has_marks(&e.watch, &h.marks),
            COUNTER => counter.is_some(),
            COUNT_TRIGGER => counter.is_some(),
            COPY | TRACE => self
                .sim
                .entities()
                .get(resolve_party(
                    e.args[0],
                    unit.id,
                    item.source,
                    item.initial_source,
                ))
                .is_some_and(GameEntity::is_alive),
            _ => true,
        };
        if e.kind == STACK && e.watch.len() > 1 {
            // Combine comparisons with the authored AND/OR policy.
            let and = e.args[3] != 0;
            matched = and;
            for (i, name) in e.watch.iter().enumerate() {
                let mut test = Packet {
                    kind: STACK,
                    event: ev::TICK,
                    stacks: active_count(catalog, &h.effects, name),
                    chance: ONE,
                    limit: -1,
                    ..Packet::default()
                };
                test.args[0] = e.nums.get(i).copied().unwrap_or(0);
                test.args[1] = match e.secondary.get(i).map(String::as_str) {
                    Some("NE") => 1,
                    Some("LT") => 2,
                    Some("LE") => 3,
                    Some("GT") => 4,
                    Some("GE") => 5,
                    _ => 0,
                };
                if (self.guest.decide(test).op == op::CHAIN) != and {
                    matched = !and;
                    break;
                }
            }
        }
        let mut facts = if matched { f::FILTER } else { 0 };
        if target.is_some() {
            facts |= f::TARGET
        }
        if unit.moving {
            facts |= f::MOVING
        }
        if impact.is_some() {
            facts |= f::WARHEAD
        }
        if clock.child != 0
            && if e.kind == ANIMATION {
                self.sim
                    .anims
                    .get(clock.child)
                    // Native pointer expiry may have detached the held animation
                    // before DEATH. Its stable ID is still ours until another
                    // live object explicitly takes ownership.
                    .is_some_and(|a| a.owner_entity().is_none_or(|owner| owner == unit.id))
            } else {
                self.sim
                    .entities()
                    .get(clock.child)
                    .is_some_and(GameEntity::is_alive)
            }
        {
            facts |= f::CHILD
        }
        let mut stacks = active_count(catalog, &h.effects, watch);
        let mut args = e.args;
        if matches!(e.kind, COUNTER | AMMO) {
            let source = if args[3] != 0 {
                Subject::read(self.sim, self.rules, item.source).unwrap_or(unit)
            } else {
                unit
            };
            let number = match args[4] {
                1 => source.ammo,
                2 => source.health,
                3 => source.capacity,
                4 => source.strength,
                _ => args[0],
            };
            args[0] = number;
            stacks = number;
        }
        if e.kind == INFO {
            args[0] = d
                .duration
                .saturating_add(item.renewed.saturating_sub(item.start).min(i32::MAX as u32) as i32)
        }
        if e.kind == STAND && facts & f::CHILD == 0 && h.depth >= MAX_DEPTH {
            return;
        }
        if e.kind == GIFT_BOX && event == ev::DEATH {
            // opening on death has no remaining initial delay
            facts |= f::EXPIRED;
        }
        if e.kind == EXTRA_FIRE
            && (if self.event.slot == 1 {
                e.secondary.is_empty()
            } else {
                e.types.is_empty()
            })
        {
            return;
        }
        let ordinal = clock.draws;
        let roll = (draw(
            item.serial,
            unit.id,
            if e.kind == OVERRIDE_WEAPON {
                item.start
            } else {
                unit.frame
            },
            (effect_index as u32)
                .wrapping_mul(65537)
                .wrapping_add(if e.kind == OVERRIDE_WEAPON {
                    0
                } else {
                    ordinal
                }),
        ) % ONE as u32) as i32;
        let mut delay = e.delay;
        let mut period = e.period;
        if matches!(e.kind, HOST | GIFT_BOX) {
            let pair = [args[12], args[13]];
            let random = |n: u32| {
                draw(
                    item.serial,
                    unit.id,
                    item.start,
                    (effect_index as u32).wrapping_mul(65537).wrapping_add(n),
                )
            };
            delay = choose(pair, random(0)) as i32;
            period = (choose(pair, random((clock.used as u32).wrapping_add(1))) as i32).max(1);
        }
        if e.kind == OVERRIDE_WEAPON && !e.types.is_empty() {
            let Some(index) = weighted(
                self.guest,
                e.types.len(),
                &e.weights,
                draw(
                    item.serial,
                    unit.id,
                    item.start,
                    0x1772u32 + effect_index as u32,
                ),
            ) else {
                return;
            };
            args[2] = index as i32 + 1;
        }
        let packet = if constant {
            Packet {
                kind: e.kind,
                event,
                args,
                ..Packet::default()
            }
        } else {
            Packet {
                kind: e.kind,
                event,
                age,
                frame: unit.frame as i32,
                health: unit.health,
                strength: unit.strength,
                ammo: unit.ammo,
                capacity: unit.capacity,
                money: unit.money,
                damage: self.event.damage,
                counter: counter.unwrap_or(0),
                stacks,
                facts,
                roll,
                used: clock.used,
                ready: clock.ready,
                limit: e.limit,
                chance: e.chance,
                period,
                delay: if event == ev::DEATH { 0 } else { delay },
                mode: e.mode,
                slot: self.event.slot,
                args,
                ..Packet::default()
            }
        };
        let p = self.guest.decide(packet);
        let item = &mut h.effects[index];
        let clock = &mut item.clocks[effect_index];
        if matches!(e.kind, ANIMATION | STAND) && facts & f::CHILD == 0 {
            clock.child = 0;
        }
        if !constant {
            clock.draws = clock.draws.wrapping_add(1);
        }
        if p.op == op::NONE {
            if e.kind == INFO && event == ev::TICK && clock.display.is_some() {
                self.terms.info = clock.display;
            }
            return;
        }
        clock.ready = p.ready;
        // Scanning an empty area or an empty source costs time but does
        // not consume a limited-use effect. The executor confirms a hit.
        if !matches!(p.op, op::DEFLECT | op::TRANSFER) {
            clock.used = p.used;
        }
        if p.op == op::WARP && p.out[0] == 2 {
            clock.warp_target = None;
        }
        let out = p.out;
        match p.op {
            op::STATS => {
                for (stat, value) in self.terms.stats.iter_mut().zip(out) {
                    *stat = multiply(*stat, value)
                }
                self.terms.range = self.terms.range.saturating_add(out[5]);
                self.terms.cloak |= out[6] & 1 != 0;
                self.terms.decloak |= out[6] & 2 != 0;
                self.terms.crush = self.terms.crush.saturating_add(out[7]);
                self.terms.crushable = self.terms.crushable.saturating_add(out[8]);
                return;
            }
            op::PROTECT => {
                self.terms.immunity |= out[0];
                return;
            }
            op::STOP => {
                self.terms.freeze = true;
                return;
            }
            op::DISARM => {
                if e.kind == NO_MONEY_NO_TALK {
                    self.terms.money_required = out[0];
                } else {
                    self.terms.disarm = true;
                }
                return;
            }
            op::HIDE => {
                self.terms.deselect = true;
                self.terms.unpickable |= out[0] != 0;
                return;
            }
            op::TAG => {
                for key in &e.types {
                    if h.marks.len() < MAX_LINKS && !h.marks.contains(key) {
                        h.marks.push(key.clone())
                    }
                }
                return;
            }
            op::REPLACE_SHOT => {
                if let Some(name) = e.types.get(out[1] as usize) {
                    self.terms.weapon = Some((out[0], name.clone()))
                }
                return;
            }
            op::TINT => {
                // Retain the original owner even if the giver is no longer alive.
                // ReceiverOwn has already been resolved at grant time.
                self.terms.tint =
                    Some((out[0], out[1], (out[2] != 0).then_some(item.source_house)));
                return;
            }
            op::SCALE => {
                for (value, multiplier) in self.terms.scale.iter_mut().zip(out) {
                    *value = multiply(*value, multiplier).clamp(100, 10 * ONE)
                }
                return;
            }
            op::DISPLAY => {
                clock.display = Some(out[0]);
                self.terms.info = clock.display;
                return;
            }
            op::WRITE_COUNTER | op::CHAIN if p.op == op::WRITE_COUNTER || out[1] == 1 => {
                if out[2] != 0 {
                    h.counters.remove(watch);
                } else if !watch.is_empty()
                    && (h.counters.len() < MAX_LINKS || h.counters.contains_key(watch))
                {
                    h.counters.insert(watch.to_string(), out[0]);
                }
                if p.op == op::WRITE_COUNTER {
                    if event == ev::INCOMING {
                        self.event.damage = out[1];
                    }
                    return;
                }
            }
            op::WRITE_AMMO => {
                self.unit.ammo = out[0];
                return;
            }
            op::CHAIN if out[1] == 2 => self.unit.ammo = out[0],
            op::RECEIVE | op::RETURN_HIT => {
                self.event.damage = out[0];
                if p.op == op::RECEIVE && e.attach.is_empty() && e.types.is_empty() {
                    return;
                }
            }
            op::SHOOT if e.kind == AUTO_WEAPON && e.period == 0 => {
                let rof = e
                    .types
                    .first()
                    .and_then(|name| self.rules.weapon(name))
                    .or_else(|| {
                        if !e.types.is_empty() || e.args[1] < 0 {
                            return None;
                        }
                        let entity = self.sim.entities().get(unit.id)?;
                        let object = entity_object_type(self.sim.interner, entity, self.rules)?;
                        crate::sim::combat::combat_weapon::get_weapon(
                            entity,
                            object,
                            e.args[1].clamp(0, 1),
                            self.sim.entities(),
                            self.rules,
                            self.sim.interner,
                        )
                    })
                    .map_or(1, |w| w.rof.max(1));
                clock.ready = age.saturating_add(rof)
            }
            _ => {}
        }
        let previous = if p.op == op::UNDO {
            TransformLayer::expire(&mut h.transforms, item.serial)
        } else {
            None
        };
        let release = match p.op {
            op::UNDO => previous.is_some(),
            op::DETACH => clock.child != 0,
            op::ANIM => e.kind == ANIMATION && out[0] == 3 && clock.child != 0,
            _ => false,
        };
        if !release && (self.commands.len() >= MAX_PENDING || matches!(p.op, op::UNDO | op::DETACH))
        {
            return;
        }
        let mut command = Command {
            id: unit.id,
            owner: if matches!(e.kind, HOST | GIFT_BOX | STAND) {
                item.source_house
            } else {
                unit.owner
            },
            cell: unit.cell,
            target,
            source: item.source,
            initial: item.initial_source,
            serial: item.serial,
            definition: item.definition,
            effect: effect_index,
            operation: p.op,
            values: out,
            frame: unit.frame,
            age,
            child: clock.child,
            previous,
            depth: h.depth,
        };
        if release {
            clock.child = 0;
            self.releases.push_back(command);
        } else if p.op == op::SUPER {
            // Delay counts from a successful shot. Snapshot the target cell
            // now so a disappearing target cannot cancel a scheduled strike.
            if out[0] != 0 {
                let Some(cell) =
                    target.and_then(|t| super::actions::cell_of(self.sim.entities(), t))
                else {
                    return;
                };
                command.target = Some(TargetKind::Cell(cell.0, cell.1));
            }
            for i in 0..out[2].clamp(0, 64) {
                if self.commands.len() >= MAX_PENDING / 2 {
                    break;
                }
                command.frame = unit.frame.saturating_add((args[4] + i * args[5]) as u32);
                self.commands.push_back(command);
            }
        } else {
            self.commands.push_back(command);
        }
    }
    fn run(&mut self, h: &mut Holder, index: usize, event: i32) {
        self.event.kind = event;
        let Some(d) = self
            .rules
            .kratos_ae
            .definitions
            .get(h.effects[index].definition)
        else {
            return;
        };
        for e in 0..d.effects.len() {
            self.invoke(h, index, e)
        }
    }
    fn frame(&mut self, h: &mut Holder) {
        let unit = self.unit;
        let catalog = &self.rules.kratos_ae;
        let mut starts = 0u64;
        h.marks.clear();
        h.blocked.retain(|_, until| *until > unit.frame);
        for index in 0..h.effects.len().min(MAX_STACKS) {
            let a = &h.effects[index];
            let Some(d) = catalog.definitions.get(a.definition) else {
                h.effects[index].discard = true;
                continue;
            };
            let expired = a.discard
                || unit.selling && d.discard_selling
                || unit.in_transport && d.discard_entry;
            let mut facts = 0;
            if expired {
                facts |= f::EXPIRED
            }
            if unit.powered {
                facts |= f::POWERED
            }
            if (!unit.building_up || !d.buildup) && !unit.limbo {
                facts |= f::READY
            }
            let age = unit.frame.wrapping_sub(a.renewed) as i32;
            let mut p = Packet {
                kind: MANAGER,
                event: ev::LIFE,
                age,
                facts,
                health: unit.health,
                strength: unit.strength,
                ..Packet::default()
            };
            p.args[..4].copy_from_slice(&[
                d.duration,
                d.max_health,
                d.min_health,
                d.powered as i32,
            ]);
            let operation = self.guest.decide(p).op;
            let had = a.active;
            let active = operation == op::ACTIVATE;
            if had && !active {
                self.run(h, index, ev::END);
                // A suspended transform can be applied again on power/health recovery.
                for (effect, clock) in d.effects.iter().zip(&mut h.effects[index].clocks) {
                    if effect.kind == TRANSFORM {
                        clock.used = 0;
                        clock.ready = 0;
                    }
                }
            }
            if !had && active {
                starts |= 1 << index
            }
            let a = &mut h.effects[index];
            a.active = active;
            if operation == op::EXPIRE {
                a.discard = true;
                let delay = choose(d.delay, draw(a.serial, unit.id, unit.frame, 0));
                if delay > 0 {
                    h.blocked
                        .insert(a.definition, unit.frame.saturating_add(delay));
                }
            }
        }
        for index in 0..h.effects.len().min(MAX_STACKS) {
            if !h.effects[index].active {
                continue;
            }
            if starts & (1 << index) != 0 {
                self.run(h, index, ev::START)
            }
            self.run(h, index, ev::TICK)
        }
        // A mark counter belongs to its active attachment(s), not to the
        // object's lifetime. A second covering stack keeps it alive.
        if !h.counters.is_empty() && h.effects.iter().any(|a| a.discard) {
            h.counters.retain(|name, _| {
                h.effects.iter().any(|a| {
                    !a.discard
                        && catalog.definitions.get(a.definition).is_some_and(|d| {
                            d.effects
                                .iter()
                                .any(|e| e.kind == COUNTER && e.watch.first() == Some(name))
                        })
                })
            });
        }
    }
}
/// TARGET is the attachment host. Its current attack order is unrelated.
pub(super) fn resolve_party(which: i32, me: u64, source: u64, initial: u64) -> u64 {
    match which {
        1 => source,
        2 | 4 => initial,
        _ => me,
    }
}
impl Manager {
    fn plan_unit(&mut self, sim: &mut Simulation, rules: &RuleSet, unit: Subject) {
        let owner = unit.owner;
        let id = unit.id;
        let catalog = &rules.kratos_ae;
        let binding = catalog.binding(sim.interner.resolve(unit.type_id));
        if let Some(h) = self.holders.get_mut(&id) {
            h.observe_type(catalog, unit.type_id);
        }
        if let Some(binding) = binding
            && !unit.limbo
        {
            let own = Grant {
                own: true,
                ..Grant::direct(id, owner)
            };
            self.attach(
                sim.kratos_inputs(),
                rules,
                unit,
                &binding.attach,
                &binding.chances,
                own,
            );
        }
        let Some(h) = self.holders.get_mut(&id) else {
            return;
        };
        let mut plan = Plan {
            guest: &mut self.guest,
            sim: sim.kratos_inputs(),
            rules,
            unit,
            commands: &mut self.commands,
            releases: &mut self.releases,
            terms: Terms::default(),
            event: Event::default(),
            reacting: false,
        };
        plan.frame(h);
        let ammo = plan.unit.ammo;
        let terms = plan.terms;
        if unit.class == 4 {
            h.projectile_tint = terms.tint;
        }
        let mut next = vec![];
        h.effects.retain(|item| {
            if item.discard {
                if let Some(def) = catalog.definitions.get(item.definition)
                    && !def.next.is_empty()
                {
                    next.push((
                        item.definition,
                        Grant {
                            from: item.source,
                            initial: item.initial_source,
                            owner: item.source_house,
                            own: false,
                            chance: ONE,
                        },
                    ));
                }
            }
            !item.discard
        });
        if terms.deselect
            && unit.class != 4
            && !sim
                .entities()
                .get(id)
                .is_some_and(GameEntity::kratos_deselected)
        {
            crate::sim::world::object_deselect(
                &mut sim.substrate.entities,
                &mut sim.lifecycle_outputs,
                id,
            );
        }
        if let Some(entity) = sim.substrate.entities.get_mut(id) {
            if terms.freeze && !entity.kratos_frozen() {
                // Stop an aim arc already in progress before the new
                // frozen frame suppresses the following aim/idle updates.
                if let Some(barrel) = entity.barrel_facing.as_mut() {
                    let now = barrel.current(unit.frame);
                    barrel.set(now, unit.frame);
                }
            }
            if terms == Terms::default() {
                entity.seldom.kratos_terms = None
            } else if let Some(existing) = entity.seldom.kratos_terms.as_deref_mut() {
                *existing = terms
            } else {
                entity.seldom.kratos_terms = Some(Box::new(terms))
            }
            if ammo != unit.ammo
                && unit.capacity >= 0
                && let Some(current) = entity.ammo_mut()
            {
                current.set_clamped(ammo as i64, unit.capacity);
            }
        }
        for (index, g) in next {
            self.attach(
                sim.kratos_inputs(),
                rules,
                unit,
                &catalog.definitions[index].next,
                &[],
                g,
            );
        }
    }

    fn event(&mut self, sim: Inputs<'_>, rules: &RuleSet, unit: Subject, event: Event<'_>) -> i32 {
        let Some(h) = self.holders.get_mut(&unit.id) else {
            return event.damage;
        };
        let mut plan = Plan {
            guest: &mut self.guest,
            sim,
            rules,
            unit,
            commands: &mut self.commands,
            releases: &mut self.releases,
            terms: Terms::default(),
            event,
            reacting: self.executing,
        };
        for index in 0..h.effects.len().min(MAX_STACKS) {
            let item = &h.effects[index];
            if item.active && !item.discard {
                plan.run(h, index, event.kind);
            } else if event.kind == ev::DEATH && item.active && item.discard {
                // Replacement/removal may have happened in this same frame.
                // There will be no later tick to release the old resources.
                plan.run(h, index, ev::END);
            }
        }
        plan.event.damage
    }
    fn death(&mut self, sim: Inputs<'_>, rules: &RuleSet, unit: Subject) {
        self.event(sim, rules, unit, Event::new(ev::DEATH));
        self.holders.remove(&unit.id);
    }

    /// Runs before native pointer expiry while identity, owner and impact
    /// position can still be read. A second retirement cannot open a gift.
    pub(crate) fn retire_projectile(&mut self, sim: Inputs<'_>, rules: &RuleSet, id: u64) {
        if self.holders.contains_key(&id)
            && let Some(unit) = Subject::read(sim, rules, id)
            && unit.class == 4
        {
            self.death(sim, rules, unit);
        }
        self.deflected_until.remove(&id);
    }

    fn advance(&mut self, sim: &mut Simulation, rules: &RuleSet) {
        // Stable IDs fix the relative order of simultaneous effects. Skip
        // types with no bindings before resolving more expensive owner state.
        self.deflected_until.retain(|&id, until| {
            *until > sim.session.binary_frame()
                && sim.projectiles.get(id).is_some()
                && !sim.object_is_pending_delete(id)
        });
        let mut candidates: Vec<u64> = sim
            .entities()
            .iter_sorted()
            .filter_map(|(id, entity)| {
                if self.holders.contains_key(&id) {
                    return Some(id);
                }
                if !entity.is_alive() || entity.in_limbo() {
                    return None;
                }
                let name = sim.interner.resolve(entity.type_ref());
                let b = rules.kratos_ae.binding(name);
                b.is_some_and(|b| !b.attach.is_empty()).then_some(id)
            })
            .collect();
        for (&id, p) in sim.projectiles.iter() {
            if sim.object_is_pending_delete(id) {
                continue;
            }
            if self.holders.contains_key(&id)
                || p.payload().projectile_type().is_some_and(|name| {
                    rules
                        .kratos_ae
                        .binding(sim.interner.resolve(name))
                        .is_some_and(|b| !b.attach.is_empty())
                })
            {
                candidates.push(id)
            }
        }
        for id in candidates {
            let Some(unit) = Subject::read(sim.kratos_inputs(), rules, id) else {
                continue;
            };
            if unit.health <= 0 {
                self.death(sim.kratos_inputs(), rules, unit);
                if let Some(entity) = sim.substrate.entities.get_mut(id) {
                    entity.seldom.kratos_terms = None
                }
            } else {
                self.plan_unit(sim, rules, unit)
            }
        }
        // A sale, silent removal or passenger disposal can bypass damage.
        // Expire orphaned stand children rather than leaking a new combatant.
        self.holders.retain(|&id, holder| {
            if sim.entities().get(id).is_some() || sim.projectiles.get(id).is_some() {
                return true;
            }
            for item in &holder.effects {
                let Some(d) = rules.kratos_ae.definitions.get(item.definition) else {
                    continue;
                };
                for (slot, (effect, clock)) in d.effects.iter().zip(&item.clocks).enumerate() {
                    if matches!(effect.kind, STAND | ANIMATION) && clock.child != 0 {
                        self.releases.push_back(Command {
                            id,
                            owner: item.source_house,
                            cell: (0, 0),
                            target: None,
                            source: item.source,
                            initial: item.initial_source,
                            serial: item.serial,
                            definition: item.definition,
                            effect: slot,
                            operation: op::DETACH,
                            values: [0; 10],
                            frame: sim.session.binary_frame(),
                            age: 0,
                            child: clock.child,
                            previous: None,
                            depth: holder.depth,
                        })
                    }
                }
            }
            false
        });
    }
}
impl Simulation {
    pub(crate) fn run_kratos_phase(
        &mut self,
        rules: &RuleSet,
        overlays: Option<&OverlayTypeRegistry>,
        effects: &mut FrameEffects<'_>,
    ) {
        if !rules.kratos_ae_enabled() {
            return;
        }
        let mut manager = std::mem::take(self.ext_modules.kratos_mut());
        manager.fly(self, rules, effects);
        manager.advance(self, rules);
        let live_children = manager.holders.values().filter(|h| h.depth > 0).count();
        manager.spawn_left = MAX_SPAWN_PER_PHASE.min(MAX_SPAWN_ALIVE.saturating_sub(live_children));
        *self.ext_modules.kratos_mut() = manager;
        let count = self.ext_modules.kratos().commands.len();
        let releases = self.ext_modules.kratos().releases.len().min(MAX_COMMANDS);
        let mut budget = MAX_COMMANDS - releases;
        self.ext_modules.kratos_mut().executing = true;
        // Never reject an undo because an ordinary action queue filled up.
        // Keep the same per-frame work limit and process only this generation.
        for _ in 0..releases {
            let Some(c) = self.ext_modules.kratos_mut().releases.pop_front() else {
                break;
            };
            self.apply_kratos_command(c, rules, overlays, effects);
        }
        for _ in 0..count {
            if budget == 0 {
                break;
            }
            let Some(c) = self.ext_modules.kratos_mut().commands.pop_front() else {
                break;
            };
            if c.operation == op::SUPER && c.frame > self.session.binary_frame() {
                self.ext_modules.kratos_mut().commands.push_back(c);
                continue;
            }
            self.apply_kratos_command(c, rules, overlays, effects);
            budget -= 1;
        }
        self.ext_modules.kratos_mut().spawn_left = 0;
        self.ext_modules.kratos_mut().executing = false;
    }
}

impl Manager {
    /// The normal module damage decision has already run at this point.
    pub(crate) fn kratos_incoming(
        &mut self,
        sim: Inputs<'_>,
        rules: &RuleSet,
        id: u64,
        from: u64,
        wh: InternedId,
        damage: i32,
        stage: DamageStage,
    ) -> Option<i32> {
        if damage <= 0 || !rules.kratos_ae_enabled() || !self.holders.contains_key(&id) {
            return None;
        }
        let unit = Subject::read(sim, rules, id)?;
        if unit.health <= 0
            || unit.protected
            || (stage == DamageStage::AtHealthWrite && damage < unit.health)
        {
            return None;
        }
        let value = self.event(
            sim,
            rules,
            unit,
            Event {
                kind: ev::INCOMING,
                damage,
                at_health_write: stage == DamageStage::AtHealthWrite,
                warhead: sim.interner.try_resolve(wh).unwrap_or(""),
                other: Some(TargetKind::Entity(from)),
                ..Event::default()
            },
        );
        (value != damage).then_some(value)
    }
    /// Map-level detonation is delivered to its source once, including
    /// empty terrain. Keep the landing cell through any remaining cooldown.
    pub(crate) fn kratos_detonation(&mut self, rules: &RuleSet, source: u64, cell: (u16, u16)) {
        let Some(h) = self.holders.get_mut(&source) else {
            return;
        };
        for item in h.effects.iter_mut().filter(|a| a.active && !a.discard) {
            let Some(d) = rules.kratos_ae.definitions.get(item.definition) else {
                continue;
            };
            for (e, clock) in d.effects.iter().zip(&mut item.clocks) {
                if e.kind == TELEPORT && matches!(e.mode, 2 | 3) {
                    clock.warp_target = Some(cell);
                }
            }
        }
    }
    pub(crate) fn kratos_hit(
        &mut self,
        sim: Inputs<'_>,
        rules: &RuleSet,
        id: u64,
        from: u64,
        wh: InternedId,
        before: i32,
        died: bool,
    ) {
        if !rules.kratos_ae_enabled() {
            return;
        }
        let Some(unit) = Subject::read(sim, rules, id) else {
            return;
        };
        let actual = before.saturating_sub(unit.health.max(0)).max(0);
        let source = Subject::read(sim, rules, from);
        let name = sim.interner.try_resolve(wh).unwrap_or("");
        if actual > 0 {
            self.event(
                sim,
                rules,
                unit,
                Event {
                    kind: ev::HIT,
                    damage: actual,
                    warhead: name,
                    other: Some(TargetKind::Entity(from)),
                    ..Event::default()
                },
            );
            if let Some(s) = source
                && s.id != id
                && s.health > 0
            {
                self.event(
                    sim,
                    rules,
                    s,
                    Event {
                        kind: ev::DEALT,
                        damage: actual,
                        warhead: name,
                        other: Some(TargetKind::Entity(id)),
                        ..Event::default()
                    },
                );
            }
        }
        if let Some(b) = rules.kratos_ae.binding(name) {
            let src = source.unwrap_or(unit);
            let receiver = if b.source { src } else { unit };
            self.attach(
                sim,
                rules,
                receiver,
                &b.attach,
                &b.chances,
                Grant::direct(src.id, src.owner),
            );
            if let Some(s) = source {
                self.attach(
                    sim,
                    rules,
                    s,
                    &b.get,
                    &b.chances,
                    Grant::direct(id, unit.owner),
                );
            }
        }
        if died || unit.health <= 0 {
            self.death(sim, rules, unit)
        }
    }
    pub(crate) fn kratos_fire(
        &mut self,
        sim: Inputs<'_>,
        rules: &RuleSet,
        id: u64,
        target: TargetKind,
        slot: i32,
        weapon: &str,
    ) {
        if !rules.kratos_ae_enabled() || self.executing {
            return;
        }
        let Some(unit) = Subject::read(sim, rules, id) else {
            return;
        };
        self.event(
            sim,
            rules,
            unit,
            Event {
                kind: ev::FIRE,
                other: Some(target),
                slot,
                ..Event::default()
            },
        );
        for name in [weapon, sim.interner.resolve(unit.type_id)] {
            if let Some(b) = rules.kratos_ae.binding(name) {
                self.attach(
                    sim,
                    rules,
                    unit,
                    &b.feedback,
                    &b.feedback_chances,
                    Grant::direct(id, unit.owner),
                );
            }
        }
    }
    pub(crate) fn kratos_deploy(
        &mut self,
        sim: Inputs<'_>,
        rules: &RuleSet,
        id: u64,
        receiver: u64,
        deployed: bool,
    ) {
        if !rules.kratos_ae_enabled() {
            return;
        }
        let Some(unit) = Subject::read(sim, rules, receiver) else {
            return;
        };
        let base = sim
            .entities()
            .get(id)
            .map_or(unit.type_id, GameEntity::type_ref);
        if let Some(b) = rules.kratos_ae.binding(sim.interner.resolve(base)) {
            let list = if deployed { &b.deploy } else { &b.undeploy };
            self.attach(
                sim,
                rules,
                unit,
                list,
                &[],
                Grant::direct(receiver, unit.owner),
            );
        }
    }
}
