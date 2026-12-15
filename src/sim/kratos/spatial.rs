//! Spatial primitives for the Kratos decision module. All scans are stable
//! by distance then id, and all movement uses the engine's placement owners.
use super::actions::{Apply, cell_of, shifted};
use super::*;
use crate::sim::ext_modules::{actions as act, cell_ref};
use crate::sim::movement::ground_pose::{position_world_coord, position_world_xy};
use crate::sim::projectile::{ProjectileCoord, ProjectileTarget};
use vera20k_wasm_ext::ActionParams as Params;

#[derive(Clone, Copy, Debug, Hash, Serialize, Deserialize)]
pub(super) struct Flight {
    start: u32,
    frames: i32,
    gravity: i32,
}

fn distance(a: [i32; 2], b: [i32; 2]) -> i32 {
    let x = i64::from(a[0]) - i64::from(b[0]);
    let y = i64::from(a[1]) - i64::from(b[1]);
    (x.saturating_mul(x).saturating_add(y.saturating_mul(y)))
        .isqrt()
        .min(i32::MAX as i64) as i32
}
fn center(cell: (u16, u16)) -> [i32; 2] {
    [i32::from(cell.0) * 256 + 128, i32::from(cell.1) * 256 + 128]
}
fn inside(d: i32, range: [i32; 2]) -> bool {
    d >= range[0] && (range[1] < 0 || d <= range[1])
}

impl Manager {
    pub(super) fn fly(
        &mut self,
        sim: &mut Simulation,
        rules: &RuleSet,
        effects: &mut FrameEffects<'_>,
    ) {
        let frame = sim.session.binary_frame();
        self.flights.retain(|id, f| {
            if !sim
                .entities()
                .get(*id)
                .is_some_and(|u| u.is_alive() && !u.in_limbo())
            {
                return false;
            }
            let age = frame.saturating_sub(f.start).min(f.frames as u32) as i32;
            let height = f.gravity.saturating_mul(age).saturating_mul(f.frames - age) / 2;
            sim.set_object_height(*id, height.clamp(0, 4096), rules, effects);
            age < f.frames
        });
    }
}

impl Apply<'_, '_> {
    pub(super) fn order(&mut self, c: Command, id: u64, target: TargetKind, attack: bool) {
        let mut p = Params {
            arg: if attack {
                MissionType::Attack
            } else {
                MissionType::Move
            }
            .id() as i32,
            ..Params::default()
        };
        match target {
            TargetKind::Entity(other) => p.other = other as i64,
            TargetKind::Cell(x, y) => p.cell = cell_ref(x, y),
        }
        self.run(c, act::SET_MISSION, id as i64, p);
    }
    fn warp(&mut self, c: Command, id: u64, cell: (u16, u16)) -> bool {
        self.run(
            c,
            act::TELEPORT,
            id as i64,
            Params {
                cell: cell_ref(cell.0, cell.1),
                arg: 1,
                ..Params::default()
            },
        )
        .is_some()
    }
    fn push(&mut self, c: Command, id: u64, cell: (u16, u16), force: i32, frames: i32) -> bool {
        self.run(
            c,
            act::PUSH,
            id as i64,
            Params {
                cell: cell_ref(cell.0, cell.1),
                value: force as i64,
                value2: frames as i64,
                ..Params::default()
            },
        )
        .is_some()
    }
    fn stand(&mut self, c: Command, e: &Effect) {
        let Some(master) = self.sim.entities().get(c.id) else {
            return;
        };
        let body = master.body_facing;
        let ammo = master.ammo().map(|a| a.current());
        let target = master.attack_target.target();
        let flags = c.values[4];
        let desired = shifted(c.cell, c.values[1], c.values[2]);
        let Some(child) = self.sim.entities().get(c.child) else {
            return;
        };
        if (child.position.rx(), child.position.ry()) != desired {
            self.warp(c, c.child, desired);
        }
        let Some(child) = self.sim.substrate.entities.get_mut(c.child) else {
            return;
        };
        if flags & 2 != 0
            && let (Some(stock), Some(ammo)) = (ammo, child.ammo_mut())
        {
            ammo.set_clamped(stock as i64, ammo.max());
        }
        if flags & 4 != 0 {
            let frame = self.sim.session.binary_frame();
            child.body_facing.snap(
                body.current(frame)
                    .wrapping_add((e.args[5] as u16).wrapping_mul(4096)),
                frame,
            );
        }
        if flags & 1 != 0
            && child.attack_target.target() != target
            && (target.is_some() || flags & 8 != 0)
        {
            let _ = self
                .sim
                .assign_target_represented(c.child, target, self.rules, self.effects);
        }
    }
    fn moving(&mut self, c: Command, e: &Effect) {
        let v = c.values;
        let Some(unit) = self.sim.entities().get(c.id) else {
            return;
        };
        let nav = unit.navigation.nav_com().map(TargetKind::from);
        match c.operation {
            op::TURN => {
                let frame = self.sim.session.binary_frame();
                if let Some(entity) = self.sim.substrate.entities.get_mut(c.id) {
                    let facing = if v[1] != 0 {
                        let Some(barrel) = entity.barrel_facing.as_mut() else {
                            return;
                        };
                        barrel
                    } else {
                        &mut entity.body_facing
                    };
                    let next = facing
                        .current(frame)
                        .wrapping_add((v[0] as u16).wrapping_mul(256));
                    facing.snap(next, frame);
                }
            }
            op::FLEE => {
                let (x, y) = if v[0] == 0 && v[1] == 0 {
                    let n = draw(c.serial, c.id, c.frame, 77);
                    let x = if n & 1 == 0 { 512 } else { -512 };
                    (x, if n & 2 == 0 { 512 } else { -512 })
                } else {
                    (v[0], v[1])
                };
                let (x, y) = shifted(c.cell, x, y);
                self.order(c, c.id, TargetKind::Cell(x, y), false)
            }
            op::WARP => {
                let dest = if v[0] == 2 {
                    c.target.and_then(|t| cell_of(self.sim.entities(), t))
                } else if v[0] != 0 {
                    Some(shifted(c.cell, v[1], v[2]))
                } else {
                    nav.or(c.target)
                        .and_then(|t| cell_of(self.sim.entities(), t))
                };
                let Some(dest) = dest else { return };
                let mut dest = shifted(dest, v[4], v[5]);
                let d = distance(center(c.cell), center(dest));
                if d == 0 || !inside(d, e.range) {
                    return;
                }
                if e.args[8] > 0 && d > e.args[8] {
                    let component = |a: u16, b: u16| {
                        ((b as i64 - a as i64) * 256 * e.args[8] as i64 / d as i64) as i32
                    };
                    dest = shifted(
                        c.cell,
                        component(c.cell.0, dest.0),
                        component(c.cell.1, dest.1),
                    );
                }
                if self.warp(c, c.id, dest) && v[7] != 0 {
                    self.run(c, act::CLEAR_TARGET, c.id as i64, Params::default());
                }
            }
            op::MOVE if v[5] != 0 => {
                // Start a ballistic impulse. The normal push owner resolves traversability,
                // and the height owner publishes layer and occupancy changes until landing.
                if !matches!(
                    unit.category(),
                    EntityCategory::Unit | EntityCategory::Infantry
                ) {
                    return;
                }
                let origin = cell_of(self.sim.entities(), TargetKind::Entity(c.source))
                    .filter(|&cell| cell != c.cell);
                let range = v[0].clamp(0, 8192);
                let frames = (range / 32).clamp(4, 96);
                let (aim, amount) = match origin {
                    Some(src) if v[2] == 0 => (src, -range),
                    _ => (shifted(c.cell, 512, 0), range),
                };
                if self.push(c, c.id, aim, amount, frames) {
                    self.sim.ext_modules.kratos_mut().flights.insert(
                        c.id,
                        Flight {
                            start: self.sim.session.binary_frame(),
                            frames,
                            gravity: v[1].clamp(1, 256),
                        },
                    );
                }
            }
            op::MOVE => {
                let (dx, dy) = (v[0], v[1]);
                let to = if v[4] != 0 {
                    c.target.and_then(|t| cell_of(self.sim.entities(), t))
                } else {
                    let largest = dx.saturating_abs().max(dy.saturating_abs()).max(1);
                    let dir = |d: i32| (d as i64 * 2048 / largest as i64) as i32;
                    Some(shifted(c.cell, dir(dx), dir(dy)))
                };
                if let Some(to) = to {
                    let length = if v[3] > 0 {
                        v[3]
                    } else {
                        distance([0, 0], [dx, dy])
                    };
                    if length > 0 {
                        self.push(c, c.id, to, length, 1);
                    }
                    if v[2] != 0 {
                        self.sim.set_object_height(
                            c.id,
                            v[2].clamp(0, 4096),
                            self.rules,
                            self.effects,
                        )
                    }
                }
            }
            _ => {}
        }
    }
    fn targets(&self, c: Command, e: &Effect) -> Vec<(i32, u64)> {
        let origin = self
            .sim
            .entities()
            .get(c.id)
            .map_or_else(|| center(c.cell), |u| position_world_xy(&u.position));
        let mut candidates = vec![];
        for (id, entity) in self.sim.entities().iter_sorted() {
            if id == c.id || !entity.is_alive() || entity.in_limbo() {
                continue;
            }
            let d = distance(origin, position_world_xy(&entity.position));
            if !inside(d, e.range) {
                continue;
            }
            let Some(unit) = Subject::read(self.sim.kratos_inputs(), self.rules, id) else {
                continue;
            };
            let marks = self
                .sim
                .ext_modules
                .kratos()
                .holders
                .get(&id)
                .map_or(&[][..], |h| h.marks.as_slice());
            if !e
                .filter
                .accepts(self.sim.kratos_inputs(), unit, c.owner, marks)
            {
                continue;
            }
            if e.kind == ATTACK_BEACON
                && !e.types.is_empty()
                && !listed(&e.types, self.sim.interner.resolve(unit.type_id))
            {
                continue;
            }
            if e.kind == ATTACK_BEACON && unit.target.is_some() && c.values[1] == 0 {
                continue;
            }
            candidates.push((d, id));
        }
        candidates.sort_unstable();
        candidates
    }
    fn area(&mut self, c: Command, e: &Effect) {
        let limit = match c.operation {
            op::AREA_ATTACH | op::ATTRACT => c.values[0],
            _ => -1,
        };
        let mut count = 0;
        for (distance, id) in self.targets(c, e) {
            let mut p = Packet {
                kind: MANAGER,
                event: ev::SELECT,
                counter: distance,
                stacks: count,
                chance: ONE,
                facts: f::FILTER,
                ..Packet::default()
            };
            p.args[..3].copy_from_slice(&[e.range[0], e.range[1], limit]);
            if self.sim.ext_modules.kratos_mut().guest.decide(p).op != op::APPLY {
                break;
            }
            match c.operation {
                op::AREA_ATTACH => {
                    self.attach(c, id, &e.attach, &e.chances, &[], c.id, c.initial);
                    if !e.secondary.is_empty() {
                        self.attach(c, c.id, &e.secondary, &[], &[], id, c.initial);
                    }
                }
                op::ATTRACT => self.order(c, id, TargetKind::Entity(c.id), true),
                op::PULL => {
                    self.push(c, id, c.cell, c.values[0].min(distance), 1);
                    if c.values[1] != 0 && (e.args[3] <= 0 || c.age % e.args[3] == 0) {
                        self.damage(c, id, c.id, c.values[1], e.types.first(), false)
                    }
                    // The receiver can retaliate. Clear its newly selected target too.
                    if c.values[2] != 0 {
                        self.run(c, act::CLEAR_TARGET, id as i64, Params::default());
                    }
                }
                _ => {}
            }
            count += 1;
        }
        if e.filter.projectile {
            self.projectiles(c, e)
        }
    }

    fn projectiles(&mut self, c: Command, e: &Effect) {
        let mut targets = vec![];
        let direct = self.sim.projectiles.get(c.id).is_some();
        let frame = self.sim.session.binary_frame();
        for (&id, bullet) in self.sim.projectiles.iter() {
            if direct && id != c.id || self.sim.object_is_pending_delete(id) {
                continue;
            }
            let source = bullet.source_id();
            if c.operation == op::DEFLECT
                && self
                    .sim
                    .ext_modules
                    .kratos()
                    .deflected_until
                    .get(&id)
                    .is_some_and(|&until| until > frame)
            {
                continue;
            }
            let pos = bullet.position();
            let d = distance(center(c.cell), [pos.x, pos.y]);
            if !direct && !inside(d, e.range) {
                continue;
            }
            if !direct {
                let Some(subject) = Subject::read(self.sim.kratos_inputs(), self.rules, id) else {
                    continue;
                };
                let marks = self
                    .sim
                    .ext_modules
                    .kratos()
                    .holders
                    .get(&id)
                    .map_or(&[][..], |h| h.marks.as_slice());
                if !e
                    .filter
                    .accepts(self.sim.kratos_inputs(), subject, c.owner, marks)
                {
                    continue;
                }
            }
            if c.operation == op::INTERCEPT
                && e.args[2] == 0
                && bullet.target() != ProjectileTarget::Entity(c.id)
            {
                continue;
            }
            targets.push((d, id, source, bullet.last_target_position()));
        }
        targets.sort_unstable_by_key(|&(d, id, ..)| (d, id));
        let mut deflected = false;
        for (index, (_, id, source, old)) in targets.into_iter().enumerate() {
            match c.operation {
                op::INTERCEPT => {
                    self.remove(c, id, true);
                    if c.values[0] != 0 {
                        break;
                    }
                }
                op::DEFLECT | op::PULL => {
                    let aim = if c.operation == op::PULL {
                        Some(c.id)
                    } else if c.values[0] != 0 && e.args[2] != 0 {
                        self.sim
                            .entities()
                            .get(c.source)
                            .and_then(|u| match u.attack_target.target() {
                                Some(TargetKind::Entity(other)) => Some(other),
                                _ => None,
                            })
                            .or(Some(source))
                    } else if c.values[0] != 0 {
                        Some(source)
                    } else if (draw(c.serial, id, c.frame, 0xeded) % ONE as u32) < e.args[3] as u32
                    {
                        let old_target = self.sim.projectiles.get(id).map(|b| b.target());
                        let choices: Vec<_> = self
                            .targets(c, e)
                            .into_iter()
                            .filter_map(|(_, tid)| {
                                (e.args[4] == 0
                                    || old_target != Some(ProjectileTarget::Entity(tid)))
                                .then_some(tid)
                            })
                            .collect();
                        choices
                            .get(draw(c.serial, id, c.frame, 0x1ad) as usize % choices.len().max(1))
                            .copied()
                    } else {
                        None
                    };
                    let destination = aim.and_then(|who| {
                        self.sim.entities().get(who).map(|u| {
                            let p = position_world_coord(&u.position);
                            (
                                ProjectileTarget::Entity(who),
                                ProjectileCoord {
                                    x: p.x,
                                    y: p.y,
                                    z: p.z,
                                },
                            )
                        })
                    });
                    let (target, pos) = destination.unwrap_or_else(|| {
                        let n = draw(c.serial, id, c.frame, index as u32);
                        let span = if e.range[1] <= 0 {
                            256
                        } else {
                            e.range[1].clamp(1, 8192)
                        };
                        let delta = |x: u32| (x % (2 * span as u32 + 1)) as i32 - span;
                        let x = old.x.saturating_add(delta(n)).clamp(0, 0x7fffff);
                        let y = old
                            .y
                            .saturating_add(delta(n.rotate_left(16)))
                            .clamp(0, 0x7fffff);
                        (
                            ProjectileTarget::Cell {
                                rx: (x / 256) as u16,
                                ry: (y / 256) as u16,
                            },
                            ProjectileCoord { x, y, z: old.z },
                        )
                    });
                    self.sim.projectiles.kratos_redirect(id, target, pos);
                    deflected |= c.operation == op::DEFLECT;
                    if c.operation == op::DEFLECT && c.values[1] > 0 {
                        self.sim
                            .ext_modules
                            .kratos_mut()
                            .deflected_until
                            .insert(id, frame.saturating_add(c.values[1] as u32));
                    }
                }
                op::AREA_ATTACH => {
                    if c.values[1] >= 0 && index >= c.values[1] as usize {
                        break;
                    }
                    self.attach(c, id, &e.attach, &e.chances, &[], c.id, c.initial);
                }
                _ => {}
            }
        }
        if deflected && let Some(clock) = self.sim.ext_modules.kratos_mut().clock(c) {
            clock.used = clock.used.saturating_add(1);
        }
    }
    pub(super) fn spatial(&mut self, c: Command, e: &Effect) {
        match c.operation {
            op::FOLLOW => self.stand(c, e),
            op::MOVE | op::TURN | op::FLEE | op::WARP => self.moving(c, e),
            op::INTERCEPT | op::DEFLECT => self.projectiles(c, e),
            op::ATTRACT | op::AREA_ATTACH | op::PULL => self.area(c, e),
            _ => {}
        }
    }
}
