//! Optional antialiasing for the GLB page only. Keep the atlas at native
//! scale and draw just its occupied area at double density in each axis.
//! The normal depth test runs before filtering. No history follows the unit.
use super::{Page, Placed, scaled_slot};

#[derive(Default)]
pub(super) struct ModelResolve {
    level: Option<u32>,
    scratch: Option<Scratch>,
}

fn slot(p: &Placed, scale: f32) -> [u32; 2] {
    scaled_slot([p.rect[2], p.rect[3]].map(|n| n.max(0) as u32), scale)
}

fn dimensions(used: [u32; 2], limit: u32) -> Option<[u32; 2]> {
    // Limit temporary colour, light index, surface normal and depth to 160 MiB in all.
    let cap = limit.min(4096) / 2;
    if used.iter().any(|&n| n == 0 || n > cap) {
        return None;
    }
    Some(used.map(|n| n.next_power_of_two().min(cap) * 2))
}

impl ModelResolve {
    pub(super) fn prepare(
        &mut self,
        device: &wgpu::Device,
        placed: &[Placed],
        scale: f32,
    ) -> Option<&Scratch> {
        // Shadow=0, balanced=1, soft=2, building relief=3, SHP unit=4.
        let style = super::ModelStyle::selected();
        let level = if style == super::ModelStyle::Shp {
            4
        } else if style != super::ModelStyle::Original {
            3
        } else {
            *self
                .level
                .get_or_insert_with(|| match std::env::var("OREO_MODEL_AA").as_deref() {
                    Ok("soft") => 2,
                    Ok("balanced") => 1,
                    _ => 0,
                })
        };
        if level == 0 {
            return None;
        }
        let mut used = [0; 2];
        for p in placed {
            let extent = slot(p, scale);
            for i in 0..2 {
                used[i] = used[i].max(p.corner[i].saturating_add(extent[i]));
            }
        }
        let size = dimensions(used, device.limits().max_texture_dimension_2d)?;
        if self
            .scratch
            .as_ref()
            .is_none_or(|s| s.size[0] < size[0] || s.size[1] < size[1])
        {
            let size = self
                .scratch
                .as_ref()
                .map_or(size, |s| [s.size[0].max(size[0]), s.size[1].max(size[1])]);
            self.scratch = Some(Scratch::new(device, size, level));
        }
        self.scratch.as_ref()
    }
}

pub(super) struct Scratch {
    pub(super) size: [u32; 2],
    views: [wgpu::TextureView; 4],
    pipeline: wgpu::RenderPipeline,
    inputs: wgpu::BindGroup,
    level: u32,
}

impl Scratch {
    fn new(device: &wgpu::Device, size: [u32; 2], level: u32) -> Self {
        use wgpu::TextureFormat::{Depth32Float, R8Uint, Rgba8UnormSrgb};
        let label = Some("GLB supersampling");
        let views = [Rgba8UnormSrgb, R8Uint, R8Uint, Depth32Float].map(|format| {
            let usage =
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label,
                    size: wgpu::Extent3d {
                        width: size[0],
                        height: size[1],
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                })
                .create_view(&Default::default())
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label,
            source: wgpu::ShaderSource::Wgsl(include_str!("model_resolve.wgsl").into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label,
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Rgba8UnormSrgb, R8Uint, R8Uint].map(|format| {
                    Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })
                }),
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let inputs = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[0u32, 1, 2, 3].map(|binding| wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::TextureView(&views[binding as usize]),
            }),
        });
        Self {
            size,
            views,
            pipeline,
            inputs,
            level,
        }
    }

    pub(super) fn views(&self) -> [&wgpu::TextureView; 4] {
        self.views.each_ref()
    }

    pub(super) fn resolve(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        page: &Page,
        placed: &[Placed],
    ) {
        let attachments = [&page.color, &page.indices, &page.normals].map(|view| {
            Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Resolve GLB coverage and light indices"),
            color_attachments: &attachments,
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.inputs, &[]);
        for p in placed {
            let [w, h] = slot(p, page.scale);
            pass.set_scissor_rect(p.corner[0], p.corner[1], w, h);
            let mode = if p.shadow {
                0
            } else if self.level >= 3 && p.light == super::ModelLight::Diffuse {
                2
            } else {
                self.level
            };
            pass.draw(0..3, mode..mode + 1);
        }
    }
}

#[cfg(all(test, tests_render_a_r))]
mod tests {
    use super::dimensions;
    #[test]
    fn supersampling_respects_memory_and_device_bounds() {
        assert_eq!(dimensions([311, 173], 8192), Some([1024, 512]));
        assert_eq!(dimensions([2048, 2048], 8192), Some([4096, 4096]));
        assert_eq!(dimensions([2049, 10], 8192), None);
        assert_eq!(dimensions([100, 513], 1024), None);
        assert_eq!(dimensions([0, 1], 1024), None);
    }
}
