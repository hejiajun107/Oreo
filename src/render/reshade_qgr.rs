//! The two QGR stages that need resources beyond the battlefield color.

mod beams;
mod surfaces;
pub(crate) use surfaces::SurfaceDraw;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::batch::{CameraUniform, SpriteInstance};
use super::gpu::GpuContext;
use super::reshade::{Quad, Tuning, create_pipeline, custom_quad, pixel_corner, quad_buffer};
use super::sprite_atlas::SpriteAtlas;
use crate::rules::ini_parser::IniFile;

const BLOOM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

#[derive(Clone, Copy)]
pub(crate) struct Emission {
    strength: u8,
    filter: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum EmissionPage {
    Indexed(usize),
    VisibleModels,
}

pub(crate) struct Emitter {
    beam: Option<beams::Segment>,
    page: Option<EmissionPage>,
    quad: Quad,
}

impl Emitter {
    pub(crate) fn occluder(
        page: Option<usize>,
        sprite: &SpriteInstance,
        camera: CameraUniform,
    ) -> Self {
        let source = page.map_or(EmissionPage::VisibleModels, EmissionPage::Indexed);
        let mut mask = Self::sprite(source, sprite, camera, Emission { strength: 0, filter: 0 });
        mask.quad.params[2] = if page.is_some() { 1. } else { 2. };
        mask
    }

    pub(crate) fn new(
        page: usize,
        sprite: &SpriteInstance,
        camera: CameraUniform,
        emission: Emission,
    ) -> Self {
        Self::sprite(EmissionPage::Indexed(page), sprite, camera, emission)
    }

    fn sprite(
        page: EmissionPage,
        sprite: &SpriteInstance,
        camera: CameraUniform,
        emission: Emission,
    ) -> Self {
        let [x, y] = sprite.position;
        let [cx, cy] = camera.camera_pos;
        Self {
            beam: None,
            page: Some(page),
            quad: Quad {
                bounds: [
                    pixel_corner(x, cx, camera.zoom),
                    pixel_corner(y, cy, camera.zoom),
                    sprite.size[0] * camera.zoom,
                    sprite.size[1] * camera.zoom,
                ],
                args: [
                    sprite.uv_origin[0],
                    sprite.uv_origin[1],
                    sprite.uv_size[0],
                    sprite.uv_size[1],
                ],
                params: [emission.strength.into(), emission.filter.into(), 0.0, 0.0],
            },
        }
    }
}

impl Emission {
    pub(crate) const FIRE: Self = Self {
        strength: 112,
        filter: 8,
    };

    // Animation families only. Art aliases are checked separately, so a mod can
    // reuse a stock effect under another name. Never classify by brightness alone.
    fn stock(name: &str) -> Option<Self> {
        let strength = match name {
            "NATSLA_B" | "NATSLA_BD" | "GAPRIS_A" | "GAPRIS_AD" => 106,
            "NATSLA_A" | "NATSLA_AD" | "GAPRIS_B" | "GAPRIS_BD" | "YAPSYT_A" | "YAPSYT_AD"
            | "YAPSYT_B" | "YAPSYT_BD" => 56,
            "ELECTRO" | "UCELEC" | "TSTIMPCT" | "KTSTLEXP" | "EMP_FX01" | "PULSBALL"
            | "DISKRAY" | "IONBEAM" | "CHRONOBM" | "UCFLASH" | "UCINIT" | "UCCONS" | "GUNFIRE"
            | "PIFF" | "PIFFPIFF" | "GCMUZZLE" | "VTMUZZLE" | "INITFIRE" => 135,
            "YURIDIE" | "NUKEDIE" | "VIRUSD" | "GENDEATH" | "RING" | "RING1" | "FORCSHLD"
            | "IRONFX" | "IRONBLST" | "FSAIR" | "FSGRND" | "FSIDLE" | "MINDANIM" | "MINDANIMR"
            | "YURICNTL" | "PDFXLOC" | "PDFXCLD" | "NUKEANIM" | "NUKEBALL" | "NUKETO"
            | "MININUKE" | "V3TAKOFF" | "FLAMEGUY" | "METSTRAL" | "METLTRAL" | "TWNK1" => 82,
            "CRIVEXP" | "CRIVEXP2" | "APOCEXP" | "VTEXPLOD" | "DEMTEXP" | "DROPEXP" | "PODRING" => {
                100
            }
            _ if [
                "TWLT",
                "S_BANG",
                "S_CLSN",
                "S_BRNL",
                "S_TUMU",
                "EXPLO",
                "BRRLEXP",
                "FIRE0",
                "BURN-",
                "FLAME",
                "H2O_EXP",
                "MGUN-",
                "WCLBOLT",
                "PULSEFX",
                "TWINKLE",
                "WARP",
                "CHRONO",
                "SPARK",
                "MUZZLE",
                "LIGHTNING",
                "PLASMA",
                "EBOLT",
                "TESLABOLT",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix)) =>
            {
                104
            }
            "FIRE" | "FIRE1" | "FIRE2" | "FIRE3" | "FIRE4" => 112,
            _ => return None,
        };
        let filter =
            if name.starts_with("WCLBOLT") || matches!(name, "ELECTRO" | "UCELEC" | "TSTIMPCT") {
                7
            } else if name.starts_with("FIRE")
                || name.starts_with("BURN-")
                || name.starts_with("TWLT")
                || name.starts_with("S_B")
                || name.starts_with("EXPLO")
                || name.starts_with("FLAME")
            {
                8
            } else {
                0
            };
        Some(Self { strength, filter })
    }
}

impl Emitter {
    pub(crate) fn segment(a: [f32; 2], b: [f32; 2], rgb: [u8; 3], radius: f32, power: f32) -> Self {
        let [r, g, blue] = rgb.map(|c| (c as f32 / 255.).powi(2) * power);
        Self {
            beam: None,
            page: None,
            quad: Quad {
                bounds: [
                    a[0].min(b[0]) - radius,
                    a[1].min(b[1]) - radius,
                    (a[0] - b[0]).abs() + 2. * radius,
                    (a[1] - b[1]).abs() + 2. * radius,
                ],
                args: [a[0], a[1], b[0], b[1]],
                params: [r, g, blue, radius],
            },
        }
    }

    pub(crate) fn masked(mut self, mask: Option<&super::impact::ImpactMask>, zoom: f32) -> Option<Self> {
        if let Some(mask) = mask {
            let weight = mask.trim(&mut self.quad.args, zoom);
            if weight <= 0. { return None; }
            for c in &mut self.quad.params[..3] { *c *= weight; }
        }
        Some(self)
    }

    pub(crate) fn line(line: &super::surface_line::SurfaceLine, zoom: f32) -> Option<Self> {
        use super::surface_line::SurfaceLineBlend;
        let rgb = match line.blend {
            SurfaceLineBlend::Replace(word) => {
                super::native_surface_format::RGB565.unpack_rgb8(word)
            }
            SurfaceLineBlend::AddAtPixel(rgb) | SurfaceLineBlend::Add(rgb) => rgb,
            _ => return None,
        };
        let project = |p: [i32; 2]| p.map(|v| (v as f32 + 0.5) * zoom);
        Some(Self::segment(
            project(line.from),
            project(line.to),
            rgb,
            (3.2 * zoom).max(2.),
            1.25,
        ))
    }

    pub(crate) fn laser(draw: super::laser::LaserDraw, camera: CameraUniform) -> Option<Self> {
        let quad = super::reshade::laser_quad(draw, camera)?;
        let [x, y, u, v] = quad.args;
        Some(Self::segment(
            [x, y],
            [u, v],
            draw.color.inner(),
            quad.params[0] * 0.72,
            quad.params[1] * 1.5,
        ).spatial(
            Some([draw.from.z, draw.to.z].map(crate::util::native_x87::adjust_for_z_standard)),
            draw.beam_light,
            camera.zoom,
        ))
    }
}

struct Cloud {
    pipeline: wgpu::RenderPipeline,
    source: wgpu::BindGroup,
}

struct BloomTargets {
    beams: wgpu::Texture,
    raw: wgpu::TextureView,
    normals: wgpu::TextureView,
    extent: wgpu::Extent3d,
    extracted: wgpu::TextureView,
    horizontal: wgpu::TextureView,
    spill_x: wgpu::TextureView,
    spill: wgpu::TextureView,
}

struct Bloom {
    surfaces: surfaces::Surfaces,
    art: HashMap<String, Emission>,
    extract: wgpu::RenderPipeline,
    beam: wgpu::RenderPipeline,
    spill_x: wgpu::RenderPipeline,
    spill_y: wgpu::RenderPipeline,
    compose_layout: wgpu::BindGroupLayout,
    horizontal: wgpu::RenderPipeline,
    vertical: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    targets: RefCell<Option<BloomTargets>>,
}

pub(super) struct QgrEffects {
    aux_layout: wgpu::BindGroupLayout,
    atlas_layout: wgpu::BindGroupLayout,
    repeat: wgpu::Sampler,
    cloud: Option<Cloud>,
    bloom: Option<Bloom>,
}

fn path_flag(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

impl QgrEffects {
    pub(super) fn cloud_requested() -> bool {
        path_flag("VERA20K_QGR_CLOUD").is_some()
    }

    pub(super) fn load(
        gpu: &GpuContext,
        frame_layout: &wgpu::BindGroupLayout,
        vertex: &wgpu::ShaderModule,
        local_cloud: Option<&Path>,
        batch: &super::batch::BatchRenderer,
        live_layout: &wgpu::BindGroupLayout,
    ) -> Option<Self> {
        let device = gpu.device();
        let texture_binding = |binding, sample_type| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let aux_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("QGR effect texture"),
            entries: &[
                texture_binding(0, wgpu::TextureSampleType::Float { filterable: true }),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let atlas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("QGR emission SHP index page"),
            entries: &[texture_binding(2, wgpu::TextureSampleType::Uint)],
        });
        let make_layout = |second: &wgpu::BindGroupLayout| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("QGR battlefield effect"),
                bind_group_layouts: &[Some(frame_layout), Some(second)],
                immediate_size: 0,
            })
        };
        let aux_pipeline = make_layout(&aux_layout);
        let atlas_pipeline = make_layout(&atlas_layout);
        let pipeline = |layout: &wgpu::PipelineLayout, format, entry| {
            create_pipeline(
                device,
                format,
                layout,
                vertex,
                include_str!("reshade_qgr.wgsl"),
                entry,
            )
        };
        let mut effects = Self {
            aux_layout,
            atlas_layout,
            repeat: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("QGR repeat"),
                address_mode_u: wgpu::AddressMode::Repeat,
                address_mode_v: wgpu::AddressMode::Repeat,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            cloud: None,
            bloom: None,
        };
        let cloud_override = path_flag("VERA20K_QGR_CLOUD");
        if let Some(path) = cloud_override.as_deref().or(local_cloud) {
            let load = || -> Result<Cloud> {
                let image = image::open(path)
                    .context("decode QGR cloud image")?
                    .into_rgba8();
                let size = wgpu::Extent3d {
                    width: image.width(),
                    height: image.height(),
                    depth_or_array_layers: 1,
                };
                let max = device.limits().max_texture_dimension_2d;
                anyhow::ensure!(
                    size.width != 0 && size.height != 0 && size.width <= max && size.height <= max,
                    "cloud image exceeds the texture limits"
                );
                let texture = texture(
                    device,
                    "QGR cloud map",
                    size,
                    wgpu::TextureFormat::Rgba8Unorm,
                    wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                );
                gpu.queue().write_texture(
                    texture.as_image_copy(),
                    &image,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(size.width * 4),
                        rows_per_image: Some(size.height),
                    },
                    size,
                );
                Ok(Cloud {
                    pipeline: pipeline(&aux_pipeline, gpu.surface_format(), "CloudMapMag")?,
                    source: effects.aux_group(device, &texture.create_view(&Default::default())),
                })
            };
            effects.cloud = loaded("CloudMapMag", path, load());
        }
        {
            let path = path_flag("VERA20K_QGR_BLOOM_ART");
            let load = || -> Result<Bloom> {
                let mut art = HashMap::new();
                if let Some(path) = &path {
                    match std::fs::read(path)
                        .map_err(anyhow::Error::from)
                        .and_then(|bytes| Ok(IniFile::from_bytes(&bytes)?))
                    {
                        Ok(ini) => {
                            for name in ini.section_names() {
                                let Some(section) = ini.section(name) else {
                                    continue;
                                };
                                if section.read_string("FXLightEnable", "", 16).is_empty() {
                                    continue;
                                }
                                let strength = if section.read_bool("FXLightEnable", false) {
                                    section.read_int("FXLightMaskValue", 94).clamp(0, 255) as u8
                                } else {
                                    0
                                };
                                let filter = match section.read_int("FXLightMaskValueHigh", 0) {
                                    x @ 0..=6 => x as u8,
                                    _ => 0,
                                };
                                art.insert(
                                    name.to_ascii_uppercase(),
                                    Emission { strength, filter },
                                );
                            }
                        }
                        Err(err) => {
                            log::warn!("Using built-in animation glow, {}: {err:#}", path.display())
                        }
                    }
                }
                let float = wgpu::TextureSampleType::Float { filterable: true };
                let compose_layout =
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("Animation glow and building spill"),
                        entries: &[
                            texture_binding(0, float),
                            texture_binding(1, float),
                            texture_binding(2, wgpu::TextureSampleType::Uint),
                            texture_binding(3, wgpu::TextureSampleType::Float { filterable: false }),
                        ],
                    });
                let compose = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("Animation lighting"),
                    bind_group_layouts: &[
                        Some(frame_layout),
                        Some(&compose_layout),
                        Some(batch.camera_bind_group_layout()),
                        Some(live_layout),
                    ],
                    immediate_size: 0,
                });
                let beam_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("Beam glow"),
                    bind_group_layouts: &[Some(frame_layout)],
                    immediate_size: 0,
                });
                Ok(Bloom {
                    art,
                    surfaces: surfaces::Surfaces::new(device, batch),
                    extract: pipeline(&atlas_pipeline, BLOOM_FORMAT, "IndexedEmit")?,
                    horizontal: pipeline(&aux_pipeline, BLOOM_FORMAT, "BloomHorizontal")?,
                    vertical: pipeline(&aux_pipeline, BLOOM_FORMAT, "BloomVertical")?,
                    beam: pipeline(&beam_layout, BLOOM_FORMAT, "BeamEmit")?,
                    spill_x: pipeline(&aux_pipeline, BLOOM_FORMAT, "SpillHorizontal")?,
                    spill_y: pipeline(&aux_pipeline, BLOOM_FORMAT, "SpillVertical")?,
                    composite: create_pipeline(
                        device,
                        gpu.surface_format(),
                        &compose,
                        vertex,
                        concat!(
                            include_str!("reshade_filter.wgsl"),
                            "\n",
                            include_str!("animation_spill.wgsl")
                        ),
                        "IndexedNeoBloom",
                    )?,
                    compose_layout,
                    targets: RefCell::new(None),
                })
            };
            effects.bloom = loaded(
                "IndexedNeoBloom",
                path.as_deref().unwrap_or(Path::new("built-in")),
                load(),
            );
        }
        (effects.cloud.is_some() || effects.bloom.is_some()).then_some(effects)
    }

    pub(super) fn cloud_enabled(&self) -> bool {
        self.cloud.is_some()
    }

    pub(super) fn active(&self, tuning: Tuning, emitting: bool) -> bool {
        (tuning.cloud > 0.0 && self.cloud_enabled())
            || (emitting && tuning.bloom > 0.0 && self.bloom_enabled())
    }

    pub(super) fn bloom_enabled(&self) -> bool {
        self.bloom.is_some()
    }

    pub(super) fn emission(
        &self,
        name: &str,
        registry: &crate::rules::art_data::ArtRegistry,
    ) -> Option<Emission> {
        let art = &self.bloom.as_ref()?.art;
        let upper;
        let name = if name.bytes().any(|c| c.is_ascii_lowercase()) {
            upper = name.to_ascii_uppercase();
            &upper
        } else {
            name
        };
        let lookup = |id: &str| art.get(id).copied().or_else(|| Emission::stock(id));
        let emission = lookup(name).or_else(|| {
            let config = registry.anim_runtime_config(name)?;
            if config.flamer || config.is_flaming_guy {
                return Some(Emission::FIRE);
            }
            lookup(&registry.resolve_anim_image_id(name))
        })?;
        (emission.strength > 0).then_some(emission)
    }

    fn aux_group(&self, device: &wgpu::Device, view: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("QGR effect texture"),
            layout: &self.aux_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.repeat),
                },
            ],
        })
    }

    pub(super) fn encode(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::Texture,
        scene: &wgpu::Texture,
        frame: &wgpu::BindGroup,
        viewport: [u32; 4],
        atlas: Option<&SpriteAtlas>,
        emitters: &[Emitter],
        tuning: Tuning,
        batch: &super::batch::BatchRenderer,
        depth: &wgpu::TextureView,
        surfaces: &[SurfaceDraw<'_>],
        receivers: &wgpu::BindGroup,
        custom: impl FnOnce(&mut wgpu::CommandEncoder, Option<&wgpu::Texture>) -> bool,
    ) {
        let size = target.size();
        let device = gpu.device();
        let target_view = target.create_view(&Default::default());
        let mut quad = custom_quad(viewport);
        quad.params = [tuning.cloud, tuning.cloud_speed, tuning.bloom, 0.0];
        let battlefield = quad_buffer(device, &[quad]);
        if let Some(cloud) = self.cloud.as_ref().filter(|_| tuning.cloud > 0.0) {
            encoder.copy_texture_to_texture(target.as_image_copy(), scene.as_image_copy(), size);
            screen_pass(
                encoder,
                &target_view,
                wgpu::LoadOp::Load,
                &cloud.pipeline,
                frame,
                &cloud.source,
                &battlefield,
            );
        }
        let Some(bloom) = self
            .bloom
            .as_ref()
            .filter(|_| tuning.bloom > 0.0 && !emitters.is_empty())
        else {
            custom(encoder, None);
            return;
        };
        let half = wgpu::Extent3d {
            width: size.width.div_ceil(2),
            height: size.height.div_ceil(2),
            depth_or_array_layers: 1,
        };
        let mut targets = bloom.targets.borrow_mut();
        if targets
            .as_ref()
            .is_none_or(|targets| targets.extent != size)
        {
            let small = wgpu::Extent3d {
                width: half.width.div_ceil(4),
                height: half.height.div_ceil(4),
                depth_or_array_layers: 1,
            };
            let make = |extent| {
                texture(
                    device,
                    "Animation glow field",
                    extent,
                    BLOOM_FORMAT,
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                )
                .create_view(&Default::default())
            };
            *targets = Some(BloomTargets {
                extent: size,
                normals: texture(
                    device,
                    "Visible model normals and lift",
                    size,
                    wgpu::TextureFormat::Rgba8Uint,
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                ).create_view(&Default::default()),
                beams: beams::texture(device, 1),
                raw: make(half),
                extracted: make(half),
                horizontal: make(half),
                spill_x: make(small),
                spill: make(small),
            });
        }
        let targets = targets.as_mut().expect("allocated for this extent");
        let beam_view = beams::upload(gpu, size, emitters, &mut targets.beams);
        bloom.surfaces.encode(
            device,
            encoder,
            batch,
            &targets.normals,
            depth,
            viewport,
            surfaces,
        );
        encoder.copy_texture_to_texture(target.as_image_copy(), scene.as_image_copy(), size);
        // Preserve the unblurred sources until the wide animation spill has
        // been resolved. Spatial beams contribute only to the tight halo.
        let mut quads: Vec<_> = emitters.iter().filter(|e| e.page.is_some()).map(|e| e.quad).collect();
        let first_beam = quads.len() as u32;
        quads.extend(emitters.iter().filter(|e| e.page.is_none() && e.beam.is_none()).map(|e| e.quad));
        let first_spatial = quads.len() as u32;
        quads.extend(emitters.iter().filter(|e| e.beam.is_some()).map(|e| e.quad));
        let instances = quad_buffer(device, &quads);
        let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
        {
            let mut pass = color_pass(encoder, &targets.raw, clear);
            pass.set_vertex_buffer(0, instances.slice(..));
            if let Some(atlas) = atlas {
                let mut groups = HashMap::new();
                pass.set_pipeline(&bloom.extract);
                pass.set_bind_group(0, frame, &[]);
                for (i, index) in emitters.iter().filter_map(|e| e.page).enumerate() {
                    let coverage = match index {
                        EmissionPage::Indexed(id) => {
                            let Some(page) = atlas.page(id) else { continue };
                            &page.texture.source_indices
                        }
                        EmissionPage::VisibleModels => &targets.normals,
                    };
                    let group = groups.entry(index).or_insert_with(|| {
                        device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("QGR indexed animation"),
                            layout: &self.atlas_layout,
                            entries: &[wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(coverage),
                            }],
                        })
                    });
                    pass.set_bind_group(1, &*group, &[]);
                    pass.draw(0..6, i as u32..i as u32 + 1);
                }
            }
            if first_beam < first_spatial {
                pass.set_pipeline(&bloom.beam);
                pass.set_bind_group(0, frame, &[]);
                pass.draw(0..6, first_beam..first_spatial);
            }
        }
        let extracted = self.aux_group(device, &targets.extracted);
        {
            let whole = quad_buffer(device, &[custom_quad([0, 0, size.width, size.height])]);
            let horizontal = self.aux_group(device, &targets.horizontal);
            let raw = self.aux_group(device, &targets.raw);
            let blur = |enc: &mut wgpu::CommandEncoder| {
                screen_pass(enc, &targets.horizontal, clear, &bloom.horizontal, frame, &raw, &whole);
                screen_pass(enc, &targets.extracted, clear, &bloom.vertical, frame, &horizontal, &whole);
            };
            if first_spatial > 0 {
                blur(encoder);
                let spill_x = self.aux_group(device, &targets.spill_x);
                screen_pass(encoder, &targets.spill_x, clear, &bloom.spill_x, frame, &extracted, &whole);
                screen_pass(encoder, &targets.spill, clear, &bloom.spill_y, frame, &spill_x, &whole);
            } else {
                drop(color_pass(encoder, &targets.spill, clear));
            }
            if first_spatial < quads.len() as u32 {
                let mut pass = color_pass(encoder, &targets.raw, wgpu::LoadOp::Load);
                pass.set_vertex_buffer(0, instances.slice(..));
                pass.set_pipeline(&bloom.beam);
                pass.set_bind_group(0, frame, &[]);
                pass.draw(0..6, first_spatial..quads.len() as u32);
                drop(pass);
                blur(encoder);
            }
        }
        // Extract before the night filter dims the scene. Add emitted light
        // afterwards, while keeping the custom filter's view of terrain intact.
        // Extraction and blur write only private attachments. The snapshot
        // taken for IndexedEmit is still the exact input to the custom pass.
        if custom(encoder, Some(scene)) {
            encoder.copy_texture_to_texture(target.as_image_copy(), scene.as_image_copy(), size);
        }
        let textures = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Glow field"),
            layout: &bloom.compose_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&targets.extracted),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&targets.spill),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&targets.normals),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&beam_view),
                },
            ],
        });
        let mut pass = color_pass(encoder, &target_view, wgpu::LoadOp::Load);
        pass.set_pipeline(&bloom.composite);
        pass.set_bind_group(0, frame, &[]);
        pass.set_bind_group(1, &textures, &[]);
        pass.set_bind_group(2, batch.camera_bind_group(), &[]);
        pass.set_bind_group(3, receivers, &[]);
        pass.set_vertex_buffer(0, battlefield.slice(..));
        pass.draw(0..6, 0..1);
    }
}

fn loaded<T>(name: &str, path: &Path, result: Result<T>) -> Option<T> {
    match result {
        Ok(effect) => {
            log::info!("QGR WGSL: loaded {name} ({})", path.display());
            Some(effect)
        }
        Err(error) => {
            log::warn!("QGR {name}: {}: {error:#}", path.display());
            None
        }
    }
}

fn texture(
    device: &wgpu::Device,
    label: &str,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

fn color_pass<'encoder>(
    encoder: &'encoder mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'encoder> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("QGR battlefield"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    })
}

fn screen_pass(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
    pipeline: &wgpu::RenderPipeline,
    frame: &wgpu::BindGroup,
    data: &wgpu::BindGroup,
    vertices: &wgpu::Buffer,
) {
    let mut pass = color_pass(encoder, target, load);
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, frame, &[]);
    pass.set_bind_group(1, data, &[]);
    pass.set_vertex_buffer(0, vertices.slice(..));
    pass.draw(0..6, 0..1);
}
