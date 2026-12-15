//! Client-only breakup. Retain visible poses, never live simulation objects or
//! transient atlas regions. Cache the sparse VXL by art and turret slot.
use crate::app::presentation::render::draw_plan_lowering::{
    ObjectPieceInstance, ObjectTexture, PlannedObjects,
};
use crate::assets::{asset_manager::AssetManager, vpl_file::VplFile};
use crate::render::batch::SpriteInstance;
use crate::render::native_z::{ZGradient, pack_z_gradient};
use crate::render::tactical_draw_plan::{
    BlitPolicy, ObjectDraw, RenderZPolicy, SpriteEncoding, TacticalLayer,
};
use crate::render::unit_atlas::PoseTilt;
use crate::render::unit_pose_cache::VxlPoseFrameCache;
use crate::render::vxl_raster::{self as raster, BodyTilt, VxlRenderParams, VxlSprite};
use crate::rules::overkill::VehicleBreakup;
use crate::rules::{
    ruleset::RuleSet, voxel_asset_catalog as catalog, voxel_frame_catalog as frames,
};
use glam::{Mat3, Mat4, Quat, Vec3};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::{OnceLock, mpsc};

pub(crate) struct Pose {
    pub tick: u32,
    pub kind: smol_str::SmolStr,
    pub origin: [f32; 2],
    pub base: SpriteInstance,
    pub params: VxlRenderParams,
    pub tilt: Option<PoseTilt>,
    pub turret_frame: u32,
    pub turret_facing: u8,
    pub turret_offset: i32,
    pub turret_index: i32,
    pub pitch: i8,
}

type Key = (smol_str::SmolStr, i32);
type Ready = Arc<OnceLock<Option<Prepared>>>;
const MAX_SAMPLES: usize = 160_000;
const CACHE_SAMPLES: usize = 2_000_000;
const FRAME_SAMPLES: usize = 320_000;
const DURATION: u32 = 36;
const MAX_ACTIVE: usize = 64;

#[derive(Default)]
pub(crate) struct Shatters {
    pub(crate) enabled: bool,
    recent: BTreeMap<u64, Pose>,
    templates: BTreeMap<Key, Ready>,
    worker: Option<mpsc::SyncSender<Job>>,
    reserved: usize,
    entries: BTreeMap<u64, Entry>,
    depth_scratch: Vec<f32>,
}
struct Job {
    key: Key,
    parts: [Option<catalog::VoxelPart>; 3],
    vpl: Option<Arc<VplFile>>,
    ready: Ready,
}
struct Prepared {
    parts: [Option<catalog::VoxelPart>; 3],
    vpl: Option<Arc<VplFile>>,
    sections: Vec<Section>,
    counts: [usize; 3],
}
struct Section {
    part: usize,
    index: usize,
    chunks: Vec<Chunk>,
    whole: Chunk,
    turret: bool,
}
struct Entry {
    tick: u32,
    mode: VehicleBreakup,
    pose: Pose,
    system: Option<System>,
}
struct System {
    origin: [f32; 2],
    base: SpriteInstance,
    vpl: Option<Arc<VplFile>>,
    chunks: Vec<Chunk>,
    count: usize,
    rendered: Option<u32>,
    images: Vec<(Vec3, Arc<VxlSprite>)>,
}
#[derive(Clone, Copy)]
struct Sample {
    point: Vec3,
    normal: Vec3,
    color: u8,
}
#[derive(Clone)]
struct Chunk {
    center: Vec3,
    local_center: Vec3,
    orbit: Vec3,
    range: std::ops::Range<usize>,
    basis: Mat3,
    samples: Arc<[Sample]>,
    axis: Vec3,
    spin: f32,
    travel: Vec3,
}
#[derive(Clone, Copy)]
struct Settings {
    spread: f32,
    lift: f32,
    duration: u32,
    age: u32,
}
fn trace() -> bool {
    static CHECK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CHECK.get_or_init(|| std::env::var_os("VIOLET_LAYER_CHECK").is_some())
}

fn piece_count(n: usize) -> usize {
    if n <= 1500 {
        1
    } else {
        n.div_ceil(1000).clamp(2, 12)
    }
}

impl Job {
    fn run(self) {
        let ready = self.ready.clone();
        let _ = ready.set(self.prepare());
    }
    fn prepare(self) -> Option<Prepared> {
        let mut counts = [0; 3];
        let mut sections = Vec::new();
        for (idx, part) in self.parts.iter().enumerate() {
            let Some(part) = part else {
                continue;
            };
            for (index, limb) in part.vxl().limbs.iter().enumerate() {
                if limb.voxels.is_empty() {
                    continue;
                }
                let lo = Vec3::from_slice(&limb.bounds);
                let size = Vec3::new(limb.size_x as f32, limb.size_y as f32, limb.size_z as f32);
                let scale = (Vec3::from_slice(&limb.bounds[3..]) - lo) / size;
                if !scale.is_finite() || scale.abs().max_element() > 256. {
                    return None;
                }
                let points: Vec<_> = limb
                    .voxels
                    .iter()
                    .map(|voxel| {
                        let grid = Vec3::new(voxel.x as f32, voxel.y as f32, voxel.z as f32);
                        Sample {
                            point: grid * scale,
                            normal: crate::render::vxl_normals::get_normal(
                                limb.normals_mode,
                                voxel.normal_index,
                            ),
                            color: voxel.color_index,
                        }
                    })
                    .collect();
                counts[idx] += points.len();
                // Never merge across VXL files or HVA sections, even if they overlap.
                let count = piece_count(points.len());
                let chunks = partition(points, count, ((idx + 1) * 131 + index) as u64);
                let samples = chunks.first()?.samples.clone();
                let whole = Chunk::from_range(samples.clone(), 0..samples.len());
                sections.push(Section {
                    whole,
                    turret: turret_section(idx, &limb.name),
                    part: idx,
                    index,
                    chunks,
                });
            }
        }
        if trace() {
            eprintln!(
                "OreoPrecut kind={} slot={} input={counts:?} sections={:?}",
                self.key.0,
                self.key.1,
                sections
                    .iter()
                    .map(|s| (s.part, s.index, s.chunks.len()))
                    .collect::<Vec<_>>()
            );
        }
        Some(Prepared {
            parts: self.parts,
            vpl: self.vpl,
            sections,
            counts,
        })
    }
}

impl Pose {
    fn key(&self) -> Key {
        (self.kind.clone(), self.turret_index)
    }
}
impl Shatters {
    pub(crate) fn remember(&mut self, id: u64, pose: Pose) {
        self.recent.insert(id, pose);
    }
    pub(crate) fn kill(&mut self, id: u64, tick: u32, mode: VehicleBreakup) {
        if self.entries.len() >= MAX_ACTIVE || self.entries.contains_key(&id) {
            return;
        }
        if let Some(pose) = self.recent.remove(&id)
            && tick.saturating_sub(pose.tick) <= 6
        {
            self.entries.insert(
                id,
                Entry {
                    mode,
                    tick,
                    pose,
                    system: None,
                },
            );
        }
    }

    // Queue a bounded amount of work on first sight, never wait on the renderer.
    fn warm(&mut self, key: Key, rules: &RuleSet, assets: &AssetManager) {
        let ready = Ready::default();
        let Some(model) = catalog::load_voxel_model(assets, &key.0, Some(rules)) else {
            self.templates.insert(key, ready);
            return;
        };
        let (turret, barrel) = if !frames::draws_turret_parts(&key.0, Some(rules), key.1) {
            (None, None)
        } else if frames::indexed_turret_count(&key.0, Some(rules)) > 0 && key.1 >= 0 {
            model.indexed_parts(key.1 as usize)
        } else {
            (model.auxiliary(), model.barrel())
        };
        let parts = [model.main().cloned(), turret.cloned(), barrel.cloned()];
        let mut size = 0;
        let mut pieces = 0;
        for limb in parts
            .iter()
            .flatten()
            .flat_map(|p| &p.vxl().limbs)
            .filter(|l| !l.voxels.is_empty())
        {
            size += limb.voxels.len();
            pieces += piece_count(limb.voxels.len());
        }
        if parts[0].is_none()
            || size == 0
            || size > MAX_SAMPLES
            || pieces > 128
            || self.reserved + size > CACHE_SAMPLES
        {
            self.templates.insert(key, ready);
            return;
        }
        let job = Job {
            key: key.clone(),
            parts,
            vpl: model.custom_vpl().cloned(),
            ready: ready.clone(),
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.worker.is_none() {
                let (send, recv) = mpsc::sync_channel::<Job>(8);
                if std::thread::Builder::new()
                    .name("vxl-precut".into())
                    .spawn(move || {
                        for job in recv {
                            job.run();
                        }
                    })
                    .is_err()
                {
                    return;
                }
                self.worker = Some(send);
            }
            if self.worker.as_ref().unwrap().try_send(job).is_err() {
                return;
            }
        }
        #[cfg(target_arch = "wasm32")]
        job.run();
        self.reserved += size;
        self.templates.insert(key, ready);
    }
    pub(crate) fn draw(
        &mut self,
        now: u32,
        rules: &RuleSet,
        assets: &AssetManager,
        cache: &mut VxlPoseFrameCache,
        plan: &mut PlannedObjects,
    ) {
        self.recent.retain(|_, p| now.wrapping_sub(p.tick) <= 6);
        self.entries
            .retain(|_, e| now.saturating_sub(e.tick) < DURATION);
        for _ in 0..2 {
            let Some(key) = self
                .entries
                .values()
                .map(|e| &e.pose)
                .chain(self.recent.values())
                .map(Pose::key)
                .find(|key| !self.templates.contains_key(key))
            else {
                break;
            };
            self.warm(key, rules, assets);
        }
        let mut next = u64::MAX;
        let mut budget = FRAME_SAMPLES;
        let mut draws = 0;
        for (&id, entry) in &mut self.entries {
            let opts = Settings {
                age: now.saturating_sub(entry.tick),
                duration: DURATION,
                spread: 68.,
                lift: 42.,
            };
            if entry.system.is_none() {
                let Some(Some(template)) =
                    self.templates.get(&entry.pose.key()).and_then(|t| t.get())
                else {
                    continue;
                };
                entry.system = System::new(&entry.pose, template, id, entry.mode);
            }
            let Some(system) = &mut entry.system else {
                continue;
            };
            if budget < system.count {
                continue;
            }
            budget -= system.count;
            draws += 1;
            let t = opts.age as f32 / (opts.duration - 1) as f32;
            let mut parts = Vec::with_capacity(system.chunks.len());
            let mut span = [f32::INFINITY, f32::NEG_INFINITY];
            let mut pixels = 0;
            // Repeated render frames at the same simulation tick reuse the same pixels.
            if system.rendered != Some(now) {
                system.images.clear();
                let vpl = system.vpl.as_deref().or_else(|| cache.fragment_vpl(assets));
                for chunk in &system.chunks {
                    let (shift, rotation) = chunk.motion(t, opts);
                    if let Some(mut sprite) = chunk.raster_into(rotation, vpl, &mut self.depth_scratch) {
                        self.depth_scratch = std::mem::take(&mut sprite.depth);
                        system.images.push((shift, Arc::new(sprite)));
                    }
                }
                system.rendered = Some(now);
            }
            for (shift, sprite) in &system.images {
                if trace() {
                    pixels += sprite.palette_indices.iter().filter(|&&p| p != 0).count();
                }
                let Some(region) = cache.place_fragment(Arc::clone(sprite)) else {
                    continue;
                };
                let x = system.origin[0] + shift.x + region.offset_x;
                let y = system.origin[1] - shift.y + region.offset_y;
                span[0] = span[0].min(x);
                span[1] = span[1].max(x + region.pixel_size[0]);
                parts.push(ObjectPieceInstance {
                    target: ObjectTexture::UnitPosePage(region.page),
                    render_z: RenderZPolicy::ReadOnly,
                    instance: SpriteInstance {
                        position: [x, y],
                        size: region.pixel_size,
                        uv_origin: region.uv_origin,
                        uv_size: region.uv_size,
                        alpha: system.base.alpha * ((1. - t) * 4.).min(1.),
                        z_adjust: system.base.z_adjust - shift.y,
                        z_gradient: pack_z_gradient(ZGradient::Flat, false),
                        zshape_origin: [0.; 2],
                        ..system.base
                    },
                });
            }
            if trace() && [0, 1, opts.duration / 2, opts.duration - 2].contains(&opts.age) {
                eprintln!(
                    "OreoBreakDraw id={id} age={} chunks={} width={} pixels={pixels} alpha={:?}",
                    opts.age,
                    parts.len(),
                    span[1] - span[0],
                    parts.first().map(|p| p.instance.alpha)
                );
            }

            if parts.is_empty() {
                continue;
            }
            while plan.iter().any(|o| o.parent.id == next) {
                next -= 1;
            }
            plan.object(
                ObjectDraw {
                    id: next,
                    layer: TacticalLayer(2),
                    display_order: u64::MAX / 2 + (u64::MAX - next),
                    policy: BlitPolicy::z_read(SpriteEncoding::Voxel),
                },
                parts,
            );
            next -= 1;
        }
        if trace() && draws > 1 {
            eprintln!(
                "OreoBurst tick={now} draws={draws} samples={}",
                FRAME_SAMPLES - budget
            );
        }
    }
}

impl System {
    fn new(p: &Pose, model: &Prepared, id: u64, mode: VehicleBreakup) -> Option<Self> {
        let hull = model.parts[0].as_ref()?;
        let mut body = p.params.clone();
        let mut gun = VxlRenderParams {
            frame: p.turret_frame,
            facing: p.turret_facing,
            ..body.clone()
        };
        let mut tube = VxlRenderParams {
            barrel_pitch: p.pitch,
            ..gun.clone()
        };
        let half_sizes = catalog::voxel_tilt_half_sizes(hull.vxl()).unwrap_or_default();
        if let Some(tilt) = p.tilt {
            body.body_tilt = Some(match tilt {
                PoseTilt::Fly(a) => BodyTilt::Fly(a),
                PoseTilt::FlyNormal { pitch, roll } => BodyTilt::FlyNormal { pitch, roll },
                PoseTilt::Jumpjet(angles) => BodyTilt::Jumpjet { angles, half_sizes },
                PoseTilt::Rocket(pitch) => BodyTilt::Rocket(pitch),
                PoseTilt::Ground(g) => {
                    let [b, t, r] = raster::ground_unit_pose_matrices(
                        body.slope_type,
                        g,
                        half_sizes,
                        p.turret_facing,
                        p.pitch,
                    );
                    gun.body_tilt = Some(BodyTilt::Matrix(t));
                    tube.body_tilt = Some(BodyTilt::Matrix(r));
                    BodyTilt::Matrix(b)
                }
            });
        }
        let (x, y) = raster::turret_pivot_screen_offset_for_slope_state(
            p.turret_offset,
            body.facing,
            body.slope_type,
            body.slope_blend,
            1.,
        );
        let (dx, dy) = raster::barrel_pivot_screen_offset(
            p.turret_offset,
            body.facing,
            p.turret_facing,
            body.slope_type,
            body.slope_blend,
            p.pitch,
        );

        let params = [body, gun, tube];
        let offsets = [
            Vec3::ZERO,
            Vec3::new(x, -y, 0.),
            Vec3::new(x + dx, -y - dy, 0.),
        ];
        let mut chunks = Vec::new();
        for section in &model.sections {
            let part = model.parts[section.part].as_ref()?;
            let limb = part.vxl().limbs.get(section.index)?;
            let params = &params[section.part];
            let raw = part
                .hva()
                .and_then(|h| h.get_transform(params.frame, section.index as u32))
                .unwrap_or(&limb.transform);
            let pose = raster::body_draw_matrix(params)
                * Mat4::from_translation(Vec3::from_slice(&limb.bounds))
                * raster::hva_to_mat4(raw, limb.scale);
            let basis = Mat3::from_mat4(pose);
            if !pose.is_finite() || basis.to_cols_array().iter().any(|v| v.abs() > 32.) {
                return None;
            }
            let pieces = match mode {
                VehicleBreakup::Sections => std::slice::from_ref(&section.whole),
                VehicleBreakup::Hybrid => section.chunks.as_slice(),
            };
            for mut c in pieces.iter().cloned() {
                c.center = pose.transform_point3(c.center) + offsets[section.part];
                if !c.center.is_finite() || c.center.abs().max_element() > 2048. {
                    return None;
                }
                c.basis = basis;
                match mode {
                    VehicleBreakup::Hybrid => c.launch(chunks.len(), id),
                    VehicleBreakup::Sections if section.turret => c.launch(0, id),
                    VehicleBreakup::Sections => {}
                }
                chunks.push(c);
            }
        }
        if mode == VehicleBreakup::Sections {
            // The turret and barrel are one rigid assembly. The hull stays
            // at the impact position until the wreck fades.
            bind_turret(&mut chunks);
        }
        let count = model.counts.iter().sum();
        if trace() {
            eprintln!(
                "OreoBreak id={id} kind={} source_tick={} input={:?} retained={} chunks={} mode={mode:?} launched={}",
                p.kind,
                p.tick,
                model.counts,
                chunks.iter().map(|c| c.range.len()).sum::<usize>(),
                chunks.len(),
                chunks.iter().filter(|c| c.spin != 0.).count()
            );
        }
        Some(Self {
            origin: p.origin,
            base: p.base,
            vpl: model.vpl.clone(),
            chunks,
            count,
            rendered: None,
            images: Vec::new(),
        })
    }
}
// Farthest-point Voronoi seeds keep nearby voxels together. Update the nearest
// seed incrementally: O(points * chunks), no simulation random numbers.
fn partition(samples: Vec<Sample>, count: usize, seed: u64) -> Vec<Chunk> {
    let mut nearest = vec![(f32::INFINITY, 0usize); samples.len()];
    let mut groups = Vec::new();
    let mut index = seed as usize % samples.len();
    for k in 0..count.min(samples.len()) {
        let center = samples[index].point;
        groups.push(Vec::new());
        let mut far = 0.;
        for (j, (sample, slot)) in samples.iter().zip(&mut nearest).enumerate() {
            let d = sample.point.distance_squared(center);
            if d < slot.0 {
                *slot = (d, k);
            }
            if slot.0 > far {
                far = slot.0;
                index = j;
            }
        }
        if far == 0. {
            break;
        }
    }
    for (s, (_, k)) in samples.into_iter().zip(nearest) {
        groups[k].push(s);
    }
    // One contiguous allocation per VXL section. Whole sections and the
    // Voronoi cells below differ only in the ranges they draw.
    let mut ranges = Vec::new();
    let mut vertices = Vec::with_capacity(groups.iter().map(Vec::len).sum());
    for group in groups {
        let start = vertices.len();
        vertices.extend(group);
        ranges.push(start..vertices.len());
    }
    let samples: Arc<[Sample]> = vertices.into();
    ranges
        .into_iter()
        .map(|range| Chunk::from_range(samples.clone(), range))
        .collect()
}

fn bind_turret(chunks: &mut [Chunk]) {
    let Some(pivot) = chunks.iter().find(|c| c.spin != 0.).map(|c| c.center) else {
        return;
    };
    for c in chunks.iter_mut().filter(|c| c.spin != 0.) {
        c.orbit = c.center - pivot;
    }
}

fn turret_section(part: usize, name: &str) -> bool {
    if part != 0 {
        return true;
    }
    let upper = name.trim_end_matches('\0').to_ascii_uppercase();
    upper.contains("TURRET")
        || upper.ends_with("TUR")
        || upper.contains("BARREL")
        || upper.ends_with("BARL")
}

impl Chunk {
    fn from_range(samples: Arc<[Sample]>, range: std::ops::Range<usize>) -> Self {
        let center =
            samples[range.clone()].iter().map(|s| s.point).sum::<Vec3>() / range.len() as f32;
        Self {
            center,
            local_center: center,
            orbit: Vec3::ZERO,
            basis: Mat3::IDENTITY,
            samples,
            range,
            axis: Vec3::X,
            spin: 0.,
            travel: Vec3::ZERO,
        }
    }
    fn vertices(&self) -> &[Sample] {
        &self.samples[self.range.clone()]
    }
    fn launch(&mut self, i: usize, seed: u64) {
        // Consecutive vehicle IDs should not produce parallel debris arcs.
        let phase = (seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as f32 / 16777216.;
        let angle = i as f32 * 2.399963 + phase * std::f32::consts::TAU;
        let (sin, cos) = angle.sin_cos();
        let axis = Vec3::new(cos, sin, (angle * 2.).sin()).normalize();
        let reach = 0.55 + 0.45 * (angle * 1.3).cos().abs();

        self.axis = axis;
        self.spin = 6. + 8. * sin.abs();
        self.travel = Vec3::new(cos * reach, sin * reach, 0.65 + 0.35 * cos.abs());
    }
    fn motion(&self, t: f32, opts: Settings) -> (Vec3, Quat) {
        if self.spin == 0. {
            return (Vec3::ZERO, Quat::IDENTITY);
        }
        let ground = self.travel * opts.spread * (t * (2. - t));
        let flight = if t < 0.72 {
            t / 0.72
        } else {
            (t - 0.72) / 0.28
        };
        let height = opts.lift
            * self.travel.z
            * 4.
            * flight
            * (1. - flight)
            * if t < 0.72 { 1. } else { 0.15 };
        let shift = Vec3::new(ground.x, height - ground.y * 0.5, ground.y);
        let spin = Quat::from_axis_angle(self.axis, self.spin * t * (1.5 - 0.5 * t));
        (shift + (spin * self.orbit - self.orbit), spin)
    }

    #[cfg(test)]
    fn raster(&self, rotation: Quat, vpl: Option<&VplFile>) -> Option<VxlSprite> {
        self.raster_into(rotation, vpl, &mut Vec::new())
    }

    fn raster_into(&self, rotation: Quat, vpl: Option<&VplFile>, scratch: &mut Vec<f32>) -> Option<VxlSprite> {
        let rotation = Mat3::from_quat(rotation) * self.basis;
        let anchor = self.center - rotation * self.local_center;
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = -lo;
        for s in self.vertices() {
            let point = anchor + rotation * s.point;
            lo = lo.min(point);
            hi = hi.max(point);
        }
        let left = lo.x.floor();
        let top = (-hi.y).floor();
        let width = (hi.x.floor() - left) as u32 + 1;
        let height = ((-lo.y).floor() - top) as u32 + 1;
        if width > 256 || height > 256 {
            return None;
        }
        let len = (width * height) as usize;
        scratch.clear();
        scratch.resize(len, f32::NEG_INFINITY);
        let mut sprite = VxlSprite {
            width,
            height,
            offset_x: left,
            offset_y: top,
            hd: None,
            palette_indices: vec![0; len],
            surface_normals: vec![0; len],
            depth: std::mem::take(scratch),
        };
        let light = crate::render::vxl_normals::world_light();
        let half = (light + Vec3::Z).normalize();
        for s in self.vertices() {
            let pos = anchor + rotation * s.point;
            let x = (pos.x.floor() - left) as u32;
            let y = ((-pos.y).floor() - top) as u32;
            let i = (y * width + x) as usize;
            if pos.z < sprite.depth[i] {
                continue;
            }
            sprite.depth[i] = pos.z;
            let n = (rotation * s.normal).normalize_or_zero();
            sprite.surface_normals[i] = raster::pack_surface_normal(n);
            sprite.palette_indices[i] = vpl.map_or(s.color, |v| {
                // VPL pages follow the vehicle diffuse + Schlick highlight curve.
                let h = n.dot(half).clamp(0., 1.);
                let page = (16. * (n.dot(light).max(0.) + h / (3. - 2. * h))) as u8;
                v.get_palette_index(page, s.color)
            });
        }
        Some(sprite)
    }
}

#[cfg(all(test, tests_app_presentation_instances))]
mod tests {
    use super::*;

    #[test]
    fn section_mode_keeps_hull_still_and_turret_rigid() {
        let source: Arc<[Sample]> = (0..4)
            .map(|x| Sample {
                point: Vec3::X * x as f32,
                normal: Vec3::Y,
                color: 1,
            })
            .collect();
        let mut parts = vec![
            Chunk::from_range(source.clone(), 0..2),
            Chunk::from_range(source.clone(), 2..3),
            Chunk::from_range(source, 3..4),
        ];
        assert!(!turret_section(0, "HULL"));
        assert!(turret_section(0, "tankTUR"));
        assert!(turret_section(1, "main"));
        for p in &mut parts[1..] {
            p.launch(0, 57);
        }
        bind_turret(&mut parts);
        let opts = Settings {
            age: 0,
            duration: DURATION,
            spread: 68.,
            lift: 42.,
        };
        for t in [0., 0.3, 0.7, 0.95] {
            assert_eq!(parts[0].motion(t, opts), (Vec3::ZERO, Quat::IDENTITY));
            let (a, r) = parts[1].motion(t, opts);
            let (b, s) = parts[2].motion(t, opts);
            assert_eq!(r, s);
            assert!((parts[2].center + b - parts[1].center - a - r * Vec3::X).length() < 0.0001);
        }
    }

    #[test]
    fn partition_retains_every_voxel_and_reconstructs_the_pose() {
        let source: Vec<_> = (0..90u8)
            .map(|i| Sample {
                point: Vec3::new((i % 6) as f32, (i / 6 % 5) as f32, (i / 30) as f32),
                normal: Vec3::X,
                color: i + 1,
            })
            .collect();
        let groups = partition(source.clone(), 12, 456);
        assert_eq!(groups.len(), 12);
        let mut seen = vec![false; source.len()];
        for c in groups {
            assert!(!c.vertices().is_empty());
            for sample in c.vertices() {
                let index = (sample.color - 1) as usize;
                assert!(!std::mem::replace(&mut seen[index], true));
                assert!(sample.point.distance(source[index].point) < 0.001);
                assert_eq!(sample.normal, source[index].normal);
            }
        }
        assert!(seen.into_iter().all(|v| v));
    }

    #[test]
    fn tumbling_changes_depth_and_exposes_hidden_voxel() {
        let mut group = partition(
            vec![
                Sample {
                    point: Vec3::Z,
                    normal: Vec3::Z,
                    color: 17,
                },
                Sample {
                    point: -Vec3::Z,
                    normal: -Vec3::Z,
                    color: 57,
                },
            ],
            1,
            0,
        )
        .pop()
        .unwrap();
        let mut scratch = vec![f32::INFINITY; 64];
        let original = scratch.as_ptr();
        let first = group.raster_into(Quat::IDENTITY, None, &mut scratch).unwrap();
        assert_eq!(first.depth.as_ptr(), original);
        assert_eq!(first.palette_indices, [17]);
        let back = group.raster(Quat::from_xyzw(1., 0., 0., 0.), None).unwrap();
        assert_eq!(back.palette_indices, [57]);
        Arc::make_mut(&mut group.samples)[0].point = Vec3::X;
        let side = group.raster(Quat::from_rotation_z(1.25), None).unwrap();
        assert_ne!(side.depth, first.depth);
    }

    #[test]

    fn only_large_parts_are_split_and_launches_share_geometry() {
        assert_eq!(piece_count(178), 1);
        assert_eq!(piece_count(1181), 1);
        assert_eq!(piece_count(6676), 7);
        let opts = Settings {
            age: 0,
            duration: DURATION,
            spread: 80.,
            lift: 32.,
        };
        let mut chunks = partition(
            vec![
                Sample {
                    point: Vec3::X,
                    normal: Vec3::Y,
                    color: 1,
                },
                Sample {
                    point: -Vec3::X,
                    normal: Vec3::Y,
                    color: 2,
                },
            ],
            2,
            5,
        );
        let original = chunks.clone();
        for (i, c) in chunks.iter_mut().enumerate() {
            c.launch(i, 5);
            assert!(Arc::ptr_eq(&c.samples, &original[i].samples));
        }
        assert_eq!(chunks[0].motion(0., opts), (Vec3::ZERO, Quat::IDENTITY));
        let mut other = chunks[0].clone();
        other.launch(0, 6);
        assert!(other.travel.distance(chunks[0].travel) > 0.5);
        let (a, ra) = chunks[0].motion(0.4, opts);
        let (b, rb) = chunks[1].motion(0.4, opts);
        assert!(a.distance(b) > 20.);
        assert_ne!(ra, rb);
    }
}
