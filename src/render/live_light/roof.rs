//! Compact camera-depth samples from the same geometry as building lighting.
//! The samples choose a draw slot only. Actual art, not this coarse grid,
//! owns every silhouette pixel.
use image::RgbaImage;

const STEP: usize = 4;
const EMPTY: i16 = i16::MIN;

#[derive(Default)]
pub(super) struct Roof {
    origin: [i32; 2],
    size: [usize; 2],
    width: usize,
    depth: Vec<i16>,
}

impl Roof {
    pub(super) fn decode(image: &RgbaImage) -> Vec<Self> {
        let mut result = Vec::new();
        for id in 0..image.width() {
            let pair = |row| {
                let [a, b, c, d] = image.get_pixel(id, row).0;
                [
                    u16::from_le_bytes([a, b]) as usize,
                    u16::from_le_bytes([c, d]) as usize,
                ]
            };
            let [w, h] = pair(2);
            if w == 0 || h == 0 {
                break;
            }
            let [x, y] = pair(1);
            if x + w > image.width() as usize || y + h > image.height() as usize {
                result.push(Self::default());
                continue;
            }
            let origin = pair(0).map(|n| n as i32 - 32768);
            let width = w.div_ceil(STEP);
            let mut depth = vec![EMPTY; width * h.div_ceil(STEP)];
            for row in 0..h {
                for col in 0..w {
                    let word =
                        u32::from_le_bytes(image.get_pixel((x + col) as u32, (y + row) as u32).0);
                    if word == 0 {
                        continue;
                    }
                    // In the 30-degree projection, Y = ground - h*cos(30).
                    // Camera depth in ground rows is Y + h/cos(30).
                    let height = ((word >> 18) & 1023) as f32;
                    let d = origin[1] as f32 + row as f32 + height / 0.8660254;
                    let p = &mut depth[row / STEP * width + col / STEP];
                    *p = (*p).max(d.round() as i16);
                }
            }
            result.push(Self {
                origin,
                size: [w, h],
                width,
                depth,
            });
        }
        result
    }

    /// The front patch is the only region receiver() can sample. Long sun
    /// shadows still use the separately authored, wider bounds.
    pub(super) fn front_bounds(&self) -> Option<[f32; 4]> {
        let [w, h] = self.size;
        let [x, y] = self.origin;
        (w > 0 && h > 0).then_some([x as f32, y as f32, x as f32 + w as f32, y as f32 + h as f32])
    }

    // Query only the portion covered by this frame. Two adjacent samples
    // reject isolated high outliers in authored height fields.
    pub(super) fn covers(&self, rect: [f32; 4], camera_depth: f32) -> Option<bool> {
        if self.width == 0 {
            return None;
        }
        let [left, top, right, bottom] = rect;
        let [ox, oy] = self.origin.map(|v| v as f32);
        let x0 = ((left - ox) / STEP as f32).floor() as usize;
        let y0 = ((top - oy) / STEP as f32).floor() as usize;
        let x1 = (((right - ox) / STEP as f32).ceil() as usize).min(self.width);
        let y1 = (((bottom - oy) / STEP as f32).ceil() as usize).min(self.depth.len() / self.width);
        let mut samples = 0;
        for y in y0..y1 {
            let mut previous = false;
            for x in x0..x1 {
                let d = self.depth[y * self.width + x];
                if d != EMPTY {
                    samples += 1;
                }
                let nearer = d != EMPTY && d as f32 >= camera_depth;
                if nearer && previous {
                    return Some(true);
                }
                previous = nearer;
            }
        }
        (samples >= 2).then_some(false)
    }
}

#[cfg(all(test, tests_render_a_r))]
mod tests {
    use super::*;
    #[test]
    fn local_depth_distinguishes_spire_roof_and_air() {
        let roof = Roof {
            origin: [-8, -4],
            size: [15, 7],
            width: 4,
            depth: vec![74, 75, 33, 34, EMPTY, EMPTY, EMPTY, EMPTY],
        };
        assert_eq!(roof.front_bounds(), Some([-8., -4., 7., 3.]));
        assert_eq!(Roof::default().front_bounds(), None);
        assert_eq!(roof.covers([-8., -4., 0., 0.], 52.), Some(true));
        assert_eq!(roof.covers([0., -4., 8., 0.], 52.), Some(false));
        assert_eq!(roof.covers([-8., -4., 8., 0.], 95.), Some(false));
        assert_eq!(roof.covers([-8., 0., 8., 4.], 20.), None);
    }
}
