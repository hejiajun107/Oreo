//! Round 55: generic extension INI metadata retention/read channel (§17).
//!
//! These tests cover the rules-layer half only: final merged raw values for
//! registered types, case-insensitive key lookup, category/type isolation,
//! ART-sourced Anim values, override precedence, and rule/save identity.

use crate::rules::art_data::ArtRegistry;
use crate::rules::extension_ini::{
    EXTENSION_INI_CATEGORY_ANIM, EXTENSION_INI_CATEGORY_FEATURE,
    EXTENSION_INI_CATEGORY_PROJECTILE, EXTENSION_INI_CATEGORY_SUPERWEAPON,
    EXTENSION_INI_CATEGORY_TECHNO, EXTENSION_INI_CATEGORY_TYPE_TEXT,
    EXTENSION_INI_TYPE_TEXT_KEYS, ExtensionIniState, feature_section_hash, type_name_hash,
};
use crate::rules::ini_parser::IniFile;
use crate::rules::ini_parser::directives::{DirectiveOptions, process_directives};
use crate::rules::native_processing::{RulesLayerKind, RulesLayerStack};
use crate::rules::ruleset::RuleSet;

const TECHNO: u8 = EXTENSION_INI_CATEGORY_TECHNO;
const ANIM: u8 = EXTENSION_INI_CATEGORY_ANIM;
const PROJECTILE: u8 = EXTENSION_INI_CATEGORY_PROJECTILE;
const SUPERWEAPON: u8 = EXTENSION_INI_CATEGORY_SUPERWEAPON;
const FEATURE: u8 = EXTENSION_INI_CATEGORY_FEATURE;
const TYPE_TEXT: u8 = EXTENSION_INI_CATEGORY_TYPE_TEXT;

fn hash(name: &str) -> u64 {
    type_name_hash(name)
}

fn value<'a>(rules: &'a RuleSet, category: u8, type_name: &str, key: &str) -> Option<&'a str> {
    rules.extension_ini_value(category, hash(type_name), key)
}

fn feature<'a>(rules: &'a RuleSet, section: &str, key: &str) -> Option<&'a str> {
    rules.extension_ini_value(FEATURE, feature_section_hash(section), key)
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

#[test]
fn functional_feature_sections_are_retained_read_only_under_category_four() {
    // Round 86 (C1 alpha): `[Oreo.Extensions.<...>]` sections are read-only
    // raw strings under category 4, keyed by FNV-1a of the ASCII-lowercased
    // full section name. Reference hashes below were computed independently
    // and are also pinned by the managed SDK harness.
    const DEMO_HASH: u64 = 0x7163_2d9e_1394_42c9;
    const FILTER_HASH: u64 = 0x5cc4_29e2_6dd3_2db6;
    const MIXED_HASH: u64 = 0x0c99_48f3_dd28_dcf9;

    let ini = IniFile::from_str(
        "[General]\n\
         SomeKey=1\n\
         [VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         AuraRange=5\n\
         [Oreo.Extensions.Mars.UI.UnitFilterBar]\n\
         Enabled=yes\n\
         ShowCount=true\n\
         Order=name, count ,asc\n\
         Threshold=5\n\
         [Oreo.Extensions.Demo]\n\
         Mode=Alpha\n\
         Title=Demo Feature\n\
         EmptyKey=\n\
         [oReO.eXtEnSiOnS.Mixed.Case]\n\
         Value=kept\n\
         [Oreo.Extensions]\n\
         NotAFeature=1\n\
         [Oreo.ExtensionsX.Demo]\n\
         NotAFeature=2\n\
         [OreoExtension.Demo]\n\
         NotAFeature=3\n\
         [Other.Oreo.Extensions.Demo]\n\
         NotAFeature=4\n",
    );
    let rules = RuleSet::from_ini(&ini).expect("feature sections load");

    // `feature_section_hash` is the existing FNV-1a over the ASCII-lowercased
    // full section name. Original section casing never changes the hash.
    assert_eq!(feature_section_hash("Oreo.Extensions.Demo"), DEMO_HASH);
    assert_eq!(feature_section_hash("oreo.extensions.demo"), DEMO_HASH);
    assert_eq!(feature_section_hash("OREO.EXTENSIONS.DEMO"), DEMO_HASH);
    assert_eq!(type_name_hash("oreo.extensions.demo"), DEMO_HASH);
    assert_eq!(
        feature_section_hash("Oreo.Extensions.Mars.UI.UnitFilterBar"),
        FILTER_HASH
    );
    assert_eq!(
        feature_section_hash("oreo.extensions.mars.ui.unitfilterbar"),
        FILTER_HASH
    );
    assert_eq!(
        feature_section_hash("oReO.eXtEnSiOnS.Mixed.Case"),
        MIXED_HASH
    );
    // ASCII case folding, not the byte-exact type-name hash: `UI` folds too.
    assert_eq!(
        feature_section_hash("Oreo.Extensions.UI"),
        0x3813_e40e_953f_bec0
    );
    assert_ne!(
        type_name_hash("Oreo.Extensions.UI"),
        feature_section_hash("Oreo.Extensions.UI")
    );
    assert_ne!(type_name_hash("Oreo.Extensions.Demo"), DEMO_HASH);
    // Only ASCII letters fold; other characters are hashed as their UTF-8
    // bytes, the same as the managed `ExtensionContext.FeatureSectionHash`.
    assert_eq!(
        feature_section_hash("Oreo.Extensions.\u{00c4}PI.\u{6f14}\u{793a}"),
        0xfc86_5350_9e4b_ea69
    );

    // Canonical mixed-case feature section and its keys.
    let filter_bar = "Oreo.Extensions.Mars.UI.UnitFilterBar";
    assert_eq!(feature(&rules, filter_bar, "Enabled"), Some("yes"));
    for key in ["enabled", "ENABLED", "EnAbLeD"] {
        assert_eq!(
            feature(&rules, filter_bar, key),
            Some("yes"),
            "case-insensitive key {key}"
        );
    }
    assert!(rules.has_extension_ini(FEATURE, FILTER_HASH, "enabled"));
    // Raw strings stay raw: booleans, numbers and comma-list spacing included.
    assert_eq!(feature(&rules, filter_bar, "ShowCount"), Some("true"));
    assert_eq!(
        feature(&rules, filter_bar, "Order"),
        Some("name, count ,asc")
    );
    assert_eq!(feature(&rules, filter_bar, "Threshold"), Some("5"));
    assert_eq!(
        feature(&rules, "oreo.extensions.mars.ui.unitfilterbar", "order"),
        Some("name, count ,asc")
    );
    assert_eq!(
        feature(&rules, "OREO.EXTENSIONS.MARS.UI.UNITFILTERBAR", "ORDER"),
        Some("name, count ,asc")
    );
    assert_eq!(
        rules.extension_ini_value(FEATURE, FILTER_HASH, "Enabled"),
        Some("yes")
    );
    // The raw cased section name is not the lookup hash: the hash is always
    // taken over the lowercased full name.
    assert_eq!(
        rules.extension_ini_value(
            FEATURE,
            type_name_hash("Oreo.Extensions.Mars.UI.UnitFilterBar"),
            "Enabled",
        ),
        None
    );

    // `[Oreo.Extensions.Demo]`.
    assert_eq!(feature(&rules, "Oreo.Extensions.Demo", "Mode"), Some("Alpha"));
    assert_eq!(feature(&rules, "oreo.extensions.demo", "mode"), Some("Alpha"));
    assert_eq!(feature(&rules, "OREO.EXTENSIONS.DEMO", "MODE"), Some("Alpha"));
    assert_eq!(
        feature(&rules, "Oreo.Extensions.Demo", "Title"),
        Some("Demo Feature")
    );
    assert_eq!(
        rules.extension_ini_value(FEATURE, DEMO_HASH, "Mode"),
        Some("Alpha")
    );
    assert_eq!(
        rules.extension_ini_value(FEATURE, type_name_hash("Oreo.Extensions.Demo"), "Mode"),
        None
    );

    // Section names match the namespace and hash ASCII-case-insensitively,
    // including a mixed-case prefix and feature name.
    assert_eq!(
        feature(&rules, "Oreo.Extensions.Mixed.Case", "Value"),
        Some("kept")
    );
    assert_eq!(
        feature(&rules, "oreo.extensions.mixed.case", "value"),
        Some("kept")
    );
    assert_eq!(
        feature(&rules, "OREO.EXTENSIONS.MIXED.CASE", "VALUE"),
        Some("kept")
    );
    assert_eq!(
        rules.extension_ini_value(FEATURE, MIXED_HASH, "value"),
        Some("kept")
    );

    // Round 86 C1: missing and explicit empty are distinct. The raw value API
    // still returns only non-empty strings (`None` for both), while the state
    // API and presence report the authored explicit empty.
    assert_eq!(feature(&rules, "Oreo.Extensions.Demo", "MissingKey"), None);
    assert!(!rules.has_extension_ini(FEATURE, DEMO_HASH, "MissingKey"));
    assert_eq!(
        rules.extension_ini_state(FEATURE, DEMO_HASH, "MissingKey"),
        ExtensionIniState::Missing
    );
    assert_eq!(feature(&rules, "Oreo.Extensions.Demo", "EmptyKey"), None);
    assert_eq!(feature(&rules, "Oreo.Extensions.Demo", "EMPTYKEY"), None);
    assert!(rules.has_extension_ini(FEATURE, DEMO_HASH, "EmptyKey"));
    for spelling in ["EmptyKey", "emptykey", "EMPTYKEY"] {
        assert_eq!(
            rules.extension_ini_state(FEATURE, DEMO_HASH, spelling),
            ExtensionIniState::Empty,
            "explicit empty is reported for {spelling}"
        );
    }
    assert_eq!(
        feature(&rules, "Oreo.Extensions.NotAuthored", "Mode"),
        None
    );

    // Only namespaced rules sections reach category 4. Near-miss sections are
    // ordinary rules sections, not features.
    let feature_entries: Vec<_> = rules
        .extension_ini_entries()
        .filter(|(category, _, _, _)| *category == FEATURE)
        .collect();
    assert_eq!(feature_entries.len(), 7, "{feature_entries:?}");
    let mut sorted = feature_entries.clone();
    sorted.sort_unstable();
    assert_eq!(feature_entries, sorted, "category-4 entries are sorted");
    assert!(
        feature_entries
            .iter()
            .all(|(_, section_hash, _, _)| {
                [FILTER_HASH, DEMO_HASH, MIXED_HASH].contains(section_hash)
            }),
        "{feature_entries:?}"
    );
    assert!(feature_entries.iter().all(|(_, _, key, _)| *key != "emptykey"));
    assert!(feature_entries.iter().all(|(_, _, key, _)| *key != "notafeature"));
    for excluded in [
        "Oreo.Extensions",
        "Oreo.ExtensionsX.Demo",
        "OreoExtension.Demo",
        "Other.Oreo.Extensions.Demo",
    ] {
        assert_eq!(
            feature(&rules, excluded, "NotAFeature"),
            None,
            "[{excluded}] is outside the feature namespace"
        );
    }

    // Categories stay isolated: a feature section/hash is never a type entry
    // and category 4 never exposes a type section.
    assert_eq!(
        rules.extension_ini_value(FEATURE, hash("MTNK"), "AuraRange"),
        None
    );
    assert_eq!(feature(&rules, "MTNK", "AuraRange"), None);
    assert_eq!(
        rules.extension_ini_value(TECHNO, DEMO_HASH, "Mode"),
        None
    );
    assert_eq!(rules.extension_ini_value(9, DEMO_HASH, "Mode"), None);
    assert_eq!(value(&rules, TECHNO, "MTNK", "AuraRange"), Some("5"));
    assert_eq!(
        value(&rules, TECHNO, "MTNK", "Strength"),
        Some("400")
    );
}

#[test]
fn functional_feature_sections_follow_final_merged_layers_and_section_order() {
    let root = IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         [Oreo.Extensions.Demo]\n\
         Mode=Alpha\n\
         Enabled=yes\n\
         List=a, b ,c\n\
         Owner=base\n\
         Title=Base Title\n",
    );
    let mut layers = RulesLayerStack::new(root);
    let demo = "Oreo.Extensions.Demo";
    let demo_hash = feature_section_hash(demo);

    let base = RuleSet::from_rules_layers(&layers).expect("base feature rules load");
    assert_eq!(feature(&base, demo, "Mode"), Some("Alpha"));
    assert_eq!(feature(&base, demo, "Enabled"), Some("yes"));
    assert_eq!(feature(&base, demo, "List"), Some("a, b ,c"));
    assert_eq!(feature(&base, demo, "Owner"), Some("base"));
    assert_eq!(feature(&base, demo, "Title"), Some("Base Title"));

    // A language layer overrides with a new key casing; the processed section
    // keeps both exact spellings and the later stored one wins.
    layers.push(
        RulesLayerKind::LangRule,
        IniFile::from_str("[Oreo.Extensions.Demo]\nmode=Beta\nFromLang=yes\n"),
    );
    let lang = RuleSet::from_rules_layers(&layers).expect("lang feature rules load");
    for key in ["Mode", "mode", "MODE", "mOdE"] {
        assert_eq!(feature(&lang, demo, key), Some("Beta"), "lang {key}");
    }
    assert_eq!(feature(&lang, demo, "Enabled"), Some("yes"));
    assert_eq!(feature(&lang, demo, "FromLang"), Some("yes"));
    assert_eq!(feature(&lang, demo, "List"), Some("a, b ,c"));
    let mode_entries: Vec<_> = lang
        .extension_ini_entries()
        .filter(|(category, section_hash, key, _)| {
            *category == FEATURE && *section_hash == demo_hash && *key == "mode"
        })
        .collect();
    assert_eq!(mode_entries, vec![(FEATURE, demo_hash, "mode", "Beta")]);

    // A later mode layer overrides another key with a new casing and replaces
    // an existing exact spelling in place; both are the final value.
    layers.push(
        RulesLayerKind::GameMode,
        IniFile::from_str(
            "[Oreo.Extensions.Demo]\nENABLED=no\nOwner=game-mode\n",
        ),
    );
    let mode = RuleSet::from_rules_layers(&layers).expect("game-mode feature rules load");
    for key in ["Enabled", "enabled", "ENABLED", "EnAbLeD"] {
        assert_eq!(feature(&mode, demo, key), Some("no"), "game-mode {key}");
    }
    assert_eq!(feature(&mode, demo, "Owner"), Some("game-mode"));
    assert_eq!(feature(&mode, demo, "Mode"), Some("Beta"));
    assert_eq!(feature(&mode, demo, "FromLang"), Some("yes"));

    // The scenario layer authors both an exact-spelling section and a
    // case-variant section name. The processed projection keeps them as two
    // sections (the lowercase one is new, hence stored later); both hash to
    // the same feature key and the later visited section's key wins.
    layers.push(
        RulesLayerKind::Scenario,
        IniFile::from_str(
            "[Oreo.Extensions.Demo]\n\
             MODE=Gamma\n\
             List=map, list\n\
             MapOnly=yes\n\
             Title=\n\
             [oreo.extensions.demo]\n\
             Mode=lower-section\n\
             LowerOnly=yes\n",
        ),
    );
    let scenario = RuleSet::from_rules_layers(&layers).expect("scenario feature rules load");
    for key in ["Mode", "mode", "MODE", "mOdE"] {
        assert_eq!(
            feature(&scenario, demo, key),
            Some("lower-section"),
            "scenario {key}"
        );
    }
    assert_eq!(feature(&scenario, demo, "Enabled"), Some("no"));
    assert_eq!(feature(&scenario, demo, "Owner"), Some("game-mode"));
    assert_eq!(feature(&scenario, demo, "List"), Some("map, list"));
    assert_eq!(feature(&scenario, demo, "MapOnly"), Some("yes"));
    assert_eq!(feature(&scenario, demo, "LowerOnly"), Some("yes"));
    assert_eq!(feature(&scenario, demo, "FromLang"), Some("yes"));
    // Round 86 C1: an authored `Title=` in the later scenario layer clears the
    // earlier non-empty value and is reported as explicit empty, not missing.
    assert_eq!(feature(&scenario, demo, "Title"), None);
    assert_eq!(
        scenario.extension_ini_state(FEATURE, demo_hash, "Title"),
        ExtensionIniState::Empty
    );
    assert_eq!(
        scenario.extension_ini_state(FEATURE, demo_hash, "title"),
        ExtensionIniState::Empty
    );
    assert!(scenario.has_extension_ini(FEATURE, demo_hash, "Title"));
    let mode_entries: Vec<_> = scenario
        .extension_ini_entries()
        .filter(|(category, section_hash, key, _)| {
            *category == FEATURE && *section_hash == demo_hash && *key == "mode"
        })
        .collect();
    assert_eq!(
        mode_entries,
        vec![(FEATURE, demo_hash, "mode", "lower-section")]
    );

    // Which of two case-variant section names supplies a colliding key is
    // purely the processed stored order: reversing the authored first-seen
    // order reverses the winner, and non-colliding keys from both survive.
    let lowercase_first = RuleSet::from_ini(&IniFile::from_str(
        "[oreo.extensions.demo]\n\
         Mode=lower-section\n\
         LowerOnly=yes\n\
         [Oreo.Extensions.Demo]\n\
         Mode=Canonical\n\
         Enabled=yes\n",
    ))
    .expect("case-variant feature sections load");
    assert_eq!(
        feature(&lowercase_first, demo, "Mode"),
        Some("Canonical"),
        "the later stored section wins"
    );
    assert_eq!(
        feature(&lowercase_first, "OREO.EXTENSIONS.DEMO", "mode"),
        Some("Canonical")
    );
    assert_eq!(feature(&lowercase_first, demo, "LowerOnly"), Some("yes"));
    assert_eq!(feature(&lowercase_first, demo, "Enabled"), Some("yes"));
    let mode_entries: Vec<_> = lowercase_first
        .extension_ini_entries()
        .filter(|(category, section_hash, key, _)| {
            *category == FEATURE && *section_hash == demo_hash && *key == "mode"
        })
        .collect();
    assert_eq!(
        mode_entries,
        vec![(FEATURE, demo_hash, "mode", "Canonical")]
    );
}

#[test]
fn functional_feature_metadata_is_covered_by_raw_rules_identity() {
    let feature_rules = |value: &str| {
        RuleSet::from_ini(&IniFile::from_str(&format!(
            "[VehicleTypes]\n\
             0=MTNK\n\
             [MTNK]\n\
             Strength=400\n\
             [Oreo.Extensions.Demo]\n\
             Mode={value}\n"
        )))
        .expect("feature rules load")
    };
    let alpha = feature_rules("alpha");
    let beta = feature_rules("beta");
    assert_eq!(feature(&alpha, "Oreo.Extensions.Demo", "Mode"), Some("alpha"));
    assert_eq!(feature(&beta, "Oreo.Extensions.Demo", "Mode"), Some("beta"));

    // Rules-authored category-4 text is covered by the raw layer-stack hash
    // (which simulation_config_hash folds) and by the raw multiplayer digest.
    // No separate typed-field or ART/category-1 fold is involved or needed.
    assert_ne!(alpha.source_ini_hash(), beta.source_ini_hash());
    assert_ne!(alpha.simulation_config_hash(), beta.simulation_config_hash());
    assert_ne!(
        IniFile::from_str("[Oreo.Extensions.Demo]\nMode=alpha\n").multiplayer_digest(),
        IniFile::from_str("[Oreo.Extensions.Demo]\nMode=beta\n").multiplayer_digest(),
    );
    // Round 86 C1: explicit feature-empty authoring is also an identity input.
    // The rules layer hash covers the authored marker (the raw multiplayer
    // digest is native SaveToPipe bytes and keeps dropping empty lines).
    let missing = RuleSet::from_ini(&IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n",
    ))
    .expect("rules without the feature section load");
    let empty = RuleSet::from_ini(&IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         [Oreo.Extensions.Demo]\n\
         Mode=\n",
    ))
    .expect("rules with an explicit feature empty load");
    assert_eq!(
        empty.extension_ini_state(FEATURE, feature_section_hash("Oreo.Extensions.Demo"), "Mode"),
        ExtensionIniState::Empty
    );
    assert_ne!(empty.source_ini_hash(), missing.source_ini_hash());
    assert_ne!(empty.simulation_config_hash(), missing.simulation_config_hash());
    assert_ne!(empty.source_ini_hash(), alpha.source_ini_hash());
    assert_ne!(alpha.source_ini_hash(), missing.source_ini_hash());
    // Same value in a non-extension section does not change feature metadata.
    assert_eq!(feature(&alpha, "General", "Mode"), None);
}

// ---------------------------------------------------------------------------
// Round 86 C1: missing vs explicit empty, layers, inheritance, save identity.
// ---------------------------------------------------------------------------

fn feature_state<'a>(rules: &'a RuleSet, section: &str, key: &str) -> ExtensionIniState<'a> {
    rules.extension_ini_state(FEATURE, feature_section_hash(section), key)
}

#[test]
fn functional_feature_sections_distinguish_missing_empty_and_values() {
    let rules = RuleSet::from_ini(&IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         AuraRange=\n\
         [Oreo.Extensions.Demo]\n\
         Mode=Alpha\n\
         EmptyKey=\n\
         SpacedEmpty=   \n\
         CommentEmpty= ; trailing comment only\n\
         HashValue=#not-a-comment\n\
         LaterEmpty=first\n\
         LaterEmpty=\n\
         Revived=\n\
         Revived=second\n\
         [Oreo.Extensions.EmptyOnly]\n\
         Only=\n\
         [Oreo.ExtensionsX.Demo]\n\
         Outside=\n",
    ))
    .expect("feature empty/value rules load");
    let demo = feature_section_hash("Oreo.Extensions.Demo");

    // Non-empty final values stay raw strings.
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "Mode"),
        ExtensionIniState::Value("Alpha")
    );
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "HashValue"),
        ExtensionIniState::Value("#not-a-comment")
    );
    // Empty then non-empty under the same spelling is a value.
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "Revived"),
        ExtensionIniState::Value("second")
    );
    // Non-empty then empty under the same spelling is explicit empty.
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "LaterEmpty"),
        ExtensionIniState::Empty
    );
    // Missing, bare `Key=`, whitespace-only and comment-only are all distinct
    // from a value; the three explicit-empty spellings all answer Empty.
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "MissingKey"),
        ExtensionIniState::Missing
    );
    for key in ["EmptyKey", "EMPTYKEY", "SpacedEmpty", "CommentEmpty"] {
        assert_eq!(
            feature_state(&rules, "Oreo.Extensions.Demo", key),
            ExtensionIniState::Empty,
            "{key} is an authored explicit empty"
        );
        assert_eq!(feature(&rules, "Oreo.Extensions.Demo", key), None);
        assert!(rules.has_extension_ini(FEATURE, demo, key));
    }
    // A feature section whose only content is explicit empties still exists
    // and is retained; raw value listing excludes the empty entries.
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.EmptyOnly", "Only"),
        ExtensionIniState::Empty
    );
    let raw_keys: Vec<&str> = rules
        .extension_ini_entries()
        .filter(|(category, section_hash, _, _)| {
            *category == FEATURE && *section_hash == demo
        })
        .map(|(_, _, key, _)| key)
        .collect();
    assert_eq!(raw_keys, vec!["hashvalue", "mode", "revived"]);
    // Out-of-namespace sections never get the feature channel, even with an
    // authored empty; categories 0-3 keep dropping empty values natively.
    assert_eq!(
        rules.extension_ini_state(FEATURE, feature_section_hash("Oreo.ExtensionsX.Demo"), "Outside"),
        ExtensionIniState::Missing
    );
    assert_eq!(
        rules.extension_ini_state(TECHNO, type_name_hash("MTNK"), "AuraRange"),
        ExtensionIniState::Missing
    );
    assert!(!rules.has_extension_ini(TECHNO, type_name_hash("MTNK"), "AuraRange"));

    // Same-section case-variant ordering: the last authored occurrence wins.
    let ordered = RuleSet::from_ini(&IniFile::from_str(
        "[Oreo.Extensions.Order]\n\
         A=1\n\
         a=\n\
         B=\n\
         b=2\n\
         C=\n\
         C=3\n\
         D=4\n\
         D=\n",
    ))
    .expect("case-variant feature order loads");
    assert_eq!(feature_state(&ordered, "Oreo.Extensions.Order", "A"), ExtensionIniState::Empty);
    assert_eq!(
        feature_state(&ordered, "Oreo.Extensions.Order", "B"),
        ExtensionIniState::Value("2")
    );
    assert_eq!(
        feature_state(&ordered, "Oreo.Extensions.Order", "C"),
        ExtensionIniState::Value("3")
    );
    assert_eq!(feature_state(&ordered, "Oreo.Extensions.Order", "D"), ExtensionIniState::Empty);
}

#[test]
fn functional_feature_empty_overrides_follow_layer_order_and_case_rules() {
    let root = IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         [Oreo.Extensions.Demo]\n\
         Mode=Alpha\n\
         Title=Base Title\n\
         Owner=base\n\
         Enabled=yes\n\
         Revive=old\n\
         Case=base\n",
    );
    let mut layers = RulesLayerStack::new(root);
    let demo = "Oreo.Extensions.Demo";
    let demo_hash = feature_section_hash(demo);

    // A later language layer with the same exact spellings clears earlier
    // values explicitly; omitted keys stay, and a new key authored only empty
    // is retained as explicit empty.
    layers.push(
        RulesLayerKind::LangRule,
        IniFile::from_str(
            "[Oreo.Extensions.Demo]\n\
             Mode=\n\
             Title=\n\
             Revive=\n\
             NewEmpty=\n\
             Case=lang\n",
        ),
    );
    let lang = RuleSet::from_rules_layers(&layers).expect("lang empty feature rules load");
    for key in ["Mode", "mode", "MODE"] {
        assert_eq!(
            feature_state(&lang, demo, key),
            ExtensionIniState::Empty,
            "lang clears {key}"
        );
        assert_eq!(feature(&lang, demo, key), None);
        assert!(lang.has_extension_ini(FEATURE, demo_hash, key));
    }
    assert_eq!(feature_state(&lang, demo, "Title"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&lang, demo, "Revive"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&lang, demo, "NewEmpty"), ExtensionIniState::Empty);
    assert_eq!(
        feature_state(&lang, demo, "Owner"),
        ExtensionIniState::Value("base"),
        "an omitted key is inherited from the earlier layer"
    );
    assert_eq!(
        feature_state(&lang, demo, "Enabled"),
        ExtensionIniState::Value("yes")
    );
    assert_eq!(
        feature_state(&lang, demo, "Case"),
        ExtensionIniState::Value("lang")
    );
    assert_eq!(feature_state(&lang, demo, "MissingKey"), ExtensionIniState::Missing);

    // Game-mode layer: fills a previously empty key, empties another, adds a
    // new case-variant of an existing key (appended, so it is the last stored
    // occurrence and wins every casing), and revives a key under the same
    // spelling a later scenario layer uses.
    layers.push(
        RulesLayerKind::GameMode,
        IniFile::from_str(
            "[Oreo.Extensions.Demo]\n\
             mode=Gamma\n\
             Owner=\n\
             NewEmpty=revived\n\
             ENABLED=no\n",
        ),
    );
    let mode = RuleSet::from_rules_layers(&layers).expect("game-mode feature rules load");
    assert_eq!(
        feature_state(&mode, demo, "Mode"),
        ExtensionIniState::Value("Gamma"),
        "a later new-casing value follows the earlier empty spelling and wins"
    );
    for key in ["Enabled", "enabled", "ENABLED"] {
        assert_eq!(
            feature_state(&mode, demo, key),
            ExtensionIniState::Value("no"),
            "new-casing override {key}"
        );
    }
    assert_eq!(feature_state(&mode, demo, "Owner"), ExtensionIniState::Empty);
    assert_eq!(
        feature_state(&mode, demo, "NewEmpty"),
        ExtensionIniState::Value("revived")
    );
    assert_eq!(feature_state(&mode, demo, "Title"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&mode, demo, "Revive"), ExtensionIniState::Empty);

    // Scenario layer: a later non-empty value under the exact same spelling
    // revives an emptied key; an omitted key keeps its empty state; the
    // previously appended `Mode` (canonical at root, lowercase later) keeps
    // the native last-stored-spelling winner until the last spelling itself
    // is overridden with an empty.
    layers.push(
        RulesLayerKind::Scenario,
        IniFile::from_str(
            "[Oreo.Extensions.Demo]\n\
             Revive=fresh\n\
             Owner=\n\
             Mode=\n\
             Title=Restored\n",
        ),
    );
    let scenario = RuleSet::from_rules_layers(&layers).expect("scenario feature rules load");
    assert_eq!(
        feature_state(&scenario, demo, "Revive"),
        ExtensionIniState::Value("fresh")
    );
    assert_eq!(feature_state(&scenario, demo, "Owner"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&scenario, demo, "NewEmpty"), ExtensionIniState::Value("revived"));
    // `Mode` was set to Gamma by the mode layer under the exact lowercase
    // spelling `mode`, which is the last stored occurrence for the key.
    // Writing canonical `Mode=` in a later layer updates the earlier canonical
    // entry in place, so the lowercase Gamma still wins (native projection
    // order). `Title` has no later lowercase spelling: Restored wins.
    assert_eq!(
        feature_state(&scenario, demo, "Mode"),
        ExtensionIniState::Value("Gamma")
    );
    assert_eq!(
        feature_state(&scenario, demo, "Title"),
        ExtensionIniState::Value("Restored")
    );
    assert_eq!(feature_state(&scenario, demo, "MissingKey"), ExtensionIniState::Missing);

    // Clearing the last stored lowercase spelling finally clears Mode.
    layers.push(
        RulesLayerKind::Scenario,
        IniFile::from_str("[Oreo.Extensions.Demo]\nmode=\nTitle=\n"),
    );
    let cleared = RuleSet::from_rules_layers(&layers).expect("cleared feature rules load");
    assert_eq!(feature_state(&cleared, demo, "Mode"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&cleared, demo, "Title"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&cleared, demo, "Revive"), ExtensionIniState::Value("fresh"));
}

#[test]
fn functional_feature_empty_keys_flow_through_inheritance_and_includes() {
    let expanded = process_directives(
        IniFile::from_str(
            "[VehicleTypes]\n\
             0=MTNK\n\
             [MTNK]\n\
             Strength=400\n\
             [Oreo.Extensions.Child]\n\
             $Inherits=Oreo.Extensions.Parent\n\
             ChildEmpty=\n\
             Shared=\n\
             [Oreo.Extensions.Parent]\n\
             ParentValue=from-parent\n\
             ParentEmpty=\n\
             Shared=parent-value\n\
             Variant=parent-exact\n\
             [Oreo.Extensions.CaseChild]\n\
             $Inherits=Oreo.Extensions.CaseParent\n\
             shared=\n\
             [Oreo.Extensions.CaseParent]\n\
             Shared=parent-value\n",
        ),
        "rulesmd.ini",
        |_| Ok(None),
        DirectiveOptions::default(),
    )
    .expect("$Inherits feature sections expand");
    assert!(expanded.diagnostics.is_empty());
    let rules = RuleSet::from_ini(&expanded.ini).expect("inherited feature rules load");

    // Parent plain value and empty marker both reach a child that does not
    // author the key. A child explicit empty under the parent's exact spelling
    // suppresses the parent copy and stays Empty.
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Child", "ParentValue"),
        ExtensionIniState::Value("from-parent")
    );
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Child", "ParentEmpty"),
        ExtensionIniState::Empty
    );
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Child", "ChildEmpty"),
        ExtensionIniState::Empty
    );
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Child", "Shared"),
        ExtensionIniState::Empty,
        "the child's explicit empty suppresses the parent's Shared value"
    );
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Child", "Variant"),
        ExtensionIniState::Value("parent-exact")
    );
    // A child only authoring a case-variant empty does not suppress the
    // parent's exact spelling; the inherited value is appended last and wins.
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.CaseChild", "Shared"),
        ExtensionIniState::Value("parent-value")
    );

    // $Include: the included document is a later layer. Its explicit empties
    // clear root values and introduce new explicit-empty keys.
    let include_root = "[$Include]\n\
                        0=extra.ini\n\
                        [VehicleTypes]\n\
                        0=MTNK\n\
                        [MTNK]\n\
                        Strength=400\n\
                        [Oreo.Extensions.Included]\n\
                        Mode=Root\n\
                        Title=Root Title\n\
                        EmptyRoot=\n\
                        Keep=root\n";
    let include_file =
        b"[Oreo.Extensions.Included]\nMode=\nFromInclude=\nAdded=include-value\n";
    let expanded_include = process_directives(
        IniFile::from_str(include_root),
        "rulesmd.ini",
        |name| Ok((name == "extra.ini").then(|| include_file.to_vec())),
        DirectiveOptions::default(),
    )
    .expect("$Include feature empties expand");
    assert!(expanded_include.diagnostics.is_empty());
    let included = RuleSet::from_ini(&expanded_include.ini).expect("included feature rules load");
    assert_eq!(
        feature_state(&included, "Oreo.Extensions.Included", "Mode"),
        ExtensionIniState::Empty
    );
    assert_eq!(
        feature_state(&included, "Oreo.Extensions.Included", "EmptyRoot"),
        ExtensionIniState::Empty
    );
    assert_eq!(
        feature_state(&included, "Oreo.Extensions.Included", "FromInclude"),
        ExtensionIniState::Empty
    );
    assert_eq!(
        feature_state(&included, "Oreo.Extensions.Included", "Title"),
        ExtensionIniState::Value("Root Title")
    );
    assert_eq!(
        feature_state(&included, "Oreo.Extensions.Included", "Added"),
        ExtensionIniState::Value("include-value")
    );
    assert_eq!(
        feature_state(&included, "Oreo.Extensions.Included", "Keep"),
        ExtensionIniState::Value("root")
    );
}

#[test]
fn functional_feature_empty_clears_are_not_resurrected_by_save_and_work_in_ares_syntax() {
    // Live projection before any save: explicit empty overrides are Empty and
    // the cleared earlier values are no longer part of the projection.
    let layers = RulesLayerStack::new(IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         [Oreo.Extensions.Demo]\n\
         Mode=Alpha\n\
         Title=Base Title\n\
         Keep=yes\n",
    ));
    let mut layers = layers;
    layers.push(
        RulesLayerKind::LangRule,
        IniFile::from_str(
            "[Oreo.Extensions.Demo]\nMode=\nTitle=\nOnlyEmpty=\nKeep=still\n",
        ),
    );
    let processed = layers.process().expect("processed feature rules");
    let live = RuleSet::from_processed_rules(&processed).expect("live processed feature rules load");
    assert_eq!(feature_state(&live, "Oreo.Extensions.Demo", "Mode"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&live, "Oreo.Extensions.Demo", "Title"), ExtensionIniState::Empty);
    assert_eq!(
        feature_state(&live, "Oreo.Extensions.Demo", "OnlyEmpty"),
        ExtensionIniState::Empty
    );

    // Round 86 C1 persistence: saved rules retain the feature-only authored
    // order and explicit-empty state. The binary round trip must keep Empty
    // as Empty (never Missing or the cleared earlier value), preserve values
    // and leave keys no layer authored Missing.
    let encoded = crate::util::save_codec::serialize(&processed).expect("encode processed rules");
    let restored: crate::rules::native_processing::ProcessedRulesLayers =
        crate::util::save_codec::deserialize(&encoded).expect("decode processed rules");
    assert_eq!(
        restored.ini().content_hash(),
        processed.ini().content_hash(),
        "the feature side channel is part of the projection identity after reload"
    );
    let rules = RuleSet::from_processed_rules(&restored).expect("restored feature rules load");
    assert_eq!(feature_state(&rules, "Oreo.Extensions.Demo", "Mode"), ExtensionIniState::Empty);
    assert_eq!(feature_state(&rules, "Oreo.Extensions.Demo", "Title"), ExtensionIniState::Empty);
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "OnlyEmpty"),
        ExtensionIniState::Empty
    );
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "Keep"),
        ExtensionIniState::Value("still")
    );
    assert_eq!(
        feature_state(&rules, "Oreo.Extensions.Demo", "MissingKey"),
        ExtensionIniState::Missing
    );
    // Case-insensitive lookups see the restored state too, and the raw
    // value-only API still returns None for explicit empties.
    assert_eq!(feature_state(&rules, "Oreo.Extensions.Demo", "mode"), ExtensionIniState::Empty);
    assert_eq!(
        rules.extension_ini_value(
            crate::rules::extension_ini::EXTENSION_INI_CATEGORY_FEATURE,
            crate::rules::extension_ini::feature_section_hash("Oreo.Extensions.Demo"),
            "Mode",
        ),
        None
    );

    // An older writer stored no feature state. Such bytes must still decode
    // (through the layout conversion path) with their non-empty values, and
    // an explicit empty can never resurrect the cleared earlier value.
    let legacy_layout = crate::util::save_codec::PreviousLayout {
        absent_fields: &[("IniFile", &["feature_state"])],
        removed_fields: &[],
        absent_variants: &[],
    };
    let legacy = crate::util::save_codec::serialize_previous(&processed, &legacy_layout)
        .expect("encode legacy processed rules");
    let mut missing = Vec::new();
    let (legacy_restored, rest) = crate::util::save_codec::deserialize_previous::<
        crate::rules::native_processing::ProcessedRulesLayers,
    >(&legacy, legacy_layout, &mut missing)
    .expect("decode legacy processed rules");
    assert!(rest.is_empty());
    assert!(
        !missing.is_empty() && missing.iter().all(|&(_, width)| width == 8),
        "the absent feature-state field is supplied as an empty vector"
    );
    let legacy_rules =
        RuleSet::from_processed_rules(&legacy_restored).expect("legacy feature rules load");
    assert_eq!(
        feature_state(&legacy_rules, "Oreo.Extensions.Demo", "Mode"),
        ExtensionIniState::Missing,
        "a pre-C1 save has no explicit-empty metadata and never sees the cleared value"
    );
    assert_eq!(
        feature_state(&legacy_rules, "Oreo.Extensions.Demo", "Title"),
        ExtensionIniState::Missing
    );
    assert_eq!(
        feature_state(&legacy_rules, "Oreo.Extensions.Demo", "OnlyEmpty"),
        ExtensionIniState::Missing
    );
    assert_eq!(
        feature_state(&legacy_rules, "Oreo.Extensions.Demo", "Keep"),
        ExtensionIniState::Value("still")
    );
    assert_eq!(
        feature_state(&legacy_rules, "Oreo.Extensions.Demo", "MissingKey"),
        ExtensionIniState::Missing
    );

    // Ares rules way: raw parsing goes through the hook-driven loader and
    // PutString replacement. Explicit empties still clear earlier values and
    // `[Child]:[Base]` copies parent empty markers.
    let ares = {
        let _ares_way = crate::rules::ares_switch::read_ares_way(true);
        let base = RuleSet::from_ini(&IniFile::from_str(
            "[VehicleTypes]\n\
             0=MTNK\n\
             [MTNK]\n\
             Strength=400\n\
             [Oreo.Extensions.Ares]\n\
             Mode=Alpha\n\
             Title=Base\n\
             Empty=\n\
             Later=value\n\
             Later=\n",
        ))
        .expect("ares feature rules load");
        assert_eq!(feature_state(&base, "Oreo.Extensions.Ares", "Mode"), ExtensionIniState::Value("Alpha"));
        assert_eq!(feature_state(&base, "Oreo.Extensions.Ares", "Title"), ExtensionIniState::Value("Base"));
        assert_eq!(feature_state(&base, "Oreo.Extensions.Ares", "Empty"), ExtensionIniState::Empty);
        assert_eq!(feature_state(&base, "Oreo.Extensions.Ares", "Later"), ExtensionIniState::Empty);

        let mut ares_layers = RulesLayerStack::new(IniFile::from_str(
            "[VehicleTypes]\n\
             0=MTNK\n\
             [MTNK]\n\
             Strength=400\n\
             [Oreo.Extensions.Ares]\n\
             Mode=Alpha\n\
             Title=Base\n",
        ));
        ares_layers.push(
            RulesLayerKind::LangRule,
            IniFile::from_str("[Oreo.Extensions.Ares]\nMode=\nTitle=\nOnlyEmpty=\n"),
        );
        let layered = RuleSet::from_rules_layers(&ares_layers).expect("ares layered feature rules load");
        assert_eq!(feature_state(&layered, "Oreo.Extensions.Ares", "Mode"), ExtensionIniState::Empty);
        assert_eq!(feature_state(&layered, "Oreo.Extensions.Ares", "Title"), ExtensionIniState::Empty);
        assert_eq!(feature_state(&layered, "Oreo.Extensions.Ares", "OnlyEmpty"), ExtensionIniState::Empty);

        let inherited = RuleSet::from_ini(&IniFile::from_str(
            "[Oreo.Extensions.AresBase]\n\
             Inherited=from-base\n\
             InheritedEmpty=\n\
             ChildEmpty=from-base\n\
             [Oreo.Extensions.AresChild]:[Oreo.Extensions.AresBase]\n\
             ChildEmpty=\n",
        ))
        .expect("ares [Child]:[Base] feature rules load");
        assert_eq!(
            feature_state(&inherited, "Oreo.Extensions.AresChild", "Inherited"),
            ExtensionIniState::Value("from-base")
        );
        assert_eq!(
            feature_state(&inherited, "Oreo.Extensions.AresChild", "InheritedEmpty"),
            ExtensionIniState::Empty
        );
        assert_eq!(
            feature_state(&inherited, "Oreo.Extensions.AresChild", "ChildEmpty"),
            ExtensionIniState::Empty
        );
        base
    };
    assert_eq!(feature_state(&ares, "Oreo.Extensions.Ares", "Mode"), ExtensionIniState::Value("Alpha"));
}

#[test]
fn functional_feature_authored_order_and_revivals_survive_binary_reload() {
    // Multiple exact spellings of one lowercase key and an empty-only section
    // make the saved authored order observable after reload: GAMMA is authored
    // last and clears gamma, while zeta revives the key after ZETA cleared it.
    let mut layers = RulesLayerStack::new(IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         [Oreo.Extensions.Order]\n\
         Alpha=one\n\
         beta=two\n\
         Gamma=three\n\
         Revived=first\n\
         EmptyOnly=\n\
         Zeta=old\n\
         [Oreo.Extensions.EmptyOnlySection]\n\
         Only=\n",
    ));
    layers.push(
        RulesLayerKind::LangRule,
        IniFile::from_str(
            "[Oreo.Extensions.Order]\n\
             Alpha=\n\
             gamma=second\n\
             GAMMA=\n\
             Revived=\n\
             Revived=again\n\
             ZETA=\n\
             zeta=last\n",
        ),
    );
    let processed = layers.process().expect("layered feature rules");
    let live = RuleSet::from_processed_rules(&processed).expect("live layered rules");
    let expected = |label: &str, rules: &RuleSet| {
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.Order", "Alpha"),
            ExtensionIniState::Empty,
            "{label}: cleared base value stays empty"
        );
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.Order", "gamma"),
            ExtensionIniState::Empty,
            "{label}: GAMMA authored after gamma=second clears it"
        );
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.Order", "beta"),
            ExtensionIniState::Value("two"),
            "{label}: untouched value survives"
        );
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.Order", "revived"),
            ExtensionIniState::Value("again"),
            "{label}: latest value wins after the empty/revive sequence"
        );
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.Order", "emptyonly"),
            ExtensionIniState::Empty,
            "{label}: empty-only key stays empty"
        );
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.Order", "zeta"),
            ExtensionIniState::Value("last"),
            "{label}: later value revives a cleared key"
        );
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.Order", "Missing"),
            ExtensionIniState::Missing,
            "{label}: never-authored key remains missing"
        );
        assert_eq!(
            feature_state(rules, "Oreo.Extensions.EmptyOnlySection", "Only"),
            ExtensionIniState::Empty,
            "{label}: authored empty-only section survives"
        );
    };
    expected("live", &live);

    // The serialized rules are the actual wire payload of SavedScenarioResources.
    let encoded = crate::util::save_codec::serialize(&processed).expect("encode processed rules");
    let restored: crate::rules::native_processing::ProcessedRulesLayers =
        crate::util::save_codec::deserialize(&encoded).expect("decode processed rules");
    assert_eq!(restored.content_hash(), processed.content_hash());
    assert_eq!(
        restored.ini().content_hash(),
        processed.ini().content_hash(),
        "saved feature authored order and state are part of projection identity"
    );
    let reloaded = RuleSet::from_processed_rules(&restored).expect("reloaded layered rules");
    expected("reloaded", &reloaded);
    // A second save/reload keeps the same restored projection identity (map
    // iteration order is not part of the format's byte equality guarantee).
    let reencoded =
        crate::util::save_codec::serialize(&restored).expect("re-encode restored rules");
    let twice: crate::rules::native_processing::ProcessedRulesLayers =
        crate::util::save_codec::deserialize(&reencoded).expect("decode twice-restored rules");
    assert_eq!(twice.ini().content_hash(), processed.ini().content_hash());
    expected(
        "twice-reloaded",
        &RuleSet::from_processed_rules(&twice).expect("twice-reloaded rules"),
    );
}

// ---------------------------------------------------------------------------
// Round 86: category 5 resolved type/ART text metadata (computed on read).
// ---------------------------------------------------------------------------

fn type_text<'a>(rules: &'a RuleSet, type_name: &str, key: &str) -> Option<&'a str> {
    rules.type_text_metadata(hash(type_name), key)
}

/// Real rules + fixed ART fixture covering every category-5 key and its
/// missing-value cases:
/// * `MTNK`: rules `Image=HTNK` selects ART `[HTNK]`, which authors every ART
///   field; rules author `Name`, `UIName`, `Image` and `Armor`.
/// * `GHOST`: rules defaults apply (`Image=GHOST`, `Armor=none`, no
///   `Name`/`UIName`); its own ART `[GHOST]` entry has only `Cameo=`, so the
///   other ART `Option` fields are `None`.
/// * `PLAIN`: no ART section at all, so every ART key is missing.
fn type_text_fixture() -> RuleSet {
    let rules_ini = IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         1=GHOST\n\
         2=PLAIN\n\
         [MTNK]\n\
         Strength=400\n\
         Name=Name:MTNK\n\
         UIName=Name:MTNKDisplay\n\
         Image=HTNK\n\
         Armor=heavy\n\
         [GHOST]\n\
         Strength=200\n\
         [PLAIN]\n\
         Strength=150\n",
    );
    let art_ini = IniFile::from_str(
        "[HTNK]\n\
         Image=BODY\n\
         Cameo=cameo.shp\n\
         AltCameo=altcameo.shp\n\
         CameoPCX=cameo.pcx\n\
         AltCameoPCX=altcameo.pcx\n\
         CameoPicture=cameo.png\n\
         AltCameoPicture=altcameo.png\n\
         [GHOST]\n\
         Cameo=ghosticon.shp\n",
    );
    let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
        .expect("resolved type/ART text fixture loads");
    rules.install_art_data(ArtRegistry::from_ini(&art_ini));
    rules
}

const MTNK_TYPE_TEXT: [(&str, &str); 13] = [
    ("Id", "MTNK"),
    ("GroupAs", "MTNK"),
    ("Name", "Name:MTNK"),
    ("UiName", "Name:MTNKDisplay"),
    ("Image", "HTNK"),
    ("Armor", "heavy"),
    ("ArtImage", "BODY"),
    ("Cameo", "cameo.shp"),
    ("AltCameo", "altcameo.shp"),
    ("CameoPCX", "cameo.pcx"),
    ("AltCameoPCX", "altcameo.pcx"),
    ("CameoPicture", "cameo.png"),
    ("AltCameoPicture", "altcameo.png"),
];

#[test]
fn type_text_metadata_exposes_resolved_object_and_art_strings() {
    let rules = type_text_fixture();
    let documented_keys = MTNK_TYPE_TEXT.map(|(key, _)| key);
    assert_eq!(
        EXTENSION_INI_TYPE_TEXT_KEYS,
        &documented_keys[..],
        "the documented canonical key list stays in sync with the tests"
    );

    for (key, expected) in MTNK_TYPE_TEXT {
        assert_eq!(
            type_text(&rules, "MTNK", key),
            Some(expected),
            "canonical key {key}"
        );
        // ASCII case-insensitive key lookup: lower, upper and mixed casing.
        for spelling in [
            key.to_ascii_lowercase(),
            key.to_ascii_uppercase(),
            format!("{}{}", &key[..1].to_ascii_lowercase(), &key[1..]),
        ] {
            assert_eq!(
                type_text(&rules, "MTNK", &spelling),
                Some(expected),
                "key spelling {spelling} of {key}"
            );
        }
    }

    // Rules Image=HTNK is the ART section key (ObjectType.image); ART
    // [HTNK] Image=BODY is the separate ArtEntry.image override.
    assert_eq!(type_text(&rules, "MTNK", "Image"), Some("HTNK"));
    assert_eq!(type_text(&rules, "MTNK", "ArtImage"), Some("BODY"));

    // GHOST: an existing ART entry whose other optional fields are absent, and
    // rules defaults (image defaults to the id; armor defaults to "none").
    assert_eq!(type_text(&rules, "GHOST", "Id"), Some("GHOST"));
    assert_eq!(type_text(&rules, "GHOST", "GroupAs"), Some("GHOST"));
    assert_eq!(type_text(&rules, "GHOST", "Image"), Some("GHOST"));
    assert_eq!(type_text(&rules, "GHOST", "Armor"), Some("none"));
    assert_eq!(type_text(&rules, "GHOST", "Cameo"), Some("ghosticon.shp"));
    for key in [
        "Name",
        "UiName",
        "ArtImage",
        "AltCameo",
        "CameoPCX",
        "AltCameoPCX",
        "CameoPicture",
        "AltCameoPicture",
    ] {
        assert_eq!(
            type_text(&rules, "GHOST", key),
            None,
            "GHOST has no resolved {key}"
        );
    }

    // PLAIN: no ART section at all. Object fields still resolve; every
    // ART-sourced key is missing.
    assert_eq!(type_text(&rules, "PLAIN", "Id"), Some("PLAIN"));
    assert_eq!(type_text(&rules, "PLAIN", "GroupAs"), Some("PLAIN"));
    assert_eq!(type_text(&rules, "PLAIN", "Image"), Some("PLAIN"));
    assert_eq!(type_text(&rules, "PLAIN", "Armor"), Some("none"));
    for key in [
        "Name",
        "UiName",
        "ArtImage",
        "Cameo",
        "AltCameo",
        "CameoPCX",
        "AltCameoPCX",
        "CameoPicture",
        "AltCameoPicture",
    ] {
        assert_eq!(
            type_text(&rules, "PLAIN", key),
            None,
            "PLAIN has no resolved {key}"
        );
    }

    // Unknown key, empty key, unknown type hash and case-mismatched type hash
    // all answer None (the type hash is byte-exact).
    assert_eq!(type_text(&rules, "MTNK", "NotAKey"), None);
    assert_eq!(type_text(&rules, "MTNK", ""), None);
    assert_eq!(rules.type_text_metadata(hash("NoSuchType"), "Id"), None);
    assert_eq!(rules.type_text_metadata(hash("mtnk"), "Id"), None);
    assert_eq!(rules.type_text_metadata(0, "Id"), None);
}

#[test]
fn type_text_metadata_group_as_is_the_final_resolved_selection_key() {
    let source = "[General]\nTypeSelectUseDeploy=no\n\
                  [VehicleTypes]\n0=ALPHA\n1=BETA\n\
                  [ALPHA]\nGroupAs=COMMON\n\
                  [BETA]\nGroupAs=beta\n";

    // Stock (non-Ares) rules way: GroupAs is not an active override, so the
    // selection key falls back to the rules ID even when the raw key is
    // authored in the section.
    let stock = {
        let _stock_way = crate::rules::ares_switch::read_ares_way(false);
        RuleSet::from_ini(&IniFile::from_str(source)).expect("stock rules load")
    };
    assert_eq!(type_text(&stock, "ALPHA", "Id"), Some("ALPHA"));
    assert_eq!(
        type_text(&stock, "ALPHA", "GroupAs"),
        Some("ALPHA"),
        "without the Ares rules way GroupAs resolves to the rules id"
    );
    assert_eq!(type_text(&stock, "BETA", "GroupAs"), Some("BETA"));

    // Ares rules way: the authored GroupAs override is the final grouping key.
    let ares = {
        let _ares_way = crate::rules::ares_switch::read_ares_way(true);
        RuleSet::from_ini(&IniFile::from_str(source)).expect("ares rules load")
    };
    assert_eq!(type_text(&ares, "ALPHA", "Id"), Some("ALPHA"));
    assert_eq!(
        type_text(&ares, "ALPHA", "GroupAs"),
        Some("COMMON"),
        "Ares SelectionGroup override is the resolved GroupAs value"
    );
    assert_eq!(type_text(&ares, "ALPHA", "groupas"), Some("COMMON"));
    assert_eq!(
        type_text(&ares, "BETA", "GroupAs"),
        Some("beta"),
        "the override keeps its authored casing"
    );
    assert_eq!(type_text(&ares, "BETA", "Id"), Some("BETA"));
    assert_eq!(type_text(&ares, "BETA", "Image"), Some("BETA"));
}

#[test]
fn type_text_metadata_is_computed_on_read_without_polluting_the_ini_store() {
    let rules = type_text_fixture();
    let before: Vec<_> = rules
        .extension_ini_entries()
        .map(|(category, type_hash, key, value)| {
            (category, type_hash, key.to_owned(), value.to_owned())
        })
        .collect();
    assert!(
        before.iter().all(|(category, _, _, _)| *category < TYPE_TEXT),
        "the stored extension INI map only holds categories 0-4"
    );

    for (key, expected) in MTNK_TYPE_TEXT {
        // Every category-5 value resolves through the dedicated reader...
        assert_eq!(type_text(&rules, "MTNK", key), Some(expected));
        // ...but category 5 is never a stored namespace.
        assert_eq!(
            rules.extension_ini_value(TYPE_TEXT, hash("MTNK"), key),
            None,
            "category 5 must not be stored ({key})"
        );
        assert!(!rules.has_extension_ini(TYPE_TEXT, hash("MTNK"), key));
    }

    // Computed keys were not written into categories 0-4 either. In
    // particular, the computed-only keys (Id, GroupAs, ArtImage, Cameo...) do
    // not appear under the Techno or Anim stores; authored raw keys that share
    // a name with a computed key stay exactly the raw rules text.
    for category in [TECHNO, ANIM, PROJECTILE, SUPERWEAPON, FEATURE] {
        for key in ["Id", "GroupAs", "ArtImage", "Cameo", "CameoPCX"] {
            assert_eq!(
                rules.extension_ini_value(category, hash("MTNK"), key),
                None,
                "computed key {key} leaked into stored category {category}"
            );
        }
    }
    assert_eq!(rules.extension_ini_value(TECHNO, hash("MTNK"), "Id"), None);
    assert_eq!(
        rules.extension_ini_value(TECHNO, hash("MTNK"), "GroupAs"),
        None
    );
    assert_eq!(
        rules.extension_ini_value(TECHNO, hash("MTNK"), "ArtImage"),
        None
    );
    assert_eq!(
        rules.extension_ini_value(TECHNO, hash("MTNK"), "Cameo"),
        None
    );
    assert_eq!(
        rules.extension_ini_value(TECHNO, hash("MTNK"), "Name"),
        Some("Name:MTNK"),
        "the Techno store keeps only the authored raw Name= text"
    );
    assert_eq!(
        rules.extension_ini_value(TECHNO, hash("MTNK"), "Image"),
        Some("HTNK"),
        "the Techno store keeps only the authored raw Image= text"
    );
    // ART cameo text resolved for a vehicle is not copied into the Anim ART
    // store (categories 1 and 5 stay isolated).
    assert_eq!(rules.extension_ini_value(ANIM, hash("MTNK"), "Cameo"), None);
    assert_eq!(rules.extension_ini_value(ANIM, hash("HTNK"), "Cameo"), None);

    // Reading category 5 is side-effect free: the stored entry list is
    // identical before and after the computed reads above.
    let after: Vec<_> = rules
        .extension_ini_entries()
        .map(|(category, type_hash, key, value)| {
            (category, type_hash, key.to_owned(), value.to_owned())
        })
        .collect();
    assert_eq!(before, after, "category-5 reads do not mutate the store");
}
