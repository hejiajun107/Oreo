//! Round 55: generic extension INI metadata retention/read channel (§17).
//!
//! A mod's type extension (Ares/Phobos `TechnoTypeExt` style) authors custom
//! keys on a registered type's own INI section, for example:
//!
//! ```ini
//! [VehicleTypes]
//! 0=MTNK
//! [MTNK]
//! AuraRange=5
//! Enabled=yes
//! Tags=infantry,vehicle
//! ```
//!
//! The engine does not know what `AuraRange` means. During rules loading the
//! native processor already keeps every raw entry of an allocated type's
//! final merged section in its compatibility projection (later layers,
//! `$Include`, `$Inherits` replication and map/mode overrides included).
//! [`RuleSet`](crate::rules::ruleset::RuleSet) copies those raw strings once
//! into a deterministic store keyed by category, type-name hash and
//! lowercase key. Nothing is added to `ObjectType` or any other per-type
//! struct, and no value is interpreted here: strings, booleans, numbers and
//! comma lists stay exactly as the INI store holds them.
//!
//! Read values through
//! [`RuleSet::extension_ini_value`](crate::rules::ruleset::RuleSet::extension_ini_value)
//! (or [`RuleSet::has_extension_ini`](crate::rules::ruleset::RuleSet::has_extension_ini)).
//!
//! ## Categories
//!
//! The category bytes line up with the Host's extension type kinds
//! (`sim::ext_native` script/extension categories):
//!
//! | byte | constant | populated from |
//! |------|----------|----------------|
//! | 0 | [`EXTENSION_INI_CATEGORY_TECHNO`] | rules INI sections of registered Infantry/Vehicle/Aircraft/Building types |
//! | 1 | [`EXTENSION_INI_CATEGORY_ANIM`] | ART INI sections of allocated AnimTypes, bound by [`RuleSet::install_art_data`](crate::rules::ruleset::RuleSet::install_art_data) |
//! | 2 | [`EXTENSION_INI_CATEGORY_PROJECTILE`] | rules INI sections of Bullet/Projectile types (weapon `Projectile=` references and `[Projectiles]`) |
//! | 3 | [`EXTENSION_INI_CATEGORY_SUPERWEAPON`] | rules INI sections of registered `[SuperWeaponTypes]` |
//!
//! Other category bytes are reserved and currently always answer `None`.
//! Anims live in ART: their rules `[Animations]` section only registers the
//! name; the section body is read from ART (`artmd.ini`), so their metadata
//! is retained from the bound ART registry and not from the rules text.
//!
//! ## Key and value canonicalization
//!
//! * Only sections of registered/allocated types are retained. Arbitrary
//!   unregistered sections are never copied.
//! * All raw entries of a retained section are copied, including engine keys
//!   such as `Strength=` and directive keys such as `$Inherits=`. The reader
//!   decides which keys it declares; the engine does not filter by semantics.
//! * Values are the final stored texts: surrounding whitespace and comments
//!   are already removed by the INI parser, lists stay raw comma strings
//!   (`a, b ,c` keeps its spacing), and empty values are not stored by the
//!   INI parser, so an authored `Key=` is indistinguishable from a missing
//!   key (`None`). Every other value is kept verbatim, case included.
//! * Lookup is ASCII case-insensitive on the key. The value retained for a
//!   lowercase key is the value of the **last** exact spelling encountered
//!   when walking the final section in its stored key order (Round 58, QA
//!   m2; earlier rounds kept the first spelling, which silently dropped a
//!   later layer's override when it was spelled with different casing).
//!   Native INI keys are exact-case, so one merged section can hold both
//!   `AuraRange=` and `AURARANGE=` as separate native entries; the store
//!   folds them onto one lowercase key and keeps the last stored occurrence,
//!   so every lookup casing returns the same final value.
//!   - Rules/mode/map layers: a later layer's key that uses a new casing is
//!     appended after the base layer's keys by the processed projection, so
//!     it is the last occurrence and wins for all casings (`AuraRange=5` in
//!     the base rules + `aurarange=9` in a map layer => `9`). A layer that
//!     reuses an existing exact spelling replaces that entry's value in
//!     place, which is likewise its final value.
//!   - Within one section, a later occurrence of a different casing wins
//!     (`AuraRange=5` then `AURARANGE=9` => `9`); the retained text is the
//!     one the final section lists last.
//!   - `$Inherits` copies only parent keys the child does not author under
//!     the same exact spelling, and appends those copies after the child's
//!     own keys. A child that spells the key exactly like its parent
//!     suppresses the parent copy and wins. If the child authors only a
//!     different casing, both exact keys survive and the appended inherited
//!     spelling is the last occurrence, so it supplies the case-insensitive
//!     value; use the parent's spelling for a child override that must win.
//! * Exact duplicate keys (same casing twice) are not special-cased: the
//!   value is whatever the underlying `IniFile` lookup selects for that
//!   section (on a fresh raw file, the native CRC index choice; in the
//!   processed rules projection, the value that lookup propagated).
//! * Type names are matched by FNV-1a 64-bit hash of the canonical type name
//!   ([`type_name_hash`], matching Host `TypeNameHash`), and hashes are
//!   case-sensitive. Techno types use the registered type id (`object.id`);
//!   projectiles use the canonical authored section name (`MyBolt`, even when
//!   a weapon wrote `Projectile=mybolt`; an empty processed member-body
//!   section under the mismatched reference spelling is skipped in favour of
//!   the authored section that holds entries); superweapons use the registry
//!   id; AnimTypes use the allocated native AnimType name and require the
//!   exact-named ART section.
//!
//! ## Identity
//!
//! Rules-authored sections (categories 0, 2, 3) are already covered by the
//! rules layer stack's raw content hash, which [`RuleSet::source_ini_hash`]
//! and [`RuleSet::simulation_config_hash`] fold, and by the multiplayer rules
//! digest over the raw rules/mode INIs. Changing a retained custom key
//! therefore changes those identities without double-folding it into a typed
//! field hash. ART-authored Anim metadata is not part of the rules source
//! hash, so [`RuleSet::simulation_config_hash`] additionally folds the sorted
//! category-1 entries when any are present; the multiplayer digest already
//! hashes the raw ART source. See
//! [`RuleSet::extension_ini_value`](crate::rules::ruleset::RuleSet::extension_ini_value).

use std::collections::BTreeMap;

use crate::rules::ini_parser::IniSection;

/// Extension INI category for Techno/object types: Infantry, Vehicle,
/// Aircraft and Building registrations (`[InfantryTypes]`, `[VehicleTypes]`,
/// `[AircraftTypes]`, `[BuildingTypes]`) share this namespace. Matches the
/// Host's Techno kind (`0`).
pub const EXTENSION_INI_CATEGORY_TECHNO: u8 = 0;

/// Extension INI category for AnimTypes. Their sections live in ART, so the
/// store is filled when the ART registry is bound
/// ([`RuleSet::install_art_data`](crate::rules::ruleset::RuleSet::install_art_data)).
/// Matches the Host's Anim kind (`1`).
pub const EXTENSION_INI_CATEGORY_ANIM: u8 = 1;

/// Extension INI category for Projectile/Bullet types reachable from weapons
/// or `[Projectiles]`, keyed by the canonical section name. Matches the
/// Host's Projectile/Bullet kind (`2`).
pub const EXTENSION_INI_CATEGORY_PROJECTILE: u8 = 2;

/// Extension INI category for registered `[SuperWeaponTypes]`. Matches the
/// Host's SuperWeapon kind (`3`).
pub const EXTENSION_INI_CATEGORY_SUPERWEAPON: u8 = 3;

/// Sorted store key: `(category, type-name FNV-1a hash, lowercase key)`.
pub type ExtensionIniKey = (u8, u64, String);

/// FNV-1a 64-bit hash of a type name, matching Host `TypeNameHash`
/// (property 26), hook `OreoHookCall.Reserved0` for Anim/Bullet subjects and
/// the round-47/49 `Scripts=` catalogs. Hashing is byte-exact: `"MTNK"` and
/// `"mtnk"` are different hashes.
pub fn type_name_hash(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Retain one raw key/value pair under `(category, type_name_hash, key)`.
///
/// The key is folded to ASCII lowercase and the value is stored verbatim.
/// The last spelling seen for a lowercase key wins (Round 58, QA m2): later
/// entries replace the stored value, so walking the final merged section in
/// its stored key order keeps the effective last occurrence. Within one
/// section that is the later spelling; across rules layers it is the later
/// layer's override even when its casing differs from the base layer's.
pub(crate) fn retain_entry(
    store: &mut BTreeMap<ExtensionIniKey, String>,
    category: u8,
    type_name_hash: u64,
    key: &str,
    value: &str,
) {
    let key = key.to_ascii_lowercase();
    store.insert((category, type_name_hash, key), value.to_owned());
}

/// Copy every stored raw entry of `section` into `store` for the given type.
///
/// Keys are visited in the section's stored key order (first-insertion order
/// in the final merged section); each value is read with
/// [`IniSection::peek_value`], the same non-recording raw lookup the
/// extension-layer `Scripts=` readers use, so extension keys never count as
/// native reads for the per-game Ares/Kratos/NPatch switches. Because
/// [`retain_entry`] lets the last occurrence win, a case-variant key appended
/// by a later rules/mode/map layer overrides the earlier base value.
pub(crate) fn retain_section_entries(
    store: &mut BTreeMap<ExtensionIniKey, String>,
    category: u8,
    type_name_hash: u64,
    section: &IniSection,
) {
    for key in section.keys() {
        let Some(value) = section.peek_value(key) else {
            continue;
        };
        retain_entry(store, category, type_name_hash, key, value);
    }
}

/// Copy pre-collected raw entries (for example an ART section's retained
/// `(key, value)` list) into `store` for the given type. The list is in the
/// ART section's stored key order, so the last case-insensitive occurrence
/// wins exactly as in [`retain_section_entries`].
pub(crate) fn retain_raw_entries(
    store: &mut BTreeMap<ExtensionIniKey, String>,
    category: u8,
    type_name_hash: u64,
    entries: &[(String, String)],
) {
    for (key, value) in entries {
        retain_entry(store, category, type_name_hash, key, value);
    }
}
