//! Readback of a composed BGRA8 or linear FP16 frame, or a rectangle of the
//! R8 tactical A plane. FP16 frames are encoded as SDR BGRA8 for callers.
//!
//! This module never renders a replacement. The app gives it the actual
//! texture after the production draws have been encoded, and it adds one copy
//! into a CPU-mappable buffer. Readback is synchronous by design and is used
//! only by explicit captures, diagnostics and tests.

use thiserror::Error;

const BGRA8_BYTES_PER_PIXEL: u32 = 4;

#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
use std::path::PathBuf;
#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
use std::sync::{Mutex, OnceLock, PoisonError};

#[derive(Debug, Error)]
pub enum FrameReadbackError {
    #[cfg(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown"))]
    #[error("synchronous GPU capture is unavailable in the browser")]
    BrowserCaptureUnsupported,
    #[error("frame readback requires non-zero dimensions, got {width}x{height}")]
    EmptyExtent { width: u32, height: u32 },
    #[error("frame readback does not support {0:?} here")]
    UnsupportedFormat(wgpu::TextureFormat),
    #[error("frame readback row-size arithmetic overflowed for width {0}")]
    RowSizeOverflow(u32),
    #[error("frame readback buffer-size arithmetic overflowed for {width}x{height}")]
    BufferSizeOverflow { width: u32, height: u32 },
    #[error("frame readback map callback was dropped: {0}")]
    MapCallbackDropped(#[from] std::sync::mpsc::RecvError),
    #[error("frame readback mapped range failed: {0}")]
    MapRange(#[from] wgpu::MapRangeError),
    #[error("frame readback map failed: {0}")]
    MapFailed(#[from] wgpu::BufferAsyncError),
    #[error("frame readback device poll failed: {0}")]
    PollFailed(#[from] wgpu::PollError),
    #[error("mapped frame length {actual} is smaller than required padded length {required}")]
    ShortMappedBuffer { actual: usize, required: usize },
    #[error("frame readback returned {actual} bytes, expected {required} for {width}x{height} BGRA8")]
    PixelBufferSize {
        width: u32,
        height: u32,
        actual: usize,
        required: usize,
    },
    #[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
    #[error("frame capture I/O failed: {0}")]
    CaptureIo(#[from] std::io::Error),
}

/// One encoded texture-to-buffer copy awaiting queue submission and mapping.
pub struct PendingTextureReadback {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    tight_bytes_per_row: u32,
    padded_bytes_per_row: u32,
    /// The texture was RGBA, whose bytes are swapped to the BGRA the callers
    /// read (Android's surface is RGBA, the desktop's BGRA).
    swizzle_rgba: bool,
    linear_half: bool,
}

impl PendingTextureReadback {
    /// Encode a copy from the final production BGRA8 texture into a mappable
    /// buffer.
    ///
    /// The caller must submit `encoder` before calling [`Self::finish`].
    pub fn encode(
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) -> Result<Self, FrameReadbackError> {
        let linear_half = format == wgpu::TextureFormat::Rgba16Float;
        let swizzle_rgba = match format {
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => false,
            // Android configures the surface as RGBA; its red and blue bytes
            // are swapped below so every caller keeps reading BGRA.
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => true,
            wgpu::TextureFormat::Rgba16Float => false,
            other => return Err(FrameReadbackError::UnsupportedFormat(other)),
        };
        Self::encode_rect(
            device,
            encoder,
            texture,
            [0, 0],
            [width, height],
            if linear_half {
                8
            } else {
                BGRA8_BYTES_PER_PIXEL
            },
            swizzle_rgba,
            linear_half,
        )
    }

    /// Encode a copy of one rectangle of a one-byte-per-texel texture, such
    /// as the tactical A plane. The same submission rule applies.
    pub fn encode_r8(
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        origin: [u32; 2],
        size: [u32; 2],
    ) -> Result<Self, FrameReadbackError> {
        if texture.format().block_copy_size(None) != Some(1) {
            return Err(FrameReadbackError::UnsupportedFormat(texture.format()));
        }
        Self::encode_rect(device, encoder, texture, origin, size, 1, false, false)
    }

    fn encode_rect(
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        origin: [u32; 2],
        [width, height]: [u32; 2],
        bytes_per_texel: u32,
        swizzle_rgba: bool,
        linear_half: bool,
    ) -> Result<Self, FrameReadbackError> {
        if width == 0 || height == 0 {
            return Err(FrameReadbackError::EmptyExtent { width, height });
        }
        let tight_bytes_per_row = width
            .checked_mul(bytes_per_texel)
            .ok_or(FrameReadbackError::RowSizeOverflow(width))?;
        let padded_bytes_per_row =
            align_up(tight_bytes_per_row, wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                .ok_or(FrameReadbackError::RowSizeOverflow(width))?;
        let buffer_size = u64::from(padded_bytes_per_row)
            .checked_mul(u64::from(height))
            .ok_or(FrameReadbackError::BufferSizeOverflow { width, height })?;

        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Texture Readback"),
            size: buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: origin[0],
                    y: origin[1],
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        Ok(Self {
            buffer,
            width,
            height,
            tight_bytes_per_row,
            padded_bytes_per_row,
            swizzle_rgba,
            linear_half,
        })
    }

    /// Wait for the submitted copy, remove GPU row padding, and return tight
    /// top-left texels.
    pub fn finish(
        self,
        device: &wgpu::Device,
        submission_index: wgpu::SubmissionIndex,
        timeout: std::time::Duration,
    ) -> Result<Vec<u8>, FrameReadbackError> {
        #[cfg(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown"))]
        {
            let _ = (device, submission_index, timeout);
            Err(FrameReadbackError::BrowserCaptureUnsupported)
        }
        #[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
        {
            let slice = self.buffer.slice(..);
            let (tx, rx) = std::sync::mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
            device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission_index),
                timeout: Some(timeout),
            })?;
            rx.recv()??;

            let mapped = slice.get_mapped_range()?;
            let mut tight = strip_row_padding(
                &mapped,
                self.width,
                self.height,
                self.tight_bytes_per_row,
                self.padded_bytes_per_row,
            )?;
            drop(mapped);
            self.buffer.unmap();
            if self.linear_half {
                let mut bgra = Vec::with_capacity(tight.len() / 2);
                for texel in tight.chunks_exact(8) {
                    let channel = |i: usize| {
                        half::f16::from_bits(u16::from_le_bytes([texel[2 * i], texel[2 * i + 1]]))
                            .to_f32()
                            .clamp(0.0, 1.0)
                    };
                    let encode = |c: f32| {
                        let srgb = if c <= 0.0031308 {
                            c * 12.92
                        } else {
                            1.055 * c.powf(1.0 / 2.4) - 0.055
                        };
                        (srgb * 255.0).round() as u8
                    };
                    bgra.extend([
                        encode(channel(2)),
                        encode(channel(1)),
                        encode(channel(0)),
                        (channel(3) * 255.0).round() as u8,
                    ]);
                }
                return Ok(bgra);
            }
            if self.swizzle_rgba {
                for texel in tight.chunks_exact_mut(4) {
                    texel.swap(0, 2);
                }
            }
            Ok(tight)
        }
    }
}

// ---------------------------------------------------------------- UI pixel capture
//
// Test-only, opt-in capture of the real presented swapchain texture. Set
// `VERA20K_UI_CAPTURE_DIR` to an output directory and
// `VERA20K_UI_CAPTURE_FRAMES` to one or more comma-separated simulation
// `binary_frame` numbers (the same counter the `-SPAWN` UI probe uses); the
// first rendered pass at or after each pending target copies the finished
// swapchain image, after every draw pass (including the optional colour-vision
// correction) and before present, into a mapped buffer and writes it as a
// binary PPM (P6, 8-bit RGB, top-down rows). With both variables unset this
// adds no GPU work and writes no files.
//
// The bytes are whatever the GPU stored in the swapchain: a `Bgra8UnormSrgb`
// surface yields sRGB-encoded values, which are written unchanged into the PPM
// (viewers treat P6 as display-referred). Alpha is dropped, as the Windows
// desktop compositor ignores swapchain alpha for an ordinary window.

/// Parsed opt-in capture request. Unset environment means no plan at all.
#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
struct UiCapturePlan {
    directory: PathBuf,
    /// Not-yet-captured targets, ascending and unique.
    pending: Mutex<Vec<u32>>,
}

#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
impl UiCapturePlan {
    fn from_env() -> Option<Self> {
        let directory = std::env::var_os("VERA20K_UI_CAPTURE_DIR")?;
        if directory.is_empty() {
            return None;
        }
        let raw = std::env::var("VERA20K_UI_CAPTURE_FRAMES").unwrap_or_default();
        let mut pending: Vec<u32> = raw
            .split(',')
            .filter_map(|token| token.trim().parse::<u32>().ok())
            .collect();
        pending.sort_unstable();
        pending.dedup();
        if pending.is_empty() {
            log::warn!(
                target: "oreo_ui_capture",
                "VERA20K_UI_CAPTURE_DIR is set but VERA20K_UI_CAPTURE_FRAMES has no frame number; capture disabled"
            );
            return None;
        }
        Some(Self {
            directory: PathBuf::from(directory),
            pending: Mutex::new(pending),
        })
    }

    fn plan() -> Option<&'static Self> {
        static PLAN: OnceLock<Option<UiCapturePlan>> = OnceLock::new();
        PLAN.get_or_init(UiCapturePlan::from_env).as_ref()
    }

    /// Claim the earliest pending target at or before `frame`, so at most one
    /// frame is copied per rendered pass.
    fn take_due(&self, frame: u32) -> Option<u32> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.first().is_some_and(|&target| target <= frame) {
            Some(pending.remove(0))
        } else {
            None
        }
    }
}

/// A captured frame's copy already encoded into the frame's command encoder.
#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
pub(crate) struct PendingUiFrameCapture {
    readback: PendingTextureReadback,
    directory: PathBuf,
    target_frame: u32,
    observed_frame: u32,
}

/// Receipt for one PPM written from the real swapchain texture.
#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
pub(crate) struct UiCaptureReceipt {
    pub(crate) path: PathBuf,
    pub(crate) target_frame: u32,
    pub(crate) observed_frame: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bytes: u64,
}

/// Test-only capture hook, called by the frame loop immediately before the
/// final swapchain image is handed to the driver. Returns `None` without
/// encoding anything unless `VERA20K_UI_CAPTURE_DIR` names a directory and
/// `observed_frame` reaches a pending `VERA20K_UI_CAPTURE_FRAMES` target.
#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn encode_ui_frame_capture(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    texture: &wgpu::Texture,
    format: wgpu::TextureFormat,
    observed_frame: Option<u32>,
) -> Result<Option<PendingUiFrameCapture>, FrameReadbackError> {
    let Some(plan) = UiCapturePlan::plan() else {
        return Ok(None);
    };
    let Some(observed_frame) = observed_frame else {
        return Ok(None);
    };
    let Some(target_frame) = plan.take_due(observed_frame) else {
        return Ok(None);
    };
    let readback = PendingTextureReadback::encode(
        device,
        encoder,
        texture,
        format,
        texture.width(),
        texture.height(),
    )?;
    Ok(Some(PendingUiFrameCapture {
        readback,
        directory: plan.directory.clone(),
        target_frame,
        observed_frame,
    }))
}

#[cfg(not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")))]
impl PendingUiFrameCapture {
    /// Wait for the handed-off frame's GPU work, map its readback copy and
    /// write the binary PPM. Call only after submitting the encoded buffer.
    pub(crate) fn finish(
        self,
        device: &wgpu::Device,
        submission_index: wgpu::SubmissionIndex,
        timeout: std::time::Duration,
    ) -> Result<UiCaptureReceipt, FrameReadbackError> {
        let Self {
            readback,
            directory,
            target_frame,
            observed_frame,
        } = self;
        let (width, height) = (readback.width, readback.height);
        let pixels = readback.finish(device, submission_index, timeout)?;
        let ppm = bgra8_to_ppm(width, height, &pixels)?;
        std::fs::create_dir_all(&directory)?;
        let path = directory.join(format!("ui_capture_t{target_frame}_f{observed_frame}.ppm"));
        std::fs::write(&path, &ppm)?;
        Ok(UiCaptureReceipt {
            path,
            target_frame,
            observed_frame,
            width,
            height,
            bytes: ppm.len() as u64,
        })
    }
}

/// Encode tightly packed top-down BGRA8 texels as a binary PPM (P6, maxval
/// 255): red and blue are swapped into RGB order and alpha is dropped.
#[cfg(any(test, not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown"))))]
fn bgra8_to_ppm(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, FrameReadbackError> {
    if width == 0 || height == 0 {
        return Err(FrameReadbackError::EmptyExtent { width, height });
    }
    let required = usize::try_from(
        u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(u64::from(BGRA8_BYTES_PER_PIXEL)))
            .ok_or(FrameReadbackError::BufferSizeOverflow { width, height })?,
    )
    .map_err(|_| FrameReadbackError::BufferSizeOverflow { width, height })?;
    if bgra.len() != required {
        return Err(FrameReadbackError::PixelBufferSize {
            width,
            height,
            actual: bgra.len(),
            required,
        });
    }
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    ppm.reserve(required / 4 * 3);
    for texel in bgra.chunks_exact(4) {
        ppm.extend_from_slice(&[texel[2], texel[1], texel[0]]);
    }
    Ok(ppm)
}

fn align_up(value: u32, alignment: u32) -> Option<u32> {
    debug_assert!(alignment.is_power_of_two());
    value
        .checked_add(alignment - 1)
        .map(|sum| sum & !(alignment - 1))
}

fn strip_row_padding(
    mapped: &[u8],
    width: u32,
    height: u32,
    tight_bytes_per_row: u32,
    padded_bytes_per_row: u32,
) -> Result<Vec<u8>, FrameReadbackError> {
    let required = usize::try_from(
        u64::from(padded_bytes_per_row)
            .checked_mul(u64::from(height))
            .ok_or(FrameReadbackError::BufferSizeOverflow { width, height })?,
    )
    .map_err(|_| FrameReadbackError::BufferSizeOverflow { width, height })?;
    if mapped.len() < required {
        return Err(FrameReadbackError::ShortMappedBuffer {
            actual: mapped.len(),
            required,
        });
    }

    let tight_len = usize::try_from(
        u64::from(tight_bytes_per_row)
            .checked_mul(u64::from(height))
            .ok_or(FrameReadbackError::BufferSizeOverflow { width, height })?,
    )
    .map_err(|_| FrameReadbackError::BufferSizeOverflow { width, height })?;
    let tight_row = tight_bytes_per_row as usize;
    let padded_row = padded_bytes_per_row as usize;
    let mut out = Vec::with_capacity(tight_len);
    for row in 0..height as usize {
        let start = row * padded_row;
        out.extend_from_slice(&mapped[start..start + tight_row]);
    }
    Ok(out)
}

#[cfg(all(test, tests_render_a_r))]
mod tests {
    use super::*;

    #[test]
    fn padding_between_rows_is_discarded() {
        let mut mapped = vec![0xEE; 16];
        mapped[0..4].copy_from_slice(&[1, 2, 3, 4]);
        mapped[8..12].copy_from_slice(&[5, 6, 7, 8]);
        let tight = strip_row_padding(&mapped, 1, 2, 4, 8).expect("tight rows");
        assert_eq!(tight, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn short_mapping_fails_closed() {
        let err = strip_row_padding(&[0; 7], 1, 2, 4, 4).expect_err("must reject");
        assert!(matches!(
            err,
            FrameReadbackError::ShortMappedBuffer {
                actual: 7,
                required: 8
            }
        ));
    }

    #[test]
    fn ppm_swaps_bgra_to_rgb_and_drops_alpha() {
        let ppm = bgra8_to_ppm(2, 1, &[1, 2, 3, 4, 5, 6, 7, 8]).expect("valid BGRA8");
        assert_eq!(&ppm[..11], b"P6\n2 1\n255\n");
        assert_eq!(&ppm[11..], &[3, 2, 1, 7, 6, 5]);
    }

    #[test]
    fn ppm_rejects_mismatched_buffer_length() {
        let err = bgra8_to_ppm(2, 2, &[0; 12]).expect_err("short buffer must fail");
        assert!(matches!(
            err,
            FrameReadbackError::PixelBufferSize {
                width: 2,
                height: 2,
                actual: 12,
                required: 16
            }
        ));
    }
}
