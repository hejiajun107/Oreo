//! Optional building points. Keep the building as the target throughout:
//! changing its identity to a cell would break ownership, expiry and damage.
use super::*;
use crate::sim::entity_store::EntityStore;

pub(crate) fn offsets<'a>(
    target: RangeTarget<'_>,
    rules: &'a RuleSet,
    interner: &StringInterner,
) -> Option<&'a [[i32; 3]]> {
    let RangeTarget::Techno(entity) = target else {
        return None;
    };
    if entity.category() != EntityCategory::Structure {
        return None;
    }
    let points = &interner
        .object_type(entity.type_ref(), rules)?
        .target_points;
    (!points.is_empty()).then_some(points)
}

fn candidate(center: DriveCoord, [x, y, z]: [i32; 3]) -> Option<DriveCoord> {
    let p = DriveCoord {
        x: center.x.checked_add(x)?,
        y: center.y.checked_add(y)?,
        z: center.z.checked_add(z)?,
    };
    (p.x >= 0
        && p.y >= 0
        && p.x / 256 < i32::from(crate::map::cell_index::MAX_CELL_SIDE)
        && p.y / 256 < i32::from(crate::map::cell_index::MAX_CELL_SIDE))
    .then_some(p)
}

fn distance(src: (i64, i64, i64), p: DriveCoord) -> i64 {
    let dx = src.0 - i64::from(p.x);
    let dy = src.1 - i64::from(p.y);
    let dz = src.2 - i64::from(p.z);
    (dx * dx + dy * dy + dz * dz).isqrt()
}

/// For guard-distance checks and navigation before a slot is selected.
pub(crate) fn nearest(
    actor: &GameEntity,
    target: RangeTarget<'_>,
    rules: &RuleSet,
    interner: &StringInterner,
    terrain: Option<&ResolvedTerrainGrid>,
) -> Option<DriveCoord> {
    let offsets = offsets(target, rules, interner)?;
    let RangeTarget::Techno(entity) = target else {
        return None;
    };
    let c = object_get_coords(entity, terrain);
    let s = object_get_coords(actor, terrain);
    let src = (s.x.into(), s.y.into(), s.z.into());
    offsets
        .iter()
        .filter_map(|p| candidate(c, *p))
        .min_by_key(|&p| distance(src, p))
}

/// Only similar distances compete (less than a quarter cell). A stable
/// per-unit preference spreads a group without per-tick RNG or saved state.
fn preference(actor: u64, index: usize) -> i64 {
    let mut n = actor ^ (index as u64).wrapping_mul(0x9e3779b97f4a7c15);
    n = (n ^ (n >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    n = (n ^ (n >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((n ^ (n >> 31)) & 63) as i64
}

pub(super) fn select(
    offsets: &[[i32; 3]],
    center: DriveCoord,
    src: (i64, i64, i64),
    actor: u64,
    mut accepts: impl FnMut(DriveCoord) -> bool,
) -> (bool, Option<DriveCoord>) {
    let mut options: Vec<_> = offsets
        .iter()
        .enumerate()
        .filter_map(|(i, &offset)| {
            let p = candidate(center, offset)?;
            let dot = (src.0 - i64::from(center.x)) * i64::from(offset[0])
                + (src.1 - i64::from(center.y)) * i64::from(offset[1]);
            let score = distance(src, p) + preference(actor, i) + if dot < 0 { 64 } else { 0 };
            Some((score, i, p))
        })
        .collect();
    options.sort_unstable_by_key(|&(score, index, _)| (score, index));
    for &(_, _, p) in &options {
        if accepts(p) {
            return (true, Some(p));
        }
    }
    // An out-of-range unit approaches the near side, without claiming a hit.
    (false, options.first().map(|&(_, _, p)| p))
}

/// Same range, minimum distance, arc and obstruction queries as InRange.
pub(crate) fn for_shot(
    actor: &GameEntity,
    target: TargetKind,
    weapon: &WeaponType,
    rules: &RuleSet,
    interner: &StringInterner,
    entities: &EntityStore,
    terrain: Option<&ResolvedTerrainGrid>,
    los: &LineOfFireInputs<'_>,
) -> Option<DriveCoord> {
    let TargetKind::Entity(id) = target else {
        return None;
    };
    let entity = entities.get(id)?;
    let target = RangeTarget::Techno(entity);
    let offsets = offsets(target, rules, interner)?;
    if let Some(terrain) = terrain {
        let cells = NativeCellQuery::canonical(terrain);
        let mut memo = RangeMemo::default();
        let src = fire_source_for_target(actor, target, weapon, &cells, (rules, interner), &mut memo)?;
        return evaluate_range(
            actor,
            src,
            target,
            weapon,
            rules,
            interner,
            &cells,
            los,
            Some(entities),
            &mut memo,
        )
        .1;
    }
    let s = object_get_coords(actor, None);
    let src = (s.x.into(), s.y.into(), s.z.into());
    select(
        offsets,
        object_get_coords(entity, None),
        src,
        actor.stable_id(),
        |p| {
            mapless_in_range(
                actor,
                MaplessTarget::Point(p),
                weapon,
                rules,
                interner,
                Some(entities),
            )
        },
    )
    .1
}
