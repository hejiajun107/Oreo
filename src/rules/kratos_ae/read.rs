//! Compile Kratos INI into bounded inputs for the effect decisions. No INI scans in a frame.
use super::abi::kind::*;
use super::{Effect, Filter, IniSection, ONE, chances, integers, names, ratio};

const PREFIXES: &[(i32, &str)] = &[
    (ANIMATION, "Anim."),
    (ATTACK_BEACON, "AttackBeacon."),
    (AUTO_WEAPON, "AutoWeapon."),
    (BROADCAST, "Broadcast."),
    (CRATE_BUFF, "Status."),
    (COUNTER, "Counter."),
    (COUNT_TRIGGER, "CountTrigger."),
    (AMMO, "Ammo."),
    (AMMO_TRIGGER, "AmmoTrigger."),
    (DAMAGE_SELF, "DamageSelf."),
    (EXTRA_FIRE, "ExtraFire."),
    (FIRE_SUPER, "FireSuperWeapon."),
    (HOST, "Host."),
    (IMMUNE, "Immune."),
    (INFO, "Info."),
    (MARK, "Mark."),
    (REVENGE, "Revenge."),
    (STACK, "Stack."),
    (STAND, "Stand."),
    (VECTOR, "Vector."),
    (TURRET_SPIN, "TurretSpin."),
    (BODY_SPIN, "BodySpin."),
    (VAMPIRE, "Vampire."),
    (COPY, "Copy."),
    (TRACE, "Trace."),
    (DAMAGE_CONTROL, "DamageControl."),
    (ANTI_BULLET, "AntiMissile."),
    (BLACK_HOLE, "BlackHole."),
    (DAMAGE_REACTION, "DamageReaction."),
    (DESELECT, "Select."),
    (DESTROY_ANIM, "DestroyAnim."),
    (DESTROY_SELF, "DestroySelf."),
    (DISABLE_WEAPON, "Weapon."),
    (ECM, "ECM."),
    (FREEZE, "Freeze."),
    (GIFT_BOX, "GiftBox."),
    (NO_MONEY_NO_TALK, "NoMoneyNoTalk."),
    (OVERRIDE_WEAPON, "OverrideWeapon."),
    (PAINTBALL, "Paintball."),
    (PUMP, "Pump."),
    (SCATTER, "Scatter."),
    (SPRINGY, "Springy."),
    (TELEPORT, "Teleport."),
    (TRANSFORM, "Transform."),
];
fn choice(value: &str, list: &[&str]) -> i32 {
    list.iter()
        .position(|v| value.eq_ignore_ascii_case(v))
        .unwrap_or(0) as i32
}
fn multiple(value: &str) -> i32 {
    match value {
        "INIT" | "SET" | "REPLACE" => 1,
        "SUB" | "SUBTRACT" => 2,
        "MUL" | "MULTIPLY" => 3,
        "DIV" | "DIVIDE" => 4,
        "MIN" => 5,
        "MAX" => 6,
        _ => 0,
    }
}
fn has_prefix(s: &IniSection, p: &str) -> bool {
    s.keys().any(|k| {
        k.get(..p.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(p))
    })
}
pub(super) fn has_state(s: &IniSection) -> bool {
    s.keys().any(|key| {
        key.eq_ignore_ascii_case("DestroySelf")
            || key.eq_ignore_ascii_case("NoMoneyNoTalk")
            || key.split_once('.').is_some_and(|(head, _)| {
                head.eq_ignore_ascii_case("AntiBullet")
                    || PREFIXES.iter().any(|(kind, prefix)| {
                        *kind >= ANTI_BULLET
                            && prefix.trim_end_matches('.').eq_ignore_ascii_case(head)
                    })
            })
    })
}

pub(super) fn effects(s: &IniSection) -> Vec<Effect> {
    let mut result = vec![];
    for &(kind, prefix) in PREFIXES {
        let alias = match kind {
            FIRE_SUPER => "FireSuper.",
            ANTI_BULLET => "AntiBullet.",
            CRATE_BUFF => "CrateBuff.",
            _ => prefix,
        };
        let prefix = if has_prefix(s, prefix) {
            prefix
        } else if alias != prefix && has_prefix(s, alias) {
            alias
        } else {
            match kind {
                ANIMATION
                    if ["Animation", "ActiveAnim", "HitAnim", "DoneAnim"]
                        .iter()
                        .any(|k| s.is_present(k)) =>
                {
                    prefix
                }
                DESTROY_SELF if s.is_present("DestroySelf") => prefix,
                NO_MONEY_NO_TALK if s.is_present("NoMoneyNoTalk") => prefix,
                _ => continue,
            }
        };
        if let Some(e) = effect(s, kind, prefix) {
            result.push(e)
        }
    }
    // Numbered counter and ammunition actions are independent, in numeric order.
    for (kind, base) in [
        (COUNT_TRIGGER, "CountTrigger"),
        (AMMO_TRIGGER, "AmmoTrigger"),
        (COUNTER, "Counter"),
        (AMMO, "Ammo"),
    ] {
        let prefixes = s
            .keys()
            .filter_map(|k| {
                let (head, _) = k.split_once('.')?;
                if !head.get(..base.len())?.eq_ignore_ascii_case(base) {
                    return None;
                }
                let suffix = head.get(base.len()..)?;
                if suffix.is_empty()
                    || suffix.len() > 3
                    || !suffix.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let id = suffix.bytes().fold(0u16, |v, b| v * 10 + (b - b'0') as u16);
                (id < 128).then_some(id)
            })
            .collect::<std::collections::BTreeSet<_>>();
        for num in prefixes {
            if result.len() >= super::MAX_LINKS {
                break;
            }
            let p = format!("{base}{num}.");
            if has_prefix(s, &p)
                && let Some(e) = effect(s, kind, &p)
            {
                result.push(e)
            }
        }
    }
    result.sort_by_key(|e| std::cmp::Reverse(e.priority));
    result
}
fn effect(s: &IniSection, kind: i32, p: &str) -> Option<Effect> {
    let key = |k: &str| format!("{p}{k}");
    let list = |k: &str| names(s, &key(k));
    let text = |k: &str, d: &str| s.read_string(&key(k), d, 128).to_ascii_uppercase();
    let i = |k: &str, d| s.read_int(&key(k), d);
    let b = |k: &str, d| s.read_bool(&key(k), d);
    let flag = |k: &str| i32::from(b(k, false));
    let r = |k: &str, d| ratio(s.read_double(&key(k), d));
    let distance = |k: &str, d| {
        let v = s.read_double(&key(k), d);
        if v < 0.0 {
            -1
        } else {
            (v * 256.0).round() as i32
        }
    };
    let coord = |k: &str| s.read_kratos_coord3(&key(k), [0; 3]);
    if !b("Enable", true) {
        return None;
    }
    let houses = match kind {
        ATTACK_BEACON => [true, false, false, false],
        BLACK_HOLE | ANTI_BULLET | ECM => [false, false, true, false],
        _ => [true; 4],
    };
    let max = if kind == BLACK_HOLE {
        distance("Range", 0.0)
    } else {
        distance("RangeMax", -1.0)
    };
    let mut e = Effect {
        kind,
        types: list("Types"),
        watch: list("Watch"),
        attach: list("AttachEffects"),
        chances: chances(s, &key("AttachChances")),
        remove: list("RemoveEffects"),
        offset: coord("Offset"),
        limit: i("TriggeredTimes", -1),
        period: i("Rate", 0).max(0),
        chance: r("Chance", 1.0).clamp(0, ONE),
        powered: b("Powered", false),
        priority: i("Priority", 0),
        filter: Filter::read(s, p, houses),
        nums: integers(s, &key("Nums")),
        range: [distance("RangeMin", 0.0), max],
        only: list("OnlyReactionWarheads"),
        except: list("NotReactionWarheads"),
        ..Effect::default()
    };
    if b("ActiveOnce", false) {
        e.limit = 1
    }
    let a = &mut e.args;
    match kind {
        ANIMATION => {
            e.types = ["Active", "Idle", "Hit", "Done"]
                .iter()
                .zip(["ActiveAnim", "Animation", "HitAnim", "DoneAnim"])
                .enumerate()
                .map(|(idx, (phase, legacy))| {
                    let id = list(&format!("{phase}.Type"))
                        .into_iter()
                        .next()
                        .or_else(|| names(s, legacy).into_iter().next())
                        .unwrap_or_default();
                    a[idx] = i32::from(!id.is_empty());
                    id
                })
                .collect();
            if a[..4] == [0; 4] {
                return None;
            }
            e.offset = coord("Idle.Offset");
        }
        ATTACK_BEACON => {
            e.period = i("Rate", 30).max(1);
            a[0] = i("Count", -1);
            a[1] = flag("Force")
        }
        AUTO_WEAPON => {
            a[0] = flag("FireToTarget");
            a[1] = i("WeaponIndex", -1);
            a[2] = flag("IsOnTarget");
            if e.types.is_empty() && a[1] < 0 {
                return None;
            }
            e.offset = coord("FireFLH");
            if b("FireOnce", false) {
                e.limit = 1
            }
            e.period = i("ROF", 0).max(0);
        }
        BROADCAST => {
            e.attach = std::mem::take(&mut e.types);
            e.secondary = list("GetTypes");
            if e.attach.is_empty() && e.secondary.is_empty() {
                return None;
            }
            a[0] = i("MaxAttachTechno", -1);
            a[1] = i("MaxAttachBullet", -1);
            e.period = i("Rate", 15).max(1);
        }
        CRATE_BUFF => {
            for (idx, name) in ["Firepower", "Armor", "Speed", "ROF", "Range"]
                .iter()
                .enumerate()
            {
                a[idx] = r(&format!("{name}Multiplier"), 1.0)
            }
            a[5] = (s.read_double(&key("RangeCell"), 0.0) * 256.0).round() as i32;
            a[6] = flag("Cloakable") | flag("ForceDecloak") << 1;
            a[7] = i("CrushLevel", 0);
            a[8] = i("CrushableLevel", 0)
        }
        COUNTER | AMMO => {
            e.watch = list("Mark");
            if kind == COUNTER && e.watch.is_empty() {
                return None;
            }
            e.mode = multiple(&text("Action", "ADD"));
            a[0] = if matches!(e.mode, 3 | 4) {
                r("Num", 1.0)
            } else {
                i("Num", 0)
            };
            a[1] = i("Min", 0);
            a[2] = i("Max", -1);
            a[3] = flag("NumFromSource");
            a[4] = match text("Num", "").as_str() {
                "AMMO" => 1,
                "HEALTH" | "HP" => 2,
                "MAXAMMO" => 3,
                "STRENGTH" | "MAXHP" => 4,
                _ => 0,
            };
            if kind == COUNTER {
                a[5] = choice(
                    &text("Reaction", "NORMAL"),
                    &["NORMAL", "HITPOINT", "SHIELD"],
                );
                a[6] = i("Reaction.Limit", -1);
                a[7] = r("Reaction.Protect", 1.0).clamp(0, ONE);
                a[8] = r("Reaction.Percent", 1.0).max(0);
                let bounds = integers(s, &key("RemoveWhenNum"));
                a[9] = bounds.first().copied().unwrap_or(0);
                a[10] = bounds.get(1).copied().unwrap_or(-1);
                a[11] = i32::from(!b("AttachIfNotFound", true));
                e.only = list("Reaction.OnlyReactionWarheads");
                e.except = list("Reaction.NotReactionWarheads");
            }
            e.limit = 1;
        }
        COUNT_TRIGGER | AMMO_TRIGGER => {
            if kind == COUNT_TRIGGER && e.watch.is_empty() {
                e.watch = names(s, "CountTrigger.Watch")
            }
            if kind == COUNT_TRIGGER && e.watch.is_empty() || !s.is_present(&key("Range")) {
                return None;
            }
            let range = integers(s, &key("Range"));
            a[0] = *range.first()?;
            a[1] = *range.get(1).unwrap_or(&a[0]);
            e.mode = multiple(&text("Action", "ADD"));
            a[2] = if matches!(e.mode, 3 | 4) {
                r("Num", 1.0)
            } else {
                i("Num", 0)
            };
            a[3] = flag("ResetNum");
            a[4] = flag("RemoveCounter");
        }
        DAMAGE_SELF => {
            a[0] = i("Damage", 1);
            a[1] = flag("Peaceful");
            e.period = i("ROF", 0).max(1);
            e.types = list("Warhead");
            a[2] = i32::from(b("IgnoreArmor", true));
            a[3] = i32::from(b("Decloak", true));
            a[4] = flag("FirepowerMultiplier");
        }
        EXTRA_FIRE => {
            e.types = list("Primary");
            if e.types.is_empty() {
                e.types = list("Weapon0")
            }
            e.secondary = list("Secondary");
            if e.secondary.is_empty() {
                e.secondary = list("Weapon1")
            }
            if e.types.is_empty() && e.secondary.is_empty() {
                return None;
            }
        }
        FIRE_SUPER => {
            if e.types.is_empty() {
                return None;
            }
            a[0] = i("Weapon", -1);
            a[1] = i32::from(b("ToTarget", true));
            a[2] = flag("RealLaunch");
            a[3] = i("LaunchCount", 1);
            a[4] = i("InitDelay", 0).clamp(0, 90000);
            a[5] = i("Delay", 0).clamp(0, 90000);
            e.period = i("Reload", 0).max(0);
            e.chances = chances(s, &key("Chances"));
        }
        HOST | GIFT_BOX => {
            a[5] = flag("Dynamic");
            a[6] = flag("DynamicFromSource");
            if e.types.is_empty() && a[5] == 0 && a[6] == 0 {
                return None;
            }
            a[0] = e
                .types
                .iter()
                .enumerate()
                .map(|(idx, _)| e.nums.get(idx).copied().unwrap_or(1).clamp(0, 64))
                .sum::<i32>()
                + a[5]
                + a[6];
            a[1] = flag("OpenWhenDestroyed");
            a[2] = r("OpenWhenHealthPercent", 1.0);
            a[3] = i32::from(kind == GIFT_BOX && b("Remove", true));
            a[4] = flag("Explodes");
            a[7] = r("HealthPercent", 1.0);
            a[8] = i("HealthNumber", 0);
            a[9] = i32::from(b("InheritTarget", true));
            a[10] = i("RandomRange", 0).clamp(0, 64);
            a[11] = flag("RandomType");
            e.mode = flag("RandomToEmptyCell");
            let pair = super::delay(s, &key("Delay"), &key("RandomDelay"));
            a[12..14].copy_from_slice(&pair);
            a[14] = flag("InheritHealthNumber");
            a[15] = flag("InheritAmmo");
            e.grants = e.chances;
            e.chances = chances(s, &key("Chances"));
            e.watch = list("OnlyOpenWhenMarks");
            e.weights = integers(s, &key("RandomWeights"));
            if a[11] != 0 {
                a[0] = if e.nums.is_empty() {
                    1
                } else {
                    e.nums.iter().map(|&v| v.clamp(0, 64)).sum()
                };
            }
            if kind == GIFT_BOX && a[3] != 0 {
                e.limit = 1
            }
        }
        IMMUNE => {
            for (bit, name) in [
                "Psionics",
                "PsionicWeapons",
                "Radiation",
                "Poison",
                "EMP",
                "Parasite",
                "Temporal",
                "IsLocomotor",
            ]
            .iter()
            .enumerate()
            {
                a[0] |= flag(name) << bit
            }
            e.only = list("AntiWarheads");
            e.except = list("AcceptWarheads");
        }
        INFO => {
            e.mode = ["Health", "Ammo", "Counter", "Stack", "Duration", "Money"]
                .iter()
                .position(|n| text(&format!("{n}.Mode"), "NONE") != "NONE")?
                as i32;
            let suffix =
                ["Health", "Ammo", "Counter", "Stack", "Duration", "Money"][e.mode as usize];
            let watch = list(&format!("{suffix}.Watch"));
            if !watch.is_empty() {
                e.watch = watch
            }
            e.period = i("Rate", 30).max(1);
        }
        MARK => {
            e.types = list("Names");
            if e.types.is_empty() {
                return None;
            }
        }
        REVENGE => {
            a[0] = r("DamageSelfPercent", 1.0);
            a[1] = r("DamageEnemyPercent", 0.0);
            a[2] = r("DamageSourcePercent", 0.0);
            a[3] = i("WeaponIndex", -1);
            a[4] = flag("ToSource")
        }
        STACK => {
            e.nums = integers(s, &key("Level"));
            e.secondary = list("Condition");
            if e.watch.is_empty() {
                return None;
            }
            a[0] = e.nums.first().copied().unwrap_or(0);
            a[1] = choice(
                &text("Condition", "EQ"),
                &["EQ", "NE", "LT", "LE", "GT", "GE"],
            );
            a[2] = i32::from(e.watch.len() > 1);
            a[3] = i32::from(text("ActionMode", "OR") == "AND");
            a[4] = flag("AttachToSource")
        }
        STAND => {
            e.types = list("Type");
            if e.types.is_empty() {
                return None;
            }
            a[..3].copy_from_slice(&e.offset);
            a[3] = i32::from(b("SameTarget", true))
                | flag("SameAmmo") << 1
                | flag("LockDirection") << 2
                | flag("SameLoseTarget") << 3;
            a[4] = flag("Explodes") | flag("ExplodesWithMaster");
            a[5] = i("Direction", 0)
        }
        VECTOR => {
            a[..3].copy_from_slice(&coord("MoveTo"));
            a[3..6].copy_from_slice(&coord("GrowRate"));
            a[6] = i("LinearSpeed", 0);
            a[7] = i("Acceleration", 0);
            a[8] = flag("ReachTarget");
            a[9] = flag("Freeze");
            a[10] = i("CircleRadius", -1);
            a[11] = i("CircleAnglePerStep", 0);
            a[12] = i("ArcHeight", 0)
        }
        TURRET_SPIN | BODY_SPIN => {
            a[0] = i("Speed", 0);
            a[1] = i("SweepPeriod", 0)
        }
        VAMPIRE => a[0] = r("Percent", 0.0),
        COPY | TRACE => {
            let who = |key, d| {
                choice(
                    &text(key, d),
                    &["TARGET", "SOURCE", "INITIALSOURCE", "ME", "RETURN"],
                )
            };
            a[0] = who("From", "TARGET");
            a[1] = who("AttachTo", "SOURCE");
            a[2] = flag("Cut");
            a[3] = who("AttachFrom", "INITIALSOURCE");
            a[4] = flag("DiscardOnInitialSourceDead");
            e.period = i("Delay", 0).max(1);
            e.only = list("WatchMarks");
            e.except = list("IgnoreMarks");
            e.secondary = list("IgnoreTypes");
            if kind == TRACE {
                e.remove = list("RemoveEffectsTarget")
            }
            e.limit = i("TriggeredTimes", if kind == COPY { 1 } else { -1 })
        }
        DAMAGE_CONTROL | DAMAGE_REACTION => {
            e.mode = choice(
                &text("Mode", "NONE"),
                &["NONE", "EVASION", "REDUCE", "FORTITUDE", "PREVENT"],
            );
            if e.mode == 0 {
                return None;
            }
            if kind == DAMAGE_CONTROL {
                if e.mode == 1 {
                    e.chance = ((e.chance as i64 * r("Value", 0.0).clamp(0, ONE) as i64)
                        / ONE as i64) as i32
                }
                a[0] = i("Value", 0);
                a[1] = flag("IMustRegroupMyForces");
                a[2] = i("FortitudeTarget", a[0]);
                a[3] = choice(
                    &text("FortitudeCompare", "GT"),
                    &["EQ", "NE", "LT", "LE", "GT", "GE"],
                );
                a[4] = multiple(&text("FortitudeAction", "SET"));
            } else {
                a[0] = if e.mode == 2 {
                    r("ReducePercent", 1.0)
                } else {
                    i("FortitudeMax", 10)
                };
                e.chance = r("Chance", 0.0).clamp(0, ONE)
            }
            e.period = i("Delay", 0).max(0);
            e.attach = list("TriggeredAttachEffects");
            e.chances = chances(s, &key("TriggeredAttachEffectChances"));
            e.types = list("Anim")
        }
        ANTI_BULLET => {
            e.range[1] = distance("Range", 0.0);
            e.period = i("Rate", 15).max(1);
            a[0] = flag("OneShotOneKill");
            a[1] = flag("Harmless");
            a[2] = flag("ScanAll");
            if !b("Self", true) {
                return None;
            }
            e.filter.projectile = b("AffectBullet", true);
        }
        BLACK_HOLE => {
            a[0] = i("CaptureSpeed", 12);
            a[1] = i("Damage", 0);
            a[2] = flag("ClearTarget");
            a[3] = i("Damage.Delay", 0);
            e.types = list("Damage.Warhead");
            e.period = i("Rate", 15).max(1)
        }
        DESELECT => {
            if !b("Disable", false) && !b("Disappear", false) {
                return None;
            }
            a[0] = flag("Disappear")
        }
        DESTROY_ANIM => {
            if e.types.is_empty() {
                return None;
            }
            a[0] = e.types.len() as i32;
            a[1] = flag("Random")
        }
        DESTROY_SELF => {
            // The stock integer reader uses atoi, so "no" and malformed
            // strings would otherwise request immediate destruction.
            let raw = if s.is_present(&key("Delay")) {
                text("Delay", "")
            } else {
                s.read_string("DestroySelf", "", 128).to_ascii_uppercase()
            };
            e.delay = match raw.trim() {
                "YES" | "TRUE" | "ON" => 0,
                value => value.parse::<i32>().ok()?,
            };
            if e.delay < 0 {
                return None;
            }
            a[0] = flag("Peaceful");
            e.limit = 1
        }
        DISABLE_WEAPON => {
            if !b("Disable", false) {
                return None;
            }
            a[0] = flag("DisableWithTarget")
        }
        ECM => {
            a[0] = flag("Feedback");
            a[1] = i("LockDuration", 0);
            a[2] = flag("FeedbackToSourceTarget");
            a[3] = r("ToTechnoChance", 0.0).clamp(0, ONE);
            a[4] = flag("ForceRetarget");
            e.filter.projectile = b("AffectBullet", true);
            e.range[1] = distance("RangeMax", 1.0);
            e.period = i("Rate", 15).max(1);
            e.limit = i("TriggeredTimes", 1);
            e.chance = r("Chance", 0.0).clamp(0, ONE)
        }
        FREEZE => {
            if !b("Enable", false) {
                return None;
            }
        }
        NO_MONEY_NO_TALK => {
            a[0] = s.read_int("NoMoneyNoTalk", i("Money", 0));
            if a[0] == 0 {
                return None;
            }
        }
        OVERRIDE_WEAPON => {
            if e.types.is_empty() {
                return None;
            }
            a[0] = e.types.len() as i32;
            a[1] = i("Index", -1);
            e.weights = integers(s, &key("Weights"))
        }
        PAINTBALL => {
            let [red, green, blue] = s.read_color_rgb(&key("Color"), [0; 3], None);
            a[0] = i32::from_be_bytes([0, red, green, blue]);
            a[1] = r("BrightMultiplier", 1.0);
            a[2] = flag("IsHouseColor")
        }
        PUMP => {
            a[0] = distance("Range", 0.0);
            a[1] = i("Gravity", 6);
            a[2] = flag("PowerBySelf");
            e.limit = 1
        }
        SCATTER => {
            a[..3].copy_from_slice(&coord("MoveToFLH"));
            a[3] = flag("Panic");
            e.limit = i("TriggeredTimes", 1)
        }
        SPRINGY => {
            e.mode = i32::from(text("Mode", "STATIC") != "STATIC");
            a[0] = r("ScaleX", 1.0);
            a[1] = r("ScaleY", 1.0);
            a[2] = r("ScaleZ", 1.0);
            a[3] = i("TransitionFrames", 0);
            a[4] = i("Rate", 55);
            for (idx, key) in ["WidthMin", "WidthMax", "HeightMin", "HeightMax"]
                .iter()
                .enumerate()
            {
                a[5 + idx] = i(key, 100).saturating_mul(100)
            }
            a[9] = i("WidthPhase", 0);
            a[10] = i("HeightPhase", 0)
        }
        TELEPORT => {
            e.mode = choice(&text("Mode", "MOVE"), &["NONE", "MOVE", "WARHEAD", "BOTH"]);
            if e.mode == 0 {
                return None;
            }
            let delta = coord("MoveTo");
            a[0] = i32::from(delta != [0; 3]);
            a[1..4].copy_from_slice(&delta);
            a[4..7].copy_from_slice(&e.offset);
            a[7] = i32::from(b("ClearTarget", true));
            a[8] = distance("Distance", -1.0);
            e.period = i("Delay", 0).max(1)
        }
        TRANSFORM => {
            e.types = list("Type");
            if e.types.is_empty() {
                return None;
            }
            e.limit = 1
        }
        _ => return None,
    }
    Some(e)
}
