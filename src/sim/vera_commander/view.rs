//! What VERA AI's commander sees of a match and remembers (docs/en/vera-ai.md).
//!
//! A computer house keeps no shroud of its own, so the commander keeps its
//! own sight: an enemy object counts as seen while one of the house's
//! objects has it within its `Sight=`. With fog off, a Spy Satellite also
//! reveals ground outside hostile gaps. Cloak and disguise still apply.
//! It remembers each enemy object it has seen: buildings until it sees their
//! cell empty, units until [`BrainTuning::memory_frames`] pass unseen or it
//! sees them die. It knows the map's start places, as every player does.
//!
//! [`BrainTuning::memory_frames`]: crate::rules::vera_ai::BrainTuning

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::model::{Force, Kind, Profile, Profiles, distance_sq};
use crate::map::entities::EntityCategory;
use crate::rules::mission_data::MissionType;
use crate::sim::intern::InternedId;
use crate::sim::world::Simulation;

/// Cells per side of an exploration block.
pub(crate) const BLOCK: u16 = 8;

/// One enemy object the commander remembers.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Remembered {
    pub owner: InternedId,
    pub type_id: InternedId,
    pub cell: (u16, u16),
    pub hp: i32,
    /// The last frame it was seen.
    pub seen: u32,
    pub building: bool,
    /// A unit whose last cell the house has seen since without it: still
    /// counted, but where it is now is not known.
    #[serde(default)]
    pub lost: bool,
    /// Who fired out of it when last seen, by type: a building occupied
    /// (`RateGarrisons=`).
    #[serde(default)]
    pub cargo: Vec<InternedId>,
}

/// What the commander remembers of the match.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Memory {
    /// Enemy objects by id.
    pub objects: BTreeMap<u64, Remembered>,
    /// The exploration blocks it has seen, one bit each, row by row.
    pub explored: Vec<u64>,
    /// Blocks per row of [`Self::explored`].
    pub explored_width: u16,
    /// The start places one of its objects has had in sight.
    #[serde(default)]
    pub seen_starts: Vec<(u16, u16)>,
    /// What the enemy objects it saw destroyed cost.
    #[serde(default)]
    pub destroyed: i64,
    /// What the enemy units (not buildings) it saw destroyed cost.
    #[serde(default)]
    pub destroyed_units: i64,
    /// The last frame one of its objects had each exploration block in
    /// sight, row by row as [`Self::explored`]; 0: never. Looking again does
    /// not clear it.
    #[serde(default)]
    pub seen_at: Vec<u32>,
}

impl Remembered {
    /// Whether it is a building infantry fired out of when last seen.
    pub(crate) fn garrisoned(&self, profile: &Profile) -> bool {
        profile.occupy_fire && !self.cargo.is_empty()
    }
}

impl Memory {
    fn block_index(&self, cell: (u16, u16)) -> Option<usize> {
        let (bx, by) = (cell.0 / BLOCK, cell.1 / BLOCK);
        (bx < self.explored_width && by < self.explored_width)
            .then(|| usize::from(by) * usize::from(self.explored_width) + usize::from(bx))
    }

    /// Whether one of its objects has had start place `cell` in sight.
    pub(crate) fn start_seen(&self, cell: (u16, u16)) -> bool {
        self.seen_starts.contains(&cell)
    }

    pub(crate) fn is_explored(&self, cell: (u16, u16)) -> bool {
        self.block_index(cell).is_some_and(|index| {
            self.explored
                .get(index / 64)
                .is_some_and(|word| word & (1 << (index % 64)) != 0)
        })
    }

    fn mark_explored(&mut self, cell: (u16, u16), frame: u32) {
        if let Some(index) = self.block_index(cell) {
            if self.explored.len() <= index / 64 {
                self.explored.resize(index / 64 + 1, 0);
            }
            self.explored[index / 64] |= 1 << (index % 64);
            if self.seen_at.len() <= index {
                self.seen_at.resize(index + 1, 0);
            }
            self.seen_at[index] = frame.max(1);
        }
    }

    /// The last frame one of its objects had `cell`'s block in sight; 0:
    /// never.
    pub(crate) fn seen_frame(&self, cell: (u16, u16)) -> u32 {
        self.block_index(cell)
            .and_then(|index| self.seen_at.get(index).copied())
            .unwrap_or(0)
    }
}

/// `Doing` of infantry undeploying (`Infantry522510`'s Undeploy31).
const UNDEPLOY_DOING: i32 = 31;

/// One of the house's own objects.
#[derive(Clone, Debug)]
pub(crate) struct Own {
    pub id: u64,
    pub type_id: InternedId,
    pub kind: Kind,
    pub cell: (u16, u16),
    pub hp: i32,
    pub mission: Option<MissionType>,
    /// A member of a team (a map's own AI team): not the commander's.
    pub in_team: bool,
    pub category: EntityCategory,
    pub ammo_full: bool,
    /// An aircraft or jumpjet up in the air, not on its pad or the ground.
    pub airborne: bool,
    /// A ground unit on a bridge's deck.
    pub on_bridge: bool,
    /// The passengers it carries.
    pub passengers: u32,
    /// For a carrier its passengers fire out of or whose gunner picks its
    /// weapon: their types, the first aboard (the gunner) first.
    pub cargo: Vec<InternedId>,
    /// A ground unit held by a building: driving out of its factory, or at
    /// a dock. An order would pull it off the factory's exit track and leave
    /// it stuck inside, so it gets none until it is free.
    pub docked: bool,
    /// Infantry deployed to fire its deployed weapon, or deploying or
    /// undeploying.
    pub deployed: bool,
}

/// One enemy object the commander sees now.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub id: u64,
    pub owner: InternedId,
    pub type_id: InternedId,
    pub kind: Kind,
    pub cell: (u16, u16),
    pub hp: i32,
    /// On a bridge's deck.
    pub on_bridge: bool,
    /// Who fires out of it, by type: a building occupied (`RateGarrisons=`).
    pub cargo: Vec<InternedId>,
}

/// Current sight for a computer house, which has no client shroud plane.
#[derive(Default)]
pub(super) struct Sight {
    sources: Sources,
    satellite: bool,
    hostile_gaps: Vec<crate::sim::vision::GapGeneratorSource>,
}

impl Sight {
    pub(super) fn add_source(&mut self, cell: (u16, u16), radius: i32) {
        self.sources.add(cell, radius);
    }

    pub(super) fn in_hostile_gap(&self, cell: (u16, u16)) -> bool {
        self.hostile_gaps
            .iter()
            .any(|gap| gap.covers(i32::from(cell.0), i32::from(cell.1)))
    }

    pub(super) fn sees(&self, cell: (u16, u16)) -> bool {
        (self.satellite && !self.in_hostile_gap(cell)) || self.sources.reach(cell)
    }
}

/// Cells of the map that see as far as their radius, in buckets of
/// [`Sources::BUCKET`] cells a side. A cell asks only the sources in its
/// own bucket and the eight around it, so a source of a radius up to the
/// bucket's side is never missed.
///
/// An inline 32x32-bucket bitmask (`active_buckets`, covering maps up to
/// 512x512 cells) rejects out-of-sight cells in two instructions without
/// touching the bucket vectors.
struct Sources {
    /// The sources in each bucket, in the order they came: `rows[by][bx]`,
    /// each row as long as its furthest bucket with one.
    rows: Vec<Vec<Vec<((u16, u16), i32)>>>,
    /// Bit `(ny * 32 + nx)` is set whenever a source exists within 1 bucket of
    /// `(nx, ny)` (for `nx < 32 && ny < 32`).
    active_buckets: [u64; 16],
    /// Set if any source landed with `bx >= 31 || by >= 31` (maps larger than
    /// 496x496 cells), disabling the bitmask shortcut.
    mask_overflow: bool,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            active_buckets: [0; 16],
            mask_overflow: false,
        }
    }
}

impl Sources {
    const BUCKET: u16 = 16;
    const MASK_SIDE: usize = 32;

    fn add(&mut self, cell: (u16, u16), radius: i32) {
        if radius < 0 {
            return;
        }
        let (bx, by) = (
            usize::from(cell.0 / Self::BUCKET),
            usize::from(cell.1 / Self::BUCKET),
        );
        if self.rows.len() <= by {
            self.rows.resize_with(by + 1, Vec::new);
        }
        let row = &mut self.rows[by];
        if row.len() <= bx {
            row.resize_with(bx + 1, Vec::new);
        }
        let bucket = &mut row[bx];
        // Deduplicate sources sharing an exact cell (e.g. stacked units or
        // garrisoned structures), keeping the widest sight radius.
        if let Some(existing) = bucket.iter_mut().find(|(c, _)| *c == cell) {
            if radius > existing.1 {
                existing.1 = radius;
            }
            return;
        }
        bucket.push((cell, radius));
        if bx + 1 >= Self::MASK_SIDE || by + 1 >= Self::MASK_SIDE {
            self.mask_overflow = true;
        } else {
            for ny in by.saturating_sub(1)..=(by + 1) {
                for nx in bx.saturating_sub(1)..=(bx + 1) {
                    let bit = ny * Self::MASK_SIDE + nx;
                    self.active_buckets[bit / 64] |= 1u64 << (bit % 64);
                }
            }
        }
    }

    /// Whether a source in `cell`'s bucket or one beside it has `cell`
    /// within its radius.
    #[inline]
    fn reach(&self, cell: (u16, u16)) -> bool {
        let (bx, by) = (
            usize::from(cell.0 / Self::BUCKET),
            usize::from(cell.1 / Self::BUCKET),
        );
        if !self.mask_overflow {
            if bx >= Self::MASK_SIDE || by >= Self::MASK_SIDE {
                return false;
            }
            let bit = by * Self::MASK_SIDE + bx;
            if self.active_buckets[bit / 64] & (1u64 << (bit % 64)) == 0 {
                return false;
            }
        }
        self.rows
            .iter()
            .take(by + 2)
            .skip(by.saturating_sub(1))
            .any(|row| {
                row.iter()
                    .take(bx + 2)
                    .skip(bx.saturating_sub(1))
                    .flatten()
                    .any(|&(source, radius)| distance_sq(source, cell) <= radius * radius)
            })
    }
}

/// The house's reading of the match at one think.
pub(crate) struct View {
    pub(super) sight: Sight,
    pub frame: u32,
    pub owner: InternedId,
    pub enemies: Vec<InternedId>,
    pub own: Vec<Own>,
    pub seen: Vec<Seen>,
    pub base_center: (u16, u16),
    /// The map's start places, the house's own first.
    pub starts: Vec<(u16, u16)>,
    pub map_size: (u16, u16),
    /// Tech buildings an engineer can take (`Capturable=`,
    /// `NeedsEngineer=`), not the house's nor an ally's, that it has seen.
    pub tech: Vec<(u64, (u16, u16))>,
    /// Bridge repair huts it has seen whose bridge is broken: what an
    /// engineer's cursor offers to mend.
    pub huts: Vec<(u64, (u16, u16))>,
    /// Empty civilian buildings the first occupant can claim, nearest the base first.
    pub neutral_garrisons: Vec<(u64, (u16, u16))>,
}

impl View {
    pub(super) fn contact(&self, id: u64) -> Option<&Seen> {
        self.seen.iter().find(|enemy| enemy.id == id)
    }

    /// With `garrisons` (`RateGarrisons=`) it reads who occupies the
    /// buildings infantry fires out of, its own and the enemy's.
    pub(crate) fn read(
        sim: &Simulation,
        rules: &crate::rules::ruleset::RuleSet,
        profiles: &Profiles,
        owner: InternedId,
        garrisons: bool,
    ) -> Option<Self> {
        let interner = &sim.interner;
        let houses = &sim.houses;
        let house = houses.get(&owner)?;
        let enemies: Vec<InternedId> = houses
            .iter()
            .filter(|(id, other)| {
                **id != owner
                    && !other.multiplay_passive()
                    && !other.is_defeated()
                    && !sim.house_alliances.is_allied(interner, owner, **id)
            })
            .map(|(id, _)| *id)
            .collect();
        // Heights above the ground, read without touching the map's shared
        // query state.
        let cells = sim
            .map
            .resolved_terrain
            .as_ref()
            .map(crate::map::resolved_terrain::NativeCellQuery::isolated);
        let satellite = house.spy_sat_active() && !sim.session.game_options().fog_of_war;
        let mut hostile_gaps = Vec::new();
        let mut own = Vec::new();
        let mut enemy_objects = Vec::new();
        let mut tech = Vec::new();
        let mut huts = Vec::new();
        let mut neutral_garrisons = Vec::new();
        let civilian_owner = if garrisons {
            crate::sim::world::civilian_side_house(interner, houses, rules).filter(|id| {
                houses
                    .get(id)
                    .is_some_and(|house| house.multiplay_passive())
            })
        } else {
            None
        };
        // Read visibility in slot order. Keep gap sources even when the
        // viewer cannot see the structure, and leave bridge and height
        // queries on the caller. Small stores run inline.
        let session = &sim.session;
        let fog = &sim.fog;
        let alliances = &sim.house_alliances;
        let candidates = sim.substrate.entities.par_filter_map_of_owners(
            |_| true,
            |_, entity| {
                if !entity.is_alive() || entity.in_limbo() {
                    return None;
                }
                let profile = profiles.get(entity.type_ref())?;
                let visible = entity.owner() == owner
                    || (crate::sim::world::object_visible_on_known_cell(
                        interner, session, fog, alliances, entity, rules, owner,
                    ) && !entity.is_disguised_to(owner, Some(fog), Some(alliances), interner));
                (visible || (satellite && entity.category() == EntityCategory::Structure))
                    .then_some((entity, profile, visible))
            },
        );
        for (entity, profile, visible) in candidates {
            let cell = (entity.position.rx(), entity.position.ry());
            let hp = entity.health.current();
            // Who fires out of a building it occupies, by type.
            let occupants = || -> Vec<InternedId> {
                if !garrisons || !profile.occupy_fire {
                    return Vec::new();
                }
                entity
                    .passenger_role()
                    .occupants()
                    .ids()
                    .iter()
                    .filter_map(|&id| sim.substrate.entities.get(id))
                    .map(|occupant| occupant.type_ref())
                    .collect()
            };
            if entity.owner() == owner {
                own.push(Own {
                    id: entity.stable_id(),
                    type_id: entity.type_ref(),
                    kind: if entity.is_harvester() {
                        Kind::Harvester
                    } else {
                        profile.kind
                    },
                    cell,
                    hp,
                    mission: entity.mission.effective().known(),
                    in_team: sim.team_script_vm.team_of(entity.stable_id()).is_some(),
                    category: entity.category(),
                    ammo_full: entity
                        .ammo()
                        .is_none_or(|ammo| ammo.max() <= 0 || ammo.current() >= ammo.max()),
                    airborne: profile.flies
                        && cells.as_ref().is_some_and(|cells| {
                            crate::sim::movement::air_movement::is_high_flying_in_query(
                                entity, cells, None,
                            )
                        }),
                    on_bridge: entity.on_bridge(),
                    passengers: entity.passenger_role().passenger_count(),
                    cargo: if profile.open_topped || profile.gunner {
                        // The hold lists the last aboard first.
                        entity
                            .passenger_role()
                            .cargo()
                            .map(|cargo| {
                                cargo
                                    .passengers()
                                    .iter()
                                    .rev()
                                    .filter_map(|&id| sim.substrate.entities.get(id))
                                    .map(|passenger| passenger.type_ref())
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        occupants()
                    },
                    docked: !profile.flies
                        && (entity.seldom.tether.partner().is_some()
                            || entity
                                .seldom
                                .radio_contacts
                                .slot(0)
                                .and_then(|contact| sim.substrate.entities.get(contact))
                                .is_some_and(|contact| {
                                    contact.category() == EntityCategory::Structure
                                })),
                    deployed: entity.infantry_deploy_doing()
                        || entity
                            .mission_leaf
                            .as_infantry()
                            .is_some_and(|leaf| leaf.doing() == UNDEPLOY_DOING),
                });
            } else {
                if satellite
                    && entity.category() == EntityCategory::Structure
                    && let Some(gap) = sim.hostile_gap_for_viewer(entity, owner, rules)
                {
                    hostile_gaps.push(gap);
                }
                if !visible {
                    continue;
                }
                if profile.capturable_tech
                    && !sim
                        .house_alliances
                        .is_allied(interner, owner, entity.owner())
                {
                    tech.push((entity.stable_id(), cell));
                }
                if profile.bridge_hut
                    && crate::sim::world::bridge_orchestrator::bridge_hut_can_repair(sim, cell)
                {
                    huts.push((entity.stable_id(), cell));
                }
                if Some(entity.owner()) == civilian_owner
                    && profile.occupy_fire
                    && entity.passenger_role().occupants().is_empty()
                    && interner
                        .object_type(entity.type_ref(), rules)
                        .is_some_and(|ty| {
                            crate::sim::passenger::uses_civilian_garrison_ownership(
                                &sim.type_tech_levels,
                                entity,
                                ty,
                            )
                        })
                {
                    neutral_garrisons.push((entity.stable_id(), cell));
                }
                if enemies.contains(&entity.owner()) {
                    enemy_objects.push(Seen {
                        id: entity.stable_id(),
                        owner: entity.owner(),
                        type_id: entity.type_ref(),
                        kind: profile.kind,
                        cell,
                        hp,
                        on_bridge: entity.on_bridge(),
                        cargo: if profile.occupy_fire
                            && garrisons
                            && interner
                                .object_type(entity.type_ref(), rules)
                                .is_some_and(|ty| {
                                    ty.show_occupant_pips
                                        && ty.pip_scale
                                            != crate::rules::object_type::PipScale::Tiberium
                                })
                        {
                            occupants()
                                .into_iter()
                                .filter_map(|rider| {
                                    let pip = interner.object_type(rider, rules)?.occupy_pip();
                                    profiles.occupant_by_pip.get(&pip).copied()
                                })
                                .collect()
                        } else {
                            Vec::new()
                        },
                    });
                }
            }
        }
        let mut sight = Sight {
            satellite,
            hostile_gaps,
            ..Sight::default()
        };
        for object in &own {
            sight.add_source(
                object.cell,
                profiles.get(object.type_id).map_or(0, |p| p.sight),
            );
        }
        let seen: Vec<Seen> = enemy_objects
            .into_iter()
            .filter(|object| sight.sees(object.cell))
            .collect();
        tech.retain(|&(_, cell)| sight.sees(cell));
        huts.retain(|&(_, cell)| sight.sees(cell));
        let starts = start_places(sim);
        // RA2 Mode keeps cell (0,0) as a house's centre when no passable
        // cell lies near its buildings, as game.exe does; the commander
        // reads that as no centre, as Yuri's Revenge's projection gives.
        let base_center = house
            .base_center()
            .filter(|&cell| !rules.ra2() || cell != (0, 0))
            .or_else(|| {
                own.iter()
                    .find(|object| object.category == EntityCategory::Structure)
                    .map(|object| object.cell)
            })
            .or_else(|| own.first().map(|object| object.cell))?;
        neutral_garrisons.retain(|&(_, cell)| sight.sees(cell));
        neutral_garrisons.sort_by_key(|&(id, cell)| (distance_sq(cell, base_center), id));
        let mut starts = starts;
        // The house's own start place first.
        if let Some(index) =
            (0..starts.len()).min_by_key(|&index| distance_sq(starts[index], base_center))
        {
            let mine = starts.remove(index);
            starts.insert(0, mine);
        }
        let map_size = (sim.fog.width(), sim.fog.height());
        Some(Self {
            sight,
            frame: sim.session.binary_frame(),
            owner,
            enemies,
            own,
            seen,
            base_center,
            starts,
            map_size,
            tech,
            huts,
            neutral_garrisons,
        })
    }

    /// Updates `memory` with what the house sees now. Returns the enemy
    /// buildings it forgot: their type and cell; `destroyed` gets the cells
    /// where enemy objects it saw were destroyed.
    pub(crate) fn remember(
        &self,
        sim: &Simulation,
        profiles: &Profiles,
        memory: &mut Memory,
        memory_frames: i32,
        destroyed_at: &mut Vec<(u16, u16)>,
    ) -> Vec<(InternedId, (u16, u16))> {
        let width = self.map_size.0.max(self.map_size.1) / BLOCK + 1;
        if memory.explored_width != width {
            memory.explored_width = width;
            memory.explored.clear();
            memory.seen_at.clear();
        }
        for &start in self.starts.iter().skip(1) {
            if !memory.start_seen(start)
                && self.own.iter().any(|object| {
                    let sight = profiles.get(object.type_id).map_or(1, |p| p.sight) - 1;
                    distance_sq(object.cell, start) <= sight.max(2) * sight.max(2)
                })
            {
                memory.seen_starts.push(start);
            }
        }
        for object in &self.own {
            // What its sight covers, a block at a time.
            let sight = profiles.get(object.type_id).map_or(1, |p| p.sight);
            let reach = sight * 7 / 10;
            for (dx, dy) in [
                (0, 0),
                (sight, 0),
                (-sight, 0),
                (0, sight),
                (0, -sight),
                (reach, reach),
                (reach, -reach),
                (-reach, reach),
                (-reach, -reach),
            ] {
                let x = i32::from(object.cell.0) + dx;
                let y = i32::from(object.cell.1) + dy;
                if x >= 0 && y >= 0 {
                    memory.mark_explored((x as u16, y as u16), self.frame);
                }
            }
        }
        for object in &self.seen {
            memory.objects.insert(
                object.id,
                Remembered {
                    owner: object.owner,
                    type_id: object.type_id,
                    cell: object.cell,
                    hp: object.hp,
                    seen: self.frame,
                    building: object.kind.building(),
                    lost: false,
                    cargo: object.cargo.clone(),
                },
            );
        }
        let frame = self.frame;
        let enemies = &self.enemies;
        let own = &self.own;
        let mut forgotten = Vec::new();
        let Memory {
            objects,
            destroyed,
            destroyed_units,
            ..
        } = memory;
        let cost = |type_id: InternedId| i64::from(profiles.get(type_id).map_or(0, |p| p.cost));
        // Oreo checks remembered deaths per commander, not in a global
        // death callback. Index the commander's witnesses once on the first
        // miss, retaining the original five-cell cap and no satellite sight.
        let mut witnesses = None;
        objects.retain(|&id, object| {
            if !enemies.contains(&object.owner) {
                if object.building {
                    forgotten.push((object.type_id, object.cell));
                }
                return false;
            }
            if object.seen == frame {
                return true;
            }
            // Its cell well in sight and it not seen there: a building is
            // gone. Keep a missing mobile unit as a last sighting.
            let in_sight = witnesses
                .get_or_insert_with(|| {
                    let mut sources = Sources::default();
                    for source in own {
                        let reach = profiles.get(source.type_id).map_or(1, |p| p.sight).min(5);
                        sources.add(source.cell, reach);
                    }
                    sources
                })
                .reach(object.cell);
            if object.building {
                if in_sight {
                    forgotten.push((object.type_id, object.cell));
                    *destroyed += cost(object.type_id);
                    destroyed_at.push(object.cell);
                }
                return !in_sight;
            }
            // A missing unit may have moved or cloaked. Only credit a death
            // when the house can actually see the dying object at its cell.
            let witnessed_death = in_sight
                && sim.substrate.entities.get(id).is_some_and(|entity| {
                    !entity.is_alive()
                        && !entity.in_limbo()
                        && (entity.position.rx(), entity.position.ry()) == object.cell
                });
            if witnessed_death {
                *destroyed += cost(object.type_id);
                *destroyed_units += cost(object.type_id);
                destroyed_at.push(object.cell);
                return false;
            }
            if in_sight {
                object.lost = true;
            }
            frame.saturating_sub(object.seen) <= memory_frames.max(0) as u32
        });
        forgotten
    }

    /// The house's units the army leads: armed, out of teams.
    pub(crate) fn army(&self) -> impl Iterator<Item = &Own> {
        self.own
            .iter()
            .filter(|object| object.kind.fights() && !object.in_team)
    }

    /// The enemy forces the commander knows of: units and defenses.
    pub(crate) fn known_enemy(&self, memory: &Memory, profiles: &Profiles) -> (Force, Force) {
        let mut units = Force::default();
        let mut defenses = Force::default();
        for object in memory.objects.values() {
            let Some(profile) = profiles.get(object.type_id) else {
                continue;
            };
            match profile.kind {
                Kind::Defense => defenses.add(object.type_id, profile, object.hp),
                kind if kind.fights() => units.add(object.type_id, profile, object.hp),
                // A building infantry fires out of defends.
                _ if object.garrisoned(profile) => {
                    defenses.add_loaded(profiles, object.type_id, object.hp, &object.cargo);
                }
                _ => {}
            }
        }
        (units, defenses)
    }
}

/// The map's start places: waypoints 0 to 7 that are set.
fn start_places(sim: &Simulation) -> Vec<(u16, u16)> {
    (0..8)
        .filter_map(|index| sim.session.waypoint_cell(index))
        .filter(|&(x, y)| x > 0 && y > 0)
        .map(|(x, y)| (x as u16, y as u16))
        .collect()
}
