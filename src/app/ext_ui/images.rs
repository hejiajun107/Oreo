//! Generic local picture cache for the managed extension overlay (C4).
//!
//! Managed `Image` nodes name a local PNG, APNG or WebP file through
//! `UiProp::Art`; this cache resolves those names with the same local-only
//! lookup and atlas the client modules' `Art=` uses ([`UiPictures`]:
//! active mod's candidates first, then the installation's — never the
//! network, never a disk scan of a pack), and exposes an explicit
//! [`UiImageStatus`] per name. Names are validated as plain relative picture
//! file names before they reach the asset lookup: no path separators, no
//! drive or stream prefix, no `..`, no leading dot, `.png` or `.webp` only.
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
use crate::render::ui_pictures::{PictureOutcome, SheetPart, UiPictures, is_picture_name};
use crate::util::ext_ui_wire::{
    UI_IMAGE_STATUS_FAILED, UI_IMAGE_STATUS_INVALID, UI_IMAGE_STATUS_LIMIT, UI_IMAGE_STATUS_MISSING,
    UI_IMAGE_STATUS_PENDING, UI_IMAGE_STATUS_READY, ui_image_name_hash,
};

/// Longest picture name the overlay accepts, in bytes (a relative file name,
/// not a path).
pub(crate) const EXT_UI_IMAGE_NAME_MAX: usize = 255;

/// Most distinct picture names one overlay epoch resolves and keeps.
pub(crate) const EXT_UI_MAX_IMAGES: usize = 1024;

/// Most over-limit requests answered with [`UiImageStatus::Limit`] per
/// epoch (their status events are reported once; later ones are dropped).
const EXT_UI_MAX_LIMIT_NOTICES: usize = 64;

/// Resolution status of one managed-overlay picture name. The numeric codes
/// are the wire values of the `ImageStatus` client event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiImageStatus {
    /// Not a plain local `.png`/`.webp` name (empty, too long, path syntax,
    /// other format or control/space characters).
    Invalid,
    /// Accepted and queued for the next local resolution pass.
    Pending,
    /// No local mod or installation asset answers the name.
    Missing,
    /// A local asset was found but could not be decoded or placed.
    Failed,
    /// The epoch's picture-name budget ([`EXT_UI_MAX_IMAGES`]) is used up.
    Limit,
    /// Decoded and placed on one of the cache's picture sheets; the node
    /// draws it.
    Ready,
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
        }
    }
}

/// Whether `name` is a generic local picture file name the overlay accepts:
/// 1..=[`EXT_UI_IMAGE_NAME_MAX`] ASCII bytes of letters, digits, `_`, `-`
/// and `.`, not starting with `.`, without `..`, ending in `.png` or
/// `.webp` (any case). No directory, device, stream or path syntax passes.
pub(crate) fn validate_picture_name(name: &str) -> bool {
    if name.is_empty() || name.len() > EXT_UI_IMAGE_NAME_MAX {
        return false;
    }
    if name.starts_with('.') || name.contains("..") || !is_picture_name(name) {
        return false;
    }
    name.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

#[derive(Clone, Debug)]
struct ImageEntry {
    name: String,
    status: UiImageStatus,
    /// Whether this epoch's `ImageStatus` event for the entry was delivered
    /// to the owning runtime.
    reported: bool,
}

/// The managed overlay's local picture cache. See the module docs.
#[derive(Default)]
pub(crate) struct ExtUiImages {
    pictures: UiPictures,
    entries: Vec<ImageEntry>,
    /// `entries` by ASCII-lower-case name.
    index: HashMap<String, usize>,
    /// Valid names waiting for the GPU loader (`UiPictures::ask`).
    pending: Vec<String>,
    /// Over-budget requests, already answered `Limit`, to report once.
    limit_notices: Vec<ImageEntry>,
}

impl ExtUiImages {
    /// Mutable access for the GPU loader closure (`UiPictures::ask`).
    #[cfg(test)]
    pub(crate) fn pictures_mut(&mut self) -> &mut UiPictures {
        &mut self.pictures
    }

    /// Sheet `sheet`'s GPU texture, once a picture was written on it.
    pub(crate) fn sheet(&self, sheet: u16) -> Option<&BatchTexture> {
        self.pictures.sheet(sheet)
    }

    /// Record that the overlay's `Art` text names `name`, returning its
    /// current status. A valid new name becomes [`UiImageStatus::Pending`]
    /// until the next [`Self::finish_pending`]; an already-known name keeps
    /// its status. The empty name (clearing the picture) is `Invalid` and is
    /// not recorded.
    pub(crate) fn request(&mut self, name: &str) -> UiImageStatus {
        if name.is_empty() {
            return UiImageStatus::Invalid;
        }
        let key = name.to_ascii_lowercase();
        if let Some(&at) = self.index.get(&key) {
            return self.entries[at].status;
        }
        if !validate_picture_name(name) {
            self.insert(name, key, UiImageStatus::Invalid);
            return UiImageStatus::Invalid;
        }
        if self.entries.len() >= EXT_UI_MAX_IMAGES {
            if self.limit_notices.len() < EXT_UI_MAX_LIMIT_NOTICES {
                self.limit_notices.push(ImageEntry {
                    name: name.to_owned(),
                    status: UiImageStatus::Limit,
                    reported: false,
                });
            }
            return UiImageStatus::Limit;
        }
        // A cache pre-seeded by tests (or by an earlier resolution) is ready
        // at once; otherwise the name waits for the GPU loader.
        let status = if self.pictures.picture(name).is_some() {
            UiImageStatus::Ready
        } else {
            UiImageStatus::Pending
        };
        self.insert(name, key, status);
        if status == UiImageStatus::Pending {
            self.pending.push(name.to_owned());
        }
        status
    }

    fn insert(&mut self, name: &str, key: String, status: UiImageStatus) {
        self.index.insert(key, self.entries.len());
        self.entries.push(ImageEntry {
            name: name.to_owned(),
            status,
            reported: false,
        });
    }

    /// Current status of `name`; `None` when this epoch never requested it.
    #[cfg(test)]
    pub(crate) fn status(&self, name: &str) -> Option<UiImageStatus> {
        if name.is_empty() {
            return None;
        }
        let key = name.to_ascii_lowercase();
        let at = *self.index.get(&key)?;
        Some(self.entries.get(at)?.status)
    }

    /// Where the ready picture `name` is drawn from, without regard to
    /// capitals; `None` unless it is [`UiImageStatus::Ready`].
    pub(crate) fn picture(&self, name: &str) -> Option<SheetPart> {
        if name.is_empty() {
            return None;
        }
        let at = *self.index.get(&name.to_ascii_lowercase())?;
        let entry = self.entries.get(at)?;
        (entry.status == UiImageStatus::Ready)
            .then(|| self.pictures.picture(&entry.name))
            .flatten()
    }

    /// Takes the valid names waiting for a GPU resolution pass.
    pub(crate) fn take_pending(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending)
    }

    /// Whether any valid name waits for the GPU loader.
    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Puts names a loader did not process back in the queue (no asset
    /// manager available yet: the next frame tries again).
    pub(crate) fn requeue_pending(&mut self, names: Vec<String>) {
        for name in names {
            let key = name.to_ascii_lowercase();
            if self
                .index
                .get(&key)
                .is_some_and(|&at| self.entries[at].status == UiImageStatus::Pending)
            {
                self.pending.push(name);
            }
        }
    }

    /// Classifies `names` after the loader ran: a picture now in the atlas
    /// is `Ready`; the rest become `Missing` or `Failed` from the lookup's
    /// recorded outcome.
    pub(crate) fn finish_pending(&mut self, names: &[String]) -> bool {
        let mut changed = false;
        for name in names {
            let key = name.to_ascii_lowercase();
            let Some(&at) = self.index.get(&key) else {
                continue;
            };
            let entry = &mut self.entries[at];
            if entry.status != UiImageStatus::Pending {
                continue;
            }
            entry.status = if self.pictures.picture(&entry.name).is_some() {
                UiImageStatus::Ready
            } else {
                match self.pictures.outcome(&entry.name) {
                    Some(PictureOutcome::Missing) => UiImageStatus::Missing,
                    _ => UiImageStatus::Failed,
                }
            };
            changed = true;
        }
        changed
    }

    /// Resolution statuses not yet reported for this epoch, as
    /// `(name_hash, status_code)` ordered by name; marks them reported. Call
    /// only when an owning runtime can receive events (`mailbox.owner()` is
    /// `Some`).
    pub(crate) fn take_unreported(&mut self) -> Vec<(u64, i32)> {
        let mut out = Vec::new();
        for entry in self.entries.iter_mut().chain(self.limit_notices.iter_mut()) {
            if !entry.reported && entry.status != UiImageStatus::Pending {
                entry.reported = true;
                out.push((ui_image_name_hash(&entry.name), entry.status.code()));
            }
        }
        self.limit_notices.retain(|entry| !entry.reported);
        out
    }

    /// Drops every name, pending request and atlas texture. The next overlay
    /// epoch starts from an empty cache; an old `UiImage` handle needs a new
    /// `Art` submission (and a new resolution pass) to draw again.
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
        for entry in &mut self.entries {
            if entry.status == UiImageStatus::Ready {
                entry.status = UiImageStatus::Pending;
                entry.reported = false;
                self.pending.push(entry.name.clone());
            }
        }
    }

    /// Runs the real GPU loader for `names` if a manager is available.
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
        self.pictures
            .ask(gpu, batch, assets, names.iter().cloned());
        true
    }
}

#[cfg(all(test, tests_app))]
mod tests {
    use super::*;
    use crate::render::sidebar_chrome::SidebarChromeEntry;
    use crate::util::ext_ui_wire::ui_image_name_hash;

    fn known(name: &str) -> UiPictures {
        let entry = SidebarChromeEntry {
            uv_origin: [0.0, 0.0],
            uv_size: [10.0 / 64.0, 8.0 / 64.0],
            pixel_size: [10.0, 8.0],
        };
        UiPictures::with_known(&[(name, SheetPart { sheet: 0, entry }, [None; 3])])
    }

    #[test]
    fn picture_names_are_plain_local_png_or_webp_file_names_only() {
        for ok in [
            "panel.png",
            "PANEL.PNG",
            "hud_icon-2.webp",
            "a.b.png",
            &format!("{}.png", "a".repeat(251)),
        ] {
            assert!(validate_picture_name(ok), "{ok} should be accepted");
        }
        for bad in [
            "",
            ".png",
            ".hidden.png",
            "a..b.png",
            "a/b.png",
            "a\\b.png",
            "C:panel.png",
            "\\\\server\\x.png",
            "a b.png",
            "pañel.png",
            "panel.apng",
            "panel.shp",
            "panel.pcx",
            "panel",
            "png",
            "panel.png ",
            "panel.png.exe",
            "a//b.png",
            "a\u{0}.png",
            &format!("{}.png", "a".repeat(252)),
        ] {
            assert!(!validate_picture_name(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn requests_track_pending_ready_invalid_and_clear_per_epoch() {
        let mut images = ExtUiImages::default();
        // Empty art is "no picture": invalid, not recorded.
        assert_eq!(images.request(""), UiImageStatus::Invalid);
        assert_eq!(images.status(""), None);
        // Bad names are invalid and never reach the GPU loader.
        assert_eq!(images.request("../secret.png"), UiImageStatus::Invalid);
        assert_eq!(
            images.status("../secret.png"),
            Some(UiImageStatus::Invalid)
        );
        assert_eq!(images.request("icon.shp"), UiImageStatus::Invalid);
        assert!(!images.has_pending());
        assert!(images.picture("icon.shp").is_none());

        // A valid unknown name is pending once, keyed without regard to case.
        assert_eq!(images.request("Panel.png"), UiImageStatus::Pending);
        assert_eq!(images.request("panel.PNG"), UiImageStatus::Pending);
        assert_eq!(images.take_pending(), vec!["Panel.png".to_owned()]);
        assert!(!images.has_pending());
        // A loader that did not run leaves names pending again.
        images.requeue_pending(vec!["Panel.png".to_owned()]);
        assert_eq!(images.status("PANEL.PNG"), Some(UiImageStatus::Pending));
        assert_eq!(images.take_pending(), vec!["Panel.png".to_owned()]);
        // With nothing in the atlas and no recorded reason the name failed.
        assert!(images.finish_pending(&["Panel.png".to_owned()]));
        assert_eq!(images.status("panel.png"), Some(UiImageStatus::Failed));
        assert!(!images.finish_pending(&["Panel.png".to_owned()]));
        assert!(images.picture("panel.png").is_none());

        // A pre-seeded atlas resolves immediately to Ready and exposes its part.
        let mut ready = ExtUiImages::default();
        *ready.pictures_mut() = known("panel.png");
        assert_eq!(ready.request("PANEL.PNG"), UiImageStatus::Ready);
        assert!(!ready.has_pending());
        let part = ready.picture("panel.png").expect("ready part");
        assert_eq!(part.entry.pixel_size, [10.0, 8.0]);
        assert!(ready.picture("other.png").is_none());

        // Terminal statuses are reported once per epoch, by normalized hash.
        let reported = ready.take_unreported();
        assert_eq!(
            reported,
            vec![(ui_image_name_hash("panel.png"), UI_IMAGE_STATUS_READY)]
        );
        assert!(ready.take_unreported().is_empty());
        // Clearing the epoch drops names and textures: the old handle must be
        // named again and starts Pending.
        ready.clear();
        assert_eq!(ready.status("panel.png"), None);
        assert!(ready.picture("panel.png").is_none());
        assert_eq!(ready.request("panel.png"), UiImageStatus::Pending);
    }

    #[test]
    fn status_codes_match_the_wire_values_and_hash_is_case_insensitive() {
        assert_eq!(UiImageStatus::Invalid.code(), 0);
        assert_eq!(UiImageStatus::Pending.code(), 1);
        assert_eq!(UiImageStatus::Missing.code(), 2);
        assert_eq!(UiImageStatus::Failed.code(), 3);
        assert_eq!(UiImageStatus::Limit.code(), 4);
        assert_eq!(UiImageStatus::Ready.code(), 5);
        assert_eq!(ui_image_name_hash("Panel.PNG"), ui_image_name_hash("panel.png"));
        assert_ne!(ui_image_name_hash("a.png"), ui_image_name_hash("b.png"));
        // FNV-1a 64-bit of "a" is a known vector.
        assert_eq!(ui_image_name_hash("a"), 0xaf63_dc4c_8601_ec8c);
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
        }
        assert_eq!(
            images.take_unreported(),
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
}
