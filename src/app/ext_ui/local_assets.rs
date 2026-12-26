//! Generic local game-format asset decoding for the managed overlay (C4).
//!
//! The managed overlay names a typed local asset through the VUI1 `Art` text
//! ([`crate::util::ext_ui_wire::parse_image_spec`]). PNG/APNG and WebP names
//! stay on the interface picture path (`render::ui_pictures`); this module
//! decodes the game formats with the engine's existing parsers and local
//! asset lookup:
//!
//! * `.pcx` — an 8-bit indexed PCX (`assets::pcx_file::PcxFile`) decoded with
//!   its embedded palette, or a 3-plane direct-RGB PCX; RGB(255,0,255)
//!   becomes transparent. Indexed pixels are keyed in the active packed
//!   surface domain exactly as the sidebar's native PCX cameo blit does
//!   (`render::native_surface_format`); direct RGB is keyed on its exact
//!   bytes. No external palette is applied to PCX.
//! * `.shp` — an SHP(TS) sprite (`assets::shp_file::ShpFile`). The selected
//!   frame (`frame=N`, zero-based, default 0) is coloured through a local
//!   `.pal` asset (`pal=NAME.pal`, default `cameo.pal`) and composited onto
//!   the file's full `width x height` canvas at its `frame_x/frame_y`
//!   offset; palette index 0 is transparent, every other index opaque. This
//!   is the same frame/palette conversion the sidebar cameo atlas uses, for
//!   any local SHP and any local palette (the generic recolour path).
//!
//! Lookup is local only: the active mod's files first, then the
//! installation's (`render::shell_ui_style_assets::ui_art_candidates`). No
//! pack path is opened, nothing is scanned from disk, and nothing here
//! reaches the simulation, its hash, saves or replays.

use crate::assets::asset_manager::AssetManager;
use crate::assets::pal_file::Palette;
use crate::render::shell_ui_style_assets::{decode_ui_pcx, decode_ui_shp, ui_art_candidates};
use crate::render::ui_pictures::{DecodedPicture, PictureOutcome};
use crate::util::ext_ui_wire::{UiImageFormat, UiImageSpec};

/// A decoded game-format local asset ready for the shared picture atlas.
pub(crate) struct DecodedLocalAsset {
    pub(crate) picture: DecodedPicture,
    /// Total frames in the source asset (SHP: every frame in the file; PCX: 1).
    pub(crate) frames: u32,
}

/// Decodes one typed local asset spec whose format is PCX/SHP. A missing
/// asset file is [`PictureOutcome::Missing`]; an asset that was found but is
/// undecodable, too large, out of frames or missing its palette is
/// [`PictureOutcome::Failed`]. Never panics on untrusted bytes (the parsers
/// refuse bad input) and never allocates past the decoders' bounds.
pub(crate) fn decode_local_asset(
    assets: &AssetManager,
    spec: &UiImageSpec,
) -> Result<DecodedLocalAsset, PictureOutcome> {
    match spec.format {
        UiImageFormat::Pcx => decode_pcx(assets, spec),
        UiImageFormat::Shp => decode_shp(assets, spec),
        UiImageFormat::Png | UiImageFormat::Webp | UiImageFormat::Unsupported => {
            Err(PictureOutcome::Failed)
        }
    }
}

fn decode_pcx(assets: &AssetManager, spec: &UiImageSpec) -> Result<DecodedLocalAsset, PictureOutcome> {
    let Some(asset) = ui_art_candidates(assets, &spec.file).next() else {
        return Err(PictureOutcome::Missing);
    };
    let pcx = decode_ui_pcx(asset.bytes).map_err(|error| {
        log::warn!(
            "local asset {}: PCX from {} cannot be decoded: {error}",
            spec.canonical,
            asset.source
        );
        PictureOutcome::Failed
    })?;
    let width = u32::from(pcx.width);
    let height = u32::from(pcx.height);
    if width == 0 || height == 0 {
        log::warn!("local asset {}: PCX from {} has zero size", spec.canonical, asset.source);
        return Err(PictureOutcome::Failed);
    }
    let mut rgba = pcx.to_rgba(None);
    if pcx.is_indexed() {
        // Native PCX blits key magenta in the packed surface word domain;
        // indexed palette entries that quantise to that word are transparent.
        crate::render::native_surface_format::ACTIVE_RETAIL_RGB565_PRESENTATION
            .apply_packed_color_key_rgba8(&mut rgba, [255, 0, 255]);
    } else {
        // Direct RGB preview PCX: exact magenta key on the 8-bit components.
        for pixel in rgba.as_chunks_mut::<4>().0 {
            if [pixel[0], pixel[1], pixel[2]] == [255, 0, 255] {
                pixel[3] = 0;
            }
        }
    }
    log::debug!(
        "local asset {}: PCX {width}x{height} ({}) resolved from {}",
        spec.canonical,
        if pcx.is_indexed() { "indexed" } else { "direct-rgb" },
        asset.source
    );
    Ok(DecodedLocalAsset {
        picture: DecodedPicture {
            width,
            height,
            rgba,
        },
        frames: 1,
    })
}

fn decode_shp(assets: &AssetManager, spec: &UiImageSpec) -> Result<DecodedLocalAsset, PictureOutcome> {
    let Some(asset) = ui_art_candidates(assets, &spec.file).next() else {
        return Err(PictureOutcome::Missing);
    };
    let shp = decode_ui_shp(asset.bytes).map_err(|error| {
        log::warn!(
            "local asset {}: SHP from {} cannot be decoded: {error}",
            spec.canonical,
            asset.source
        );
        PictureOutcome::Failed
    })?;
    let frames = u32::from(u16::try_from(shp.frames.len()).unwrap_or(u16::MAX));
    let Some(frame) = shp.frames.get(spec.frame as usize) else {
        log::warn!(
            "local asset {}: SHP from {} has {frames} frame(s); frame {} does not exist",
            spec.canonical,
            asset.source,
            spec.frame
        );
        return Err(PictureOutcome::Failed);
    };
    let Some(palette_asset) = ui_art_candidates(assets, &spec.palette).next() else {
        log::warn!(
            "local asset {}: palette {} for SHP {} is not a local asset",
            spec.canonical,
            spec.palette,
            spec.file
        );
        return Err(PictureOutcome::Failed);
    };
    let palette = Palette::from_bytes(palette_asset.bytes).map_err(|error| {
        log::warn!(
            "local asset {}: palette {} cannot be decoded: {error}",
            spec.canonical,
            spec.palette
        );
        PictureOutcome::Failed
    })?;
    let frame_rgba = shp.frame_to_rgba(spec.frame as usize, &palette).map_err(|error| {
        log::warn!(
            "local asset {}: SHP frame {} cannot be coloured: {error}",
            spec.canonical,
            spec.frame
        );
        PictureOutcome::Failed
    })?;
    let full_width = u32::from(shp.width);
    let full_height = u32::from(shp.height);
    if full_width == 0 || full_height == 0 {
        log::warn!(
            "local asset {}: SHP from {} has a zero-sized canvas",
            spec.canonical,
            asset.source
        );
        return Err(PictureOutcome::Failed);
    }
    let mut rgba = vec![0u8; full_width as usize * full_height as usize * 4];
    crate::render::sidebar_cameo_atlas::blit_frame_into_full_bounds(
        &mut rgba,
        full_width,
        full_height,
        frame,
        &frame_rgba,
        4,
    );
    log::debug!(
        "local asset {}: SHP frame {} of {frames} on {full_width}x{full_height} with palette {} resolved from {}",
        spec.canonical,
        spec.frame,
        spec.palette,
        asset.source
    );
    Ok(DecodedLocalAsset {
        picture: DecodedPicture {
            width: full_width,
            height: full_height,
            rgba,
        },
        frames,
    })
}
