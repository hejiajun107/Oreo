//! Kratos attach effects. A game owns a single ordered ledger in ExtModules;
//! an entity holds only the derived properties its hot readers need. No
//! attachment, random draw or callback is scheduled without the INI opt-in.
//! Resolve one generation of commands at a time: a reaction cannot recursively
//! mutate the list being traversed, even if it creates or destroys its source.
mod actions;
mod guest;
mod planner;
mod spatial;
#[cfg(all(test, tests_sim_h_o))]
mod tests;

use crate::map::entities::EntityCategory;
use crate::rules::kratos_ae::{
    Catalog, Effect, Filter, MAX_STACKS,
    abi::{ONE, Packet, event as ev, fact as f, kind::*, op},
};
use crate::rules::overlay_types::OverlayTypeRegistry;
use crate::rules::ruleset::RuleSet;
use crate::sim::combat::TargetKind;
use crate::sim::game_entity::GameEntity;
use crate::sim::intern::InternedId;
use crate::sim::mission::MissionType;
use crate::sim::world::{FrameEffects, Simulation, entity_object_type};
use guest::Guest;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::hash::{Hash, Hasher};

const MAX_PENDING: usize = 16384;
const MAX_COMMANDS: usize = 4096;
const MAX_LINKS: usize = 64;
const MAX_DEPTH: u8 = 8;
const MAX_SPAWN_PER_PHASE: usize = 128;
const MAX_SPAWN_ALIVE: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DamageStage {
    Incoming,
    AtHealthWrite,
}

#[derive(Clone, Debug, Default, Hash, Serialize, Deserialize)]
pub(crate) struct Manager {
    #[serde(skip)]
    guest: Guest,
    holders: BTreeMap<u64, Holder>,
    flights: BTreeMap<u64, spatial::Flight>,
    deflected_until: BTreeMap<u64, u32>,
    commands: VecDeque<Command>,
    // At most one release per successfully acquired handle. Each consumes
    // its clock's handle immediately, so pressure cannot duplicate it.
    releases: VecDeque<Command>,
    next: u64,
    #[serde(skip)]
    executing: bool,
    #[serde(skip)]
    spawn_left: usize,
}
#[derive(Clone, Debug, Default, Hash, Serialize, Deserialize)]
struct Holder {
    base: Option<InternedId>,
    effects: Vec<Instance>,
    blocked: BTreeMap<usize, u32>,
    once: Vec<usize>,
    counters: BTreeMap<String, i32>,
    marks: Vec<String>,
    /// Bullets have no GameEntity record. Their optional presentation
    /// state follows the same ledger entry as their other attachments.
    projectile_tint: Option<(i32, i32, Option<InternedId>)>,
    /// Actual application order can differ from the order of attachment
    /// (initial delays, power interruptions and a full command queue).
    transforms: Vec<TransformLayer>,
    /// Stops an AE-created stand or gift recursively creating copies forever.
    depth: u8,
}
#[derive(Clone, Debug, Hash, Serialize, Deserialize)]
struct TransformLayer {
    serial: u64,
    original: InternedId,
    converted: InternedId,
}

impl Holder {
    /// Observe a type change before accepting a new grant. A grant issued
    /// just after conversion already belongs to the new type, even if the
    /// next planning pass has not yet seen it.
    fn observe_type(&mut self, catalog: &Catalog, current: InternedId) {
        if self.base.replace(current).is_some_and(|old| old != current) {
            self.once.clear();
            for item in &mut self.effects {
                if catalog
                    .definitions
                    .get(item.definition)
                    .is_some_and(|def| def.discard_transform)
                    && !self
                        .transforms
                        .iter()
                        .any(|layer| layer.serial == item.serial)
                {
                    item.discard = true;
                }
            }
        }
    }
}

impl TransformLayer {
    fn expire(stack: &mut Vec<Self>, serial: u64) -> Option<InternedId> {
        let index = stack.iter().position(|layer| layer.serial == serial)?;
        let ended = stack.remove(index);
        if let Some(cover) = stack.get_mut(index) {
            // The covered layer never becomes visible again. The live
            // layer inherits its restoration target instead.
            cover.original = ended.original;
            None
        } else {
            Some(ended.original)
        }
    }
}

#[derive(Clone, Debug, Hash, Serialize, Deserialize)]
struct Instance {
    definition: usize,
    serial: u64,
    source: u64,
    initial_source: u64,
    source_house: InternedId,
    // Refresh extends the lifetime without restarting periods or choosing a
    // different candidate for an already active effect.
    start: u32,
    renewed: u32,
    active: bool,
    self_bound: bool,
    discard: bool,
    clocks: Vec<Clock>,
}
#[derive(Clone, Debug, Default, Hash, Serialize, Deserialize)]
struct Clock {
    used: i32,
    ready: i32,
    child: u64,
    draws: u32,
    warp_target: Option<(u16, u16)>,
    display: Option<i32>,
}

#[derive(Clone, Copy, Debug, Hash, Serialize, Deserialize)]
struct Command {
    id: u64,
    owner: InternedId,
    cell: (u16, u16),
    target: Option<TargetKind>,
    source: u64,
    initial: u64,
    serial: u64,
    definition: usize,
    effect: usize,
    operation: i32,
    values: [i32; 10],
    frame: u32,
    child: u64,
    previous: Option<InternedId>,
    depth: u8,
    age: i32,
}
#[derive(Clone, Copy, Debug)]
struct Subject {
    id: u64,
    type_id: InternedId,
    owner: InternedId,
    cell: (u16, u16),
    target: Option<TargetKind>,
    health: i32,
    strength: i32,
    ammo: i32,
    capacity: i32,
    money: i32,
    frame: u32,
    powered: bool,
    protected: bool,
    building_up: bool,
    selling: bool,
    in_transport: bool,
    limbo: bool,
    moving: bool,
    airborne: bool,
    class: usize,
}
/// Only these read-only owners are visible to an effect decision. Changes to
/// the world are scheduled separately, once the current event has returned.
#[derive(Clone, Copy)]
pub(crate) struct Inputs<'a> {
    entities: &'a crate::sim::entity_store::EntityStore,
    anims: &'a crate::sim::anim_class::AnimStore,
    interner: &'a crate::sim::intern::StringInterner,
    houses: &'a crate::sim::houses::Houses,
    house_alliances: &'a crate::sim::house_diplomacy::HouseAlliances,
    projectiles: &'a crate::sim::projectile::ProjectileStore,
    power_states: &'a crate::sim::power_system::PowerStates,
    frame: u32,
}
impl<'a> Inputs<'a> {
    pub(crate) fn new(
        substrate: &'a crate::sim::world::ObjectSubstrate,
        interner: &'a crate::sim::intern::StringInterner,
        houses: &'a crate::sim::houses::Houses,
        house_alliances: &'a crate::sim::house_diplomacy::HouseAlliances,
        projectiles: &'a crate::sim::projectile::ProjectileStore,
        power_states: &'a crate::sim::power_system::PowerStates,
        frame: u32,
    ) -> Self {
        Self {
            entities: &substrate.entities,
            anims: &substrate.anims,
            interner,
            houses,
            house_alliances,
            projectiles,
            power_states,
            frame,
        }
    }
    fn entities(&self) -> &'a crate::sim::entity_store::EntityStore {
        self.entities
    }
}

impl Simulation {
    /// Paint to use on a live projectile body, never its shadow.
    pub fn kratos_projectile_tint(&self, id: u64) -> Option<(i32, i32, Option<InternedId>)> {
        self.ext_modules.kratos().holders.get(&id)?.projectile_tint
    }

    fn kratos_inputs(&self) -> Inputs<'_> {
        Inputs::new(
            &self.substrate,
            &self.interner,
            &self.houses,
            &self.house_alliances,
            &self.projectiles,
            &self.power_states,
            self.session.binary_frame(),
        )
    }
}

impl Subject {
    fn read(sim: Inputs<'_>, rules: &RuleSet, id: u64) -> Option<Self> {
        let Some(entity) = sim.entities().get(id) else {
            use crate::sim::projectile::ProjectileTarget;
            let bullet = sim.projectiles.get(id)?;
            let owner = bullet.firer_house().or_else(|| {
                sim.entities()
                    .get(bullet.source_id())
                    .map(GameEntity::owner)
            })?;
            let pos = bullet.position();
            let target = match bullet.target() {
                ProjectileTarget::Entity(id) => Some(TargetKind::Entity(id)),
                ProjectileTarget::Cell { rx, ry } => Some(TargetKind::Cell(rx, ry)),
                _ => None,
            };
            return Some(Self {
                id,
                type_id: bullet.payload().projectile_type()?,
                owner,
                cell: ((pos.x.max(0) / 256) as u16, (pos.y.max(0) / 256) as u16),
                target,
                health: 1,
                strength: 1,
                ammo: 0,
                capacity: 0,
                money: crate::sim::credit_income::available_money(sim.houses, owner),
                frame: sim.frame,
                powered: true,
                protected: false,
                building_up: false,
                selling: false,
                in_transport: false,
                limbo: false,
                moving: true,
                airborne: true,
                class: 4,
            });
        };
        let owner = entity.owner();
        let frame = sim.frame;
        let class = match entity.category() {
            EntityCategory::Unit => 0,
            EntityCategory::Infantry => 1,
            EntityCategory::Structure => 2,
            EntityCategory::Aircraft => 3,
        };
        let object = entity_object_type(sim.interner, entity, rules);
        let mission = entity.mission.effective().known();
        Some(Self {
            id,
            type_id: entity.type_ref(),
            owner,
            cell: (entity.position.rx(), entity.position.ry()),
            target: entity.attack_target.target(),
            health: entity.health.current(),
            strength: object
                .map_or(entity.health.current(), |o| o.strength)
                .max(1),
            ammo: entity.ammo().map_or(0, |a| a.current()),
            capacity: entity.ammo().map_or(0, |a| a.max()),
            money: crate::sim::credit_income::available_money(sim.houses, owner),
            frame,
            powered: !sim.power_states.get(&owner).is_some_and(|p| p.low_power()),
            protected: crate::sim::superweapon::invulnerability::is_invulnerable(
                entity.invulnerability.as_ref(),
                frame,
            ),
            building_up: mission == Some(MissionType::Construction),
            selling: mission == Some(MissionType::Selling),
            in_transport: entity.passenger_role().transporter().is_some(),
            limbo: entity.in_limbo(),
            moving: entity.navigation.nav_com().is_some(),
            class,
            airborne: class == 3,
        })
    }
}
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Terms {
    stats: [i32; 5],
    range: i32,
    cloak: bool,
    decloak: bool,
    freeze: bool,
    disarm: bool,
    money_required: i32,
    immunity: i32,
    crush: i32,
    crushable: i32,
    unpickable: bool,
    deselect: bool,
    weapon: Option<(i32, String)>,
    tint: Option<(i32, i32, Option<InternedId>)>,
    scale: [i32; 3],
    info: Option<i32>,
}

impl Default for Terms {
    fn default() -> Self {
        Self {
            stats: [ONE; 5],
            range: 0,
            cloak: false,
            decloak: false,
            freeze: false,
            disarm: false,
            money_required: 0,
            immunity: 0,
            crush: 0,
            crushable: 0,
            unpickable: false,
            deselect: false,
            weapon: None,
            tint: None,
            scale: [ONE; 3],
            info: None,
        }
    }
}
impl GameEntity {
    pub(crate) fn kratos_weapon_override(&self) -> Option<(i32, &str)> {
        self.kratos_terms()?
            .weapon
            .as_ref()
            .map(|(i, name)| (*i, name.as_str()))
    }
    pub(crate) fn kratos_cloakable(&self) -> bool {
        self.kratos_terms().is_some_and(|t| t.cloak)
    }
    pub(crate) fn kratos_force_decloak(&self) -> bool {
        self.kratos_terms().is_some_and(|t| t.decloak)
    }
    pub(crate) fn kratos_disarmed(&self) -> bool {
        self.kratos_terms().is_some_and(|t| t.disarm || t.freeze)
    }
    pub(crate) fn kratos_immune(&self, mask: i32) -> bool {
        self.kratos_terms().is_some_and(|t| t.immunity & mask != 0)
    }
    pub(crate) fn kratos_range_delta(&self) -> i32 {
        self.kratos_terms().map_or(0, |t| t.range)
    }
    pub(crate) fn kratos_crush_level(&self) -> i32 {
        self.kratos_terms().map_or(0, |t| t.crush)
    }
    pub(crate) fn kratos_crushable_level(&self) -> i32 {
        self.kratos_terms().map_or(0, |t| t.crushable)
    }
    fn kratos_terms(&self) -> Option<&Terms> {
        self.seldom.kratos_terms.as_deref()
    }
    pub(crate) fn kratos_factor(&self, slot: usize) -> f64 {
        self.kratos_terms()
            .map_or(1.0, |t| f64::from(t.stats[slot]) / f64::from(ONE))
    }
    pub(crate) fn kratos_frozen(&self) -> bool {
        self.kratos_terms().is_some_and(|t| t.freeze)
    }
    pub(crate) fn kratos_resists_parasites(&self) -> bool {
        self.kratos_terms()
            .is_some_and(|terms| terms.immunity & (1 << 5) != 0)
    }
    pub(crate) fn kratos_resists_lift(&self) -> bool {
        self.kratos_terms()
            .is_some_and(|terms| terms.immunity & (1 << 7) != 0)
    }
    pub(crate) fn kratos_money_gate(&self, base: i32) -> i32 {
        if base != 0 {
            return base;
        }
        self.kratos_terms().map_or(0, |terms| terms.money_required)
    }
    pub fn kratos_unpickable(&self) -> bool {
        self.kratos_terms().is_some_and(|t| t.unpickable)
    }
    pub fn kratos_deselected(&self) -> bool {
        self.kratos_terms().is_some_and(|t| t.deselect)
    }
    /// RGB, fixed-point brightness (10,000 is 1.0), and the house-color switch.
    pub fn kratos_tint(&self) -> Option<(i32, i32, Option<InternedId>)> {
        self.kratos_terms().and_then(|t| t.tint)
    }
    pub fn kratos_scale(&self) -> Option<[i32; 3]> {
        self.kratos_terms()
            .map(|t| t.scale)
            .filter(|s| *s != [ONE; 3])
    }
    pub fn kratos_info(&self) -> Option<i32> {
        self.kratos_terms().and_then(|t| t.info)
    }
}
impl RuleSet {
    pub(crate) fn kratos_ae_enabled(&self) -> bool {
        self.kratos() && !self.kratos_ae.definitions.is_empty()
    }
}

// Hash local stable identities and draw ordinal, never consume the scenario RNG.
// All truncations and shifts have defined behavior on wasm32 and native hosts.
fn draw(serial: u64, id: u64, frame: u32, ordinal: u32) -> u32 {
    let mut z = serial.wrapping_add(id.rotate_left(23)) ^ ((frame as u64) << 32 | ordinal as u64);
    z = z.wrapping_add(0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    (z ^ (z >> 31)) as u32
}
fn choose(pair: [i32; 2], random: u32) -> u32 {
    let span = pair[1].saturating_sub(pair[0]).max(0) as u32;
    (pair[0].max(0) as u32).saturating_add(random % (span + 1))
}
/// Roll a bounded ticket on the host. The guest chooses the type, even for
/// lists longer than its fixed argument array.
fn weighted(guest: &mut Guest, count: usize, weights: &[i32], random: u32) -> Option<usize> {
    let weight = |ix: usize| weights.get(ix).copied().unwrap_or(1).clamp(0, 1_000_000);
    let count = count.min(MAX_LINKS + 2);
    let total = (0..count).map(weight).sum::<i32>();
    if total <= 0 {
        return None;
    }
    let mut roll = (random % total as u32) as i32;
    for start in (0..count).step_by(16) {
        let mut p = Packet {
            kind: MANAGER,
            event: ev::PICK,
            roll,
            ..Packet::default()
        };
        for (ix, w) in p.args.iter_mut().take(count - start).enumerate() {
            *w = weight(start + ix);
        }
        let result = guest.decide(p);
        if result.op == op::APPLY {
            let index = start + result.out[0].clamp(0, 15) as usize;
            return (index < count).then_some(index);
        }
        roll = result.out[0];
    }
    None
}
fn money_ok(money: i32, limit: i32) -> bool {
    if limit >= 0 {
        money >= limit
    } else {
        money < limit.saturating_abs()
    }
}
fn listed(list: &[String], item: &str) -> bool {
    list.iter().any(|name| name.eq_ignore_ascii_case(item))
}
fn has_marks(filter: &[String], marks: &[String]) -> bool {
    filter.iter().any(|name| marks.contains(name))
}
impl Filter {
    fn accepts(&self, sim: Inputs<'_>, to: Subject, from: InternedId, marks: &[String]) -> bool {
        if (if to.class == 4 {
            !self.projectile
        } else {
            !self.techno || !self.classes[to.class]
        }) || !self.airborne && to.airborne
        {
            return false;
        }
        let name = sim.interner.resolve(to.type_id);
        if !self.types.is_empty() && !listed(&self.types, name) || listed(&self.exclude, name) {
            return false;
        }
        let relation = if to.owner == from {
            0
        } else if sim
            .houses
            .get(&to.owner)
            .is_some_and(|h| h.multiplay_passive())
        {
            3
        } else if sim.house_alliances.is_allied(sim.interner, from, to.owner) {
            1
        } else {
            2
        };
        self.houses[relation]
            && (self.marks.is_empty() || has_marks(&self.marks, marks))
            && !has_marks(&self.not_marks, marks)
    }
}
#[derive(Clone, Copy)]
struct Grant {
    from: u64,
    initial: u64,
    owner: InternedId,
    own: bool,
    chance: i32,
}
impl Grant {
    fn direct(source: u64, owner: InternedId) -> Self {
        Self {
            from: source,
            initial: source,
            owner,
            own: false,
            chance: ONE,
        }
    }
}
impl Manager {
    pub(crate) fn is_empty(&self) -> bool {
        self.holders.is_empty()
            && self.flights.is_empty()
            && self.deflected_until.is_empty()
            && self.commands.is_empty()
            && self.releases.is_empty()
            && self.next == 0
    }
    pub(crate) fn checksum(&self) -> Option<u32> {
        if self.is_empty() {
            return None;
        }
        let mut h = crate::util::state_hasher::StateHasher::new();
        self.hash(&mut h);
        let value = h.finish();
        Some((value ^ (value >> 32)) as u32)
    }
    fn grant(
        &mut self,
        sim: Inputs<'_>,
        rules: &RuleSet,
        to: Subject,
        index: usize,
        g: Grant,
    ) -> bool {
        let Some(d) = rules.kratos_ae.definitions.get(index) else {
            return false;
        };
        if to.health <= 0
            || !g.own && to.protected && !d.penetrates
            || !money_ok(to.money, d.need_money)
            || !money_ok(
                crate::sim::credit_income::available_money(sim.houses, g.owner),
                d.from_money,
            )
        {
            return false;
        }
        let h = self.holders.entry(to.id).or_default();
        h.observe_type(&rules.kratos_ae, to.type_id);
        if h.blocked.get(&index).is_some_and(|until| *until > to.frame)
            || g.own && d.once && h.once.contains(&index)
            || !d.filter.accepts(sim, to, g.owner, &h.marks)
        {
            return false;
        }
        let mut same = 0;
        let mut group = 0;
        let mut total = 0;
        for item in h.effects.iter().filter(|item| !item.discard) {
            if item.definition == index {
                total += 1;
                if match d.cumulative {
                    2 => item.source == g.from,
                    3 => item.source_house == g.owner,
                    _ => true,
                } {
                    same += 1
                }
            } else if let Some(other) = rules.kratos_ae.definitions.get(item.definition) {
                if d.conflicts.contains(&other.name) {
                    return false;
                }
                if !d.group.is_empty() && other.group == d.group {
                    group += 1
                }
            }
        }
        if g.own
            && h.effects
                .iter()
                .any(|a| a.definition == index && a.self_bound && !a.discard)
        {
            return false;
        }
        self.next = self.next.wrapping_add(1);
        let random = draw(self.next, to.id, to.frame, index as u32);
        let mut p = Packet {
            kind: MANAGER,
            event: ev::BIND,
            stacks: same,
            counter: group,
            facts: f::FILTER,
            roll: (random % ONE as u32) as i32,
            chance: g.chance,
            ..Packet::default()
        };
        p.args[..4].copy_from_slice(&[
            i32::from(d.cumulative == 1),
            d.max,
            d.refresh as i32,
            d.replace as i32,
        ]);
        match self.guest.decide(p).op {
            op::REFRESH => {
                if let Some(item) = h.effects.iter_mut().find(|item| {
                    item.definition == index
                        && !item.discard
                        && match d.cumulative {
                            2 => item.source == g.from,
                            3 => item.source_house == g.owner,
                            _ => true,
                        }
                }) {
                    item.renewed = to.frame.max(item.start);
                }
                return false;
            }
            op::APPLY | op::REPLACE => {
                if h.effects.len() >= MAX_STACKS || d.max >= 0 && total >= d.max {
                    return false;
                }
                if group > 0 {
                    for item in &mut h.effects {
                        if item.definition != index
                            && rules
                                .kratos_ae
                                .definitions
                                .get(item.definition)
                                .is_some_and(|other| other.group == d.group)
                        {
                            item.discard = true
                        }
                    }
                }
            }
            _ => return false,
        }
        let source = if d.receiver_own { to.id } else { g.from };
        let start = to
            .frame
            .saturating_add(choose(d.initial, random.rotate_left(13)));
        h.effects.push(Instance {
            definition: index,
            serial: self.next,
            source,
            initial_source: g.initial,
            source_house: if d.receiver_own { to.owner } else { g.owner },
            start,
            renewed: start,
            active: false,
            self_bound: g.own,
            discard: false,
            clocks: vec![Clock::default(); d.effects.len()],
        });
        if g.own && d.once {
            h.once.push(index)
        }
        true
    }
    fn attach(
        &mut self,
        sim: Inputs<'_>,
        rules: &RuleSet,
        to: Subject,
        list: &[String],
        chances: &[i32],
        grant: Grant,
    ) -> bool {
        let mut changed = false;
        for (slot, key) in list.iter().enumerate().take(MAX_LINKS) {
            if let Some(index) = rules.kratos_ae.id(key) {
                changed |= self.grant(
                    sim,
                    rules,
                    to,
                    index,
                    Grant {
                        chance: chances.get(slot).copied().unwrap_or(grant.chance),
                        ..grant
                    },
                );
            }
        }
        changed
    }
    fn remove(&mut self, id: u64, rules: &RuleSet, remove: &[String]) {
        if let Some(h) = self.holders.get_mut(&id) {
            for item in &mut h.effects {
                if rules
                    .kratos_ae
                    .definitions
                    .get(item.definition)
                    .is_some_and(|d| remove.contains(&d.name))
                {
                    item.discard = true
                }
            }
        }
    }
    fn clock(&mut self, c: Command) -> Option<&mut Clock> {
        self.holders
            .get_mut(&c.id)?
            .effects
            .iter_mut()
            .find(|a| a.serial == c.serial)?
            .clocks
            .get_mut(c.effect)
    }
}
