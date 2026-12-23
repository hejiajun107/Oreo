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
//! Round 86 adds the first C1 alpha slice: official read-only functional
//! feature sections (`[Oreo.Extensions.<...>]`, category 4) read as raw
//! strings from the final merged rules. See "Functional feature sections"
//! below. This is a deliberately narrow alpha: typed validation,
//! missing-versus-explicit-empty distinction and scenario/epoch reload rules
//! are not provided.
//!
//! Round 86 also adds category 5: resolved, read-only type/ART **text
//! metadata** computed on read from the loaded `ObjectType` and the bound ART
//! registry (no storage, no new identity input). See "Resolved type/ART text
//! metadata" below.
//!
//! ## Categories
//!
//! The category bytes 0-3 line up with the Host's extension type kinds
//! (`sim::ext_native` script/extension categories); category 4 is the
//! functional feature-section namespace; category 5 is a read-only computed
//! view over already-resolved type and ART strings:
//!
//! | byte | constant | populated from |
//! |------|----------|----------------|
//! | 0 | [`EXTENSION_INI_CATEGORY_TECHNO`] | rules INI sections of registered Infantry/Vehicle/Aircraft/Building types |
//! | 1 | [`EXTENSION_INI_CATEGORY_ANIM`] | ART INI sections of allocated AnimTypes, bound by [`RuleSet::install_art_data`](crate::rules::ruleset::RuleSet::install_art_data) |
//! | 2 | [`EXTENSION_INI_CATEGORY_PROJECTILE`] | rules INI sections of Bullet/Projectile types (weapon `Projectile=` references and `[Projectiles]`) |
//! | 3 | [`EXTENSION_INI_CATEGORY_SUPERWEAPON`] | rules INI sections of registered `[SuperWeaponTypes]` |
//! | 4 | [`EXTENSION_INI_CATEGORY_FEATURE`] | final merged rules INI sections whose full name starts ASCII-case-insensitively with `Oreo.Extensions.`, keyed by [`feature_section_hash`] of the ASCII-lowercased full section name |
//! | 5 | [`EXTENSION_INI_CATEGORY_TYPE_TEXT`] | computed on read from the resolved `ObjectType` and the bound ART registry; never stored in the extension INI map |
//!
//! Category bytes other than `0..=5` are reserved and currently always answer
//! `None`.
//! Anims live in ART: their rules `[Animations]` section only registers the
//! name; the section body is read from ART (`artmd.ini`), so their metadata
//! is retained from the bound ART registry and not from the rules text.
//!
//! ## Functional feature sections (Round 86, C1 alpha)
//!
//! Extension packs that own functional settings (instead of per-type
//! metadata) author them in their own namespaced rules sections:
//!
//! ```ini
//! [Oreo.Extensions.Mars.UI.UnitFilterBar]
//! Enabled=yes
//! Order=name, count ,asc
//! [Oreo.Extensions.Demo]
//! Mode=Alpha
//! ```
//!
//! * **Convention.** The full section name, without brackets, is
//!   `Oreo.Extensions.<...>` and must be authored in the final merged rules
//!   (base rules, language/mode/map layers, `$Include` and `$Inherits`
//!   processed as for every other rules section). The namespace is reserved
//!   for extension feature settings; an extension does not scan files and
//!   does not read anything private. The SDK form is
//!   `ExtensionContext.TryReadFeatureIni(section, key, out value)` with the
//!   section name spelled as inside the brackets.
//! * **Which sections are retained.** Every rules section whose
//!   ASCII-lowercased full name starts with `oreo.extensions.` is retained
//!   under category 4. Matching the prefix is ASCII case-insensitive and the
//!   whole name is compared, so `[Oreo.Extensions.Demo]`,
//!   `[OREO.EXTENSIONS.DEMO]` and `[oreo.extensions.demo]` are the same
//!   feature namespace, while `[Oreo.Extensions]`, `[Oreo.ExtensionsX.Demo]`
//!   and `[Other.Oreo.Extensions.Demo]` are ordinary rules sections and are
//!   not retained by this channel. Unlike categories 0-3 the section does not
//!   have to be registered as a type: the `Oreo.Extensions.` prefix is the
//!   registration.
//! * **Section hash.** The store key for category 4 is
//!   [`feature_section_hash`]: FNV-1a 64-bit over the **ASCII-lowercased full
//!   section name** (the same FNV-1a function as [`type_name_hash`], fed the
//!   lowercase name). The original section casing therefore never matters,
//!   and the Host `IniValue` callback's name-hash operand carries this
//!   feature-section hash when its category is 4. It is not a type name and
//!   never aliases a type entry: categories remain isolated.
//! * **Keys and values.** Keys are ASCII case-insensitive exactly as in
//!   categories 0-3 (lowercased into the store, last stored spelling wins).
//!   Values are the final merged non-empty raw strings, verbatim apart from
//!   the INI parser's surrounding-whitespace/comment removal: no type, range
//!   or enumeration validation is done here, and lists stay raw comma
//!   strings. All raw entries of the section are retained, including
//!   engine-looking keys; the reader decides which keys it declares.
//! * **Alpha limitation: empty is indistinguishable from missing.** The INI
//!   parser does not store empty values, so an authored `Key=` is not
//!   retained and reads back exactly like an absent key (`None` in Rust,
//!   `Missing` in the SDK). An empty override in a later layer likewise does
//!   not clear an earlier non-empty value. Distinguishing a missing key from
//!   an explicit empty value is part of the full C1 target and is **not**
//!   claimed by this slice.
//! * **Duplicates and layers.** Retention runs over the processed final
//!   projection (`ProcessedRulesLayers::ini`), not over raw files. Layers
//!   that spell a section name identically are already folded into one final
//!   section in pass order; later values replace earlier ones, and a later
//!   layer's key with a new casing is appended so it is the last occurrence
//!   for the case-insensitive lookup. Sections whose names differ only in
//!   ASCII case are distinct native INI sections and stay distinct in the
//!   projection; they hash to the same feature key, so they are visited in
//!   the projection's stored section order (first-seen order) and a key in a
//!   later visited section overwrites the earlier one. The result is always
//!   deterministic for a given layer stack.
//! * **Lifetime.** Like categories 0, 2 and 3, category 4 is built once when
//!   the [`RuleSet`](crate::rules::ruleset::RuleSet) is projected from the
//!   processed rules and is read-only thereafter; values are not re-read from
//!   disk at runtime, and this slice defines no scenario/epoch reload API.
//!
//! ## Resolved type/ART text metadata (Round 86, category 5)
//!
//! Mars `UnitFilterBar` / `SelectionHighlight` need final string metadata
//! that the engine has already resolved while loading rules and ART: the
//! rules type id, the final selection-group key, names, rules image/armor and
//! the ART image/cameo file names. Category 5 exposes those strings through
//! the same Host `IniValue` callback. It is **not** a stored category: no
//! entry is added to the extension INI map, no persistent allocation is made
//! and `extension_ini_entries()` (which lists only categories 0-4) is
//! unaffected.
//!
//! * **Lookup.** `type_name_hash` is the FNV-1a 64-bit [`type_name_hash`] of
//!   the resolved `ObjectType.id` (the rules ID such as `MTNK`), byte-exact
//!   and case-sensitive. `RuleSet::type_text_metadata` finds that object and
//!   resolves `key` ASCII case-insensitively. Unknown type hashes and
//!   unsupported keys answer `None` (Host `0`).
//! * **Object keys** (from the resolved `ObjectType`):
//!
//!   | key | source | absent |
//!   |-----|--------|--------|
//!   | `Id` | `ObjectType.id`, the rules ID (e.g. `MTNK`) | empty id answers missing |
//!   | `GroupAs` | `ObjectType::type_selection_key()`: the Ares `GroupAs=` selection-group override when the Ares rules way is active and the override is non-empty, otherwise `Id` | never absent in practice (falls back to `Id`) |
//!   | `Name` | `ObjectType.name`: final parsed `Name=` text or CSF key | `None`/empty answers missing |
//!   | `UiName` | `ObjectType.ui_name`: final parsed `UIName=` text or CSF key (e.g. `Name:MTNK`) | `None`/empty answers missing |
//!   | `Image` | `ObjectType.image`: final parsed rules `Image=`, i.e. the ART section key; defaults to `Id` | empty answers missing |
//!   | `Armor` | `ObjectType.armor`: final parsed rules `Armor=` raw string; defaults to `none` | empty answers missing |
//!
//!   `Name` and `UiName` are returned as stored; the engine does not resolve
//!   them through the CSF string table here, so a typical value is the string
//!   table ID (or the raw display text when authored directly). `Image` is
//!   the **rules** image/section key, not the ART `Image=` override.
//! * **ART keys** (from `RuleSet::art().get(&ObjectType.image)`, the bound
//!   [`ArtRegistry`](crate::rules::art_data::ArtRegistry) entry for the rules
//!   image key):
//!
//!   | key | `ArtEntry` field | ART key |
//!   |-----|------------------|---------|
//!   | `ArtImage` | `image` | `Image=` (body/alias override) |
//!   | `Cameo` | `cameo` | `Cameo=` |
//!   | `AltCameo` | `alt_cameo` | `AltCameo=` |
//!   | `CameoPCX` | `cameo_pcx` | `CameoPCX=` (Ares) |
//!   | `AltCameoPCX` | `alt_cameo_pcx` | `AltCameoPCX=` (Ares) |
//!   | `CameoPicture` | `cameo_picture` | `CameoPicture=` (VERA picture/model art) |
//!   | `AltCameoPicture` | `alt_cameo_picture` | `AltCameoPicture=` (VERA picture/model art) |
//!
//!   `ArtImage` names the ART `Image=` field; it is distinct from the
//!   `Image` key above (the rules `Image=` that selects the ART section). An
//!   unbound/absent ART entry, an absent `Option` field or an empty string
//!   answers missing.
//! * **Raw final strings.** Values are the strings the engine holds after
//!   its normal rules/ART parsing and layer resolution, verbatim: file names
//!   and case are not normalized, and no asset file is probed, resolved,
//!   loaded or checked for existence. This channel performs no CSF
//!   resolution, no path joining and no typed validation.
//! * **Lifetime.** Computed on every read from the already loaded, read-only
//!   `RuleSet` (the `ObjectType` list and bound ART registry); it never reads
//!   disk and defines no reload API. Like category 1, ART-derived answers
//!   follow the ART registry currently bound by
//!   [`RuleSet::install_art_data`](crate::rules::ruleset::RuleSet::install_art_data).
//! * **SDK.** `ExtensionContext.TryReadTypeText(typeNameHash, key, out value)`
//!   returns `OreoTypeTextStatus` (Found / Missing / invalid argument / host
//!   availability), and `Techno.TryReadTypeText(key, out value)` uses the
//!   object's own `TypeNameHash`. Additive only: the Host API/ABI struct and
//!   its `IniValue` callback are unchanged; only the meaning of the
//!   previously reserved category byte `5` is defined.
//!
//! ## Key and value canonicalization
//!
//! * For categories 0-3 only sections of registered/allocated types are
//!   retained; arbitrary unregistered sections are never copied. Category 4
//!   is the explicit exception: every rules section in the reserved
//!   `Oreo.Extensions.` namespace is retained as described above.
//! * All raw entries of a retained section are copied, including engine keys
//!   such as `Strength=` and directive keys such as `$Inherits=`. The reader
//!   decides which keys it declares; the engine does not filter by semantics.
//! * Values are the final stored texts: surrounding whitespace and comments
//!   are already removed by the INI parser, lists stay raw comma strings
//!   (`a, b ,c` keeps its spacing), and empty values are not stored by the
//!   INI parser, so an authored `Key=` is indistinguishable from a missing
//!   key (`None`). This is also the documented C1 alpha limitation for
//!   category 4. Every other value is kept verbatim, case included.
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
//!   Functional feature sections (category 4) instead use
//!   [`feature_section_hash`], the same FNV-1a 64-bit function over the
//!   ASCII-lowercased full section name rather than over a type name.
//!
//! ## Identity
//!
//! Rules-authored sections (categories 0, 2, 3 and 4, including the
//! functional `[Oreo.Extensions.<...>]` sections) are already covered by the
//! rules layer stack's raw content hash, which [`RuleSet::source_ini_hash`]
//! and [`RuleSet::simulation_config_hash`] fold, and by the multiplayer rules
//! digest over the raw rules/mode INIs. Changing a retained custom key or a
//! functional feature value therefore changes those identities through the
//! raw rules text without double-folding it into a typed field hash;
//! the rules-authored categories 0, 2, 3 and 4 are not ART inputs and are not
//! folded as category-1 entries. ART-authored Anim metadata is not part of
//! the rules source hash, so [`RuleSet::simulation_config_hash`] additionally
//! folds the sorted category-1 entries when any are present; the multiplayer
//! digest already hashes the raw ART source. See
//! [`RuleSet::extension_ini_value`](crate::rules::ruleset::RuleSet::extension_ini_value).
//! Category 5 adds no stored entries and no identity input: it is computed
//! on read from the resolved `ObjectType` fields (rules-authored, already
//! covered by the rules layer stack) and the bound ART registry (the same
//! ART input as categories 1 and the other ART-derived projections).

use std::collections::BTreeMap;

use crate::rules::art_data::ArtRegistry;
use crate::rules::ini_parser::{IniFile, IniSection};
use crate::rules::object_type::ObjectType;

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

/// Round 86 (C1 alpha): extension INI category for functional feature
/// sections. Populated from every final merged rules section whose full name
/// starts ASCII-case-insensitively with `Oreo.Extensions.` (the convention is
/// `[Oreo.Extensions.<...>]`), and keyed by [`feature_section_hash`] of the
/// ASCII-lowercased full section name rather than by a type name. Values are
/// the final merged non-empty raw strings. Category `4`; the Host `IniValue`
/// callback's `type_name_hash` operand carries the feature-section hash for
/// this category. See the module docs for the alpha limitations
/// (missing-versus-explicit-empty is not yet distinguishable).
pub const EXTENSION_INI_CATEGORY_FEATURE: u8 = 4;

/// Round 86: extension INI category for read-only resolved type/ART **text
/// metadata**. Unlike categories 0-4 this is not a stored namespace: the Host
/// `IniValue` callback resolves keys on read through
/// `RuleSet::type_text_metadata` from the resolved `ObjectType` and the bound
/// ART registry. `type_name_hash` is the FNV-1a 64-bit hash of the type's
/// rules ID (`ObjectType.id`); keys are matched ASCII case-insensitively and
/// are listed in [`EXTENSION_INI_TYPE_TEXT_KEYS`]. Values are final parsed
/// strings, never asset-probed; unknown type/key or a `None`/empty field
/// answers missing. Category `5`.
pub const EXTENSION_INI_CATEGORY_TYPE_TEXT: u8 = 5;

/// Canonical key spellings served by [`EXTENSION_INI_CATEGORY_TYPE_TEXT`]
/// (lookup itself is ASCII case-insensitive). Object metadata from the
/// resolved `ObjectType`: `Id`, `GroupAs`, `Name`, `UiName`, `Image`, `Armor`.
/// ART metadata from the `ArtEntry` bound for the rules `Image` key:
/// `ArtImage` (ART `Image=`), `Cameo`, `AltCameo`, `CameoPCX`,
/// `AltCameoPCX`, `CameoPicture`, `AltCameoPicture`. See the module docs for
/// the exact field mapping and missing-value semantics.
pub const EXTENSION_INI_TYPE_TEXT_KEYS: &[&str] = &[
    "Id",
    "GroupAs",
    "Name",
    "UiName",
    "Image",
    "Armor",
    "ArtImage",
    "Cameo",
    "AltCameo",
    "CameoPCX",
    "AltCameoPCX",
    "CameoPicture",
    "AltCameoPicture",
];

/// Lowercase form of the reserved functional feature section namespace. The
/// comparison is ASCII-case-insensitive by lowercasing the authored full
/// section name with [`str::to_ascii_lowercase`].
const FEATURE_SECTION_PREFIX: &str = "oreo.extensions.";

/// Sorted store key: `(category, type-name FNV-1a hash, lowercase key)`.
///
/// For category [`EXTENSION_INI_CATEGORY_FEATURE`] the middle field is
/// [`feature_section_hash`] of the section name instead of a type-name hash.
/// Category [`EXTENSION_INI_CATEGORY_TYPE_TEXT`] is computed on read and never
/// appears in this map.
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

/// Round 86: FNV-1a 64-bit hash of a functional feature section name, matching
/// the Host/SDK feature-section hash. The **full** section name (as written
/// inside the brackets, without the brackets) is ASCII-lowercased first and
/// then hashed with the same FNV-1a function as [`type_name_hash`]. Section
/// spelling therefore never changes the key:
/// `feature_section_hash("Oreo.Extensions.Demo") ==
/// feature_section_hash("oreo.extensions.demo")`, which is
/// [`type_name_hash`] of `"oreo.extensions.demo"`.
pub fn feature_section_hash(name: &str) -> u64 {
    type_name_hash(&name.to_ascii_lowercase())
}

/// Round 86: resolve one category-5 type/ART text metadata value for `object`
/// and the bound `art` registry. `key` is matched ASCII case-insensitively;
/// the returned `&str` is borrowed from `object` or `art` (no allocation on
/// success and no storage). `None` covers an unsupported key, a missing ART
/// entry, a `None` `Option` field and an empty string.
///
/// Supported keys: `Id`, `GroupAs`, `Name`, `UiName`, `Image`, `Armor`
/// (object fields) and `ArtImage`, `Cameo`, `AltCameo`, `CameoPCX`,
/// `AltCameoPCX`, `CameoPicture`, `AltCameoPicture` (ART fields of the entry
/// named by `object.image`). See [`EXTENSION_INI_CATEGORY_TYPE_TEXT`] and the
/// module docs for field semantics. Values are returned verbatim: no CSF
/// lookup, no asset probing and no path handling.
pub(crate) fn type_text_value<'a>(
    object: &'a ObjectType,
    art: &'a ArtRegistry,
    key: &str,
) -> Option<&'a str> {
    let key = key.to_ascii_lowercase();
    let non_empty = |text: Option<&'a str>| text.filter(|value| !value.is_empty());
    match key.as_str() {
        "id" => non_empty(Some(object.id.as_str())),
        "groupas" => non_empty(Some(object.type_selection_key())),
        "name" => non_empty(object.name.as_deref()),
        "uiname" => non_empty(object.ui_name.as_deref()),
        "image" => non_empty(Some(object.image.as_str())),
        "armor" => non_empty(Some(object.armor.as_str())),
        "artimage" | "cameo" | "altcameo" | "cameopcx" | "altcameopcx" | "cameopicture"
        | "altcameopicture" => {
            let entry = art.get(&object.image)?;
            let value = match key.as_str() {
                "artimage" => entry.image.as_deref(),
                "cameo" => entry.cameo.as_deref(),
                "altcameo" => entry.alt_cameo.as_deref(),
                "cameopcx" => entry.cameo_pcx.as_deref(),
                "altcameopcx" => entry.alt_cameo_pcx.as_deref(),
                "cameopicture" => entry.cameo_picture.as_deref(),
                "altcameopicture" => entry.alt_cameo_picture.as_deref(),
                _ => return None,
            };
            non_empty(value)
        }
        _ => None,
    }
}

/// Round 86 (C1 alpha): retain every final merged rules section in the
/// reserved `[Oreo.Extensions.<...>]` namespace under
/// [`EXTENSION_INI_CATEGORY_FEATURE`].
///
/// Sections are visited in `ini.section_names()` order (the processed
/// projection's stored first-seen section order). A section is retained when
/// its ASCII-lowercased full name starts with `oreo.extensions.`; its store
/// hash is [`feature_section_hash`] of that name. Every raw entry of the
/// section is copied through [`retain_section_entries`], so keys are ASCII
/// case-insensitive with the last stored spelling winning and values are the
/// final merged non-empty raw strings.
///
/// The INI passed here is the processed final projection
/// (`ProcessedRulesLayers::ini`), where passes sharing an exact section
/// spelling have already been folded in layer order. Section names that
/// differ only in ASCII case remain separate projection sections but hash to
/// the same feature key; visiting them in stored order lets the later section
/// overwrite colliding lowercased keys, deterministically for a given layer
/// stack. Native duplicate sections/keys inside one pass are likewise
/// resolved by the projection's selected final section before this copy.
///
/// Empty values are not stored by the INI parser, so `Key=` is skipped; the
/// missing-versus-explicit-empty distinction is a documented alpha limitation
/// and not claimed here.
pub(crate) fn retain_feature_sections(
    store: &mut BTreeMap<ExtensionIniKey, String>,
    ini: &IniFile,
) {
    for name in ini.section_names() {
        if !name.to_ascii_lowercase().starts_with(FEATURE_SECTION_PREFIX) {
            continue;
        }
        let Some(section) = ini.section(name) else {
            continue;
        };
        retain_section_entries(
            store,
            EXTENSION_INI_CATEGORY_FEATURE,
            feature_section_hash(name),
            section,
        );
    }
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
