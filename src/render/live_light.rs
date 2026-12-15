//! Per-view bins of world-space receivers/casters and short-lived explosion lights.
mod assets;
mod roof;

use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
};

use assets::Geometry;

use super::gpu::GpuContext;

mod built_in {
    include!("live_building_ids.rs");
}

pub(super) const WIDTH: usize = 256;
const TILE: f32 = 128.0;

pub(crate) struct LightGrid {
    origin: [f32; 2],
    columns: usize,
    rows: usize,
    bins: Vec<Vec<[f32; 4]>>,
}

impl LightGrid {
    pub(crate) fn new(origin: [f32; 2], view_size: [f32; 2]) -> Self {
        let columns = (view_size[0] / TILE).ceil().max(1.) as usize + 1;
        let rows = (view_size[1] / TILE).ceil().max(1.) as usize + 1;
        Self {
            origin,
            columns,
            rows,
            bins: vec![Vec::new(); columns * rows],
        }
    }

    pub(crate) fn insert(&mut self, data: [f32; 4], bounds: [f32; 4]) {
        let x = |v: f32| ((v - self.origin[0]) / TILE).floor() as i32;
        let y = |v: f32| ((v - self.origin[1]) / TILE).floor() as i32;
        for row in y(bounds[1]).max(0)..=y(bounds[3]).min(self.rows as i32 - 1) {
            for col in x(bounds[0]).max(0)..=x(bounds[2]).min(self.columns as i32 - 1) {
                self.bins[row as usize * self.columns + col as usize].push(data);
            }
        }
    }

    pub(super) fn pack(self, tick: u32) -> Vec<[f32; 4]> {
        let mut records = vec![[0.; 4]; self.bins.len() + 2];
        records[0] = [
            self.origin[0],
            self.origin[1],
            self.columns as f32,
            self.rows as f32,
        ];
        records[1][0] = tick as f32;
        for (i, bin) in self.bins.into_iter().enumerate() {
            records[i + 2] = [records.len() as f32, bin.len() as f32, 0., 0.];
            records.extend(bin);
        }
        records
    }
}

pub(super) fn texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Live tactical light data"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

pub(super) fn upload(gpu: &GpuContext, texture: &wgpu::Texture, bytes: &[u8], height: u32, stride: u32) {
    gpu.queue().write_texture(
        texture.as_image_copy(),
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: None,
        },
        wgpu::Extent3d {
            width: texture.width(),
            height,
            depth_or_array_layers: 1,
        },
    );
}

pub(super) struct LiveData {
    pub(super) group: wgpu::BindGroup,
    scene: wgpu::Texture,
    atlas: wgpu::TextureView,
    loaded: Option<bool>,
}
pub(crate) struct LivePlane {
    pub(super) layout: wgpu::BindGroupLayout,
    pub(super) data: RefCell<LiveData>,
    assets: Option<PathBuf>,
    overrides: RefCell<HashMap<String, Geometry>>,
    roofs: RefCell<Vec<roof::Roof>>,
}
impl LivePlane {
    pub(super) fn new(gpu: &GpuContext, settings: Option<&Path>) -> anyhow::Result<Self> {
        let entry = |binding, sample_type| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = gpu
            .device()
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("Live building lighting"),
                entries: &[
                    entry(0, wgpu::TextureSampleType::Float { filterable: false }),
                    entry(1, wgpu::TextureSampleType::Uint),
                ],
            });
        let placeholder = texture(gpu.device(), 1, 1, wgpu::TextureFormat::Rgba8Uint);
        let view = placeholder.create_view(&Default::default());
        let data = RefCell::new(Self::allocate(gpu, &layout, view, 1, None));
        Ok(Self {
            layout,
            data,
            assets: settings.map(|dir| dir.join("RenderAssets/BuildingDepth")),
            overrides: RefCell::new(HashMap::new()),
            roofs: RefCell::new(Vec::new()),
        })
    }

    pub(crate) fn ensure_loaded(&self, gpu: &GpuContext) -> bool {
        let mut data = self.data.borrow_mut();
        if let Some(loaded) = data.loaded {
            return loaded;
        }
        let load = || -> anyhow::Result<wgpu::TextureView> {
            let mut image =
                image::load_from_memory(include_bytes!("live-buildings.png"))?.into_rgba8();
            let limit = gpu.device().limits().max_texture_dimension_2d;
            anyhow::ensure!(
                image.width().max(image.height()) <= limit,
                "GPU texture limit is {limit}"
            );
            if let Some(path) = &self.assets {
                let (combined, overrides) = assets::append(image, path, limit)?;
                image = combined;
                *self.overrides.borrow_mut() = overrides;
            }
            *self.roofs.borrow_mut() = roof::Roof::decode(&image);
            let atlas = texture(
                gpu.device(),
                image.width(),
                image.height(),
                wgpu::TextureFormat::Rgba8Uint,
            );
            upload(gpu, &atlas, &image, image.height(), image.width() * 4);
            Ok(atlas.create_view(&Default::default()))
        };
        match load() {
            Ok(atlas) => {
                *data = Self::allocate(gpu, &self.layout, atlas, 1, Some(true));
                true
            }
            Err(error) => {
                log::warn!("Live lighting atlas unavailable: {error:#}");
                data.loaded = Some(false);
                false
            }
        }
    }

    pub(crate) fn roof_covers(&self, id: &str, back: [f32; 2], body: Option<[f32; 2]>,
        blast: &super::batch::SpriteInstance, camera_depth: f32) -> Option<bool> {
        let (index, raw, _) = self.lookup(id)?;
        let [x, y] = if let Some([dx, dy]) = raw {
            let p = body?;
            [p[0] - f32::from(dx), p[1] - f32::from(dy)]
        } else {
            back
        };
        let left = blast.position[0] - x;
        let top = blast.position[1] - y;
        self.roofs.borrow().get(usize::from(index))?.covers(
            [left, top, left + blast.size[0], top + blast.size[1]], camera_depth - y)
    }

    pub(crate) fn front_bounds(&self, asset: u16) -> Option<[f32; 4]> {
        self.roofs.borrow().get(usize::from(asset))?.front_bounds()
    }

    pub(crate) fn lookup(&self, id: &str) -> Option<Geometry> {
        let overrides = self.overrides.borrow();
        overrides
            .get(id)
            .copied()
            .or_else(|| {
                if id.bytes().any(|c| c.is_ascii_lowercase()) {
                    overrides.get(&id.to_ascii_uppercase()).copied()
                } else {
                    None
                }
            })
            .or_else(|| built_in::lookup(id))
    }

    fn allocate(
        gpu: &GpuContext,
        layout: &wgpu::BindGroupLayout,
        atlas: wgpu::TextureView,
        rows: u32,
        loaded: Option<bool>,
    ) -> LiveData {
        let scene = texture(
            gpu.device(),
            WIDTH as u32,
            rows,
            wgpu::TextureFormat::Rgba32Float,
        );
        let view = scene.create_view(&Default::default());
        let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Live building lighting"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas),
                },
            ],
        });
        LiveData {
            group,
            scene,
            atlas,
            loaded,
        }
    }

    pub(crate) fn update(&self, gpu: &GpuContext, grid: LightGrid, tick: u32) {
        let mut records = grid.pack(tick);
        let mut rows = records.len().div_ceil(WIDTH) as u32;
        if rows > gpu.device().limits().max_texture_dimension_2d {
            records.clear();
            rows = 1;
        }
        records.resize(rows as usize * WIDTH, [0.; 4]);
        let mut data = self.data.borrow_mut();
        if rows > data.scene.height() {
            *data = Self::allocate(gpu, &self.layout, data.atlas.clone(), rows, data.loaded);
        }
        upload(
            gpu,
            &data.scene,
            bytemuck::cast_slice(&records),
            rows,
            WIDTH as u32 * 16,
        );
    }
}

#[cfg(all(test, tests_render_a_r))]
mod tests {
    use super::*;

    #[test]
    fn grid_includes_bottom_right_of_zoomed_view_and_culls_distant_objects() {
        let mut grid = LightGrid::new([100., 200.], [3840., 2160.]);
        let visible = [3938., 2358., 0., -1.];
        grid.insert(visible, [3937., 2357., 3941., 2361.]);
        grid.insert([0.; 4], [-400., -300., -200., -100.]);
        let data = grid.pack(17);
        let column = (3838. / TILE).floor() as usize;
        let row = (2158. / TILE).floor() as usize;
        let bin = data[2 + row * data[0][2] as usize + column];
        assert_eq!(bin[1], 1.);
        assert_eq!(data[bin[0] as usize], visible);
        assert_eq!(data[1][0], 17.);
    }
}
