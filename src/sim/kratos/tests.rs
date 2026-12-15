//! Real binary + rules layering + standard simulation owners. No redistributable
//! game data here. Set RA2_DIR and VERA20K_REQUIRE_RETAIL_ASSETS=1 for packaging.
use super::*;
use crate::headless_scenario::{HeadlessScenario, battle_session, load_with_mod_folder};
use crate::sim::ext_modules::{ActionContext, ModuleSource, actions as act, run_action};
use crate::sim::house_state::HouseState;
use vera20k_wasm_ext::{ActionParams, Status};

const MAP: &str = "XMP03T4.MAP";
struct Scene {
    world: HeadlessScenario,
    a: u64,
    b: u64,
}
fn scene(fragment: &str) -> Option<Scene> {
    patched(fragment, &[])
}
fn patched(fragment: &str, edits: &[(&str, &str)]) -> Option<Scene> {
    patched_with_lua(fragment, edits, true)
}
fn patched_with_lua(fragment: &str, edits: &[(&str, &str)], with_lua: bool) -> Option<Scene> {
    let (retail, assets) = crate::rules::retail_ini_fixture::retail_assets()?;
    let scratch = tempfile::tempdir().expect("temporary Kratos mod folder");
    let rules = assets
        .resolve_ref("rulesmd.ini")
        .expect("retail rules")
        .bytes
        .to_vec();
    let mut ini = vec![];
    let mut general = false;
    let mut present = vec![false; edits.len()];
    for line in rules.split_inclusive(|&b| b == b'\n') {
        ini.extend_from_slice(line);
        let key = line.split(|&b| b == b';').next().unwrap().trim_ascii();
        for (idx, (section, values)) in edits.iter().enumerate() {
            if !present[idx] && key.eq_ignore_ascii_case(section.as_bytes()) {
                ini.extend_from_slice(values.as_bytes());
                ini.extend_from_slice(b"\r\n");
                present[idx] = true;
            }
        }
        if !general && line.trim_ascii().eq_ignore_ascii_case(b"[General]") {
            ini.extend_from_slice(b"KratosWasm=yes\r\n");
            general = true;
        }
    }
    assert!(general);
    assert!(present.iter().all(|v| *v), "missing section in {edits:?}");
    ini.extend_from_slice(b"\r\n");
    ini.extend_from_slice(fragment.as_bytes());
    for (name, content) in [
        ("mod.ini", &b"[Mod]\nName=Kratos WASM integration\n"[..]),
        ("rulesmd.ini", ini.as_slice()),
        (
            "rules.lua",
            &b"function on_start() vera.log('kratos-test-lua') end\n"[..],
        ),
    ] {
        if with_lua || name != "rules.lua" {
            std::fs::write(scratch.path().join(name), content).unwrap()
        }
    }
    let mut world = load_with_mod_folder(
        &retail,
        MAP,
        0x1269,
        battle_session(MAP, &[]),
        scratch.path(),
    )
    .expect("retail + mod");
    let sim = &mut world.runtime.simulation;
    let rules = &world.runtime.resources.rules;
    assert!(
        rules.kratos_ae_enabled(),
        "Kratos switch = {}, bindings = {:?}",
        rules.kratos(),
        rules.kratos_ae.bindings
    );
    for (name, side) in [("Americans", 0), ("Russians", 1)] {
        let house = sim.interner.intern(name);
        sim.houses.get_or_register_for_test(house, || {
            let mut state = HouseState::new(house, side, None, true, 10000, 10);
            state.initialize_scenario_name(name);
            state
        });
    }
    let occupied: Vec<_> = sim
        .entities()
        .values_sorted()
        .map(|e| (e.position.rx(), e.position.ry()))
        .collect();
    let (x, y) = (20..120u16)
        .flat_map(|y| (20..120u16).map(move |x| (x, y)))
        .find(|&(x, y)| {
            let (Some(grid), Some(terrain)) = (sim.path_grid(), sim.resolved_terrain()) else {
                return false;
            };
            let Some(level) = terrain.cell(x, y).map(|c| c.level) else {
                return false;
            };
            (x - 2..=x + 4).all(|cx| {
                (y - 2..=y + 2).all(|cy| {
                    terrain.cell(cx, cy).is_some_and(|c| c.level == level)
                        && grid.cell(cx, cy).is_some_and(|c| c.ground_walkable)
                })
            }) && occupied
                .iter()
                .all(|&(ox, oy)| ox.abs_diff(x).max(oy.abs_diff(y)) >= 12)
        })
        .expect("level terrain");
    for (plant, owner) in [("GAPOWR", "Americans"), ("NAPOWR", "Russians")] {
        (20..120u16)
            .flat_map(|py| (20..120u16).map(move |px| (px, py)))
            .filter(|&(px, py)| px.abs_diff(x).max(py.abs_diff(y)) >= 16)
            .find_map(|(px, py)| sim.spawn_object(plant, owner, px, py, 0, rules))
            .expect("power");
    }
    let a = sim
        .spawn_object("HTNK", "Americans", x, y, 0, rules)
        .expect("tank A");
    let b = sim
        .spawn_object("MTNK", "Russians", x + 2, y, 0, rules)
        .expect("tank B");
    sim.resolve_type_handles(rules);
    Some(Scene { world, a, b })
}

impl Scene {
    fn sim(&self) -> &Simulation {
        &self.world.runtime.simulation
    }
    fn rules(&self) -> &RuleSet {
        &self.world.runtime.resources.rules
    }
    fn entity(&self, id: u64) -> &GameEntity {
        self.sim().entities().get(id).expect("live object")
    }
    fn phase(&mut self) {
        let runtime = &mut self.world.runtime;
        let rules = &runtime.resources.rules;
        runtime.simulation.run_kratos_phase(
            rules,
            Some(rules.overlay_registry()),
            &mut FrameEffects::default(),
        )
    }
    fn tick(&mut self, n: usize) {
        for _ in 0..n {
            self.world.tick()
        }
    }
    fn grant(&mut self, id: u64, from: u64, ae: &str) -> bool {
        let runtime = &mut self.world.runtime;
        let rules = &runtime.resources.rules;
        let sim = &mut runtime.simulation;
        let to = Subject::read(sim.kratos_inputs(), rules, id).unwrap();
        let g = Grant::direct(from, sim.entities().get(from).unwrap().owner());
        let mut m = std::mem::take(sim.ext_modules.kratos_mut());
        let index = rules
            .kratos_ae
            .id(&ae.to_ascii_uppercase())
            .expect("registered test definition");
        let ok = m.grant(sim.kratos_inputs(), rules, to, index, g);
        *sim.ext_modules.kratos_mut() = m;
        ok
    }
    fn holder(&self, id: u64) -> &Holder {
        &self.sim().ext_modules.kratos().holders[&id]
    }
    fn damage(&mut self, id: u64, source: u64, value: i64, wh: &str) {
        let runtime = &mut self.world.runtime;
        let rules = &runtime.resources.rules;
        let params = ActionParams {
            id: rules.warhead_index(wh).expect("warhead") as i32,
            value,
            other: source as i64,
            ..Default::default()
        };
        let ctx = ActionContext {
            rules,
            overlay_registry: Some(rules.overlay_registry()),
            frame_effects: &mut FrameEffects::default(),
            text: "",
            trigger_house: None,
            source: ModuleSource::Map,
        };
        let result = run_action(
            &mut runtime.simulation,
            act::DAMAGE,
            id as i64,
            &params,
            ctx,
        )
        .unwrap();
        assert_eq!(result.1, Status::Ok)
    }
}

#[test]
fn kratos_wasm_real_ledger_lua_and_expiration() {
    let Some(mut t) = scene(
        "[KBindings]\nAttachEffectTypes=KBuff,KSecond,KLimit,KFreeze,KCycle
[KBuff]
Duration=3
InitialDelay=1
Status.FirepowerMultiplier=150%
Status.SpeedMultiplier=80%
Status.RangeCell=1
Status.Cloakable=yes
Paintball.Color=255,64,32
Springy.ScaleX=1.25
Select.Disable=yes
Weapon.Disable=yes
Mark.Names=KLight
Next=KSecond
[KSecond]
Duration=6
Mark.Names=KDone
[KLimit]
Cumulative=yes
MaxStack=2
Status.ArmorMultiplier=2
[KFreeze]
Freeze.Enable=yes
[KCycle]
Duration=1
Next=KCycle
Mark.Names=Cycle\n",
    ) else {
        return;
    };
    let id = t.a;
    assert!(t.grant(id, id, "KBuff"));
    assert!(!t.grant(id, id, "KBuff"));
    assert!(t.grant(id, id, "KLimit"));
    assert!(t.grant(id, id, "KLimit"));
    assert!(!t.grant(id, id, "KLimit"));
    t.phase();
    assert_eq!(t.entity(id).effect_firepower_multiplier(), 1.0);
    assert_eq!(t.entity(id).kratos_factor(1), 4.0);
    t.tick(2);
    let e = t.entity(id);
    assert_eq!(e.effect_firepower_multiplier(), 1.5);
    assert_eq!(e.effect_speed_multiplier(), 0.8);
    assert_eq!(e.module_range_terms(), Some((1.0, 256)));
    assert!(e.effect_cloakable() && e.module_weapons_disabled() && e.kratos_deselected());
    assert_eq!(e.kratos_tint(), Some((0xff4020, ONE, None)));
    assert_eq!(e.kratos_scale(), Some([12500, ONE, ONE]));
    assert!(t.holder(id).marks.contains(&"KLIGHT".to_string()));
    t.tick(4);
    let e = t.entity(id);
    assert_eq!(e.kratos_tint(), None);
    assert_eq!(e.effect_firepower_multiplier(), 1.0);
    assert!(t.holder(id).marks.contains(&"KDONE".to_string()));
    assert!(t.grant(id, id, "KFreeze"));
    assert!(t.grant(id, id, "KCycle"));
    t.tick(4);
    assert_eq!(t.entity(id).effect_speed_multiplier(), 0.0);
    assert!(t.holder(id).effects.len() < 8);
    let logs = t.world.runtime.simulation.ext_modules_mut().take_log();
    assert!(
        logs.iter().any(|s| s.contains("kratos-test-lua")),
        "{logs:?}"
    );
}

#[test]
fn kratos_wasm_real_counter_triggers_propagate_and_cut() {
    let Some(mut t) = scene(
        "[KBindings]\nAttachEffectTypes=KCount,KSpread,KCopy,KTrace,KStack
[KCount]
Counter.Mark=Charge
Counter.Num=5
CountTrigger.Watch=Charge
CountTrigger.Range=5,6
CountTrigger.Action=SET
CountTrigger.Num=1
CountTrigger.AttachEffects=KCharged
[KCharged]
Mark.Names=Charged
[KSpread]
Broadcast.Types=KCharged
Broadcast.RangeMax=4
Broadcast.AffectsOwner=no
Broadcast.TriggeredTimes=1
[KCopy]
Copy.Enable=yes
Copy.From=Source
Copy.AttachTo=Me
Copy.Watch=KCount
Copy.Cut=yes
Copy.TriggeredTimes=1
[KTrace]
Trace.Enable=yes
Trace.From=Source
Trace.Watch=KCharged
Trace.AttachTo=Me
Trace.AttachEffects=KSeen
Trace.TriggeredTimes=1
[KSeen]
Mark.Names=Seen
[KStack]
Stack.Watch=KCharged
Stack.Level=1
Stack.AttachEffects=KStacked
Stack.TriggeredTimes=1
[KStacked]
Mark.Names=Stacked\n",
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    assert!(t.grant(a, a, "KCount"));
    assert!(t.grant(a, a, "KSpread"));
    t.phase();
    t.phase();
    assert_eq!(t.holder(a).counters["CHARGE"], 1);
    for id in [a, b] {
        assert!(listed(&t.holder(id).marks, "CHARGED"))
    }
    for key in ["KCopy", "KTrace", "KStack"] {
        assert!(t.grant(b, a, key))
    }
    t.phase();
    t.phase();
    assert!(listed(&t.holder(b).marks, "SEEN"));
    assert!(listed(&t.holder(b).marks, "STACKED"));
    assert_eq!(t.holder(b).counters["CHARGE"], 1);
    let index = t.rules().kratos_ae.id("KCOUNT").unwrap();
    assert!(t.holder(a).effects.iter().all(|a| a.definition != index));
}

#[test]
fn kratos_wasm_real_damage_chain_respects_charges() {
    let Some(mut t) = scene(
        "[KBindings]\nAttachEffectTypes=KShield,KHeal,KSlow,KCap,KIgnore
[KShield]
DamageReaction.Mode=EVASION
DamageReaction.Chance=100%
DamageReaction.TriggeredTimes=1
DamageReaction.TriggeredAttachEffects=KMark
[KMark]
Mark.Names=Evaded
[KHeal]
Vampire.Percent=50%
[KSlow]
DamageSelf.Damage=20
DamageSelf.ROF=3
DamageSelf.Warhead=AP
[KCap]
DamageControl.Mode=FORTITUDE
DamageControl.Value=5
[KIgnore]
Immune.AntiWarheads=AP
Immune.Radiation=yes\n",
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    let initial = t.entity(a).health.current();
    t.grant(a, a, "KShield");
    t.grant(b, b, "KHeal");
    t.phase();
    t.damage(a, b, 80, "AP");
    t.phase();
    assert_eq!(t.entity(a).health.current(), initial);
    t.phase();
    assert!(listed(&t.holder(a).marks, "EVADED"));
    t.damage(b, a, 40, "AP");
    let other = t.entity(b).health.current();
    t.damage(a, b, 80, "AP");
    let damage = initial - t.entity(a).health.current();
    assert!(damage > 5);
    t.phase();
    assert!(t.entity(b).health.current() > other);
    t.grant(a, a, "KCap");
    t.phase();
    let before = t.entity(a).health.current();
    t.damage(a, b, 80, "AP");
    let loss = before - t.entity(a).health.current();
    assert!(
        (1..damage).contains(&loss),
        "loss {loss} versus unmodified {damage}"
    );
    t.grant(a, a, "KIgnore");
    t.phase();
    let before = t.entity(a).health.current();
    t.damage(a, b, 100, "AP");
    assert_eq!(t.entity(a).health.current(), before);
    let old = t.entity(b).health.current();
    t.grant(b, b, "KSlow");
    t.phase();
    let new = t.entity(b).health.current();
    assert!(new < old);
    t.phase();
    assert_eq!(new, t.entity(b).health.current());
}

#[test]
fn kratos_wasm_real_spawn_follow_convert_and_remove() {
    let Some(mut t) = scene(
        "[KBindings]\nAttachEffectTypes=KStand,KGift,KTransform,KRemove
[KStand]
Stand.Type=E1
Stand.Offset=0,256,0
Duration=3
[KGift]
GiftBox.Types=E1
GiftBox.Nums=2
GiftBox.Remove=no
GiftBox.TriggeredTimes=1
[KTransform]
Transform.Type=MTNK
Duration=3
[KRemove]
DestroySelf.Delay=0
DestroySelf.Peaceful=yes\n",
    ) else {
        return;
    };
    let id = t.a;
    t.grant(id, id, "KStand");
    t.phase();
    let child = t.holder(id).effects[0].clocks[0].child;
    assert!(child != 0 && t.entity(child).is_alive());
    t.tick(5);
    assert!(
        t.sim()
            .entities()
            .get(child)
            .is_none_or(|u| !u.is_alive() || u.in_limbo())
    );
    t.grant(id, id, "KGift");
    t.phase();
    assert_eq!(
        t.sim()
            .ext_modules
            .kratos()
            .holders
            .iter()
            .filter(|(id, h)| h.depth == 1
                && t.sim()
                    .entities()
                    .get(**id)
                    .is_some_and(|child| child.is_alive() && !child.in_limbo()))
            .count(),
        2
    );
    let original = t.entity(id).type_ref();
    t.grant(id, id, "KTransform");
    t.phase();
    assert_eq!(t.sim().interner.resolve(t.entity(id).type_ref()), "MTNK");
    t.tick(5);
    assert_eq!(t.entity(id).type_ref(), original);
    t.grant(id, id, "KRemove");
    t.phase();
    assert!(
        t.sim()
            .entities()
            .get(id)
            .is_none_or(|u| !u.is_alive() || u.in_limbo())
    );
}

impl Scene {
    fn shoot(&mut self, id: u64, enemy: u64) {
        self.aim(id, enemy);
        use crate::sim::combat::world_fire::FireVisit;
        let runtime = &mut self.world.runtime;
        let rules = &runtime.resources.rules;
        runtime.simulation.commit_fire_visit(
            FireVisit::Direct {
                id,
                target: TargetKind::Entity(enemy),
                weapon_index: 0,
            },
            rules,
            Some(rules.overlay_registry()),
            &mut FrameEffects::default(),
        );
    }

    fn pose(&self, id: u64) -> [i32; 3] {
        let pos =
            crate::sim::movement::ground_pose::position_world_coord(&self.entity(id).position);
        [pos.x, pos.y, pos.z]
    }

    fn aim(&mut self, id: u64, other: u64) {
        let rt = &mut self.world.runtime;
        let _ = rt.simulation.assign_target_represented(
            id,
            Some(TargetKind::Entity(other)),
            &rt.resources.rules,
            &mut FrameEffects::default(),
        );
        assert_eq!(
            self.entity(id).attack_target.target(),
            Some(TargetKind::Entity(other))
        );
    }

    fn bullets(&self) -> Vec<u64> {
        self.sim()
            .projectiles
            .iter()
            .map(|(&id, _)| id)
            .filter(|id| !self.sim().object_is_pending_delete(*id))
            .collect()
    }
}

#[test]
fn kratos_wasm_real_bindings_selection_status_and_ammo() {
    let Some(mut t) = patched(
        "[KBase]
Ammo.Action=INIT
Ammo.Num=4
AmmoTrigger.Range=4,4
AmmoTrigger.Num=1
AmmoTrigger.Action=SUB
AmmoTrigger.AttachEffects=KAmmo
Info.Ammo.Mode=TEXT
Info.Rate=3
[KAmmo]
Mark.Names=loaded
[KDenied]
NoMoneyNoTalk=2000000
Duration=3
[KHit]
Mark.Names=impacted
[KDeploy]
Mark.Names=deployed
[KShot]
Mark.Names=fired
[KRef]
AttachEffectTypes=KDenied\n",
        &[
            (
                "[HTNK]",
                "AttachEffectTypes=KBase\nSelect.Disappear=yes\nPaintball.Color=50,100,150\nAmmo=5\nDeployToAttachEffects=KDeploy",
            ),
            ("[AP]", "AttachEffectTypes=KHit"),
            ("[120mm]", "Feedback0.AttachEffects=KShot"),
        ],
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    t.phase();
    t.phase();
    let entity = t.entity(a);
    assert!(entity.kratos_deselected() && entity.kratos_unpickable());
    assert!(!t.sim().object_is_selectable(a, t.rules()));
    assert_eq!(entity.kratos_tint(), Some((0x326496, ONE, None)));
    assert_eq!(entity.ammo().unwrap().current(), 3);
    assert_eq!(entity.kratos_info(), Some(3));
    assert!(listed(&t.holder(a).marks, "LOADED"));
    t.shoot(a, b);
    t.damage(b, a, 15, "AP");
    let rt = &mut t.world.runtime;
    rt.simulation.ext_modules.kratos_mut().kratos_deploy(
        crate::sim::kratos::Inputs::new(
            &rt.simulation.substrate,
            &rt.simulation.interner,
            &rt.simulation.houses,
            &rt.simulation.house_alliances,
            &rt.simulation.projectiles,
            &rt.simulation.power_states,
            rt.simulation.session.binary_frame(),
        ),
        &rt.resources.rules,
        a,
        a,
        true,
    );
    t.grant(a, a, "KDenied");
    t.phase();
    assert!(listed(&t.holder(b).marks, "IMPACTED"));
    assert!(listed(&t.holder(a).marks, "FIRED"));
    assert!(listed(&t.holder(a).marks, "DEPLOYED"));
    assert_eq!(t.entity(a).kratos_money_gate(0), 2000000);
    assert_eq!(t.entity(a).kratos_money_gate(100), 100);
    assert!(
        !t.entity(a).module_weapons_disabled(),
        "DontNeedMoney weapons retain their exception"
    );
    t.tick(5);
    assert_eq!(t.entity(a).kratos_money_gate(0), 0);
}

#[test]
fn kratos_wasm_real_fire_modes_free_and_charged_supers() {
    use crate::sim::combat::combat_weapon;
    let Some(mut t) = scene(
        "[KBindings]
AttachEffectTypes=KOverride,KAuto,KExtra,KFree,KCharged
[KOverride]
OverrideWeapon.Types=105mm
OverrideWeapon.Index=0
[KAuto]
AutoWeapon.WeaponIndex=0
AutoWeapon.FireToTarget=yes
[KExtra]
ExtraFire.Primary=105mm
ExtraFire.TriggeredTimes=1
[KFree]
FireSuperWeapon.Types=IronCurtainSpecial
FireSuperWeapon.ToTarget=yes
FireSuperWeapon.RealLaunch=no
FireSuperWeapon.InitDelay=2
[KCharged]
FireSuperWeapon.Types=IronCurtainSpecial
FireSuperWeapon.RealLaunch=yes
FireSuperWeapon.ToTarget=no\n",
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    t.grant(a, a, "KOverride");
    t.phase();
    let actor = t.entity(a);
    let obj = entity_object_type(&t.sim().interner, actor, t.rules()).unwrap();
    let weapon = combat_weapon::get_weapon(
        actor,
        obj,
        0,
        t.sim().entities(),
        t.rules(),
        &t.sim().interner,
    )
    .unwrap();
    assert!(weapon.id.eq_ignore_ascii_case("105mm"), "{}", weapon.id);
    let rof = weapon.rof;
    t.aim(a, b);
    t.grant(a, a, "KAuto");
    t.phase();
    assert_eq!(t.bullets().len(), 1);
    assert_eq!(t.holder(a).effects[1].clocks[0].ready, rof);
    t.phase();
    assert_eq!(t.bullets().len(), 1);
    for name in ["KExtra", "KFree", "KCharged"] {
        assert!(t.grant(a, a, name));
    }
    t.phase();
    t.shoot(a, b);
    let n = t.bullets().len();
    assert_eq!(n, 2);
    t.phase();
    assert_eq!(t.bullets().len(), n + 1);
    assert!(t.entity(b).invulnerability.is_none());
    assert!(t.entity(a).invulnerability.is_none());
    t.tick(4);
    assert!(t.entity(b).invulnerability.is_some(), "scripted free super");
    assert!(
        t.entity(a).invulnerability.is_none(),
        "real launch requires charge"
    );
}

#[test]
fn kratos_wasm_real_interception_deflection_and_projectile_ownership() {
    use crate::sim::projectile::ProjectileTarget;
    let Some(mut t) = scene(
        "[KBindings]
AttachEffectTypes=KFeedback,KIntercept,KOther
[KFeedback]
ECM.Feedback=yes
ECM.LockDuration=8
ECM.Rate=1
ECM.Chance=100%
ECM.RangeMax=8
[KOther]
ECM.Chance=100%
ECM.RangeMax=8
[KIntercept]
AntiMissile.Enable=yes
AntiMissile.Range=8
AntiMissile.ScanAll=yes
AntiMissile.OneShotOneKill=yes\n",
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    assert!(t.grant(b, b, "KFeedback"));
    t.phase();
    assert_eq!(t.holder(b).effects[0].clocks[0].used, 0);
    t.tick(2);
    assert_eq!(t.holder(b).effects[0].clocks[0].used, 0);
    t.shoot(a, b);
    let incoming = *t.bullets().first().expect("an admitted tank shot");
    assert_eq!(
        t.sim().projectiles.get(incoming).unwrap().target(),
        ProjectileTarget::Entity(b)
    );
    t.phase();
    assert_eq!(t.holder(b).effects[0].clocks[0].used, 1);
    assert_eq!(
        t.sim().projectiles.get(incoming).unwrap().target(),
        ProjectileTarget::Entity(a)
    );
    assert!(t.grant(b, b, "KOther"));
    t.phase();
    assert_eq!(
        t.sim().projectiles.get(incoming).unwrap().target(),
        ProjectileTarget::Entity(a)
    );
    assert!(
        t.sim()
            .ext_modules
            .kratos()
            .deflected_until
            .contains_key(&incoming)
    );
    t.shoot(b, a);
    t.grant(b, b, "KIntercept");
    t.phase();
    assert!(!t.bullets().contains(&incoming));
    assert_eq!(t.bullets().len(), 1);
    t.tick(2);
    assert!(
        !t.sim()
            .ext_modules
            .kratos()
            .deflected_until
            .contains_key(&incoming)
    );
}

#[test]
fn kratos_wasm_real_area_motion_spins_and_summons() {
    let Some(mut t) = scene(
        "[KBindings]
AttachEffectTypes=KTurn,KCall,KPull,KScatter,KTeleport,KVector,KHost
[KTurn]
BodySpin.Speed=2
TurretSpin.Speed=3
[KCall]
AttackBeacon.Types=MTNK
AttackBeacon.AffectsEnemies=yes
AttackBeacon.Force=yes
AttackBeacon.RangeMax=4\nAttackBeacon.TriggeredTimes=1
[KPull]
BlackHole.Range=4
BlackHole.CaptureSpeed=30
BlackHole.ClearTarget=yes
BlackHole.Damage=6
BlackHole.TriggeredTimes=1
[KScatter]
Scatter.MoveToFLH=256,0,0
[KTeleport]
Teleport.MoveTo=0,256,0
Teleport.TriggeredTimes=1
[KVector]
Vector.MoveTo=48,0,0
Vector.TriggeredTimes=1
[KHost]
Host.Types=E1
Host.Nums=2
Host.TriggeredTimes=1\n",
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    let frame = t.sim().session.binary_frame();
    let body = t.entity(a).body_facing.current(frame);
    let turret = t.entity(a).barrel_facing.as_ref().unwrap().current(frame);
    t.grant(a, a, "KTurn");
    t.grant(a, a, "KCall");
    t.phase();
    assert_eq!(
        t.entity(a).body_facing.current(frame),
        body.wrapping_add(512)
    );
    assert_eq!(
        t.entity(a).barrel_facing.as_ref().unwrap().current(frame),
        turret.wrapping_add(768)
    );
    assert_eq!(
        t.entity(b).attack_target.target(),
        Some(TargetKind::Entity(a))
    );
    let before = t.entity(b).health.current();
    t.grant(a, a, "KPull");
    t.phase();
    assert!(t.entity(b).health.current() < before);
    assert_eq!(t.entity(b).attack_target.target(), None);
    t.grant(b, b, "KScatter");
    t.phase();
    assert!(
        t.entity(b).navigation.nav_com().is_some()
            || t.entity(b).mission.effective().known() == Some(MissionType::Move)
    );
    let old = t.pose(a);
    t.grant(a, a, "KVector");
    t.phase();
    t.tick(2);
    assert_ne!(t.pose(a)[0], old[0]);
    // Teleport needs a free destination. Do this before the unit spawner
    // can populate its neighboring cells with real infantry.
    let from = t.entity(a).position.ry();
    t.grant(a, a, "KTeleport");
    t.phase();
    // Teleport goes through the native locomotor and its delay.
    for _ in 0..90 {
        if t.entity(a).position.ry() == from + 1 {
            break;
        }
        t.tick(1);
    }
    assert_eq!(t.entity(a).position.ry(), from + 1);
    assert!(t.grant(a, a, "KHost"));
    t.phase();
    let live_spawns = t
        .sim()
        .ext_modules
        .kratos()
        .holders
        .iter()
        .filter(|(id, h)| {
            h.depth == 1
                && t.sim().entities().get(**id).is_some_and(|child| {
                    child.is_alive()
                        && !child.in_limbo()
                        && t.sim().interner.resolve(child.type_ref()) == "E1"
                })
        })
        .count();
    assert_eq!(live_spawns, 2);
}

#[test]
fn kratos_wasm_real_pump_lands_and_revenge_terminates() {
    let Some(mut t) = scene(
        "[KBindings]
AttachEffectTypes=KLaunch,KReturn
[KLaunch]
Pump.Range=1
Pump.Gravity=8
[KReturn]
Revenge.DamageEnemyPercent=50%\n",
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    for id in [a, b] {
        t.grant(id, id, "KReturn");
    }
    t.phase();
    let hp = t.entity(b).health.current();
    t.damage(a, b, 60, "AP");
    t.phase();
    assert!(t.entity(b).health.current() < hp);
    assert!(t.sim().ext_modules.kratos().commands.is_empty());
    let start = t.pose(a);
    t.grant(a, b, "KLaunch");
    t.phase();
    assert!(t.sim().ext_modules.kratos().flights.contains_key(&a));
    t.tick(4);
    assert!(t.pose(a)[2] > start[2]);
    t.tick(7);
    assert_eq!(t.pose(a)[2], start[2]);
    assert!(!t.sim().ext_modules.kratos().flights.contains_key(&a));
}

#[test]
fn kratos_wasm_real_anim_cleanup_death_and_gift() {
    let Some(mut t) = scene(
        "[KBindings]
AttachEffectTypes=KIdle,KEnd
[KIdle]
Animation=EXPLOSML
Duration=3
[KEnd]
DestroyAnim.Types=EXPLOSML
GiftBox.Types=E1
GiftBox.OpenWhenDestroyed=yes
GiftBox.Nums=2
GiftBox.Remove=no\n",
    ) else {
        return;
    };
    let a = t.a;
    t.grant(a, a, "KIdle");
    t.phase();
    let key = t.holder(a).effects[0].clocks[0].child;
    assert!(key > 0);
    assert!(
        t.sim()
            .substrate
            .anims
            .iter()
            .any(|(&id, v)| id == key && v.owner_entity() == Some(a))
    );
    t.tick(5);
    assert!(!t.sim().substrate.anims.iter().any(|(&id, _)| id == key));
    t.grant(a, a, "KEnd");
    t.phase();
    t.damage(a, t.b, 12000, "AP");
    assert!(
        t.sim()
            .ext_modules
            .kratos()
            .commands
            .iter()
            .any(|c| c.operation == op::ANIM)
    );
    let count = t.sim().substrate.anims.iter().count();
    let children = |t: &Scene| {
        t.sim()
            .entities()
            .values_sorted()
            .filter(|u| t.sim().interner.resolve(u.type_ref()) == "E1")
            .count()
    };
    let n = children(&t);
    t.phase();
    assert_eq!(children(&t), n + 2);
    assert!(t.sim().substrate.anims.iter().count() > count);
}

#[test]
fn kratos_wasm_real_ledger_hash_and_failed_cut() {
    let fragment = "[KBindings]
AttachEffectTypes=KGuard,KCut,KCycle
[KGuard]
Counter.Mark=hits
Counter.Num=8
Duration=4
[KCut]
Copy.From=Source
Copy.AttachTo=Me
Copy.Cut=yes
Copy.Watch=KGuard
Copy.TriggeredTimes=1
[KCycle]
Mark.Names=repeat
Duration=2
Next=KCycle\n";
    let (Some(mut left), Some(mut right)) = (scene(fragment), scene(fragment)) else {
        return;
    };
    let initial = left.sim().state_hash();
    assert_eq!(initial, right.sim().state_hash());
    left.grant(left.a, left.a, "KGuard");
    assert_ne!(
        initial,
        left.sim().state_hash(),
        "ledger participates in lockstep"
    );
    right.grant(right.a, right.a, "KGuard");
    for t in [&mut left, &mut right] {
        t.grant(t.b, t.b, "KGuard");
        t.grant(t.b, t.a, "KCut");
        t.grant(t.a, t.a, "KCycle");
        t.phase();
        t.phase();
        assert_eq!(
            t.holder(t.a).counters["HITS"],
            8,
            "rejected cut retained source"
        );
    }
    for frame in 0..40 {
        left.tick(1);
        right.tick(1);
        assert_eq!(
            left.sim().state_hash(),
            right.sim().state_hash(),
            "frame {frame}"
        );
    }
    for id in [left.a, left.b] {
        assert!(!left.holder(id).counters.contains_key("HITS"));
    }
}

#[test]
fn kratos_wasm_current_match_snapshot_keeps_cooldowns_and_pending_actions() {
    use crate::sim::snapshot::GameSnapshot;
    let Some(mut t) = scene(
        "[KBindings]
AttachEffectTypes=KWatch
[KWatch]
Counter.Mark=hp
Counter.Num=MAXHP
Status.SpeedMultiplier=70%
FireSuperWeapon.Types=IronCurtainSpecial
FireSuperWeapon.InitDelay=20\n",
    ) else {
        return;
    };
    t.grant(t.a, t.a, "KWatch");
    t.phase();
    t.shoot(t.a, t.b);
    t.phase();
    let before = t.sim().ext_modules.kratos();
    assert!(!before.commands.is_empty());
    assert_eq!(t.holder(t.a).counters["HP"], t.entity(t.a).health.current());
    let data = GameSnapshot::save(t.sim(), 0, 0, "current AE match", 0);
    let restored = GameSnapshot::load(&data)
        .unwrap()
        .restore_references_for_test()
        .unwrap();
    assert_eq!(restored.ext_modules.kratos().checksum(), before.checksum());
    assert_eq!(
        restored
            .entities()
            .get(t.a)
            .unwrap()
            .effect_speed_multiplier(),
        0.7
    );
}

#[test]
fn kratos_wasm_real_shield_depletes_and_damage_self_obeys_armor() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KPool,KRaw,KNormal,KPower
[KPool]
Counter.Mark=Guard
Counter.Num=60
Counter.Reaction=SHIELD
Counter.Reaction.OnlyReactionWarheads=AP
[KPower]
Status.FirepowerMultiplier=150%
[KRaw]
DamageSelf.Damage=20
DamageSelf.ROF=30
DamageSelf.Warhead=SA
DamageSelf.FirepowerMultiplier=yes
[KNormal]
DamageSelf.Damage=20
DamageSelf.ROF=30
DamageSelf.Warhead=SA
DamageSelf.IgnoreArmor=no\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    assert!(t.sim().ext_modules.is_empty());
    assert!(t.grant(a, a, "KPool"));
    t.phase();
    let hp = t.entity(a).health.current();
    t.damage(a, b, 40, "AP");
    assert_eq!(t.entity(a).health.current(), hp);
    assert_eq!(t.holder(a).counters["GUARD"], 20);
    t.damage(a, b, 40, "AP");
    assert!(t.entity(a).health.current() < hp);
    assert_eq!(t.holder(a).counters["GUARD"], 0);
    assert!(t.grant(a, a, "KPower"));
    t.phase();
    let hp = t.entity(b).health.current();
    assert!(t.grant(b, a, "KRaw"));
    t.phase();
    assert_eq!(hp - t.entity(b).health.current(), 30);
    let hp = t.entity(b).health.current();
    assert!(t.grant(b, b, "KNormal"));
    t.phase();
    assert!((1..20).contains(&(hp - t.entity(b).health.current())));
}
#[test]
fn kratos_wasm_real_without_lua_movement_and_crush_level() {
    use crate::sim::movement::bump_crush::{CrushCapability, CrushTarget, can_crush_with_effects};
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KDozer,KResist,KVector,KSourceColor,KLocalColor
[KSourceColor]
Paintball.IsHouseColor=yes
[KLocalColor]
ReceiverOwn=yes
Paintball.IsHouseColor=yes
[KDozer]
Status.CrushLevel=1
[KResist]
Status.CrushableLevel=1
[KVector]
Vector.MoveTo=48,0,0
Vector.TriggeredTimes=1\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    let crush = |t: &Scene, ally, iron| {
        can_crush_with_effects(
            CrushCapability::new(true, false),
            CrushTarget {
                category: EntityCategory::Unit,
                crushable: false,
                deploy_crush_immune: false,
                omni_crush_resistant: false,
                iron_curtained: iron,
                owner: t.entity(b).owner(),
            },
            t.entity(a),
            Some(t.entity(b)),
            |_| ally,
        )
    };
    assert!(!crush(&t, false, false));
    assert!(t.grant(a, a, "KDozer"));
    assert!(t.grant(a, b, "KSourceColor"));
    assert!(t.grant(b, a, "KLocalColor"));
    t.phase();
    assert_ne!(t.entity(a).owner(), t.entity(b).owner());
    for id in [a, b] {
        assert_eq!(
            t.entity(id).kratos_tint().unwrap().2,
            Some(t.entity(b).owner())
        );
    }
    assert!(crush(&t, false, false));
    assert!(!crush(&t, true, false));
    assert!(!crush(&t, false, true));
    assert!(t.grant(b, b, "KResist"));
    assert!(t.grant(a, a, "KVector"));
    let old = t.pose(a);
    t.phase();
    assert!(!crush(&t, false, false));
    t.tick(2);
    assert_ne!(t.pose(a)[0], old[0]);
}

#[test]
fn kratos_wasm_real_release_and_revert_survive_a_full_queue() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KLease,KAlter
[KLease]
Stand.Powered=yes
Anim.Powered=yes
Stand.Type=E1
Stand.Offset=256,0,0
Animation=EXPLOSML
[KAlter]
Transform.Powered=yes
Transform.Type=MTNK\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    let original = t.entity(a).type_ref();
    assert!(t.grant(a, a, "KAlter"));
    assert!(t.grant(b, b, "KLease"));
    t.phase();
    let clocks = &t.holder(b).effects[0].clocks;
    let (anim, stand) = (clocks[0].child, clocks[1].child);
    assert_ne!(t.entity(a).type_ref(), original);
    assert!(anim != 0 && stand != 0 && t.entity(stand).is_alive());
    let pending = Command {
        id: a,
        owner: t.entity(a).owner(),
        cell: (0, 0),
        target: None,
        source: a,
        initial: a,
        serial: 0,
        definition: usize::MAX,
        effect: 0,
        operation: op::SUPER,
        values: [0; 10],
        frame: u32::MAX,
        child: 0,
        previous: None,
        depth: 0,
        age: 0,
    };
    for id in [a, b] {
        let owner = t.entity(id).owner();
        t.world
            .runtime
            .simulation
            .power_states
            .house_mut(owner)
            .set_is_low_power_for_test(true);
        assert!(
            !Subject::read(t.sim().kratos_inputs(), t.rules(), id)
                .unwrap()
                .powered
        );
    }
    let m = t.world.runtime.simulation.ext_modules.kratos_mut();
    m.commands.resize(MAX_PENDING, pending);
    for id in [a, b] {
        m.holders.get_mut(&id).unwrap().effects[0].discard = true;
    }
    t.phase();
    assert_eq!(t.entity(a).type_ref(), original);
    // Native UnInit detaches the owner first. The destructor runs at the
    // end of the logic frame, not inside the AE phase.
    assert!(t.sim().object_is_pending_delete(anim));
    assert!(
        t.sim()
            .substrate
            .anims
            .get(anim)
            .is_none_or(|v| v.owner_entity() != Some(b))
    );
    assert!(
        t.sim()
            .entities()
            .get(stand)
            .is_none_or(|v| !v.is_alive() || v.in_limbo())
    );
    assert!(t.sim().ext_modules.kratos().releases.is_empty());
    assert_eq!(t.sim().ext_modules.kratos().commands.len(), MAX_PENDING);
    t.tick(2);
    assert!(t.sim().substrate.anims.get(anim).is_none());
}
#[test]
fn kratos_wasm_real_deployment_changes_receiver_without_external_modules() {
    let Some(mut t) = patched_with_lua(
        "[KYard]\nStartAfterBuildup=no\nMark.Names=yard\n[KTruck]\nMark.Names=truck\n",
        &[
            ("[AMCV]", "DeployToAttachEffects=KYard"),
            ("[GACNST]", "UndeployToAttachEffects=KTruck"),
        ],
        false,
    ) else {
        return;
    };
    let runtime = &mut t.world.runtime;
    let sim = &mut runtime.simulation;
    let rules = &runtime.resources.rules;
    let registry = Some(rules.overlay_registry());
    let occupied: Vec<_> = sim
        .entities()
        .values_sorted()
        .map(|e| (e.position.rx(), e.position.ry()))
        .collect();
    let (x, y) = (20..120u16)
        .flat_map(|y| (20..120u16).map(move |x| (x, y)))
        .find(|&(x, y)| {
            let Some(grid) = sim.path_grid() else {
                return false;
            };
            let Some(terrain) = sim.resolved_terrain() else {
                return false;
            };
            let Some(level) = terrain.cell(x, y).map(|v| v.level) else {
                return false;
            };
            (x - 3..=x + 3).all(|cx| {
                (y - 3..=y + 3).all(|cy| {
                    grid.cell(cx, cy).is_some_and(|v| v.ground_walkable)
                        && terrain.cell(cx, cy).is_some_and(|v| v.level == level)
                })
            }) && occupied
                .iter()
                .all(|&(px, py)| px.abs_diff(x).max(py.abs_diff(y)) > 6)
        })
        .expect("flat deployment site");
    let id = sim
        .spawn_object("AMCV", "Americans", x, y, 128, rules)
        .unwrap();
    sim.resolve_type_handles(rules);
    assert!(sim.deploy_mcv(id, rules, registry, &mut FrameEffects::default()));
    t.phase();
    let yard = *t
        .sim()
        .ext_modules
        .kratos()
        .holders
        .iter()
        .find(|(_, h)| listed(&h.marks, "YARD"))
        .expect("deployment mark")
        .0;
    assert_eq!(
        t.sim().interner.resolve(t.entity(yard).type_ref()),
        "GACNST"
    );
    let rt = &mut t.world.runtime;
    let rules = &rt.resources.rules;
    rt.simulation.finish_undeploy(
        yard,
        rules,
        Some(rules.overlay_registry()),
        &mut FrameEffects::default(),
    );
    t.phase();
    let truck = *t
        .sim()
        .ext_modules
        .kratos()
        .holders
        .iter()
        .find(|(_, h)| listed(&h.marks, "TRUCK"))
        .expect("undeploy mark")
        .0;
    assert_eq!(t.sim().interner.resolve(t.entity(truck).type_ref()), "AMCV");
    assert_ne!(truck, id);
}

#[test]
fn kratos_wasm_real_weighted_spawning_and_override() {
    let mut guest = Guest::default();
    assert_eq!(weighted(&mut guest, 2, &[0, 0], 1), None);
    let mut weights = [0; 64];
    weights[60] = i32::MAX;
    assert_eq!(weighted(&mut guest, 64, &weights, u32::MAX), Some(60));
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KGifts,KSelect,KSameCell
[KSameCell]
GiftBox.Types=E2,E1
GiftBox.RandomType=yes
GiftBox.Nums=1,2
GiftBox.RandomWeights=0,3
GiftBox.Remove=no
GiftBox.TriggeredTimes=1
[KGifts]
GiftBox.Types=E2,E1
GiftBox.RandomType=yes
GiftBox.Nums=1,2
GiftBox.RandomWeights=0,3
GiftBox.Remove=no
GiftBox.RandomDelay=1,2
GiftBox.RandomRange=1
GiftBox.RandomToEmptyCell=yes
GiftBox.TriggeredTimes=1
GiftBox.HealthNumber=19
GiftBox.AttachEffects=KParent
GiftBox.AttachChances=100%
[KParent]
Mark.Names=Child
[KSelect]
OverrideWeapon.Types=120mm,105mm
OverrideWeapon.Weights=0,1
OverrideWeapon.Index=0\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    assert!(t.grant(a, b, "KGifts"));
    assert!(t.grant(a, a, "KSelect"));
    t.phase();
    assert_eq!(
        t.entity(a)
            .kratos_terms()
            .unwrap()
            .weapon
            .as_ref()
            .unwrap()
            .1,
        "105MM"
    );
    let children = |t: &Scene| {
        t.sim()
            .ext_modules
            .kratos()
            .holders
            .iter()
            .filter_map(|(&id, h)| (h.depth > 0).then_some(id))
            .collect::<Vec<_>>()
    };
    assert!(children(&t).is_empty());
    let mut seen = vec![];
    for _ in 0..5 {
        t.tick(1);
        seen.push(children(&t).len());
    }
    let ids = children(&t);
    assert_eq!(ids.len(), 3, "counts {seen:?}, {:?}", t.holder(a));
    let cells: std::collections::BTreeSet<_> = ids
        .iter()
        .map(|id| (t.entity(*id).position.rx(), t.entity(*id).position.ry()))
        .collect();
    assert_eq!(cells.len(), 3);
    assert!(!cells.contains(&(t.entity(a).position.rx(), t.entity(a).position.ry())));
    for id in ids {
        assert!(listed(&t.holder(id).marks, "CHILD"));
        assert_eq!(t.sim().interner.resolve(t.entity(id).type_ref()), "E1");
        assert_eq!(t.entity(id).health.current(), 19);
        assert_eq!(t.entity(id).owner(), t.entity(b).owner());
    }
    // An enemy-owned gift without an explicit radius must still be able
    // to use a free neighbor when the original placement is refused.
    assert!(t.grant(a, b, "KSameCell"));
    t.phase();
    assert_eq!(
        children(&t).len(),
        6,
        "same-cell creation: {:?}",
        t.holder(a)
    );
}

#[test]
fn kratos_wasm_real_discarded_effect_releases_on_death_during_outage() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KLease\n[KLease]\nStand.Type=E1\nStand.Offset=256,0,0\nStand.Powered=yes\nAnim.Powered=yes\nAnimation=EXPLOSML\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    assert!(t.grant(a, a, "KLease"));
    t.phase();
    let clocks = &t.holder(a).effects[0].clocks;
    let (anim, stand) = (clocks[0].child, clocks[1].child);
    assert!(anim != 0 && stand != 0);
    let owner = t.entity(a).owner();
    let sim = &mut t.world.runtime.simulation;
    sim.power_states
        .house_mut(owner)
        .set_is_low_power_for_test(true);
    sim.ext_modules
        .kratos_mut()
        .holders
        .get_mut(&a)
        .unwrap()
        .effects[0]
        .discard = true;
    t.damage(a, b, 3000, "AP");
    t.phase();
    assert!(
        t.sim()
            .entities()
            .get(stand)
            .is_none_or(|x| !x.is_alive() || x.in_limbo())
    );
    assert!(t.sim().object_is_pending_delete(anim) || t.sim().substrate.anims.get(anim).is_none());
}

#[test]
fn kratos_wasm_real_prevent_after_verses_and_live_money_threshold() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KKeep,KMoney\n[KKeep]\nDamageReaction.Mode=PREVENT\nDamageReaction.Chance=100%\nDamageReaction.TriggeredTimes=1\n[KMoney]\nNoMoneyNoTalk=10\n",
        &[(
            "[AP]",
            "Verses=200%,200%,200%,200%,200%,200%,200%,200%,200%,200%,200%",
        )],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    assert!(t.grant(a, a, "KKeep"));
    assert!(t.grant(a, a, "KMoney"));
    t.phase();
    assert_eq!(t.entity(a).kratos_money_gate(0), 10);
    assert_eq!(t.entity(a).kratos_money_gate(-5), -5);
    let hp = t.entity(a).health.current();
    // The tank's SA armor makes this ostensibly lethal hit nonfatal.
    t.damage(a, b, i64::from(hp + 1), "SA");
    let left = t.entity(a).health.current();
    assert!(left > 0 && left < hp);
    assert_eq!(t.holder(a).effects[0].clocks[0].used, 0);
    // A smaller AP hit is lethal with this mod's armor table.
    let hit = i64::from(left * 3 / 4);
    t.damage(a, b, hit, "AP");
    assert_eq!(t.entity(a).health.current(), left);
    assert_eq!(t.holder(a).effects[0].clocks[0].used, 1);
    t.damage(a, b, hit, "AP");
    assert!(
        t.sim()
            .entities()
            .get(a)
            .is_none_or(|x| !x.is_alive() || x.health.current() <= 0)
    );
}

#[test]
fn kratos_wasm_real_teleport_waits_for_own_impact_on_empty_ground() {
    use crate::sim::projectile::ProjectileCoord;
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KWarp\n[KWarp]\nTeleport.Mode=WARHEAD\nTeleport.MoveTo=0,256,0\nTeleport.TriggeredTimes=1\n",
        &[("[AP]", "Teleporter=yes")],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    let cell = |t: &Scene, id| (t.entity(id).position.rx(), t.entity(id).position.ry());
    let start = cell(&t, a);
    let dest = (start.0, start.1 - 1);
    for id in [a, b] {
        assert!(t.grant(id, id, "KWarp"));
    }
    t.phase();
    t.tick(3);
    assert_eq!(cell(&t, a), start);
    assert_eq!(t.holder(a).effects[0].clocks[0].used, 0);
    let owner = t.entity(a).owner();
    let runtime = &mut t.world.runtime;
    let sim = &mut runtime.simulation;
    let rules = &runtime.resources.rules;
    let wh = sim.interner.intern("AP");
    crate::sim::combat::world_receiver::apply_area_damage(
        sim,
        rules,
        Some(rules.overlay_registry()),
        ProjectileCoord::new(
            i32::from(dest.0) * 256 + 128,
            i32::from(dest.1) * 256 + 128,
            0,
        ),
        1,
        rules.warhead("AP").unwrap(),
        false,
        (a, Some(owner), wh),
        &mut FrameEffects::default(),
    );
    assert_eq!(t.holder(a).effects[0].clocks[0].warp_target, Some(dest));
    assert!(t.holder(b).effects[0].clocks[0].warp_target.is_none());
    t.phase();
    for _ in 0..90 {
        if cell(&t, a) == dest {
            break;
        }
        t.tick(1);
    }
    assert_eq!(cell(&t, a), dest);
    assert_eq!(t.holder(b).effects[0].clocks[0].used, 0);
}

#[test]
fn kratos_wasm_real_copy_waits_for_the_host_and_keeps_periods_on_refresh() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KTake,KSoon,KBurn
[KTake]
Copy.Enable=yes
Copy.Watch=KSoon
Copy.Cut=yes
[KSoon]
Mark.Names=Soon
[KBurn]
Duration=4
ResetDurationOnReapply=yes
DamageSelf.Damage=5
DamageSelf.ROF=3\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    assert!(t.grant(a, b, "KTake"));
    t.phase();
    t.tick(3);
    assert_eq!(t.holder(a).effects[0].clocks[0].used, 0);
    assert!(t.grant(a, a, "KSoon"));
    t.tick(3);
    assert!(listed(&t.holder(b).marks, "SOON"));
    assert!(!listed(&t.holder(a).marks, "SOON"));
    assert_eq!(t.holder(a).effects[0].clocks[0].used, 1);
    let hp = t.entity(a).health.current();
    assert!(t.grant(a, b, "KBurn"));
    for _ in 0..8 {
        t.tick(1);
        t.grant(a, b, "KBurn");
    }
    assert_eq!(hp - t.entity(a).health.current(), 15);
}

#[test]
fn kratos_wasm_real_projectile_paint_retirement_and_gift_once() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KFuse,KColor,KGift
[KFuse]
AffectBullet=yes
DestroySelf.Delay=0
DestroySelf.Peaceful=yes
[KColor]
AffectBullet=yes
Paintball.Color=4,5,6
Paintball.BrightMultiplier=1.35
GiftBox.OpenWhenDestroyed=yes
GiftBox.Types=E1
GiftBox.Remove=no
[KGift]
AffectBullet=yes
GiftBox.Types=E1
GiftBox.Remove=yes\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    let children = |t: &Scene| {
        t.sim()
            .entities()
            .values_sorted()
            .filter(|x| t.sim().interner.resolve(x.type_ref()) == "E1")
            .count()
    };
    let initial = children(&t);
    t.shoot(a, b);
    let id = t.bullets()[0];
    assert!(t.grant(id, a, "KColor"));
    t.phase();
    assert_eq!(
        t.sim().kratos_projectile_tint(id),
        Some((0x040506, 13500, None))
    );
    assert_eq!(children(&t), initial);
    assert!(t.grant(id, a, "KFuse"));
    t.phase();
    assert!(t.bullets().is_empty());
    assert!(t.sim().kratos_projectile_tint(id).is_none());
    t.phase();
    t.phase();
    assert_eq!(children(&t), initial + 1);
    t.shoot(b, a);
    let other = t.bullets()[0];
    assert!(t.grant(other, b, "KGift"));
    t.phase();
    assert!(t.bullets().is_empty());
    assert_eq!(children(&t), initial + 2);
}
#[test]
fn kratos_wasm_real_projectile_natural_detonation_releases_its_gift() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KOnImpact\n[KOnImpact]\nAffectBullet=yes\nGiftBox.Types=E1\nGiftBox.Remove=no\nGiftBox.OpenWhenDestroyed=yes\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    let children = |t: &Scene| {
        t.sim()
            .entities()
            .values_sorted()
            .filter(|x| t.sim().interner.resolve(x.type_ref()) == "E1")
            .count()
    };
    let initial = children(&t);
    t.shoot(a, b);
    let id = t.bullets()[0];
    assert!(t.grant(id, a, "KOnImpact"));
    t.phase();
    assert_eq!(children(&t), initial);
    for _ in 0..60 {
        if !t.bullets().contains(&id) {
            break;
        }
        t.tick(1);
    }
    assert!(!t.bullets().contains(&id));
    t.tick(2);
    assert_eq!(children(&t), initial + 1);
}

#[test]
fn kratos_wasm_real_overlapping_transform_layers_restore_in_both_orders() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KFirst,KSecond
[KFirst]
Transform.Type=MTNK
[KSecond]
Transform.Type=APOC\n",
        &[],
        false,
    ) else {
        return;
    };
    let a = t.a;
    let name = |t: &Scene| {
        t.sim()
            .interner
            .resolve(t.entity(a).type_ref())
            .to_ascii_uppercase()
    };
    for bottom_first in [true, false] {
        assert_eq!(name(&t), "HTNK");
        assert!(t.grant(a, a, "KFirst"));
        t.phase();
        assert_eq!(name(&t), "MTNK");
        assert!(t.grant(a, a, "KSecond"));
        t.phase();
        assert_eq!(name(&t), "APOC");
        let remove = |t: &mut Scene, key: &str| {
            let runtime = &mut t.world.runtime;
            runtime.simulation.ext_modules.kratos_mut().remove(
                a,
                &runtime.resources.rules,
                &[key.into()],
            );
            t.phase();
        };
        remove(&mut t, if bottom_first { "KFIRST" } else { "KSECOND" });
        assert_eq!(name(&t), if bottom_first { "APOC" } else { "MTNK" });
        remove(&mut t, if bottom_first { "KSECOND" } else { "KFIRST" });
        assert_eq!(name(&t), "HTNK");
        assert!(t.holder(a).transforms.is_empty());
    }
}

#[test]
fn kratos_wasm_real_freeze_stops_existing_and_future_turret_arcs() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KHold\n[KHold]\nFreeze.Enable=yes\nDuration=30\n",
        &[],
        false,
    ) else {
        return;
    };
    let (a, b) = (t.a, t.b);
    t.aim(a, b);
    let angle = |t: &Scene| {
        t.entity(a)
            .barrel_facing
            .as_ref()
            .unwrap()
            .current(t.sim().session.binary_frame())
    };
    let sim = &mut t.world.runtime.simulation;
    let frame = sim.session.binary_frame();
    let turret = sim
        .substrate
        .entities
        .get_mut(a)
        .unwrap()
        .barrel_facing
        .as_mut()
        .unwrap();
    turret.snap(0x1400, frame);
    turret.set_rot(2);
    turret.set(0x7300, frame);
    assert!(turret.is_rotating(frame));
    let expected = angle(&t);
    assert!(t.grant(a, a, "KHold"));
    t.phase();
    assert_eq!(angle(&t), expected);
    for _ in 0..10 {
        t.tick(1);
        assert!(t.entity(a).kratos_frozen());
        assert_eq!(angle(&t), expected);
    }
}

#[test]
fn kratos_wasm_real_override_gate_and_unweighted_selection_are_independent() {
    let Some(mut t) = patched_with_lua(
        "[KBindings]\nAttachEffectTypes=KChoose\n[KChoose]\nOverrideWeapon.Types=120mm,105mm\nOverrideWeapon.Chance=50%\n",
        &[],
        false,
    ) else {
        return;
    };
    let a = t.a;
    let mut seen = [0; 3];
    for _ in 0..128 {
        assert!(t.grant(a, a, "KChoose"));
        t.phase();
        let pick = |t: &Scene| match t.entity(a).kratos_weapon_override() {
            None => 0,
            Some((_, "120MM")) => 1,
            Some((_, "105MM")) => 2,
            other => panic!("unexpected candidate {other:?}"),
        };
        let index = pick(&t);
        seen[index] += 1;
        t.phase();
        assert_eq!(pick(&t), index);
        let rt = &mut t.world.runtime;
        rt.simulation
            .ext_modules
            .kratos_mut()
            .remove(a, &rt.resources.rules, &["KCHOOSE".into()]);
        t.phase();
    }
    assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
}
