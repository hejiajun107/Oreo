//! Joined gunner callbacks through commands and retained snapshot state.

use super::{OWNER, entity, temporal_attack_arena};
use crate::sim::command::Command;
use crate::sim::rng::SimRng;
use crate::sim::snapshot::GameSnapshot;
use crate::sim::world::SnapshotProcessState;
use crate::sim::world::retain_process_state_for_load;
use crate::sim::world::rng_state;

#[test]
fn ares_ifv_at_slot_126_restores_both_temporal_devices_after_reload() {
    use crate::rules::{ini_parser::IniFile, ruleset::RuleSet};
    use crate::sim::combat::TargetKind;
    use crate::sim::mission::MissionType;

    let _ares = crate::rules::ares_switch::read_ares_way(true);
    let rules = RuleSet::from_ini(&IniFile::from_str(
        "[General]\nAres=yes\n[InfantryTypes]\n0=CLEG\n[VehicleTypes]\n0=FV\n1=HTNK\n\
         [Warheads]\n0=TimeWH\n1=OtherWH\n[CLEG]\nStrength=125\nArmor=none\nSpeed=4\n\
         Size=1\nIFVMode=126\nPrimary=Normal\nSecondary=GunnerTime\n\
         Locomotor={4A582744-9839-11D1-B709-00A024DDAFD1}\n\
         [FV]\nStrength=200\nArmor=light\nSpeed=4\nROT=10\nSight=6\nPassengers=1\nSizeLimit=1\n\
         Turret=yes\nGunner=yes\nTurretCount=127\nWeaponCount=127\nWeapon1=VehicleTime\n\
         Weapon127=GunnerTime\nWeaponTurretIndex127=126\n\
         Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n\
         [HTNK]\nStrength=400\nArmor=heavy\nSpeed=4\nSight=5\n\
         Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n\
         [VehicleTime]\nDamage=3\nROF=60\nRange=7\nProjectile=Instant\nSpeed=100\nWarhead=TimeWH\n\
         [GunnerTime]\nDamage=11\nROF=60\nRange=7\nProjectile=Instant\nSpeed=100\nWarhead=TimeWH\n\
         [Normal]\nDamage=1\nROF=60\nRange=7\nProjectile=Instant\nSpeed=100\nWarhead=OtherWH\n\
         [Instant]\nInviso=yes\n[TimeWH]\nTemporal=yes\n[OtherWH]\n",
    ))
    .unwrap();
    assert!(rules.ares());
    let (mut sim, grid) = super::arena(&rules);
    let ifv = sim.spawn_object("FV", OWNER, 16, 16, 64, &rules).unwrap();
    let passenger = sim.spawn_object("CLEG", OWNER, 16, 15, 64, &rules).unwrap();
    assert!(entity(&sim, ifv).temporal.has_link());
    assert_eq!(entity(&sim, passenger).temporal.weapon_slot(), 1);
    assert!(sim.apply_command(
        OWNER,
        &Command::clicked_mission(passenger, MissionType::Enter, TargetKind::Entity(ifv)),
        Some(&rules),
    ));
    for _ in 0..240 {
        sim.advance_tick(&[], Some(&rules), Some(&grid), None, 67);
        if entity(&sim, ifv).temporal.borrowed_gunner() == Some(passenger) {
            break;
        }
    }
    assert_eq!(
        entity(&sim, ifv).temporal.borrowed_gunner(),
        Some(passenger)
    );
    super::assert_selection(&sim, ifv, (126, 126));
    assert!(!entity(&sim, passenger).temporal.has_link());

    let target = sim
        .spawn_object("HTNK", "Russians", 20, 16, 192, &rules)
        .unwrap();
    assert!(sim.apply_command(
        OWNER,
        &Command::Attack {
            attacker_id: ifv,
            target_id: target
        },
        Some(&rules)
    ));
    for _ in 0..240 {
        sim.advance_tick(&[], Some(&rules), Some(&grid), None, 67);
        if entity(&sim, target).temporal.is_warped() {
            break;
        }
    }
    let before = entity(&sim, ifv).temporal.warp_remaining().unwrap();
    assert_eq!(entity(&sim, ifv).temporal.warp_target(), Some(target));
    sim.advance_tick(&[], Some(&rules), Some(&grid), None, 67);
    assert_eq!(
        entity(&sim, ifv).temporal.warp_remaining(),
        Some(before - 11)
    );

    let terrain = sim.map.resolved_terrain.as_ref().unwrap().clone();
    let bytes = GameSnapshot::save(&sim, 0, 0, "Ares IFV gunner loan", 0);
    let mut restored = GameSnapshot::load(&bytes).unwrap().sim;
    assert_eq!(entity(&restored, ifv).temporal, entity(&sim, ifv).temporal);
    restored.restore_after_snapshot_load().unwrap();
    restored.resolve_type_handles(&rules);
    restored.install_resolved_terrain_for_new_map(terrain);
    assert!(restored.rebuild_dynamic_navigation(&rules));
    assert!(restored.apply_command(
        OWNER,
        &Command::UnloadPassengers { transport_id: ifv },
        Some(&rules)
    ));
    for _ in 0..240 {
        restored.advance_tick(&[], Some(&rules), Some(&grid), None, 67);
        if entity(&restored, ifv).temporal.borrowed_gunner().is_none() {
            break;
        }
    }
    assert_eq!(entity(&restored, ifv).temporal.borrowed_gunner(), None);
    assert!(entity(&restored, ifv).temporal.has_link());
    assert!(entity(&restored, passenger).temporal.has_link());
    assert_eq!(entity(&restored, passenger).temporal.weapon_slot(), 1);
    assert!(!entity(&restored, target).temporal.is_warped());
    assert_eq!(entity(&restored, ifv).current_weapon_number(), 0);
}

/// The normal Unload command clears TarCom before its delayed departure.
/// Continue both the live state and its saved equivalent through that command,
/// real Unlimbo and the departing CLEG's next admitted Temporal shot.
#[test]
fn retail_unload_and_snapshot_resume_preserve_the_gunners_rearm() {
    let Some(retail) = crate::rules::retail_ini_fixture::retail_battle_rules() else {
        return;
    };
    let rules = &retail.rules;
    let (mut sim, grid, ifv, passenger, target) = temporal_attack_arena(rules);
    let terrain = sim.map.resolved_terrain.as_ref().unwrap().clone();
    let saved = GameSnapshot::save(&sim, 0, 0, "Temporal gunner before unload", 0);
    let mut restored = GameSnapshot::load(&saved).unwrap().sim;
    retain_process_state_for_load(
        &mut restored.substrate.raw_cell_occupation,
        &mut restored.session,
        &mut restored.main_rng,
        &mut restored.mapgen_rng,
        &mut restored.map.resolved_terrain,
        &mut restored.map.shared_cell_dummy,
        SnapshotProcessState::Live(&sim),
    );
    // The existing native load owner consumes the saved Scenario bytes, then
    // seeds zero. Compare continuations with that same RNG input; the gunner's
    // retained burst, timer and link must survive independently of this reset.
    sim.scenario_rng = SimRng::new(0);
    assert_eq!(
        rng_state(
            &restored.scenario_rng,
            &restored.main_rng,
            &restored.mapgen_rng
        ),
        rng_state(&sim.scenario_rng, &sim.main_rng, &sim.mapgen_rng)
    );
    restored.restore_after_snapshot_load().unwrap();
    restored.resolve_type_handles(rules);
    restored.install_resolved_terrain_for_new_map(terrain);
    assert!(restored.rebuild_dynamic_navigation(rules));
    for id in [ifv, passenger, target] {
        let (before, after) = (entity(&sim, id), entity(&restored, id));
        assert_eq!(before.seldom.rearm_timer, after.seldom.rearm_timer);
        assert_eq!(
            before.seldom.weapon_burst.index(),
            after.seldom.weapon_burst.index()
        );
        assert_eq!(before.temporal, after.temporal);
    }
    let mut histories = Vec::new();
    for mut sim in [sim, restored] {
        let commanded = sim.session.binary_frame() as i32;
        assert!(sim.apply_command(
            OWNER,
            &Command::UnloadPassengers { transport_id: ifv },
            Some(rules),
        ));
        for _ in 0..180 {
            sim.advance_tick(&[], Some(rules), Some(&grid), None, 67);
            if !entity(&sim, passenger)
                .passenger_role()
                .is_inside_transport()
            {
                break;
            }
        }
        let gunner = entity(&sim, passenger);
        assert!(
            gunner.passenger_role().is_none(),
            "ordinary unload must finish"
        );
        assert!(!gunner.lifecycle.in_limbo());
        assert!(gunner.temporal.has_link());
        assert!(!entity(&sim, ifv).temporal.has_link());
        assert!(!entity(&sim, target).temporal.is_warped());
        let rearm = gunner.seldom.rearm_timer;
        assert!(rearm.start_frame() >= commanded);
        assert!(rearm.remaining(sim.session.binary_frame() as i32) > 0);
        assert!(sim.apply_command(
            OWNER,
            &Command::Attack {
                attacker_id: passenger,
                target_id: target,
            },
            Some(rules),
        ));
        let mut first_shot = None;
        for _ in 0..240 {
            let frame = sim.session.binary_frame() as i32;
            let waiting = entity(&sim, passenger).seldom.rearm_timer.remaining(frame);
            sim.fire_events.clear_for_test();
            sim.advance_tick(&[], Some(rules), Some(&grid), None, 67);
            if let Some(shot) = sim
                .fire_events
                .iter()
                .find(|event| event.attacker_id == passenger)
            {
                assert_eq!(waiting, 0, "the returned gunner cannot fire during rearm");
                assert_eq!(sim.interner.resolve(shot.weapon_id), "NeutronRifle");
                first_shot.get_or_insert(frame);
            }
            if first_shot.is_some()
                && entity(&sim, passenger).temporal.warp_target() == Some(target)
            {
                break;
            }
        }
        assert!(
            first_shot.is_some(),
            "the departing gunner must fire after rearm"
        );
        assert_eq!(entity(&sim, passenger).temporal.warp_target(), Some(target));
        histories.push((
            rearm.start_frame(),
            rearm.duration(),
            first_shot,
            entity(&sim, passenger).seldom.rearm_timer,
            sim.scenario_rng.native_state_hex(),
        ));
    }
    assert_eq!(histories[0], histories[1], "saved and live continuations");
}
