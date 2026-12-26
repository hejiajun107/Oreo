//! Generic local picture/asset cache for the managed extension overlay (C4).
//!
//! Managed `Image` nodes name a typed local asset through `UiProp::Art`
//! ([`parse_image_spec`]): PNG/APNG and WebP pictures, or game-format PCX and
//! SHP(TS) assets. This cache resolves those names from local assets only —
//! the active mod's files first, then the installation's (`UiPictures::ask`
//! for pictures, `ui_art_candidates` + the existing PCX/SHP/PAL decoders for
//! game formats) — never the network and never a disk scan by a pack — and
//! exposes an explicit [`UiImageStatus`] plus decoded width/height/frame
//! facts per canonical spec.
//!
//! Every drawable format is placed on the same interface picture atlas
//! ([`UiPictures`]) so the real draw pass needs only one texture lookup per
//! sheet. PNG/APNG/WebP keep their existing decoder, timeline and limits;
//! PCX and SHP are decoded by [`super::local_assets`] into straight RGBA and
//! placed as one still frame each (`#frame=N` picks the SHP frame).
//!
//! The cache belongs to one [`super::ExtUiHost`], which is one match's
//! presentation state. [`ExtUiImages::clear`] drops every entry, pending
//! request and atlas texture (reset, viewport/owner change, quarantine,
//! overlay teardown); [`ExtUiImages::forget_pictures`] re-resolves every
//! ready name after a lost graphics device. Nothing here reaches the
//! simulation, its hash, snapshots or replays.

use std::collections::HashMap;

use crate::render::batch::{BatchRenderer, BatchTexture};
use crate::render::gpu::GpuContext;
use crate::render::ui_pictures::{PictureOutcome, SheetPart, UiPictures};
use crate::util::ext_ui_wire::{
    UI_IMAGE_STATUS_FAILED, UI_IMAGE_STATUS_INVALID, UI_IMAGE_STATUS_LIMIT, UI_IMAGE_STATUS_MISSING,
    UI_IMAGE_STATUS_PENDING, UI_IMAGE_STATUS_READY, UI_IMAGE_STATUS_UNSUPPORTED, UiClientEvent,
    UiImageFormat, UiImageSpec, parse_image_spec, ui_image_name_hash,
};

/// Longest asset name/spec the overlay accepts, in bytes.
pub(crate) const EXT_UI_IMAGE_NAME_MAX: usize = 255;

/// Most distinct picture/asset specs one overlay epoch resolves and keeps.
pub(crate) const EXT_UI_MAX_IMAGES: usize = 1024;

/// Most over-limit requests answered with [`UiImageStatus::Limit`] per
/// epoch (their status events are reported once; later ones are dropped).
const EXT_UI_MAX_LIMIT_NOTICES: usize = 64;

/// Resolution status of one managed-overlay local asset spec. The numeric
/// codes are the wire values of the `ImageStatus` client event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiImageStatus {
    /// Not a well-formed local asset spec (empty, too long, path syntax or
    /// malformed SHP/palette options).
    Invalid,
    /// Accepted and queued for the next local resolution pass.
    Pending,
    /// No local mod or installation asset answers the name.
    Missing,
    /// A local asset was found but could not be decoded or placed, was too
    /// large, named a frame the SHP does not have, or its palette was
    /// missing/undecodable.
    Failed,
    /// The epoch's asset-spec budget ([`EXT_UI_MAX_IMAGES`]) is used up.
    Limit,
    /// Decoded and placed on one of the cache's picture sheets; the node
    /// draws it. This is the `Found` status.
    Ready,
    /// A well-formed local file name in a format the overlay does not decode
    /// (for example `.vxl`, `.tmp`, `.bmp`, `.apng`): nothing is read or drawn.
    Unsupported,
}

impl UiImageStatus {
    pub(crate) const fn code(self) -> i32 {
        match self {
            Self::Invalid => UI_IMAGE_STATUS_INVALID,
            Self::Pending => UI_IMAGE_STATUS_PENDING,
            Self::Missing => UI_IMAGE_STATUS_MISSING,
            Self::Failed => UI_IMAGE_STATUS_FAILED,
            Self::Limit => UI_IMAGE_STATUS_LIMIT,
            Self::Ready => UI_IMAGE_STATUS_READY,
            Self::Unsupported => UI_IMAGE_STATUS_UNSUPPORTED,
        }
    }
}

/// Decoded facts about a resolved asset, reported in the `ImageInfo` event:
/// pixel width/height (SHP: full canvas) and the asset's total frame count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UiImageInfo {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) frames: u32,
}

#[derive(Clone, Debug)]
struct ImageEntry {
    /// Canonical spec text (ASCII lower case) for a well-formed name; the
    /// supplied text for a malformed one (reported `Invalid`).
    name: String,
    status: UiImageStatus,
    /// Whether this epoch's `ImageStatus` (and `ImageInfo`) event for the
    /// entry was delivered to the owning runtime.
    reported: bool,
    /// Decoded dimensions/frames once [`UiImageStatus::Ready`].
    info: Option<UiImageInfo>,
}

/// The managed overlay's local asset/picture cache. See the module docs.
#[derive(Default)]
pub(crate) struct ExtUiImages {
    pictures: UiPictures,
    entries: Vec<ImageEntry>,
    /// `entries` by canonical lower-case spec.
    index: HashMap<String, usize>,
    /// Valid canonical specs waiting for the GPU loader.
    pending: Vec<String>,
    /// Over-budget requests, already answered `Limit`, to report once.
    limit_notices: Vec<ImageEntry>,
    /// Decoded facts recorded by [`Self::load`] for game-format specs whose
    /// total frame count differs from the one placed frame (SHP).
    resolved_info: HashMap<String, UiImageInfo>,
}

impl ExtUiImages {
    /// Mutable access for the GPU loader closure (`UiPictures::ask`).
    #[cfg(test)]
    pub(crate) fn pictures_mut(&mut self) -> &mut UiPictures {
        &mut self.pictures
    }

    /// Sheet `sheet`'s GPU texture, once a picture was placed on it.
    pub(crate) fn sheet(&self, sheet: u16) -> Option<&BatchTexture> {
        self.pictures.sheet(sheet)
    }

    /// Record that the overlay's `Art` text names `name`, returning its
    /// current status. A well-formed new spec becomes [`UiImageStatus::Pending`]
    /// until the next [`Self::finish_pending`] (or `Ready` when the atlas
    /// already holds it); a well-formed name of an undecoded format becomes
    /// [`UiImageStatus::Unsupported`]; a malformed name is recorded `Invalid`.
    /// The empty name (clearing the picture) is `Invalid` and is not recorded.
    pub(crate) fn request(&mut self, name: &str) -> UiImageStatus {
        if name.is_empty() {
            return UiImageStatus::Invalid;
        }
        let Some(spec) = parse_image_spec(name) else {
            let key = name.to_ascii_lowercase();
            if let Some(&at) = self.index.get(&key) {
                return self.entries[at].status;
            }
            self.insert(name, key, UiImageStatus::Invalid);
            return UiImageStatus::Invalid;
        };
        let key = spec.canonical.clone();
        if let Some(&at) = self.index.get(&key) {
            return self.entries[at].status;
        }
        if self.entries.len() >= EXT_UI_MAX_IMAGES {
            if self.limit_notices.len() < EXT_UI_MAX_LIMIT_NOTICES {
                self.limit_notices.push(ImageEntry {
                    name: spec.canonical,
                    status: UiImageStatus::Limit,
                    reported: false,
                    info: None,
                });
            }
            return UiImageStatus::Limit;
        }
        if spec.format == UiImageFormat::Unsupported {
            self.insert(&spec.canonical, key, UiImageStatus::Unsupported);
            return UiImageStatus::Unsupported;
        }
        // A cache pre-seeded by tests (or by an earlier resolution) is ready
        // at once; otherwise the spec waits for the GPU loader.
        let status = if self.pictures.picture(&spec.canonical).is_some() {
            UiImageStatus::Ready
        } else {
            UiImageStatus::Pending
        };
        let info = if status == UiImageStatus::Ready {
            self.picture_info(&spec.canonical)
        } else {
            None
        };
        self.insert(&spec.canonical, key, status);
        if let Some(info) = info {
            if let Some(entry) = self.entries.last_mut() {
                entry.info = Some(info);
            }
        }
        if status == UiImageStatus::Pending {
            self.pending.push(spec.canonical);
        }
        status
    }

    fn insert(&mut self, name: &str, key: String, status: UiImageStatus) {
        self.index.insert(key, self.entries.len());
        self.entries.push(ImageEntry {
            name: name.to_owned(),
            status,
            reported: false,
            info: None,
        });
    }

    /// Current status of `name`; `None` when this epoch never requested it.
    #[cfg(test)]
    pub(crate) fn status(&self, name: &str) -> Option<UiImageStatus> {
        if name.is_empty() {
            return None;
        }
        let key = parse_image_spec(name)
            .map_or_else(|| name.to_ascii_lowercase(), |spec| spec.canonical);
        let at = *self.index.get(&key)?;
        Some(self.entries.get(at)?.status)
    }

    /// Decoded facts recorded for `name` in this epoch (test inspection).
    #[cfg(test)]
    pub(crate) fn info(&self, name: &str) -> Option<UiImageInfo> {
        let key = parse_image_spec(name)?.canonical;
        let at = *self.index.get(&key)?;
        self.entries.get(at)?.info
    }

    /// Where the ready asset `name` is drawn from, without regard to
    /// capitals or option order; `None` unless the spec is
    /// [`UiImageStatus::Ready`].
    pub(crate) fn picture(&self, name: &str) -> Option<SheetPart> {
        let spec: UiImageSpec = parse_image_spec(name)?;
        let at = *self.index.get(&spec.canonical)?;
        let entry = self.entries.get(at)?;
        (entry.status == UiImageStatus::Ready)
            .then(|| self.pictures.picture(&entry.name))
            .flatten()
    }

    /// Takes the valid canonical specs waiting for a GPU resolution pass.
    pub(crate) fn take_pending(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending)
    }

    /// Whether any valid spec waits for the GPU loader.
    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Puts specs a loader did not process back in the queue (no asset
    /// manager available yet: the next frame tries again).
    pub(crate) fn requeue_pending(&mut self, names: Vec<String>) {
        for name in names {
            let key = parse_image_spec(&name).map_or_else(|| name.to_ascii_lowercase(), |spec| spec.canonical);
            if self
                .index
                .get(&key)
                .is_some_and(|&at| self.entries[at].status == UiImageStatus::Pending)
            {
                // The pending queue always holds canonical specs, so a
                // requeue reports the same name `request` and `take_pending`
                // would (for example `Panel.png` -> `panel.png`).
                self.pending.push(key);
            }
        }
    }

    /// Decoded facts for a picture already in the shared atlas: its size and
    /// frame count (PNG/APNG/WebP). `None` for a failed/absent picture.
    fn picture_info(&self, name: &str) -> Option<UiImageInfo> {
        let size = self.pictures.size(name)?;
        let frames = self.pictures.frame_count(name).max(1) as u32;
        Some(UiImageInfo {
            width: size[0],
            height: size[1],
            frames,
        })
    }

    /// Classifies `names` after the loader ran: a picture now in the atlas
    /// is `Ready` with its decoded facts; the rest become `Missing` or
    /// `Failed` from the lookup's recorded outcome.
    pub(crate) fn finish_pending(&mut self, names: &[String]) -> bool {
        let mut changed = false;
        for name in names {
            let key = parse_image_spec(name).map_or_else(|| name.to_ascii_lowercase(), |spec| spec.canonical);
            let Some(&at) = self.index.get(&key) else {
                continue;
            };
            if self.entries[at].status != UiImageStatus::Pending {
                continue;
            }
            let canonical = self.entries[at].name.clone();
            let (status, info) = if self.pictures.picture(&canonical).is_some() {
                let info = self
                    .resolved_info
                    .get(&key)
                    .copied()
                    .or_else(|| self.picture_info(&canonical));
                (UiImageStatus::Ready, info)
            } else {
                let status = match self.pictures.outcome(&canonical) {
                    Some(PictureOutcome::Missing) => UiImageStatus::Missing,
                    _ => UiImageStatus::Failed,
                };
                (status, None)
            };
            let entry = &mut self.entries[at];
            entry.status = status;
            entry.info = info;
            changed = true;
        }
        changed
    }

    /// Resolution statuses and decoded facts not yet reported for this epoch,
    /// as ordered client events: each terminal entry yields its
    /// `ImageStatus` event and, when [`UiImageStatus::Ready`] with known
    /// facts, one `ImageInfo` event right after it. Marks them reported. Call
    /// only when an owning runtime can receive events (`mailbox.owner()` is
    /// `Some`).
    pub(crate) fn take_unreported(&mut self) -> Vec<UiClientEvent> {
        let mut out = Vec::new();
        for entry in self.entries.iter_mut().chain(self.limit_notices.iter_mut()) {
            if !entry.reported && entry.status != UiImageStatus::Pending {
                entry.reported = true;
                let hash = ui_image_name_hash(&entry.name);
                out.push(UiClientEvent::image_status(hash, entry.status.code()));
                if let Some(info) = entry.info {
                    out.push(UiClientEvent::image_info(
                        hash,
                        info.width,
                        info.height,
                        info.frames,
                    ));
                }
            }
        }
        self.limit_notices.retain(|entry| !entry.reported);
        out
    }

    /// Drops every name, pending request, decoded fact and atlas texture.
    /// The next overlay epoch starts from an empty cache; an old `UiImage`
    /// handle needs a new `Art` submission (and a new resolution pass) to
    /// draw again.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Drops the sheet textures after the graphics device was lost and
    /// queues every ready name for resolution again on the replacement
    /// device (`UiPictures::forget`). Statuses become `Pending` again.
    #[cfg_attr(
        not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")),
        allow(dead_code, reason = "the browser build alone loses its device")
    )]
    pub(crate) fn forget_pictures(&mut self) {
        if self.entries.is_empty() && self.limit_notices.is_empty() {
            return;
        }
        self.pictures.forget();
        self.resolved_info.clear();
        for entry in &mut self.entries {
            if entry.status == UiImageStatus::Ready {
                entry.status = UiImageStatus::Pending;
                entry.reported = false;
                entry.info = None;
                self.pending.push(entry.name.clone());
            }
        }
    }

    /// Runs the real GPU loader for `names` if a manager is available:
    /// PNG/WebP names through the interface picture atlas (`UiPictures::ask`),
    /// PCX/SHP names through the existing PCX/SHP/PAL decoders into the same
    /// atlas (`UiPictures::ask_decoded`). Facts for every placed asset are
    /// recorded for [`Self::finish_pending`].
    pub(crate) fn load(
        &mut self,
        gpu: &GpuContext,
        batch: &BatchRenderer,
        assets: Option<&crate::assets::asset_manager::AssetManager>,
        names: &[String],
    ) -> bool {
        let Some(assets) = assets else {
            return false;
        };
        let mut picture_names: Vec<String> = Vec::new();
        let mut game_items: Vec<(String, Result<crate::render::ui_pictures::DecodedPicture, PictureOutcome>)> =
            Vec::new();
        let mut game_info: Vec<(String, UiImageInfo)> = Vec::new();
        for name in names {
            let Some(spec) = parse_image_spec(name) else {
                continue;
            };
            match spec.format {
                UiImageFormat::Png | UiImageFormat::Webp => picture_names.push(name.clone()),
                UiImageFormat::Pcx | UiImageFormat::Shp => {
                    match super::local_assets::decode_local_asset(assets, &spec) {
                        Ok(decoded) => {
                            game_info.push((
                                spec.canonical.clone(),
                                UiImageInfo {
                                    width: decoded.picture.width,
                                    height: decoded.picture.height,
                                    frames: decoded.frames,
                                },
                            ));
                            game_items.push((name.clone(), Ok(decoded.picture)));
                        }
                        Err(outcome) => {
                            log::warn!(
                                "Art={}: local asset {} is not drawable; the node shows none",
                                spec.canonical,
                                if outcome == PictureOutcome::Missing {
                                    "missing from every local source"
                                } else {
                                    "found but undecodable/out of frames"
                                }
                            );
                            game_items.push((name.clone(), Err(outcome)));
                        }
                    }
                }
                UiImageFormat::Unsupported => {}
            }
        }
        if !picture_names.is_empty() {
            self.pictures
                .ask(gpu, batch, assets, picture_names.iter().cloned());
            for name in &picture_names {
                if let Some(info) = self.picture_info(name) {
                    self.resolved_info.insert(name.to_ascii_lowercase(), info);
                }
            }
        }
        if !game_items.is_empty() {
            self.pictures.ask_decoded(gpu, batch, game_items);
            for (key, info) in game_info {
                self.resolved_info.insert(key, info);
            }
        }
        true
    }
}

#[cfg(all(test, tests_app))]
mod tests {
    use super::*;
    use crate::render::sidebar_chrome::SidebarChromeEntry;
    use crate::util::ext_ui_wire::UI_EVENT_IMAGE_INFO;

    fn known(name: &str) -> UiPictures {
        let entry = SidebarChromeEntry {
            uv_origin: [0.0, 0.0],
            uv_size: [10.0 / 64.0, 8.0 / 64.0],
            pixel_size: [10.0, 8.0],
        };
        UiPictures::with_known(&[(name, SheetPart { sheet: 0, entry }, [None; 3])])
    }

    fn status_events(events: &[UiClientEvent]) -> Vec<(u64, i32)> {
        events
            .iter()
            .filter(|event| event.kind == crate::util::ext_ui_wire::UI_EVENT_IMAGE_STATUS)
            .map(|event| (event.reference as u64, event.value))
            .collect()
    }

    #[test]
    fn image_specs_cover_pictures_pcx_shp_and_typed_unsupported_formats() {
        // Pictures keep their plain-name rules and canonical lower case.
        for ok in [
            "panel.png",
            "PANEL.PNG",
            "hud_icon-2.webp",
            "a.b.png",
            "cameo.PCX",
            &format!("{}.png", "a".repeat(251)),
        ] {
            let spec = parse_image_spec(ok).unwrap_or_else(|| panic!("{ok} should parse"));
            assert!(matches!(
                spec.format,
                UiImageFormat::Png | UiImageFormat::Webp | UiImageFormat::Pcx
            ));
            assert_eq!(spec.canonical, ok.to_ascii_lowercase());
            assert_eq!(spec.frame, 0);
            assert!(spec.palette.is_empty());
        }
        // SHP defaults, explicit frame/palette and canonical option order.
        let base = parse_image_spec("Icon.SHP").expect("shp");
        assert_eq!(base.format, UiImageFormat::Shp);
        assert_eq!(base.canonical, "icon.shp");
        assert_eq!((base.frame, base.palette.as_str()), (0, "cameo.pal"));
        let defaults = parse_image_spec("icon.shp#frame=0&pal=CAMEO.PAL").expect("defaults");
        assert_eq!(defaults.canonical, "icon.shp");
        let frame = parse_image_spec("icon.shp#Frame=2").expect("frame");
        assert_eq!((frame.canonical.as_str(), frame.frame, frame.palette.as_str()), ("icon.shp#frame=2", 2, "cameo.pal"));
        let pal = parse_image_spec("icon.shp#pal=UNITTeM.PAL").expect("pal");
        assert_eq!((pal.canonical.as_str(), pal.palette.as_str()), ("icon.shp#pal=unittem.pal", "unittem.pal"));
        let both = parse_image_spec("ICON.SHP#PAL=UNITTeM.PAL&FRAME=3").expect("both");
        assert_eq!(both.canonical, "icon.shp#frame=3&pal=unittem.pal");
        assert_eq!(parse_image_spec("icon.shp#frame=65535").map(|spec| spec.frame), Some(65535));

        // Well-formed plain file names in other formats are typed Unsupported.
        for name in ["panel.apng", "thing.vxl", "thing.tmp", "panel.png.exe", "thing.bmp"] {
            let spec = parse_image_spec(name).unwrap_or_else(|| panic!("{name} should parse"));
            assert_eq!(spec.format, UiImageFormat::Unsupported, "{name}");
            assert_eq!(spec.canonical, name);
            assert!(spec.palette.is_empty());
        }
        // Malformed names, bad option syntax and path syntax never parse.
        for bad in [
            "", ".png", ".hidden.png", "a..b.png", "a/b.png", "a\\b.png", "C:panel.png",
            "\\\\server\\x.png", "a b.png", "pañel.png", "panel", "png", "panel.png ",
            "a//b.png", "a\u{0}.png", &format!("{}.png", "a".repeat(252)),
            "icon.shp#", "icon.shp#frame=", "icon.shp#frame=-1", "icon.shp#frame=65536",
            "icon.shp#frame=1x", "icon.shp#frame=0&frame=1", "icon.shp#pal=cameo.txt",
            "icon.shp#pal=../x.pal", "icon.shp#pal=.hidden.pal", "icon.shp#foo=1",
            "icon.shp#frame=1&", "icon.shp#frame=1&&pal=cameo.pal", "icon.shp##frame=1",
            "icon.png#frame=1", "icon.webp#pal=cameo.pal", "cameo.pcx#pal=cameo.pal",
            "thing.vxl#frame=1",
        ] {
            assert!(parse_image_spec(bad).is_none(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn requests_track_pending_ready_invalid_unsupported_and_clear_per_epoch() {
        let mut images = ExtUiImages::default();
        // Empty art is "no picture": invalid, not recorded.
        assert_eq!(images.request(""), UiImageStatus::Invalid);
        assert_eq!(images.status(""), None);
        // Bad names are invalid, never reach the GPU loader and report once.
        assert_eq!(images.request("../secret.png"), UiImageStatus::Invalid);
        assert_eq!(images.status("../secret.png"), Some(UiImageStatus::Invalid));
        assert_eq!(images.request("icon.shp#frame=99999"), UiImageStatus::Invalid);
        assert!(!images.has_pending());
        assert!(images.picture("../secret.png").is_none());
        // Well-formed undecoded formats are typed Unsupported: reported, never queued or drawn.
        assert_eq!(images.request("icon.vxl"), UiImageStatus::Unsupported);
        assert_eq!(images.request("ICON.VXL"), UiImageStatus::Unsupported);
        assert_eq!(images.status("icon.vxl"), Some(UiImageStatus::Unsupported));
        assert!(!images.has_pending());
        assert!(images.picture("icon.vxl").is_none());

        // A valid unknown name is pending once, keyed by canonical spec.
        assert_eq!(images.request("Panel.png"), UiImageStatus::Pending);
        assert_eq!(images.request("panel.PNG"), UiImageStatus::Pending);
        assert_eq!(images.take_pending(), vec!["panel.png".to_owned()]);
        assert!(!images.has_pending());
        // A loader that did not run leaves names pending again.
        images.requeue_pending(vec!["Panel.png".to_owned()]);
        assert_eq!(images.status("PANEL.PNG"), Some(UiImageStatus::Pending));
        assert_eq!(images.take_pending(), vec!["panel.png".to_owned()]);
        // With nothing in the atlas and no recorded reason the name failed.
        assert!(images.finish_pending(&["Panel.png".to_owned()]));
        assert_eq!(images.status("panel.png"), Some(UiImageStatus::Failed));
        assert!(!images.finish_pending(&["Panel.png".to_owned()]));
        assert!(images.picture("panel.png").is_none());
        // SHP specs canonicalize before caching: two spellings are one entry.
        assert_eq!(images.request("ICON.SHP#PAL=UNITTeM.PAL&FRAME=2"), UiImageStatus::Pending);
        assert_eq!(images.request("icon.shp#frame=2&pal=unittem.pal"), UiImageStatus::Pending);
        assert_eq!(images.take_pending(), vec!["icon.shp#frame=2&pal=unittem.pal".to_owned()]);

        // A pre-seeded atlas resolves immediately to Ready and exposes its part.
        let mut ready = ExtUiImages::default();
        *ready.pictures_mut() = known("panel.png");
        assert_eq!(ready.request("PANEL.PNG"), UiImageStatus::Ready);
        assert!(!ready.has_pending());
        let part = ready.picture("panel.png").expect("ready part");
        assert_eq!(part.entry.pixel_size, [10.0, 8.0]);
        assert!(ready.picture("other.png").is_none());

        // Terminal statuses are reported once per epoch by canonical hash;
        // Ready also reports the picture's decoded size and frame count.
        let reported = ready.take_unreported();
        assert_eq!(
            status_events(&reported),
            vec![(ui_image_name_hash("panel.png"), UI_IMAGE_STATUS_READY)]
        );
        assert_eq!(reported.len(), 2);
        assert_eq!(reported[1].kind, UI_EVENT_IMAGE_INFO);
        assert_eq!(reported[1].reference as u64, ui_image_name_hash("panel.png"));
        assert_eq!(reported[1].id, ((10 << 16) | 8) as i32);
        assert_eq!(reported[1].value, 1);
        assert_eq!(ready.info("panel.png"), Some(UiImageInfo { width: 10, height: 8, frames: 1 }));
        assert!(ready.take_unreported().is_empty());
        // Clearing the epoch drops names and textures: the old handle must be
        // named again and starts Pending.
        ready.clear();
        assert_eq!(ready.status("panel.png"), None);
        assert!(ready.picture("panel.png").is_none());
        assert_eq!(ready.request("panel.png"), UiImageStatus::Pending);
        assert_eq!(ready.info("panel.png"), None);
    }

    #[test]
    fn status_codes_match_the_wire_values_and_hash_is_case_insensitive() {
        assert_eq!(UiImageStatus::Invalid.code(), 0);
        assert_eq!(UiImageStatus::Pending.code(), 1);
        assert_eq!(UiImageStatus::Missing.code(), 2);
        assert_eq!(UiImageStatus::Failed.code(), 3);
        assert_eq!(UiImageStatus::Limit.code(), 4);
        assert_eq!(UiImageStatus::Ready.code(), 5);
        assert_eq!(UiImageStatus::Unsupported.code(), 6);
        assert_eq!(ui_image_name_hash("Panel.PNG"), ui_image_name_hash("panel.png"));
        assert_ne!(ui_image_name_hash("a.png"), ui_image_name_hash("b.png"));
        // FNV-1a 64-bit of "a" is a known vector.
        assert_eq!(ui_image_name_hash("a"), 0xaf63_dc4c_8601_ec8c);
        // The image-info event packs width high, height low and frames in value.
        let info = UiClientEvent::image_info(0x1234, 64, 48, 8);
        assert_eq!(info.kind, UI_EVENT_IMAGE_INFO);
        assert_eq!(info.reference, 0x1234);
        assert_eq!(info.id, (64 << 16) | 48);
        assert_eq!(info.value, 8);
        assert_eq!(info.source, 0);
        // Oversized values saturate rather than wrap negative.
        let huge = UiClientEvent::image_info(1, 70000, 1, u32::MAX);
        assert_eq!(huge.id, ((0xFFFFu32 << 16) | 1) as i32);
        assert_eq!(huge.value, i32::MAX);
    }

    #[test]
    fn missing_and_failed_pictures_stay_undrawn_with_a_reason() {
        let mut images = ExtUiImages::default();
        *images.pictures_mut() =
            UiPictures::with_failures_for_test(&["gone.png"], &["broken.png"]);
        for name in ["gone.png", "broken.png", "odd.png"] {
            assert_eq!(images.request(name), UiImageStatus::Pending);
        }
        let names = images.take_pending();
        assert_eq!(names, vec!["gone.png", "broken.png", "odd.png"]);
        assert!(images.finish_pending(&names));
        assert_eq!(images.status("gone.png"), Some(UiImageStatus::Missing));
        assert_eq!(images.status("broken.png"), Some(UiImageStatus::Failed));
        // No atlas part and no recorded outcome is still a failure, never Ready.
        assert_eq!(images.status("odd.png"), Some(UiImageStatus::Failed));
        for name in &names {
            assert!(images.picture(name).is_none());
            assert_eq!(images.info(name), None);
        }
        assert_eq!(
            status_events(&images.take_unreported()),
            vec![
                (ui_image_name_hash("gone.png"), UI_IMAGE_STATUS_MISSING),
                (ui_image_name_hash("broken.png"), UI_IMAGE_STATUS_FAILED),
                (ui_image_name_hash("odd.png"), UI_IMAGE_STATUS_FAILED),
            ]
        );
        // Nothing is queued again for names already resolved.
        assert!(!images.has_pending());
        assert!(!images.finish_pending(&names), "already resolved: no change");
    }

    #[test]
    fn typed_statuses_and_decoded_facts_are_reported_once_per_epoch() {
        let mut images = ExtUiImages::default();
        // Malformed and unsupported names report without loader work, in the
        // order they were first named.
        assert_eq!(images.request("bad/name.png"), UiImageStatus::Invalid);
        assert_eq!(images.request("probe.vxl"), UiImageStatus::Unsupported);
        let events = images.take_unreported();
        assert_eq!(
            status_events(&events),
            vec![
                (ui_image_name_hash("bad/name.png"), UI_IMAGE_STATUS_INVALID),
                (ui_image_name_hash("probe.vxl"), UI_IMAGE_STATUS_UNSUPPORTED),
            ]
        );
        assert!(events.iter().all(|event| event.kind != UI_EVENT_IMAGE_INFO));
        assert!(images.take_unreported().is_empty());

        // A resolved SHP frame carries the canvas size and the file's total
        // frame count (not the one placed frame) in its ImageInfo event.
        assert_eq!(images.request("ICON.SHP#frame=2"), UiImageStatus::Pending);
        let pending = images.take_pending();
        assert_eq!(pending, vec!["icon.shp#frame=2".to_owned()]);
        *images.pictures_mut() = known("icon.shp#frame=2");
        images.resolved_info.insert(
            "icon.shp#frame=2".to_owned(),
            UiImageInfo { width: 64, height: 48, frames: 8 },
        );
        assert!(images.finish_pending(&pending));
        assert_eq!(images.status("icon.shp#frame=2"), Some(UiImageStatus::Ready));
        assert_eq!(images.info("icon.shp#frame=2"), Some(UiImageInfo { width: 64, height: 48, frames: 8 }));
        let events = images.take_unreported();
        assert_eq!(status_events(&events), vec![(ui_image_name_hash("icon.shp#frame=2"), UI_IMAGE_STATUS_READY)]);
        let info_event = events.iter().find(|event| event.kind == UI_EVENT_IMAGE_INFO).expect("info event");
        assert_eq!((info_event.reference as u64, info_event.id, info_event.value), (ui_image_name_hash("icon.shp#frame=2"), (64 << 16) | 48, 8));
        // A different frame is a different spec with its own status.
        assert_eq!(images.request("icon.shp#frame=3"), UiImageStatus::Pending);
    }
}
