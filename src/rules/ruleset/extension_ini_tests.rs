//! Round 55: generic extension INI metadata retention/read channel (§17).
//!
//! These tests cover the rules-layer half only: final merged raw values for
//! registered types, case-insensitive key lookup, category/type isolation,
//! ART-sourced Anim values, override precedence, and rule/save identity.

use crate::rules::art_data::ArtRegistry;
use crate::rules::extension_ini::{
    EXTENSION_INI_CATEGORY_ANIM, EXTENSION_INI_CATEGORY_PROJECTILE,
    EXTENSION_INI_CATEGORY_SUPERWEAPON, EXTENSION_INI_CATEGORY_TECHNO, type_name_hash,
};
use crate::rules::ini_parser::IniFile;
use crate::rules::ini_parser::directives::{DirectiveOptions, process_directives};
use crate::rules::native_processing::{RulesLayerKind, RulesLayerStack};
use crate::rules::ruleset::RuleSet;

const TECHNO: u8 = EXTENSION_INI_CATEGORY_TECHNO;
const ANIM: u8 = EXTENSION_INI_CATEGORY_ANIM;
const PROJECTILE: u8 = EXTENSION_INI_CATEGORY_PROJECTILE;
const SUPERWEAPON: u8 = EXTENSION_INI_CATEGORY_SUPERWEAPON;

fn hash(name: &str) -> u64 {
    type_name_hash(name)
}

fn value<'a>(rules: &'a RuleSet, category: u8, type_name: &str, key: &str) -> Option<&'a str> {
    rules.extension_ini_value(category, hash(type_name), key)
}

#[test]
fn techno_extension_values_are_retained_generically_for_all_four_registries() {
    let ini = IniFile::from_str(
        "[InfantryTypes]\n\
         0=GI\n\
         [GI]\n\
         Strength=125\n\
         AuraRange=1\n\
         Enabled=yes\n\
         Tags=infantry, guard ,cheap\n\
         [VehicleTypes]\n\
         0=MTNK\n\
         1=GHOST\n\
         [MTNK]\n\
         Strength=400\n\
         AuraRange=5\n\
         Enabled = yes \n\
         Tags=a, b ,c\n\
         EmptyKey=\n\
         [AircraftTypes]\n\
         0=ORCA\n\
         [ORCA]\n\
         AuraRange=2\n\
         [BuildingTypes]\n\
         0=GAPOWR\n\
         [GAPOWR]\n\
         AuraRange=3\n\
         [UNREGISTERED]\n\
         AuraRange=99\n",
    );
    let rules = RuleSet::from_ini(&ini).expect("minimal registered types load");

    // Every Techno registry shares category 0; the raw values stay untouched.
    assert_eq!(value(&rules, TECHNO, "GI", "AuraRange"), Some("1"));
    assert_eq!(value(&rules, TECHNO, "ORCA", "AuraRange"), Some("2"));
    assert_eq!(value(&rules, TECHNO, "GAPOWR", "AuraRange"), Some("3"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "AuraRange"), Some("5"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Enabled"), Some("yes"));
    // A list is retained as the raw comma string, internal spacing included.
    assert_eq!(value(&rules, TECHNO, "MTNK", "Tags"), Some("a, b ,c"));
    assert_eq!(
        value(&rules, TECHNO, "GI", "Tags"),
        Some("infantry, guard ,cheap")
    );
    // Engine-known keys are raw entries too; the engine filters nothing.
    assert_eq!(value(&rules, TECHNO, "MTNK", "Strength"), Some("400"));
    assert!(rules.has_extension_ini(TECHNO, hash("MTNK"), "AuraRange"));
    assert!(!rules.has_extension_ini(TECHNO, hash("MTNK"), "MissingKey"));

    // Missing key -> None; empty value is dropped by the INI parser, so an
    // authored `EmptyKey=` is indistinguishable from absence (documented).
    assert_eq!(value(&rules, TECHNO, "MTNK", "MissingKey"), None);
    assert_eq!(value(&rules, TECHNO, "MTNK", "EmptyKey"), None);
    // A registered id with no section has no metadata; unregistered sections
    // are never copied into the store.
    assert_eq!(value(&rules, TECHNO, "GHOST", "AuraRange"), None);
    assert_eq!(value(&rules, TECHNO, "UNREGISTERED", "AuraRange"), None);
    assert!(
        rules
            .extension_ini_entries()
            .all(|(_, type_hash, _, _)| type_hash != hash("UNREGISTERED"))
    );

    // Type-name hashes are byte-exact (canonical registered spelling).
    assert_eq!(
        rules.extension_ini_value(TECHNO, hash("MTNK"), "AuraRange"),
        Some("5")
    );
    assert_eq!(
        rules.extension_ini_value(TECHNO, hash("mtnk"), "AuraRange"),
        None
    );

    // The store iterates in deterministic sorted order.
    let entries: Vec<_> = rules.extension_ini_entries().collect();
    let mut sorted = entries.clone();
    sorted.sort_unstable();
    assert_eq!(entries, sorted);
    assert!(entries.contains(&(TECHNO, hash("MTNK"), "aurarange", "5")));
}

#[test]
fn extension_key_lookup_is_ascii_case_insensitive_with_last_spelling_winning() {
    let ini = IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         AuraRange=5\n\
         AURARANGE=9\n\
         Enabled=yes\n",
    );
    let rules = RuleSet::from_ini(&ini).expect("rules load");

    // Round 58 (QA m2): the final section keeps both exact-case native keys;
    // the case-insensitive store folds them onto one lowercase key and keeps
    // the last stored occurrence (`AURARANGE=9`), for every lookup spelling.
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&rules, TECHNO, "MTNK", key),
            Some("9"),
            "lookup {key}"
        );
        assert!(rules.has_extension_ini(TECHNO, hash("MTNK"), key));
    }
    assert_eq!(value(&rules, TECHNO, "MTNK", "ENABLED"), Some("yes"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "enabled"), Some("yes"));
    // Exactly one lowercased entry, with the effective last value.
    let aurarange: Vec<_> = rules
        .extension_ini_entries()
        .filter(|(category, type_hash, key, _)| {
            *category == TECHNO && *type_hash == hash("MTNK") && *key == "aurarange"
        })
        .collect();
    assert_eq!(aurarange, vec![(TECHNO, hash("MTNK"), "aurarange", "9")]);

    // Reversing the authored order deterministically reverses the winner.
    let reversed = RuleSet::from_ini(&IniFile::from_str(
        "[VehicleTypes]\n0=MTNK\n[MTNK]\nStrength=400\nAURARANGE=9\nAuraRange=5\n",
    ))
    .expect("rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&reversed, TECHNO, "MTNK", key),
            Some("5"),
            "reversed lookup {key}"
        );
    }
}

#[test]
fn case_variant_layer_overrides_follow_final_merged_value() {
    // Round 58 (QA m2): a later rules/mode/map layer spelled with different
    // casing from the base rules must override for every lookup spelling.
    let root = IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         AuraRange=5\n\
         Enabled=yes\n\
         Tags=base, list\n",
    );
    let mut layers = RulesLayerStack::new(root);

    // Base only: the base spelling supplies the value.
    let base = RuleSet::from_rules_layers(&layers).expect("base rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(value(&base, TECHNO, "MTNK", key), Some("5"), "base {key}");
    }

    // Lang layer overrides with lowercase `aurarange`.
    layers.push(
        RulesLayerKind::LangRule,
        IniFile::from_str("[MTNK]\naurarange=7\nFromLang=yes\n"),
    );
    let lang = RuleSet::from_rules_layers(&layers).expect("lang-layer rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(value(&lang, TECHNO, "MTNK", key), Some("7"), "lang {key}");
    }
    assert_eq!(value(&lang, TECHNO, "MTNK", "Enabled"), Some("yes"));
    assert_eq!(value(&lang, TECHNO, "MTNK", "FromLang"), Some("yes"));
    assert_eq!(value(&lang, TECHNO, "MTNK", "Strength"), Some("400"));

    // Game mode overrides with uppercase `AURARANGE`.
    layers.push(
        RulesLayerKind::GameMode,
        IniFile::from_str("[MTNK]\nAURARANGE=8\nEnabled=no\n"),
    );
    let mode = RuleSet::from_rules_layers(&layers).expect("mode-layer rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(value(&mode, TECHNO, "MTNK", key), Some("8"), "mode {key}");
    }

    // Scenario/map layer overrides with mixed case `AuRaRaNgE`.
    layers.push(
        RulesLayerKind::Scenario,
        IniFile::from_str("[MTNK]\nAuRaRaNgE=9\nMapOnly=list\n"),
    );
    let rules = RuleSet::from_rules_layers(&layers).expect("scenario-layer rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(value(&rules, TECHNO, "MTNK", key), Some("9"), "map {key}");
    }
    assert_eq!(value(&rules, TECHNO, "MTNK", "Enabled"), Some("no"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "FromLang"), Some("yes"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "MapOnly"), Some("list"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Strength"), Some("400"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Tags"), Some("base, list"));
    // Exactly one final value per lowercased key is retained, carrying the
    // last layer's value.
    let aurarange: Vec<_> = rules
        .extension_ini_entries()
        .filter(|(category, type_hash, key, _)| {
            *category == TECHNO && *type_hash == hash("MTNK") && *key == "aurarange"
        })
        .collect();
    assert_eq!(aurarange, vec![(TECHNO, hash("MTNK"), "aurarange", "9")]);

    // A layer that omits the key keeps the earlier layer's value; the final
    // merged value still follows the last layer that authored it.
    let mut omitted = RulesLayerStack::new(IniFile::from_str(
        "[VehicleTypes]\n0=MTNK\n[MTNK]\nAuraRange=5\n",
    ));
    omitted.push(
        RulesLayerKind::LangRule,
        IniFile::from_str("[MTNK]\naurarange=7\n"),
    );
    omitted.push(
        RulesLayerKind::GameMode,
        IniFile::from_str("[MTNK]\nUnrelated=no\n"),
    );
    let kept = RuleSet::from_rules_layers(&omitted).expect("omitted-key rules load");
    assert_eq!(value(&kept, TECHNO, "MTNK", "AuraRange"), Some("7"));
    assert_eq!(value(&kept, TECHNO, "MTNK", "aurarange"), Some("7"));
    assert_eq!(value(&kept, TECHNO, "MTNK", "Unrelated"), Some("no"));
}

#[test]
fn case_variant_overrides_across_inherits_include_and_final_processed_ini() {
    // $Inherits: a parent-only key is replicated and visible under every
    // lookup casing.
    let inherited_only = process_directives(
        IniFile::from_str(
            "[VehicleTypes]\n\
             0=MTNK\n\
             [MTNK]\n\
             $Inherits=BaseTank\n\
             Strength=400\n\
             [BaseTank]\n\
             AuraRange=5\n\
             Enabled=yes\n",
        ),
        "rulesmd.ini",
        |_| Ok(None),
        DirectiveOptions::default(),
    )
    .expect("$Inherits expands");
    assert!(inherited_only.diagnostics.is_empty());
    let rules = RuleSet::from_ini(&inherited_only.ini).expect("inherited rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&rules, TECHNO, "MTNK", key),
            Some("5"),
            "inherited-only {key}"
        );
    }
    assert_eq!(value(&rules, TECHNO, "MTNK", "Enabled"), Some("yes"));

    // $Inherits child override using the parent's exact spelling: the parent
    // copy is suppressed, so the child's value is the only/last occurrence.
    let child_same_case = process_directives(
        IniFile::from_str(
            "[VehicleTypes]\n\
             0=MTNK\n\
             [MTNK]\n\
             $Inherits=BaseTank\n\
             AuraRange=9\n\
             [BaseTank]\n\
             AuraRange=5\n\
             InheritedOnly=from-parent\n",
        ),
        "rulesmd.ini",
        |_| Ok(None),
        DirectiveOptions::default(),
    )
    .expect("$Inherits expands");
    assert!(child_same_case.diagnostics.is_empty());
    let rules = RuleSet::from_ini(&child_same_case.ini).expect("inherited rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&rules, TECHNO, "MTNK", key),
            Some("9"),
            "same-spelling child override {key}"
        );
    }
    assert_eq!(
        value(&rules, TECHNO, "MTNK", "InheritedOnly"),
        Some("from-parent")
    );

    // $Inherits with a case-variant child key: native keys are exact-case, so
    // the parent's `AuraRange` is still copied and appended after the child's
    // `aurarange`. Under the Round 58 final-section last-occurrence policy
    // the appended inherited spelling is the last stored occurrence and
    // supplies the case-insensitive value; a child that needs to override an
    // inherited key must spell it as the parent does (asserted above).
    let child_case_variant = process_directives(
        IniFile::from_str(
            "[VehicleTypes]\n\
             0=MTNK\n\
             [MTNK]\n\
             $Inherits=BaseTank\n\
             Strength=400\n\
             aurarange=9\n\
             [BaseTank]\n\
             AuraRange=5\n",
        ),
        "rulesmd.ini",
        |_| Ok(None),
        DirectiveOptions::default(),
    )
    .expect("$Inherits expands");
    assert!(child_case_variant.diagnostics.is_empty());
    let expanded_mtnk = child_case_variant
        .ini
        .section("MTNK")
        .expect("expanded MTNK section exists");
    let expanded_keys: Vec<&str> = expanded_mtnk.keys().collect();
    let child_at = expanded_keys
        .iter()
        .position(|key| *key == "aurarange")
        .expect("child-authored casing is stored");
    let parent_at = expanded_keys
        .iter()
        .position(|key| *key == "AuraRange")
        .expect("parent exact-case key is appended");
    assert!(
        child_at < parent_at,
        "inherited parent keys are appended after child keys: {expanded_keys:?}"
    );
    let rules = RuleSet::from_ini(&child_case_variant.ini).expect("inherited rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&rules, TECHNO, "MTNK", key),
            Some("5"),
            "case-variant child vs inherited parent {key}"
        );
    }

    // $Include: the included document is read after the root; a differently
    // cased key in the include is the final value for every lookup casing.
    let include_root = "[$Include]\n\
                        0=extra.ini\n\
                        [VehicleTypes]\n\
                        0=MTNK\n\
                        [MTNK]\n\
                        Strength=400\n\
                        AuraRange=5\n\
                        FromRoot=yes\n";
    let include_file = b"[MTNK]\naurarange=3\nFromInclude=yes\n";
    let expanded = process_directives(
        IniFile::from_str(include_root),
        "rulesmd.ini",
        |name| Ok((name == "extra.ini").then(|| include_file.to_vec())),
        DirectiveOptions::default(),
    )
    .expect("$Include expands");
    assert!(expanded.diagnostics.is_empty());
    let rules = RuleSet::from_ini(&expanded.ini).expect("included rules load");
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&rules, TECHNO, "MTNK", key),
            Some("3"),
            "include case-variant override {key}"
        );
    }
    assert_eq!(value(&rules, TECHNO, "MTNK", "FromRoot"), Some("yes"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "FromInclude"), Some("yes"));

    // ART Anim metadata: raw ART entries are retained in stored key order,
    // so the later case-variant spelling wins for every lookup casing, and
    // reversing the authored order reverses the winner.
    let rules_ini = IniFile::from_str(
        "[Animations]\n\
         0=FIRE\n\
         [VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n",
    );
    let art = IniFile::from_str("[FIRE]\nEnd=20\nAuraRange=7\naurarange=9\n");
    let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art).expect("rules load");
    rules.install_art_data(ArtRegistry::from_ini(&art));
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&rules, ANIM, "FIRE", key),
            Some("9"),
            "ART later casing {key}"
        );
    }
    let art_reversed = IniFile::from_str("[FIRE]\nEnd=20\naurarange=9\nAuraRange=7\n");
    let mut rules =
        RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_reversed).expect("rules load");
    rules.install_art_data(ArtRegistry::from_ini(&art_reversed));
    for key in ["AuraRange", "aurarange", "AURARANGE", "AuRaRaNgE"] {
        assert_eq!(
            value(&rules, ANIM, "FIRE", key),
            Some("7"),
            "ART reversed casing {key}"
        );
    }
}

#[test]
fn extension_values_follow_inherits_and_include_expansion() {
    // $Inherits: the child's own key overrides the parent; only missing keys
    // are replicated from the parent.
    let inherit_root = "[VehicleTypes]\n\
                        0=MTNK\n\
                        [MTNK]\n\
                        $Inherits=BaseTank\n\
                        Strength=400\n\
                        AuraRange=5\n\
                        Enabled=yes\n\
                        [BaseTank]\n\
                        AuraRange=1\n\
                        InheritedOnly=from-parent\n\
                        Armor=heavy\n";
    let expanded = process_directives(
        IniFile::from_str(inherit_root),
        "rulesmd.ini",
        |_| Ok(None),
        DirectiveOptions::default(),
    )
    .expect("$Inherits expands");
    assert!(expanded.diagnostics.is_empty());
    let rules = RuleSet::from_ini(&expanded.ini).expect("inherited rules load");
    assert_eq!(value(&rules, TECHNO, "MTNK", "AuraRange"), Some("5"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Enabled"), Some("yes"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Strength"), Some("400"));
    assert_eq!(
        value(&rules, TECHNO, "MTNK", "InheritedOnly"),
        Some("from-parent")
    );
    // Raw entries include the directive key itself; readers declare keys.
    assert_eq!(value(&rules, TECHNO, "MTNK", "$Inherits"), Some("BaseTank"));

    // $Include: the included document is read after the root document, so
    // its value is the final merged one.
    let include_root = "[$Include]\n\
                        0=extra.ini\n\
                        [VehicleTypes]\n\
                        0=MTNK\n\
                        [MTNK]\n\
                        Strength=400\n\
                        AuraRange=5\n\
                        FromRoot=yes\n";
    let include_file = b"[MTNK]\nAuraRange=3\nFromInclude=yes\n";
    let expanded = process_directives(
        IniFile::from_str(include_root),
        "rulesmd.ini",
        |name| {
            Ok((name == "extra.ini").then(|| include_file.to_vec()))
        },
        DirectiveOptions::default(),
    )
    .expect("$Include expands");
    assert!(expanded.diagnostics.is_empty());
    let rules = RuleSet::from_ini(&expanded.ini).expect("included rules load");
    assert_eq!(value(&rules, TECHNO, "MTNK", "AuraRange"), Some("3"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "FromRoot"), Some("yes"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "FromInclude"), Some("yes"));
}

#[test]
fn extension_values_follow_final_rule_layers_and_map_overrides() {
    let root = IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         AuraRange=5\n\
         Enabled=yes\n\
         Tags=base, list\n",
    );
    let mut layers = RulesLayerStack::new(root);
    layers.push(
        RulesLayerKind::LangRule,
        IniFile::from_str("[MTNK]\nAuraRange=7\nFromLang=yes\n"),
    );
    layers.push(
        RulesLayerKind::GameMode,
        IniFile::from_str("[MTNK]\nEnabled=no\n"),
    );
    layers.push(
        RulesLayerKind::Scenario,
        IniFile::from_str("[MTNK]\nAuraRange=9\nMapOnly=list\n"),
    );
    let rules = RuleSet::from_rules_layers(&layers).expect("layered rules load");

    // Final merged values: map override wins over mode/language/root; keys a
    // later layer omits keep their earlier value.
    assert_eq!(value(&rules, TECHNO, "MTNK", "AuraRange"), Some("9"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Enabled"), Some("no"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "FromLang"), Some("yes"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "MapOnly"), Some("list"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Strength"), Some("400"));
    assert_eq!(value(&rules, TECHNO, "MTNK", "Tags"), Some("base, list"));
    // Exactly one final value per lowercased key is retained.
    assert_eq!(
        rules
            .extension_ini_entries()
            .filter(|(category, type_hash, key, _)| {
                *category == TECHNO && *type_hash == hash("MTNK") && *key == "aurarange"
            })
            .count(),
        1
    );
    // The untouched spawned fixture with a plain base load carries the base
    // value only; it never sees the layered override.
    let base = RuleSet::from_ini(&IniFile::from_str(
        "[VehicleTypes]\n0=MTNK\n[MTNK]\nStrength=400\nAuraRange=5\n",
    ))
    .expect("base rules load");
    assert_eq!(value(&base, TECHNO, "MTNK", "AuraRange"), Some("5"));
}

#[test]
fn projectile_and_superweapon_sections_are_retained_under_their_canonical_names() {
    let ini = IniFile::from_str(
        "[Warheads]\n\
         0=AP\n\
         [AP]\n\
         Verses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\n\
         [VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         Primary=Gun\n\
         [Gun]\n\
         Damage=25\n\
         ROF=30\n\
         Range=4\n\
         Projectile=mybolt\n\
         Speed=10\n\
         Warhead=AP\n\
         [MyBolt]\n\
         Arcing=yes\n\
         AuraRange=3\n\
         Tags=shell, tracer\n\
         [SuperWeaponTypes]\n\
         0=TestSW\n\
         [TestSW]\n\
         Type=MultiMissile\n\
         Action=Nuke\n\
         RechargeTime=10\n\
         IsPowered=no\n\
         AuraRange=11\n\
         Tags=nuke, orbital\n",
    );
    let rules = RuleSet::from_ini(&ini).expect("projectile and superweapon rules load");

    // The weapon wrote `Projectile=mybolt`; the canonical section is
    // [MyBolt], and the store is keyed by that canonical spelling.
    assert!(rules.projectile("MyBolt").is_some());
    assert_eq!(value(&rules, PROJECTILE, "MyBolt", "AuraRange"), Some("3"));
    assert_eq!(
        value(&rules, PROJECTILE, "MyBolt", "Tags"),
        Some("shell, tracer")
    );
    assert_eq!(value(&rules, PROJECTILE, "MyBolt", "Arcing"), Some("yes"));
    assert_eq!(
        rules.extension_ini_value(PROJECTILE, hash("mybolt"), "AuraRange"),
        None
    );

    // Category 3 holds registered superweapons.
    assert_eq!(
        value(&rules, SUPERWEAPON, "TestSW", "AuraRange"),
        Some("11")
    );
    assert_eq!(
        value(&rules, SUPERWEAPON, "TestSW", "Tags"),
        Some("nuke, orbital")
    );
    assert_eq!(
        value(&rules, SUPERWEAPON, "TestSW", "Strength"),
        None
    );

    // Categories and type hashes stay isolated: the same hash is absent from
    // the other populated categories, and other names do not alias it.
    assert_eq!(value(&rules, TECHNO, "MyBolt", "AuraRange"), None);
    assert_eq!(value(&rules, SUPERWEAPON, "MyBolt", "AuraRange"), None);
    assert_eq!(value(&rules, TECHNO, "TestSW", "AuraRange"), None);
    assert_eq!(value(&rules, PROJECTILE, "TestSW", "AuraRange"), None);
    assert_eq!(value(&rules, SUPERWEAPON, "OtherSW", "AuraRange"), None);
    assert_eq!(value(&rules, 9, "TestSW", "AuraRange"), None);
}

#[test]
fn anim_extension_values_come_from_the_bound_art_registry() {
    let rules_ini = IniFile::from_str(
        "[Animations]\n\
         0=FIRE\n\
         1=GLOW\n\
         [VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n",
    );
    let art_a = IniFile::from_str(
        "[FIRE]\n\
         End=20\n\
         AuraRange=7\n\
         Tags=one, two\n\
         [GLOW]\n\
         End=20\n\
         [UNUSED]\n\
         AuraRange=99\n",
    );

    // Rules-only load: Anim metadata is not read from the rules text (its
    // [Animations] registry carries names only; the body lives in ART).
    let mut rules = RuleSet::from_ini(&rules_ini).expect("anim rules load");
    assert_eq!(value(&rules, ANIM, "FIRE", "AuraRange"), None);

    // Binding the ART registry populates category 1 for allocated AnimTypes
    // whose exact-named ART section exists.
    rules.install_art_data(ArtRegistry::from_ini(&art_a));
    assert_eq!(value(&rules, ANIM, "FIRE", "AuraRange"), Some("7"));
    assert_eq!(value(&rules, ANIM, "FIRE", "Tags"), Some("one, two"));
    assert_eq!(value(&rules, ANIM, "FIRE", "End"), Some("20"));
    assert_eq!(value(&rules, ANIM, "FIRE", "AuraRange"), Some("7"));
    assert_eq!(value(&rules, ANIM, "FIRE", "AURARANGE"), Some("7"));
    // No custom key on GLOW; UNUSED is not an allocated AnimType, so the
    // store does not become a dump of every ART section.
    assert_eq!(value(&rules, ANIM, "GLOW", "AuraRange"), None);
    assert_eq!(value(&rules, ANIM, "UNUSED", "AuraRange"), None);
    assert!(
        rules
            .extension_ini_entries()
            .all(|(_, type_hash, _, _)| type_hash != hash("UNUSED"))
    );
    // Category 0 still holds the rules-authored Techno values.
    assert_eq!(value(&rules, TECHNO, "MTNK", "Strength"), Some("400"));
    // Anim data is not exposed under the Techno category.
    assert_eq!(value(&rules, TECHNO, "FIRE", "AuraRange"), None);

    // Rebinding a different ART registry replaces category 1 cleanly: the
    // changed value is visible and no stale entry survives.
    let art_b = IniFile::from_str("[FIRE]\nEnd=20\nAuraRange=8\nTags=one, two\n[GLOW]\nEnd=20\n");
    rules.install_art_data(ArtRegistry::from_ini(&art_b));
    assert_eq!(value(&rules, ANIM, "FIRE", "AuraRange"), Some("8"));
    assert_eq!(
        rules
            .extension_ini_entries()
            .filter(|(category, type_hash, key, _)| {
                *category == ANIM && *type_hash == hash("FIRE") && *key == "aurarange"
            })
            .count(),
        1
    );
    // A new ART with no custom key removes the old value.
    let art_c = IniFile::from_str("[FIRE]\nEnd=20\n");
    rules.install_art_data(ArtRegistry::from_ini(&art_c));
    assert_eq!(value(&rules, ANIM, "FIRE", "AuraRange"), None);
    assert_eq!(value(&rules, ANIM, "FIRE", "End"), Some("20"));
}

#[test]
fn same_type_name_in_different_categories_is_isolated() {
    // One type name registered both as a Vehicle (rules section) and as an
    // Anim (ART section) has the same FNV hash but distinct category bytes.
    let rules_ini = IniFile::from_str(
        "[Animations]\n\
         0=FLAME\n\
         [VehicleTypes]\n\
         0=FLAME\n\
         [FLAME]\n\
         Strength=100\n\
         AuraRange=5\n",
    );
    let art_ini = IniFile::from_str("[FLAME]\nEnd=20\nAuraRange=7\n");
    let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
        .expect("same-named vehicle and anim load");
    rules.install_art_data(ArtRegistry::from_ini(&art_ini));

    let type_hash = hash("FLAME");
    assert_eq!(
        rules.extension_ini_value(TECHNO, type_hash, "AuraRange"),
        Some("5")
    );
    assert_eq!(
        rules.extension_ini_value(ANIM, type_hash, "AuraRange"),
        Some("7")
    );
    assert_eq!(
        rules.extension_ini_value(PROJECTILE, type_hash, "AuraRange"),
        None
    );
    assert_eq!(
        rules.extension_ini_value(SUPERWEAPON, type_hash, "AuraRange"),
        None
    );
    assert_eq!(
        rules.extension_ini_value(TECHNO, type_hash, "End"),
        None,
        "ART-only keys do not leak into the Techno category"
    );
}

#[test]
fn extension_metadata_enters_rules_and_save_identity() {
    let rules_with_aura = |aura: &str| {
        RuleSet::from_ini(&IniFile::from_str(&format!(
            "[VehicleTypes]\n0=MTNK\n[MTNK]\nStrength=400\nAuraRange={aura}\n"
        )))
        .expect("rules load")
    };
    let five = rules_with_aura("5");
    let six = rules_with_aura("6");
    assert_eq!(value(&five, TECHNO, "MTNK", "AuraRange"), Some("5"));
    assert_eq!(value(&six, TECHNO, "MTNK", "AuraRange"), Some("6"));
    // Rules-authored metadata is covered by the raw layer-stack hash (which
    // simulation_config_hash folds) and by the raw multiplayer digest.
    assert_ne!(five.source_ini_hash(), six.source_ini_hash());
    assert_ne!(five.simulation_config_hash(), six.simulation_config_hash());
    assert_ne!(
        IniFile::from_str("[MTNK]\nAuraRange=5\n").multiplayer_digest(),
        IniFile::from_str("[MTNK]\nAuraRange=6\n").multiplayer_digest(),
    );

    // ART-authored Anim metadata is NOT folded into simulation_config_hash:
    // stock ART sections are full of engine raw keys (Image=/Rate=/End=...),
    // so folding all retained raw entries would change the stock config hash
    // and reject pre-existing saves/replays with RulesMismatch. Raw ART source
    // text is already covered by the multiplayer rules digest; the
    // single-player save/replay identity stays compatible with pre-Round-55
    // stock data. Custom ART extension keys therefore change the multiplayer
    // digest (below) but not simulation_config_hash.
    let rules_ini = IniFile::from_str(
        "[Animations]\n0=FIRE\n[VehicleTypes]\n0=MTNK\n[MTNK]\nStrength=400\n",
    );
    let anim_rules = |art_text: &str| {
        let art_ini = IniFile::from_str(art_text);
        let mut rules =
            RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini).expect("rules load");
        rules.install_art_data(ArtRegistry::from_ini(&art_ini));
        rules
    };
    let base = anim_rules("[FIRE]\nEnd=20\nAuraRange=7\n");
    let changed = anim_rules("[FIRE]\nEnd=20\nAuraRange=8\n");
    assert_eq!(value(&base, ANIM, "FIRE", "AuraRange"), Some("7"));
    assert_eq!(value(&changed, ANIM, "FIRE", "AuraRange"), Some("8"));
    assert_eq!(
        base.source_ini_hash(),
        changed.source_ini_hash(),
        "ART text is not part of the rules source hash"
    );
    assert_eq!(
        base.simulation_config_hash(),
        changed.simulation_config_hash(),
        "ART raw keys must not perturb the stock simulation_config_hash"
    );
    // Neither key order nor unrelated (non-Anim) ART sections change it.
    let reordered = anim_rules("[FIRE]\nAuraRange=7\nEnd=20\n");
    assert_eq!(
        base.simulation_config_hash(),
        reordered.simulation_config_hash()
    );
    let unused_a = anim_rules("[FIRE]\nEnd=20\nAuraRange=7\n[UNUSED]\nAuraRange=1\n");
    let unused_b = anim_rules("[FIRE]\nEnd=20\nAuraRange=7\n[UNUSED]\nAuraRange=2\n");
    assert_eq!(
        base.simulation_config_hash(),
        unused_a.simulation_config_hash()
    );
    assert_eq!(
        unused_a.simulation_config_hash(),
        unused_b.simulation_config_hash()
    );
    // The raw multiplayer digest covers the ART source and custom keys.
    assert_ne!(
        IniFile::from_str("[FIRE]\nEnd=20\nAuraRange=7\n").multiplayer_digest(),
        IniFile::from_str("[FIRE]\nEnd=20\nAuraRange=8\n").multiplayer_digest(),
    );
}
