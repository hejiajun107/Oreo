//! Kratos PP attachment rules. These names are independent of the Phobos
//! [AttachEffectTypes] registry. Only explicitly enabled games scan for bindings.
pub(crate) mod abi;
mod read;

use super::ini_parser::{IniFile, IniSection};
use super::ini_value::{parse_read_double, parse_read_int_value};
use abi::ONE;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MAX_DEFINITIONS: usize = 4096;
const MAX_LINKS: usize = 64;
pub(crate) const MAX_STACKS: usize = 64;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Catalog {
    pub definitions: Vec<Definition>,
    ids: BTreeMap<String, usize>,
    pub bindings: BTreeMap<String, Binding>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub attach: Vec<String>,
    pub chances: Vec<i32>,
    pub feedback: Vec<String>,
    pub feedback_chances: Vec<i32>,
    pub source: bool,
    pub get: Vec<String>,
    pub deploy: Vec<String>,
    pub undeploy: Vec<String>,
    pub teleporter: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Filter {
    pub types: Vec<String>,
    pub exclude: Vec<String>,
    pub marks: Vec<String>,
    pub not_marks: Vec<String>,
    pub classes: [bool; 4],
    pub houses: [bool; 4],
    pub airborne: bool,
    pub projectile: bool,
    pub techno: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Definition {
    pub name: String,
    pub duration: i32,
    pub delay: [i32; 2],
    pub initial: [i32; 2],
    pub next: Vec<String>,
    pub once: bool,
    pub group: String,
    pub replace: bool,
    pub cumulative: i32,
    pub max: i32,
    pub refresh: bool,
    pub powered: bool,
    pub buildup: bool,
    pub discard_entry: bool,
    pub discard_transform: bool,
    pub discard_selling: bool,
    pub receiver_own: bool,
    pub penetrates: bool,
    pub min_health: i32,
    pub max_health: i32,
    pub need_money: i32,
    pub from_money: i32,
    pub conflicts: Vec<String>,
    pub filter: Filter,
    pub effects: Vec<Effect>,
}

// Handle lists stay in the host. The guest selects operations and indices;
// strings never become addresses in the guest or native object pointers.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Effect {
    pub kind: i32,
    pub mode: i32,
    pub args: [i32; 16],
    pub period: i32,
    pub delay: i32,
    pub limit: i32,
    pub chance: i32,
    pub priority: i32,
    pub powered: bool,
    pub types: Vec<String>,
    pub secondary: Vec<String>,
    pub watch: Vec<String>,
    pub attach: Vec<String>,
    pub chances: Vec<i32>,
    pub remove: Vec<String>,
    pub nums: Vec<i32>,
    pub weights: Vec<i32>,
    pub grants: Vec<i32>,
    pub range: [i32; 2],
    pub filter: Filter,
    pub only: Vec<String>,
    pub except: Vec<String>,
    pub offset: [i32; 3],
}

fn names(s: &IniSection, k: &str) -> Vec<String> {
    s.read_trimmed_list(k, 4096)
        .unwrap_or_default()
        .into_iter()
        .filter(|id| {
            !id.is_empty() && !id.eq_ignore_ascii_case("none") && !id.eq_ignore_ascii_case("<none>")
        })
        .take(MAX_LINKS)
        .map(|id| id.to_ascii_uppercase())
        .collect()
}
fn integers(s: &IniSection, k: &str) -> Vec<i32> {
    s.read_trimmed_list(k, 2048)
        .unwrap_or_default()
        .into_iter()
        .take(MAX_LINKS)
        .map(|v| parse_read_int_value(v).unwrap_or(0))
        .collect()
}
fn ratio(n: f64) -> i32 {
    if n.is_finite() {
        (n * ONE as f64).round() as i32
    } else {
        0
    }
}
fn chances(s: &IniSection, k: &str) -> Vec<i32> {
    s.read_trimmed_list(k, 2048)
        .unwrap_or_default()
        .into_iter()
        .take(MAX_LINKS)
        .map(|v| ratio(parse_read_double(v)).clamp(0, ONE))
        .collect()
}
fn delay(s: &IniSection, base: &str, random: &str) -> [i32; 2] {
    let pair = integers(s, random);
    if let [lo, hi, ..] = pair.as_slice()
        && lo < hi
        && *lo >= 0
    {
        return [*lo, *hi];
    }
    [s.read_int(base, 0).max(0); 2]
}
impl Filter {
    fn read(s: &IniSection, prefix: &str, houses: [bool; 4]) -> Self {
        let list = |k: &str| names(s, &format!("{prefix}{k}"));
        let b = |k: &str, d| s.read_bool(&format!("{prefix}{k}"), d);
        Self {
            types: list("AffectTypes"),
            exclude: list("NotAffectTypes"),
            marks: list("OnlyAffectMarks"),
            not_marks: list("NotAffectMarks"),
            classes: [
                "AffectUnit",
                "AffectInfantry",
                "AffectBuilding",
                "AffectAircraft",
            ]
            .map(|k| b(k, true)),
            houses: std::array::from_fn(|i| {
                b(
                    [
                        "AffectsOwner",
                        "AffectsAllies",
                        "AffectsEnemies",
                        "AffectsCivilian",
                    ][i],
                    houses[i],
                )
            }),
            airborne: b("AffectInAir", true),
            projectile: b("AffectBullet", false),
            techno: b("AffectTechno", true),
        }
    }
}
impl Definition {
    fn read(s: &IniSection, name: String) -> Option<Self> {
        let duration = s.read_int("Duration", -1);
        if duration == 0 || duration < -1 {
            return None;
        }
        let effects = read::effects(s);
        if effects.is_empty() {
            return None;
        }
        let cumulative = match s
            .read_string("Cumulative", "no", 32)
            .to_ascii_uppercase()
            .as_str()
        {
            "YES" | "TRUE" | "1" | "Y" => 1,
            "ATTACKER" | "SOURCE" => 2,
            "HOUSE" => 3,
            _ => 0,
        };
        let group = s.read_string("Group", "", 128).to_ascii_uppercase();
        Some(Self {
            name,
            duration: if s.read_bool("HoldDuration", duration < 0) {
                -1
            } else {
                duration
            },
            delay: delay(s, "Delay", "RandomDelay"),
            initial: delay(s, "InitialDelay", "InitialRandomDelay"),
            next: names(s, "Next"),
            once: s.read_bool("AttachOnceInTechnoType", false),
            group: if group == "-1" || group == "NONE" {
                String::new()
            } else {
                group
            },
            replace: s.read_bool("OverrideSameGroup", false),
            cumulative,
            max: s.read_int("MaxStack", -1),
            refresh: s.read_bool("ResetDurationOnReapply", false),
            powered: s.read_bool("Powered", false),
            buildup: s.read_bool("StartAfterBuildup", true),
            discard_entry: s.read_bool("DiscardOnEntry", false),
            discard_transform: !s
                .read_bool("Inheritable", !s.read_bool("DiscardOnTransform", true)),
            discard_selling: s.read_bool("DiscardOnSelling", false),
            receiver_own: s.read_bool("ReceiverOwn", false),
            penetrates: s.read_bool("PenetratesIronCurtain", false),
            min_health: ratio(s.read_double("DeactiveWhenHealthPercent", 0.0)),
            max_health: ratio(s.read_double("ActiveWhenHealthPercent", 1.0)),
            need_money: s.read_int("ReceiverNeedMoney", 0),
            from_money: s.read_int("AttachNeedMoney", 0),
            conflicts: names(s, "AttachWithOutTypes"),
            filter: Filter::read(s, "", [true; 4]),
            effects,
        })
    }
}
impl Catalog {
    pub fn binding(&self, name: &str) -> Option<&Binding> {
        self.bindings.get(name).or_else(|| {
            if name.bytes().any(|b| b.is_ascii_lowercase()) {
                self.bindings.get(&name.to_ascii_uppercase())
            } else {
                None
            }
        })
    }
    pub fn id(&self, name: &str) -> Option<usize> {
        self.ids.get(name).copied()
    }
    pub fn read(
        ini: &IniFile,
        objects: &[super::object_type::ObjectType],
        bullets: &[super::projectile_type::ProjectileType],
    ) -> Self {
        let general = ini.section_or_empty("General");
        if !super::kratos_switch::kratos_read(|| general.read_bool("KratosWasm", false)) {
            return Self::default();
        }
        // Respect the player's Kratos override and [General] Kratos=no.
        let mut result = Self::default();
        // A projected INI may use exact section names, while references are
        // case-insensitive. Keep the first physical spelling for the lookup.
        let mut sections = BTreeMap::new();
        let mut todo = BTreeSet::new();
        for name in ini.section_names() {
            sections.entry(name.to_ascii_uppercase()).or_insert(name);
            let s = ini.section_or_empty(name);
            if !s.keys().any(|key| {
                matches!(
                    key.to_ascii_uppercase().as_str(),
                    "ATTACHEFFECTTYPES"
                        | "GETEFFECTTYPES"
                        | "DEPLOYTOATTACHEFFECTS"
                        | "UNDEPLOYTOATTACHEFFECTS"
                        | "TELEPORTER"
                        | "ATTACHFIRE.ATTACHEFFECTS"
                ) || (key
                    .get(..8)
                    .is_some_and(|n| n.eq_ignore_ascii_case("Feedback")))
            }) {
                continue;
            }
            let mut feedback = names(s, "AttachFire.AttachEffects");
            let mut chances_fire = chances(s, "AttachFire.AttachChances");
            chances_fire.resize(feedback.len(), ONE);
            for key in s.keys() {
                let Some((head, rest)) = key.split_once('.') else {
                    continue;
                };
                if !rest.eq_ignore_ascii_case("AttachEffects")
                    || !head
                        .get(..8)
                        .is_some_and(|x| x.eq_ignore_ascii_case("Feedback"))
                    || !head[8..].bytes().all(|b| b.is_ascii_digit())
                {
                    continue;
                }
                let more = names(s, key);
                let mut chance = chances(s, &format!("{head}.AttachChances"));
                chance.resize(more.len(), ONE);
                feedback.extend(more);
                chances_fire.extend(chance);
                if feedback.len() >= MAX_LINKS {
                    break;
                }
            }
            feedback.truncate(MAX_LINKS);
            chances_fire.truncate(MAX_LINKS);
            let binding = Binding {
                attach: names(s, "AttachEffectTypes"),
                chances: chances(s, "AttachEffectChances"),
                feedback,
                feedback_chances: chances_fire,
                source: s.read_bool("AttachToSource", false),
                get: names(s, "GetEffectTypes"),
                deploy: names(s, "DeployToAttachEffects"),
                undeploy: names(s, "UndeployToAttachEffects"),
                teleporter: s.read_bool("Teleporter", false),
            };
            for list in [
                &binding.attach,
                &binding.feedback,
                &binding.get,
                &binding.deploy,
                &binding.undeploy,
            ] {
                todo.extend(list.iter().cloned())
            }
            result.bindings.insert(name.to_ascii_uppercase(), binding);
        }
        // State effectors may be declared directly on the owner. Restrict
        // this pass to registered types: an arbitrary AE section is not a unit.
        // Never inherit a projectile's Duration or a building's Power as AE data.
        for (name, bullet) in objects
            .iter()
            .map(|o| (&o.id, false))
            .chain(bullets.iter().map(|o| (&o.id, true)))
        {
            if result.definitions.len() >= MAX_DEFINITIONS {
                break;
            }
            let owner = name.to_ascii_uppercase();
            let Some(s) = sections.get(&owner).and_then(|id| ini.section(id)) else {
                continue;
            };
            if !read::has_state(s) {
                continue;
            }
            let mut effects = read::effects(s);
            effects.retain(|e| e.kind >= abi::kind::ANTI_BULLET);
            if effects.is_empty() {
                continue;
            }
            let key = format!("@KRATOS.{}.{owner}", if bullet { "P" } else { "T" });
            if sections.contains_key(&key) || result.ids.contains_key(&key) {
                continue;
            }
            let binding = result.bindings.entry(owner).or_default();
            if binding.attach.len() >= MAX_LINKS {
                continue;
            }
            for e in &effects {
                todo.extend(e.attach.iter().cloned());
            }
            binding.chances.resize(binding.attach.len(), ONE);
            binding.attach.push(key.clone());
            binding.chances.push(ONE);
            result.ids.insert(key.clone(), result.definitions.len());
            result.definitions.push(Definition {
                name: key,
                duration: -1,
                delay: [0; 2],
                initial: [0; 2],
                next: vec![],
                once: true,
                group: String::new(),
                replace: false,
                cumulative: 0,
                max: 1,
                refresh: false,
                powered: false,
                buildup: false,
                discard_entry: false,
                discard_transform: true,
                discard_selling: false,
                receiver_own: true,
                penetrates: true,
                min_health: 0,
                max_health: ONE,
                need_money: 0,
                from_money: 0,
                conflicts: vec![],
                filter: Filter {
                    classes: [true; 4],
                    houses: [true; 4],
                    airborne: true,
                    projectile: bullet,
                    techno: !bullet,
                    ..Filter::default()
                },
                effects,
            });
        }
        let mut seen = BTreeSet::new();
        while let Some(name) = todo.pop_first() {
            if seen.len() >= MAX_DEFINITIONS || result.definitions.len() >= MAX_DEFINITIONS {
                log::warn!("Kratos WASM definition limit reached");
                break;
            }
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(def) = ini
                .section(sections.get(&name).copied().unwrap_or(&name))
                .and_then(|s| Definition::read(s, name.clone()))
            else {
                log::warn!("Kratos WASM: unknown or empty AE [{name}]");
                continue;
            };
            todo.extend(def.next.iter().cloned());
            for e in &def.effects {
                todo.extend(e.attach.iter().cloned());
                if e.kind == abi::kind::BROADCAST {
                    todo.extend(e.secondary.iter().cloned())
                }
            }
            result.ids.insert(name, result.definitions.len());
            result.definitions.push(def);
        }
        if !result.definitions.is_empty() {
            log::info!(
                "Kratos WASM: {} AE definitions, {} effectors",
                result.definitions.len(),
                result
                    .definitions
                    .iter()
                    .map(|d| d.effects.len())
                    .sum::<usize>()
            );
        }
        result
    }
}

#[cfg(all(test, tests_rules_a_n))]
mod tests {
    use super::*;
    use crate::rules::ruleset::RuleSet;
    fn catalog_ini() -> &'static str {
        crate::test_fixture::text("wasm-ext/kratos/fixtures/catalog.ini")
    }
    #[test]
    fn kratos_wasm_catalog_covers_all_registered_effectors() {
        let ini = IniFile::from_str(catalog_ini());
        let rules = RuleSet::from_ini(&ini).unwrap();
        assert!(rules.kratos());
        let c = &rules.kratos_ae;
        let d = &c.definitions[c.id("KALL").unwrap_or_else(|| panic!("missing KAll {c:?}"))];
        let kinds = d.effects.iter().map(|e| e.kind).collect::<BTreeSet<_>>();
        assert_eq!(kinds, (1..=44).collect());
        assert_eq!(d.effects.len(), 44);
        assert_eq!(d.duration, 150);
        assert_eq!(c.definitions.len(), 2);
        assert_eq!(d.effects[4].args[0], 15000);
        assert_eq!(d.effects[28].args[0], 5000);
    }
    #[test]
    fn kratos_wasm_is_opt_in_and_respects_master_switch() {
        let ini = IniFile::from_str(&catalog_ini().replace("KratosWasm=yes", ""));
        assert!(Catalog::read(&ini, &[], &[]).definitions.is_empty());
        let ini = IniFile::from_str(
            &catalog_ini().replace("KratosWasm=yes", "Kratos=no\nKratosWasm=yes"),
        );
        assert!(!RuleSet::from_ini(&ini).unwrap().kratos());
    }
    #[test]
    fn kratos_wasm_invalid_and_cyclic_references_are_bounded() {
        let ini = IniFile::from_str(
            "[General]\nKratosWasm=yes\n[U]\nAttachEffectTypes=A,B,C,D\n[A]\nNext=A\nFreeze.Enable=yes\n[B]\nDuration=0\nMark.Names=A\n[C]\nUnknown.Enable=yes\n[D]\nCountTrigger.Watch=x\nCountTrigger0.Range=1,2\nCountTrigger1.Range=4,5\n",
        );
        let c = Catalog::read(&ini, &[], &[]);
        assert_eq!(c.definitions.len(), 2);
        assert_eq!(c.definitions[c.id("D").unwrap()].effects.len(), 2);
    }
    #[test]
    fn kratos_wasm_destroy_self_is_strict_on_types_and_attachments() {
        for (tag, delay) in [
            ("DestroySelf=no", None),
            ("DestroySelf=false", None),
            ("DestroySelf.Delay=no", None),
            ("DestroySelf.Delay=", None),
            ("DestroySelf.Delay=3sec", None),
            ("DestroySelf=2147483648", None),
            ("DestroySelf=-1", None),
            ("DestroySelf=yes", Some(0)),
            ("DestroySelf.Delay=0", Some(0)),
            ("DestroySelf.Delay=42", Some(42)),
        ] {
            let ini = IniFile::from_str(&format!(
                "[General]\nKratosWasm=yes\n[VehicleTypes]\n0=KTRUCK\n[KTRUCK]\n{tag}\nAttachEffectTypes=KTest\n[KTest]\n{tag}\n"
            ));
            let rules = RuleSet::from_ini(&ini).unwrap();
            let c = &rules.kratos_ae;
            let mut kinds = vec![];
            for d in &c.definitions {
                for e in &d.effects {
                    assert_eq!(e.kind, abi::kind::DESTROY_SELF);
                    kinds.push(e.delay);
                }
            }
            assert_eq!(kinds, delay.map_or_else(Vec::new, |n| vec![n, n]), "{tag}");
        }
    }
}
