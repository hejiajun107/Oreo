//! Phobos fast entry for mobile transports, after the passenger's movement.

use crate::map::entities::EntityCategory;
use crate::map::resolved_terrain::{NativeCellQuery, ResolvedTerrainGrid};
use crate::rules::ruleset::RuleSet;
use crate::rules::terrain_rules::LandType;
use crate::sim::components::NavTargetRef;
use crate::sim::entity_store::EntityStore;
use crate::sim::game_entity::GameEntity;
use crate::sim::intern::StringInterner;
use crate::sim::mission::MissionType;
use crate::sim::movement::ground_pose::object_location;
use crate::util::lepton::GROUND_LEVEL_HEIGHT_LEPTONS;

use crate::sim::passenger::BoardingArm;

fn within_boarding_range(
    a: &GameEntity,
    b: &GameEntity,
    terrain: Option<&ResolvedTerrainGrid>,
    distance: i32,
) -> bool {
    let Some(distance) = u32::try_from(distance).ok().filter(|d| *d > 0) else {
        return false;
    };
    let a = object_location(a, terrain);
    let b = object_location(b, terrain);
    a.x.abs_diff(b.x) < distance
        && a.y.abs_diff(b.y) < distance
        && a.z.abs_diff(b.z) < GROUND_LEVEL_HEIGHT_LEPTONS as u32
}

pub(super) fn quick_boarding_target(entities: &EntityStore, id: u64) -> Option<u64> {
    let passenger = entities.get(id)?;
    if !matches!(
        passenger.category(),
        EntityCategory::Infantry | EntityCategory::Unit
    ) || passenger.deactivated.is_offline()
        || entities.is_under_emp(id)
        || passenger.is_warping_in()
        || passenger.is_warped_out()
        || passenger.lifecycle.in_limbo()
    {
        return None;
    }
    let pending = passenger.pending_entry();
    let target = if passenger.mission.current().known() == Some(MissionType::Enter) {
        passenger.seldom.radio_contacts.slot(0).or(pending)
    } else {
        pending
    }?;
    let carrier = entities.get(target)?;
    (id != target
        && carrier.category() == EntityCategory::Unit
        && !carrier.on_bridge()
        && !carrier.lifecycle.in_limbo())
    .then_some(target)
}

pub(super) enum QuickBoardingOrder {
    Board(BoardingArm),
    Approach,
}

/// A linked rider in range keeps its reservation. Farther riders can approach
/// without keeping a closer waiter from boarding.
pub(super) fn quick_boarding_order(
    entities: &EntityStore,
    interner: &StringInterner,
    terrain: Option<&ResolvedTerrainGrid>,
    rules: &RuleSet,
    id: u64,
    carrier_id: u64,
) -> Option<QuickBoardingOrder> {
    let passenger = entities.get(id)?;
    let carrier = entities.get(carrier_id)?;
    let transport_type = interner.object_type(carrier.type_ref(), rules)?;
    let distance = rules.quick_boarding_distance(transport_type)?;
    if !within_boarding_range(passenger, carrier, terrain, distance) {
        return (passenger.pending_entry() == Some(carrier_id)
            && passenger.navigation.nav_com().is_none()
            && carrier.navigation.nav_com().is_none())
        .then_some(QuickBoardingOrder::Approach);
    }
    if terrain.is_some_and(|terrain| {
        let cells = NativeCellQuery::canonical(terrain);
        let at = (carrier.position.rx() as i16, carrier.position.ry() as i16);
        cells.land_type(cells.lookup(at)) == i32::from(LandType::Water.as_index())
    }) {
        return None;
    }
    let reserved = carrier
        .seldom
        .radio_contacts
        .slot(0)
        .filter(|&linked| linked != id)
        .and_then(|linked| entities.get(linked))
        .filter(|linked| linked.navigation.nav_com() == Some(NavTargetRef::object(carrier_id)))
        .filter(|linked| within_boarding_range(linked, carrier, terrain, distance))
        .and_then(|linked| interner.object_type(linked.type_ref(), rules));
    if let Some(reserved) = reserved
        && let Some(passenger_type) = interner.object_type(passenger.type_ref(), rules)
        && !crate::sim::radio::receive::transport_has_room(
            carrier,
            transport_type,
            passenger_type,
            rules,
            Some(reserved),
        )
    {
        return None;
    }
    let arm = match passenger.category() {
        EntityCategory::Infantry => BoardingArm::InfantryTransport,
        EntityCategory::Unit => BoardingArm::UnitTransport,
        _ => return None,
    };
    Some(QuickBoardingOrder::Board(arm))
}
