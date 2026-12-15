//! Native battlefield effects inspired by ReShade for Yuri's Revenge.
//! wgpu validates the WGSL and creates the battlefield pipelines at startup.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

use super::batch::{BatchRenderer, CameraUniform};
use super::gpu::{GpuContext, block_on};
use super::laser::LaserDraw;
use super::reshade_qgr::{Emission, Emitter, QgrEffects};
use super::reshade_snow::Snow;
use super::reshade_water::{WaterMask, WaterRipples};
use super::reshade_wgsl::{ColorAdjustment, ShaderClock, ShaderOptions};

const COMMON_SHADER: &str = concat!(
    include_str!("reshade_color.wgsl"),
    "\n",
    include_str!("reshade_common.wgsl"),
);

fn shader_source(body: &str) -> String {
    format!("{COMMON_SHADER}\n{body}")
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Quad {
    pub(super) bounds: [f32; 4],
    pub(super) args: [f32; 4],
    pub(super) params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Frame {
    target_time: [f32; 4],
    viewport: [f32; 4],
    camera: [f32; 4],
    extra_arg: f32,
    color: [f32; 3],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FilterUniforms {
    speed: f32,
    extra_arg: f32,
    color: ColorAdjustment,
}

#[derive(Clone, Copy)]
pub(crate) struct Tuning {
    pub(crate) water: f32,
    pub(crate) water_speed: f32,
    pub(crate) water_threshold: f32,
    pub(crate) cloud: f32,
    pub(crate) cloud_speed: f32,
    pub(crate) snow_density: f32,
    pub(crate) snow_speed: f32,
    pub(crate) snow_direction: f32,
    pub(crate) snow_size: f32,
    pub(crate) snow_transparency: f32,
    pub(crate) snow_fade_seconds: f32,
    pub(crate) snow_color: ColorAdjustment,
    pub(crate) laser: f32,
    pub(crate) bloom: f32,
    pub(crate) vxl_surface: bool,
}

const PRESET_NAME: &str = "oreo-render-preset.json";
const WGSL_FOLDER: &str = "RenderFilters";
pub(crate) const SNOW_SIZE_RANGE: [f32; 2] = [0.25, 2.0];
pub(crate) const MAX_SNOW_FADE_SECONDS: f32 = 2.0;

fn default_water_threshold() -> f32 {
    0.35
}

fn default_snow_multiplier() -> f32 {
    1.0
}

fn default_snow_fade_seconds() -> f32 {
    0.5
}

impl Tuning {
    pub(super) fn snow_visible(self) -> bool {
        self.snow_density > 0.0 && self.snow_transparency < 1.0
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct RenderPreset {
    #[serde(default)]
    vxl_surface: bool,
    #[serde(default = "default_bloom")]
    bloom: f32,
    water: f32,
    water_speed: f32,
    #[serde(default = "default_water_threshold")]
    water_threshold: f32,
    cloud: f32,
    cloud_speed: f32,
    #[serde(default)]
    snow_density: f32,
    #[serde(default = "default_snow_multiplier")]
    snow_speed: f32,
    #[serde(default)]
    snow_direction: f32,
    #[serde(default = "default_snow_multiplier")]
    snow_size: f32,
    #[serde(default)]
    snow_transparency: f32,
    #[serde(default = "default_snow_fade_seconds")]
    snow_fade_seconds: f32,
    #[serde(default)]
    snow_color: ColorAdjustment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wgsl_filter: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    wgsl_values: BTreeMap<String, f32>,
    // Keep the startup filter in the original fields for older clients.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    wgsl_history: FilterHistory,
}

type FilterHistory = BTreeMap<String, BTreeMap<String, f32>>;

#[cfg(feature = "dev-overlays")]
fn write_preset(directory: &Path, preset: &impl serde::Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(preset)?;
    std::fs::create_dir_all(directory)?;
    let path = directory.join(PRESET_NAME);
    crate::util::file_system::write_staged(directory, &bytes, |stage| std::fs::rename(stage, &path))?;
    Ok(())
}

// A slider edit must not commit the preview selection or any other unsaved
// controls. Patch only this file's parameters, preserving unknown preset keys.
#[cfg(feature = "dev-overlays")]
fn write_filter_values(directory: &Path, name: &str, values: &BTreeMap<String, f32>) -> Result<()> {
    let mut preset = match std::fs::read(directory.join(PRESET_NAME)) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({
            "water": 0.0, "water_speed": 1.0, "cloud": 0.0, "cloud_speed": 1.0,
        }),
        Err(error) => return Err(error.into()),
    };
    let fields = preset.as_object_mut().context("Invalid render preset")?;
    let values = serde_json::to_value(values)?;
    if fields.get("wgsl_filter").and_then(|v| v.as_str()) == Some(name) {
        fields.insert("wgsl_values".into(), values);
    } else {
        fields.entry("wgsl_history").or_insert_with(|| serde_json::json!({}))
            .as_object_mut().context("Invalid WGSL history")?.insert(name.into(), values);
    }
    write_preset(directory, &preset)
}

fn default_bloom() -> f32 { 1.0 }

impl RenderPreset {
    fn read(directory: &Path) -> Option<Self> {
        let path = directory.join(PRESET_NAME);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                log::warn!("Could not read render preset {}: {error}", path.display());
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(preset) => {
                log::info!("Loaded render preset: {}", path.display());
                Some(preset)
            }
            Err(error) => {
                log::warn!("Invalid render preset {}: {error}", path.display());
                None
            }
        }
    }

    #[cfg(feature = "dev-overlays")]
    fn take_history(&mut self) -> FilterHistory {
        let mut history = std::mem::take(&mut self.wgsl_history);
        if let Some(name) = self.wgsl_filter.take() {
            history.insert(name, std::mem::take(&mut self.wgsl_values));
        }
        history
    }

    fn apply(self, tuning: &mut Tuning) {
        tuning.vxl_surface = self.vxl_surface;
        tuning.bloom = self.bloom.clamp(0.0, 2.0);
        tuning.water = self.water.clamp(0.0, 2.0);
        tuning.water_speed = self.water_speed.clamp(0.0, 3.0);
        tuning.water_threshold = self.water_threshold.clamp(0.0, 1.0);
        tuning.cloud = self.cloud.clamp(0.0, 2.0);
        tuning.cloud_speed = self.cloud_speed.clamp(0.0, 3.0);
        tuning.snow_density = self.snow_density.clamp(0.0, 2.0);
        tuning.snow_speed = self.snow_speed.clamp(0.0, 3.0);
        tuning.snow_direction = self.snow_direction.clamp(-180.0, 180.0);
        tuning.snow_size = self.snow_size.clamp(SNOW_SIZE_RANGE[0], SNOW_SIZE_RANGE[1]);
        tuning.snow_transparency = self.snow_transparency.clamp(0.0, 1.0);
        tuning.snow_fade_seconds = self.snow_fade_seconds.clamp(0.0, MAX_SNOW_FADE_SECONDS);
        tuning.snow_color = self.snow_color.clamped();
    }
}

fn filter_path(directory: &Path, name: &str) -> Option<PathBuf> {
    let name_path = Path::new(name);
    if name.contains(['/', '\\', ':']) || name_path.file_name()?.to_str()? != name {
        return None;
    }
    name_path.extension()?.eq_ignore_ascii_case("wgsl").then(|| {
        directory.join(WGSL_FOLDER).join(name)
    })
}

#[cfg(any(feature = "dev-overlays", test))]
pub(crate) fn wgsl_files(directory: &Path) -> Result<Vec<String>> {
    let folder = directory.join(WGSL_FOLDER);
    std::fs::create_dir_all(&folder)?;
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Ok(name) = entry.file_name().into_string()
            && filter_path(directory, &name).is_some()
        {
            files.push(name);
        }
    }
    files.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));
    Ok(files)
}

struct CustomFilter {
    path: PathBuf,
    library_name: Option<String>,
    pipeline: Option<wgpu::RenderPipeline>,
    options: ShaderOptions,
    saved: BTreeMap<String, f32>,
    clock: Cell<ShaderClock>,
}

impl CustomFilter {
    fn new(path: PathBuf, library_name: Option<String>) -> Self {
        Self {
            path, library_name, pipeline: None, options: ShaderOptions::default(),
            saved: BTreeMap::new(), clock: Cell::default(),
        }
    }

    #[cfg(feature = "dev-overlays")]
    fn library(path: PathBuf, name: &str, history: &FilterHistory) -> Self {
        let mut filter = Self::new(path, Some(name.to_owned()));
        if let Some(values) = history.get(name) {
            filter.saved.clone_from(values);
        }
        filter
    }

    #[cfg(feature = "dev-overlays")]
    fn values(&self) -> BTreeMap<String, f32> {
        if self.pipeline.is_some() { self.options.values() } else { self.saved.clone() }
    }

    fn reload(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        layout: &wgpu::PipelineLayout,
        vertex: &wgpu::ShaderModule,
    ) -> Result<()> {
        let path = &self.path;
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("Read WGSL {}", path.display()))?;
        let source = source.trim_start_matches('\u{feff}');
        let mut values = self.saved.clone();
        values.extend(self.options.values());
        let options = ShaderOptions::read(source, &values)?;
        let fragment = format!("{}\n{source}", include_str!("reshade_filter.wgsl"));
        let pipeline = create_pipeline(device, format, layout, vertex, &fragment, "main")
            .with_context(|| format!("Validate WGSL {}", path.display()))?;
        self.pipeline = Some(pipeline);
        self.options = options;
        self.saved.clear();
        if let Some(name) = &self.library_name {
            log::debug!("ReShade filter library entry: {name}");
        }
        log::info!("ReShade WGSL: loaded {} (main)", path.display());
        Ok(())
    }
}

fn pipeline_parts(device: &wgpu::Device) -> (
    wgpu::BindGroupLayout,
    wgpu::PipelineLayout,
    wgpu::ShaderModule,
) {
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ReShade"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(size_of::<Frame>() as u64),
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("ReShade"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("ReShade quad"),
        source: wgpu::ShaderSource::Wgsl(shader_source(include_str!("reshade_quad.wgsl")).into()),
    });
    (layout, pipeline_layout, vertex)
}

pub(crate) struct Effects {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    scratch: RefCell<Option<wgpu::Texture>>,
    water: Option<WaterRipples>,
    pub(crate) water_mask: WaterMask,
    laser: Option<wgpu::RenderPipeline>,
    cloud: Option<wgpu::RenderPipeline>,
    snow: Option<Snow>,
    #[cfg(feature = "dev-overlays")]
    pub(crate) preview_ready: bool,
    pub(crate) tuning: Tuning,
    custom: Option<CustomFilter>,
    #[cfg(feature = "dev-overlays")]
    wgsl_history: FilterHistory,
    pub(crate) live: super::live_light::LivePlane,
    #[cfg(feature = "dev-overlays")]
    custom_layout: wgpu::PipelineLayout,
    #[cfg(feature = "dev-overlays")]
    custom_vertex: wgpu::ShaderModule,
    qgr: Option<QgrEffects>,
}

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Laser,
    Custom,
    Cloud,
}

impl Effects {
    pub(crate) fn load(gpu: &GpuContext, batch: &BatchRenderer, directory: Option<&Path>) -> Option<Self> {
        Self::load_with_preview(gpu, batch, directory, false)
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn load_for_developer(gpu: &GpuContext, batch: &BatchRenderer, directory: Option<&Path>) -> Option<Self> {
        Self::load_with_preview(gpu, batch, directory, true)
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn save_preset(&self, directory: &Path) -> Result<()> {
        let tuning = self.tuning;
        let mut wgsl_history = self.wgsl_history.clone();
        let wgsl_filter = self.custom.as_ref().and_then(|filter| filter.library_name.clone());
        let wgsl_values = if let (Some(name), Some(filter)) = (&wgsl_filter, &self.custom) {
            wgsl_history.remove(name);
            filter.values()
        } else {
            BTreeMap::new()
        };
        let preset = RenderPreset {
            vxl_surface: tuning.vxl_surface,
            bloom: tuning.bloom,
            water: tuning.water,
            water_speed: tuning.water_speed,
            water_threshold: tuning.water_threshold,
            cloud: tuning.cloud,
            cloud_speed: tuning.cloud_speed,
            snow_density: tuning.snow_density,
            snow_speed: tuning.snow_speed,
            snow_direction: tuning.snow_direction,
            snow_size: tuning.snow_size,
            snow_transparency: tuning.snow_transparency,
            snow_fade_seconds: tuning.snow_fade_seconds,
            snow_color: tuning.snow_color,
            wgsl_filter,
            wgsl_values,
            wgsl_history,
        };
        write_preset(directory, &preset)?;
        log::info!("Saved render preset: {}", directory.join(PRESET_NAME).display());
        Ok(())
    }

    fn load_with_preview(
        gpu: &GpuContext,
        batch: &BatchRenderer,
        directory: Option<&Path>,
        preview: bool,
    ) -> Option<Self> {
        let saved = directory.and_then(RenderPreset::read);
        let preview = preview || saved.is_some();
        let assets = directory.filter(|_| preview).map(|dir| dir.join("RenderAssets"));
        let water_assets = assets.as_deref().filter(|dir| dir.join("DefaultPreset.ini").is_file());
        let cloud_asset = assets.as_ref()
            .map(|dir| dir.join("reshade-shaders/Textures/cloud_map.jpg"))
            .filter(|path| path.is_file());
        let preset = std::env::var_os("VERA20K_RESHADE").is_some_and(|value| value == "1");
        let custom = std::env::var_os("VERA20K_RESHADE_WGSL")
            .filter(|value| !value.is_empty())
            .map(|path| CustomFilter::new(path.into(), None))
            .or_else(|| {
                let preset = saved.as_ref()?;
                let name = preset.wgsl_filter.as_deref()?;
                let path = filter_path(directory?, name)?;
                let mut filter = CustomFilter::new(path, Some(name.to_owned()));
                filter.saved.clone_from(&preset.wgsl_values);
                Some(filter)
            });
        match Self::new(
            gpu, batch, preset, custom, preview,
            water_assets, cloud_asset.as_deref(), directory,
        ) {
            Ok(mut effects) => {
                if let Some(saved) = saved {
                    #[cfg(feature = "dev-overlays")]
                    let mut saved = saved;
                    #[cfg(feature = "dev-overlays")]
                    {
                        effects.wgsl_history = saved.take_history();
                    }
                    saved.apply(&mut effects.tuning);
                }
                Some(effects)
            }
            Err(error) => {
                log::warn!("ReShade effects disabled: {error:#}");
                None
            }
        }
    }

    fn new(
        gpu: &GpuContext,
        batch: &BatchRenderer,
        preset: bool,
        mut custom: Option<CustomFilter>,
        preview: bool,
        water_assets: Option<&Path>,
        cloud_asset: Option<&Path>,
        directory: Option<&Path>,
    ) -> Result<Self> {
        let device = gpu.device();
        let (layout, pipeline_layout, vertex) = pipeline_parts(device);
        let load = |source: &str, entry| {
            create_pipeline(
                device,
                gpu.surface_format(),
                &pipeline_layout,
                &vertex,
                source,
                entry,
            )
        };
        let water_mask = WaterMask::new(gpu);
        let live = super::live_light::LivePlane::new(gpu, directory)?;
        let custom_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Oreo WGSL filters"),
            bind_group_layouts: &[Some(&layout), Some(water_mask.layout()), Some(batch.camera_bind_group_layout()), Some(&live.layout)],
            immediate_size: 0,
        });
        let water = (preset || preview)
            .then(|| {
                WaterRipples::load(gpu, &layout, water_mask.layout(), &vertex, water_assets)
                    .inspect_err(|error| log::warn!("ReShade water ripples disabled: {error:#}"))
                    .ok()
            })
            .flatten();
        let laser = (preset || preview)
            .then(|| {
                load(include_str!("reshade_preset.wgsl"), "BlitLaser")
                    .inspect(|_| log::info!("ReShade WGSL: loaded BlitLaser"))
                    .inspect_err(|error| log::warn!("ReShade WGSL BlitLaser: {error:#}"))
                    .ok()
            })
            .flatten();
        if let Some(filter) = &mut custom
            && let Err(error) = filter.reload(device, gpu.surface_format(), &custom_layout, &vertex)
        {
            log::warn!("ReShade WGSL: {error:#}");
        }
        let qgr = QgrEffects::load(gpu, &layout, &vertex, cloud_asset,
            batch, &live.layout);
        let cloud = (preview && !qgr.as_ref().is_some_and(QgrEffects::cloud_enabled))
            .then(|| {
                load(include_str!("reshade_cloud.wgsl"), "PreviewCloud")
                    .inspect_err(|error| log::warn!("Developer clouds unavailable: {error:#}"))
                    .ok()
            })
            .flatten();
        let snow = preview
            .then(|| {
                Snow::new(gpu, batch, water_mask.layout())
                    .inspect(|_| log::info!("ReShade WGSL: loaded ProceduralSnow"))
                    .inspect_err(|error| log::warn!("Procedural snow unavailable: {error:#}"))
                    .ok()
            })
            .flatten();
        ensure!(
            water.is_some() || laser.is_some() || qgr.is_some()
                || custom.as_ref().is_some_and(|filter| filter.pipeline.is_some())
                || cloud.is_some() || snow.is_some(),
            "no shader loaded"
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("ReShade linear clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let tuning = Tuning {
            vxl_surface: false,
            water: if preset && water.is_some() { 1.0 } else { 0.0 },
            water_speed: 1.0,
            water_threshold: default_water_threshold(),
            cloud: if QgrEffects::cloud_requested() && qgr.as_ref().is_some_and(QgrEffects::cloud_enabled) {
                1.0
            } else {
                0.0
            },
            cloud_speed: 1.0,
            snow_density: 0.0,
            snow_speed: default_snow_multiplier(),
            snow_direction: 0.0,
            snow_size: default_snow_multiplier(),
            snow_transparency: 0.0,
            snow_fade_seconds: default_snow_fade_seconds(),
            snow_color: ColorAdjustment::default(),
            laser: if preset && laser.is_some() { 1.0 } else { 0.0 },
            bloom: if qgr.as_ref().is_some_and(QgrEffects::bloom_enabled) { 1.0 } else { 0.0 },
        };
        Ok(Self {
            layout,
            sampler,
            scratch: RefCell::new(None),
            water,
            water_mask,
            laser,
            cloud,
            snow,
            #[cfg(feature = "dev-overlays")]
            preview_ready: preview,
            #[cfg(feature = "dev-overlays")]
            wgsl_history: FilterHistory::new(),
            tuning,
            custom,
            live,
            #[cfg(feature = "dev-overlays")]
            custom_layout,
            #[cfg(feature = "dev-overlays")]
            custom_vertex: vertex,
            qgr,
        })
    }

    pub(crate) fn water(&self) -> Option<&WaterRipples> {
        self.water.as_ref().filter(|_| self.tuning.water > 0.0)
    }

    pub(crate) fn snow_visible(&self) -> bool {
        self.snow.is_some() && self.tuning.snow_visible()
    }

    pub(crate) fn custom_uses_water(&self) -> bool {
        self.custom.as_ref().is_some_and(|filter| filter.pipeline.is_some() && filter.options.water)
    }

    pub(crate) fn live_lighting(&self) -> bool {
        self.custom.as_ref().is_some_and(|filter| filter.pipeline.is_some() && filter.options.live_lighting)
    }

    pub(crate) fn custom_uses_elevation(&self) -> bool {
        self.custom.as_ref().is_some_and(|filter| filter.pipeline.is_some() && filter.options.elevation)
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn available(&self) -> [bool; 7] {
        let water = self.water.is_some();
        let cloud = self.cloud.is_some() || self.qgr.as_ref().is_some_and(QgrEffects::cloud_enabled);
        [
            water, water, water, cloud, cloud, self.laser.is_some(),
            self.qgr.as_ref().is_some_and(QgrEffects::bloom_enabled),
        ]
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn snow_available(&self) -> bool {
        self.snow.is_some()
    }

    pub(crate) fn bloom_emission(&self, name: &str, art: &crate::rules::art_data::ArtRegistry) -> Option<Emission> {
        self.qgr.as_ref().filter(|_| self.tuning.bloom > 0.0)?.emission(name, art)
    }

    pub(crate) fn indexed_bloom_enabled(&self) -> bool {
        self.tuning.bloom > 0.0 && self.qgr.as_ref().is_some_and(QgrEffects::bloom_enabled)
    }

    pub(crate) fn snow_animating(&self) -> bool {
        self.snow_visible() && self.tuning.snow_speed > 0.0
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn active_wgsl(&self) -> Option<&str> {
        let filter = self.custom.as_ref()?;
        filter.pipeline.as_ref()?;
        filter.library_name.as_deref()
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn load_wgsl(
        &mut self, gpu: &GpuContext, directory: &Path, name: &str,
    ) -> Result<()> {
        let path = filter_path(directory, name).context("Invalid WGSL filename")?;
        if let Some(filter) = &mut self.custom && filter.path == path {
            return filter.reload(gpu.device(), gpu.surface_format(), &self.custom_layout, &self.custom_vertex);
        }
        let mut filter = CustomFilter::library(path, name, &self.wgsl_history);
        filter.reload(gpu.device(), gpu.surface_format(), &self.custom_layout, &self.custom_vertex)?;
        self.remember_wgsl();
        self.custom = Some(filter);
        Ok(())
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn reload_wgsl(&mut self, gpu: &GpuContext) -> Result<bool> {
        let Some(filter) = &mut self.custom else { return Ok(false) };
        filter.reload(gpu.device(), gpu.surface_format(), &self.custom_layout, &self.custom_vertex)?;
        Ok(true)
    }

    #[cfg(feature = "dev-overlays")]
    fn remember_wgsl(&mut self) {
        if let Some(filter) = &self.custom && let Some(name) = &filter.library_name {
            self.wgsl_history.insert(name.clone(), filter.values());
        }
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn save_wgsl_values(&self, directory: &Path) -> Result<()> {
        if let Some(name) = self.active_wgsl() && let Some(filter) = &self.custom {
            write_filter_values(directory, name, &filter.options.values())?;
        }
        Ok(())
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn disable_wgsl(&mut self) {
        self.remember_wgsl();
        self.custom = None;
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn wgsl_parameters(&self) -> &[super::reshade_wgsl::Parameter] {
        self.custom.as_ref().map_or(&[], |filter| &filter.options.parameters)
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn set_wgsl_parameter(&mut self, index: usize, fraction: f32) {
        if let Some(parameter) = self.custom.as_mut().and_then(|filter| filter.options.parameters.get_mut(index)) {
            parameter.set_fraction(fraction);
        }
    }

    #[cfg(feature = "dev-overlays")]
    pub(crate) fn reset_wgsl_parameters(&mut self) {
        if let Some(filter) = &mut self.custom {
            for parameter in &mut filter.options.parameters {
                parameter.value = parameter.default;
            }
        }
    }

    fn encode_custom(
        &self, gpu: &GpuContext, encoder: &mut wgpu::CommandEncoder, target: &wgpu::Texture,
        viewport: [u32; 4], batch: &BatchRenderer, water: Option<&wgpu::BindGroup>, seconds: f32,
        snapshot: Option<&wgpu::Texture>,
    ) {
        let Some(filter) = &self.custom else { return };
        if filter.pipeline.is_none() { return; }
        let mut clock = filter.clock.get();
        let (times, speed) = clock.advance(seconds, filter.options.speed());
        filter.clock.set(clock);
        let mut quad = custom_quad(viewport);
        let parameters = filter.options.effect_parameters();
        for (slot, parameter) in quad.args.iter_mut().chain(quad.params[..2].iter_mut())
            .zip(parameters)
        {
            *slot = parameter.value;
        }
        quad.params[2..].copy_from_slice(&times);
        let uniforms = FilterUniforms {
            speed,
            extra_arg: parameters.get(6).map_or(0.0, |parameter| parameter.value),
            color: filter.options.color_adjustment(),
        };
        let groups = (water.unwrap_or_else(|| self.water_mask.dry()), batch.camera_bind_group());
        self.encode(
            Stage::Custom, gpu, encoder, target, viewport, batch.camera_uniform(),
            seconds, &[quad], Some((groups.0, groups.1, uniforms, snapshot)),
        );
    }

    pub(crate) fn encode_battlefield(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::Texture,
        viewport: [u32; 4],
        water: Option<&wgpu::BindGroup>,
        seconds: f32,
        atlas: Option<&super::sprite_atlas::SpriteAtlas>,
        emitters: &[Emitter],
        batch: &BatchRenderer,
        depth: &wgpu::TextureView,
        surfaces: &[super::reshade_qgr::SurfaceDraw<'_>],
    ) {
        let camera = batch.camera_uniform();
        let custom = |encoder: &mut wgpu::CommandEncoder, snapshot: Option<&wgpu::Texture>| {
            self.encode_custom(gpu, encoder, target, viewport, batch, water, seconds, snapshot);
            self.enabled(Stage::Custom)
        };
        if self.cloud.is_some() && self.tuning.cloud > 0.0 {
            let mut quad = custom_quad(viewport);
            quad.params = [self.tuning.cloud, self.tuning.cloud_speed, 0.0, 0.0];
            self.encode(Stage::Cloud, gpu, encoder, target, viewport, camera, seconds, &[quad], None);
        }
        if viewport[2] == 0 || viewport[3] == 0 { return; }
        let Some(qgr) = self.qgr.as_ref().filter(|qgr| qgr.active(self.tuning, !emitters.is_empty())) else {
            custom(encoder, None);
            return;
        };
        let device = gpu.device();
        let scratch = self.scratch(device, target);
        let group = self.frame_group(device, &scratch, viewport, camera, seconds, false, FilterUniforms::default());
        qgr.encode(
            gpu, encoder, target, &scratch, &group, viewport, atlas, emitters, self.tuning,
            batch, depth, surfaces, &self.live.data.borrow().group, custom,
        );
    }

    fn pipeline(&self, stage: Stage) -> Option<&wgpu::RenderPipeline> {
        match stage {
            Stage::Laser => self.laser.as_ref().filter(|_| self.tuning.laser > 0.0),
            Stage::Custom => self.custom.as_ref()?.pipeline.as_ref(),
            Stage::Cloud => self.cloud.as_ref(),
        }
    }

    pub(crate) fn encode_snow(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: [u32; 4],
        batch: &BatchRenderer,
        mask: Option<&wgpu::BindGroup>,
        seconds: f32,
    ) {
        if let Some(snow) = &self.snow {
            snow.encode(
                gpu, encoder, target, viewport, batch,
                mask.unwrap_or_else(|| self.water_mask.dry()), seconds, self.tuning,
            );
        }
    }

    pub(crate) fn enabled(&self, stage: Stage) -> bool {
        self.pipeline(stage).is_some()
    }

    pub(crate) fn encode(
        &self,
        stage: Stage,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::Texture,
        viewport: [u32; 4],
        camera: CameraUniform,
        seconds: f32,
        quads: &[Quad],
        custom_groups: Option<(&wgpu::BindGroup, &wgpu::BindGroup, FilterUniforms, Option<&wgpu::Texture>)>,
    ) {
        let [x, y, width, height] = viewport;
        if width == 0 || height == 0 || quads.is_empty() {
            return;
        }
        let Some(pipeline) = self.pipeline(stage) else {
            return;
        };
        let device = gpu.device();
        let snapshot = custom_groups.and_then(|groups| groups.3);
        let scratch = snapshot.cloned().unwrap_or_else(|| self.scratch(device, target));
        let uniforms = custom_groups.map_or_else(FilterUniforms::default, |groups| groups.2);
        let group = self.frame_group(device, &scratch, viewport, camera, seconds, false, uniforms);
        let laser_quads;
        let quads = if matches!(stage, Stage::Laser) {
            laser_quads = quads.iter().map(|quad| {
                let mut quad = *quad;
                quad.params[1] *= self.tuning.laser;
                quad
            }).collect::<Vec<_>>();
            &laser_quads
        } else {
            quads
        };
        let instances = quad_buffer(device, quads);
        if snapshot.is_none() {
            encoder.copy_texture_to_texture(target.as_image_copy(), scratch.as_image_copy(), target.size());
        }
        let output = target.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ReShade battlefield"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &output,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        let live = self.live.data.borrow();
        pass.set_pipeline(pipeline);
        pass.set_scissor_rect(x, y, width, height);
        pass.set_bind_group(0, &group, &[]);
        if let Some((water, shroud, _, _)) = custom_groups {
            pass.set_bind_group(1, water, &[]);
            pass.set_bind_group(2, shroud, &[]);
            pass.set_bind_group(3, &live.group, &[]);
        }
        pass.set_vertex_buffer(0, instances.slice(..));
        pass.draw(0..6, 0..quads.len() as u32);
    }

    fn scratch(&self, device: &wgpu::Device, target: &wgpu::Texture) -> wgpu::Texture {
        let extent = target.size();
        let mut scratch = self.scratch.borrow_mut();
        if scratch
            .as_ref()
            .is_none_or(|texture| texture.size() != extent || texture.format() != target.format())
        {
            *scratch = Some(device.create_texture(&wgpu::TextureDescriptor {
                label: Some("ReShade color snapshot"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: target.format(),
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            }));
        }
        scratch.as_ref().expect("allocated for this extent").clone()
    }

    pub(super) fn frame_group(
        &self,
        device: &wgpu::Device,
        scratch: &wgpu::Texture,
        viewport: [u32; 4],
        camera: CameraUniform,
        seconds: f32,
        mixed_water: bool,
        uniforms: FilterUniforms,
    ) -> wgpu::BindGroup {
        let extent = scratch.size();
        let frame = Frame {
            target_time: [extent.width as f32, extent.height as f32, seconds, uniforms.speed],
            viewport: viewport.map(|value| value as f32),
            camera: [camera.camera_pos[0], camera.camera_pos[1], camera.zoom, if mixed_water { 1.0 } else { 0.0 }],
            extra_arg: uniforms.extra_arg,
            color: uniforms.color.lanes(),
        };
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("ReShade frame"),
            contents: bytemuck::bytes_of(&frame),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let input = scratch.create_view(&Default::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ReShade"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&input),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }
}

pub(super) fn quad_buffer(device: &wgpu::Device, quads: &[Quad]) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("ReShade quads"),
        contents: bytemuck::cast_slice(quads),
        usage: wgpu::BufferUsages::VERTEX,
    })
}

pub(super) fn create_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    layout: &wgpu::PipelineLayout,
    vertex: &wgpu::ShaderModule,
    source: &str,
    entry: &str,
) -> Result<wgpu::RenderPipeline> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(entry),
        source: wgpu::ShaderSource::Wgsl(shader_source(source).into()),
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(entry),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: vertex,
            entry_point: Some("main"),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<Quad>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4],
            })],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &fragment,
            entry_point: Some(entry),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    if let Some(error) = block_on(scope.pop()) {
        return Err(error.into());
    }
    Ok(pipeline)
}

pub(super) fn pixel_corner(position: f32, camera: f32, zoom: f32) -> f32 {
    (position - camera + 0.5).floor() * zoom + if zoom == 1.0 { 0.0 } else { 0.015625 }
}

pub(crate) fn visible_laser_quad(
    draw: LaserDraw,
    camera: CameraUniform,
    mask: Option<&super::impact::ImpactMask>,
) -> Option<Quad> {
    let mut quad = laser_quad(draw, camera)?;
    if let Some(mask) = mask {
        quad.params[1] *= mask.trim(&mut quad.args, camera.zoom);
    }
    (quad.params[1] > 0.).then_some(quad)
}

pub(crate) fn laser_quad(draw: LaserDraw, camera: CameraUniform) -> Option<Quad> {
    if draw.duration <= 0 || draw.age >= draw.duration {
        return None;
    }
    let project = |p: crate::sim::projectile::ProjectileCoord| {
        let (x, y) = crate::util::lepton::absolute_leptons_to_screen(p.x, p.y, p.z);
        [
            pixel_corner(x, camera.camera_pos[0], camera.zoom),
            pixel_corner(y, camera.camera_pos[1], camera.zoom),
        ]
    };
    let [x1, y1] = project(draw.from);
    let [x2, y2] = project(draw.to);
    if [x1, y1] == [x2, y2] {
        return None;
    }
    let radius = (draw.width as f32 + 5.0).clamp(6.0, 24.0) * camera.zoom;
    Some(Quad {
        bounds: [
            x1.min(x2) - radius,
            y1.min(y2) - radius,
            (x2 - x1).abs() + 2.0 * radius,
            (y2 - y1).abs() + 2.0 * radius,
        ],
        args: [x1, y1, x2, y2],
        params: [
            radius,
            // Bloom, 3D spill and distortion all use this envelope. Refreshing
            // a sustained beam resets its expiry timer, not its brightness.
            if draw.tracking {
                1.0
            } else {
                (1.0 - draw.age as f32 / draw.duration as f32).clamp(0.0, 1.0)
            },
            0.0,
            0.0,
        ],
    })
}

pub(crate) fn custom_quad(viewport: [u32; 4]) -> Quad {
    Quad {
        bounds: viewport.map(|value| value as f32),
        args: [0.0; 4],
        params: [0.0; 4],
    }
}

#[cfg(all(test, tests_render_a_r))]
mod tests {
    use super::{CustomFilter, RenderPreset, block_on, filter_path, pipeline_parts, shader_source, wgsl_files};

    #[test]
    fn old_snow_presets_keep_their_density_and_speed() {
        let preset: RenderPreset = serde_json::from_value(serde_json::json!({
            "water": 0.5, "water_speed": 1.0, "water_edge": 1.0,
            "cloud": 0.5, "cloud_speed": 1.0, "snow_density": 1.2, "snow_speed": 0.8,
        })).unwrap();
        assert_eq!(preset.bloom, 1.0);
        assert_eq!(preset.snow_density, 1.2);
        assert_eq!(preset.snow_speed, 0.8);
        assert_eq!(preset.snow_direction, 0.0);
        assert_eq!(preset.snow_size, 1.0);
        assert_eq!(preset.snow_transparency, 0.0);
        assert_eq!(preset.snow_fade_seconds, 0.5);
        assert_eq!(preset.snow_color.lanes(), [1.0, 0.0, 1.0]);
        assert_eq!(preset.water_threshold, 0.35);
        assert!(!preset.vxl_surface);
        assert_eq!(preset.wgsl_filter, None);
        assert!(preset.wgsl_values.is_empty());
    }

    #[cfg(feature = "dev-overlays")]
    #[test]
    fn filter_edits_preserve_startup_choice_and_other_controls() {
        use super::{ShaderOptions, write_filter_values, write_preset};
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let rain = "rain.wgsl";
        let moon = "dappled-moonlight.wgsl";
        let rain_source = include_str!("../../RenderFilters/rain.wgsl");
        let adjusted = [("speed".to_owned(), 2.25), ("color_hue".to_owned(), -70.)].into();
        write_filter_values(dir, rain, &adjusted).unwrap();
        let mut preset = RenderPreset::read(dir).unwrap();
        assert!(preset.wgsl_filter.is_none());
        assert_eq!(preset.wgsl_history[rain], adjusted);

        // A legacy startup selection keeps its own speed when a different
        // filter edits the same ID during preview.
        preset.wgsl_filter = Some(moon.into());
        preset.wgsl_values.insert("speed".into(), 0.31);
        preset.bloom = 0.73;
        preset.vxl_surface = true;
        write_preset(dir, &preset).unwrap();
        write_filter_values(dir, rain, &adjusted).unwrap();
        let mut preset = RenderPreset::read(dir).unwrap();
        assert_eq!(preset.wgsl_filter.as_deref(), Some(moon));
        assert_eq!(preset.bloom, 0.73);
        assert!(preset.vxl_surface);
        let history = preset.take_history();
        let restored = CustomFilter::library(dir.join(rain), rain, &history);
        let options = ShaderOptions::read(rain_source, &restored.saved).unwrap();
        assert_eq!(options.speed(), 2.25);
        assert_eq!(options.color_adjustment().hue, -70.);
        assert_eq!(history[moon]["speed"], 0.31);

        let defaults = ShaderOptions::read(rain_source, &Default::default()).unwrap().values();
        write_filter_values(dir, rain, &defaults).unwrap();
        write_filter_values(dir, moon, &[("speed".to_owned(), 0.56)].into()).unwrap();
        let mut preset = RenderPreset::read(dir).unwrap();
        assert_eq!(preset.wgsl_values["speed"], 0.56);
        assert_eq!(preset.take_history()[rain], defaults);
    }

    #[cfg(feature = "dev-overlays")]
    #[test]
    #[ignore = "requires a wgpu adapter; run explicitly"]
    fn wgsl_history_survives_disable_switch_reset_and_restart() {
        use super::{BatchRenderer, Effects, GpuContext};
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let rain = "rain.wgsl";
        let fog = "volumetric-fog.wgsl";
        let folder = dir.join(super::WGSL_FOLDER);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join(rain), include_str!("../../RenderFilters/rain.wgsl")).unwrap();
        std::fs::write(folder.join(fog), include_str!("../../RenderFilters/volumetric-fog.wgsl")).unwrap();
        let gpu = GpuContext::new_offscreen((80, 64), wgpu::Backends::PRIMARY).unwrap();
        let batch = BatchRenderer::new(&gpu);
        let start = || Effects::load_for_developer(&gpu, &batch, Some(dir)).unwrap();
        let values = |fx: &Effects| fx.custom.as_ref().unwrap().options.values();

        let mut fx = start();
        fx.load_wgsl(&gpu, dir, rain).unwrap();
        fx.set_wgsl_parameter(1, 0.75);
        fx.set_wgsl_parameter(7, 0.25);
        let adjusted = values(&fx);
        assert_eq!(adjusted["speed"], 2.25);
        assert_eq!(adjusted["color_hue"], -90.);
        fx.save_wgsl_values(dir).unwrap();
        fx.disable_wgsl();
        assert!(fx.active_wgsl().is_none());
        fx.load_wgsl(&gpu, dir, rain).unwrap();
        assert_eq!(values(&fx), adjusted);
        fx.load_wgsl(&gpu, dir, fog).unwrap();
        fx.set_wgsl_parameter(5, 0.5);
        fx.save_wgsl_values(dir).unwrap();
        assert_eq!(values(&fx)["speed"], 1.5);
        assert!(fx.load_wgsl(&gpu, dir, "missing.wgsl").is_err());
        assert_eq!(fx.active_wgsl(), Some(fog));
        fx.load_wgsl(&gpu, dir, rain).unwrap();
        assert_eq!(values(&fx), adjusted);
        fx.disable_wgsl();
        fx.save_preset(dir).unwrap();
        drop(fx);

        let mut fx = start();
        assert!(fx.active_wgsl().is_none());
        fx.load_wgsl(&gpu, dir, rain).unwrap();
        assert_eq!(values(&fx), adjusted);
        fx.reset_wgsl_parameters();
        fx.save_wgsl_values(dir).unwrap();
        drop(fx);
        let mut fx = start();
        fx.load_wgsl(&gpu, dir, rain).unwrap();
        assert_eq!(values(&fx)["speed"], 1.);
        assert_eq!(values(&fx)["color_hue"], 0.);
        fx.load_wgsl(&gpu, dir, fog).unwrap();
        assert_eq!(values(&fx)["speed"], 1.5);
    }

    #[test]
    fn rain_shader_sliders_restore_by_id_and_use_independent_impact_time() {
        use super::super::reshade_wgsl::{ShaderClock, ShaderOptions};
        let source = include_str!("../../RenderFilters/rain.wgsl");
        let values = [
            ("speed".to_owned(), 2.0),
            ("fade".to_owned(), 6.0),
            ("color_hue".to_owned(), 210.0),
            ("color_brightness".to_owned(), 0.6),
        ].into();
        let options = ShaderOptions::read(source, &values).unwrap();
        assert!(options.water);
        assert_eq!(options.effect_parameters().len(), 6);
        assert_eq!(options.parameters.len(), 9);
        assert_eq!(options.speed(), 2.0);
        assert_eq!(options.values()["fade"], 2.0);
        assert_eq!(options.color_adjustment().lanes(), [1.0, 180.0, 0.6]);
        assert_eq!(options.values()["color_hue"], 180.0);
        let mut clock = ShaderClock::default();
        clock.advance(3.0, options.speed());
        assert_eq!(clock.advance(4.0, options.speed()), ([2.0, 1.0], 2.0));
        assert_eq!(clock.advance(5.0, 0.0), ([2.0, 1.0], 2.0));
    }

    #[test]
    fn wgsl_library_lists_only_shader_files_in_name_order() {
        let directory = tempfile::tempdir().unwrap();
        assert!(wgsl_files(directory.path()).unwrap().is_empty());
        for name in ["zebra.wgsl", "Amber.WGSL", "水色.wgsl"] {
            std::fs::write(filter_path(directory.path(), name).unwrap(), "").unwrap();
        }
        let folder = directory.path().join(super::WGSL_FOLDER);
        std::fs::write(folder.join("notes.txt"), "").unwrap();
        std::fs::create_dir(folder.join("nested.wgsl")).unwrap();
        assert_eq!(wgsl_files(directory.path()).unwrap(), ["Amber.WGSL", "zebra.wgsl", "水色.wgsl"]);
        for name in ["", "../outside.wgsl", "nested/file.wgsl", "nested\\file.wgsl", "C:outside.wgsl"] {
            assert!(filter_path(directory.path(), name).is_none());
        }
    }

    #[test]
    #[ignore = "requires a wgpu adapter; run explicitly"]
    fn wgsl_reload_replaces_pipeline_only_after_validation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("test.wgsl");
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, _) = block_on(adapter.request_device(&Default::default())).unwrap();
        let (_, layout, vertex) = pipeline_parts(&device);
        let format = wgpu::TextureFormat::Bgra8UnormSrgb;
        let mut filter = CustomFilter::new(path, Some("test.wgsl".into()));
        let sample = include_str!("../../RenderFilters/grayscale.wgsl");
        std::fs::write(&filter.path, sample).unwrap();
        filter.reload(&device, format, &layout, &vertex).unwrap();
        let initial = filter.pipeline.clone();
        std::fs::write(&filter.path, "invalid WGSL").unwrap();
        assert!(filter.reload(&device, format, &layout, &vertex).is_err());
        assert_eq!(filter.pipeline, initial);
        std::fs::write(&filter.path, sample.replace("0.2126", "0.3")).unwrap();
        filter.reload(&device, format, &layout, &vertex).unwrap();
        assert_ne!(filter.pipeline, initial);
    }

    #[test]
    fn wgsl_battlefield_entries_validate() {
        let guide = include_str!("../../docs/zh-CN/reshade-wgsl.md");
        let (_, sample) = guide.split_once("~~~wgsl").expect("WGSL example");
        let (sample, _) = sample.split_once("~~~").expect("end of WGSL example");
        for (body, entries) in [
            (include_str!("reshade_quad.wgsl"), &["main"][..]),
            (include_str!("reshade_preset.wgsl"), &["BlitLaser"][..]),
            (
                concat!(
                    include_str!("reshade_water_mask.wgsl"),
                    include_str!("reshade_water.wgsl")
                ),
                &["WaterRippleHorizontal", "WaterRippleVertical"][..],
            ),
            (
                include_str!("reshade_qgr.wgsl"),
                &[
                    "CloudMapMag",
                    "IndexedEmit",
                    "BeamEmit",
                    "BloomHorizontal",
                    "BloomVertical",
                    "SpillHorizontal",
                    "SpillVertical",
                ][..],
            ),
            (
                concat!(include_str!("reshade_filter.wgsl"), "\n", include_str!("animation_spill.wgsl")),
                &[
                    "IndexedNeoBloom",
                ][..],
            ),
            (
                concat!(
                    include_str!("reshade_water_mask.wgsl"),
                    include_str!("reshade_qgr_water.wgsl")
                ),
                &["QgrWaterHorizontal", "QgrWaterVertical"][..],
            ),
            (sample, &["main"][..]),
            (concat!(include_str!("reshade_filter.wgsl"), "\n", include_str!("../../RenderFilters/rain.wgsl")), &["main"][..]),
            (concat!(include_str!("reshade_filter.wgsl"), "\n", include_str!("../../RenderFilters/LiveBuildingLight.wgsl")), &["main"][..]),
            (concat!(include_str!("reshade_filter.wgsl"), "\n", include_str!("../../RenderFilters/battlefield-embers.wgsl")), &["main"][..]),
            (concat!(include_str!("reshade_filter.wgsl"), "\n", include_str!("../../RenderFilters/cherry-blossoms.wgsl")), &["main"][..]),
            (concat!(include_str!("reshade_filter.wgsl"), "\n", include_str!("../../RenderFilters/dappled-moonlight.wgsl")), &["main"][..]),
            (concat!(include_str!("reshade_filter.wgsl"), "\n", include_str!("../../RenderFilters/sandstorm.wgsl")), &["main"][..]),
            (
                concat!(
                    include_str!("reshade_filter.wgsl"),
                    "\n",
                    include_str!("../../RenderFilters/volumetric-fog.wgsl")
                ),
                &["main"][..],
            ),
        ] {
            let source = shader_source(body);
            let module = naga::front::wgsl::parse_str(&source)
                .unwrap_or_else(|error| panic!("{}", error.emit_to_string(&source)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            .unwrap_or_else(|error| panic!("{}: {error:#}", entries[0]));
            let actual: Vec<_> = module
                .entry_points
                .iter()
                .map(|entry| entry.name.as_str())
                .collect();
            assert_eq!(actual, entries);
        }
    }
}
