use serde::Serialize;
use std::sync::LazyLock;

// [centre x, centre z, width, depth, height]. The cross-repo smoke test
// compares this asset with the geometry rendered by Core.
type Cover = [f32; 5];
static BLOCKS: LazyLock<Vec<Cover>> =
    LazyLock::new(|| serde_json::from_str(include_str!("pier.json")).unwrap());

#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct Pos {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}
impl Pos {
    pub fn offset(self, v: Self, d: f32) -> Self {
        Self {
            x: self.x + v.x * d,
            y: self.y + v.y * d,
            z: self.z + v.z * d,
        }
    }
    pub fn dist(self, x: f32, z: f32) -> f32 {
        (self.x - x).hypot(self.z - z)
    }
    pub fn slide(&mut self, dx: f32, dz: f32) {
        if !blocked(self.x + dx, self.z, 0.36, 0.) {
            self.x += dx;
        }
        if !blocked(self.x, self.z + dz, 0.36, 0.) {
            self.z += dz;
        }
    }
}

pub(super) fn blocked(x: f32, z: f32, r: f32, y: f32) -> bool {
    x.abs() > 19. - r
        || z.abs() > 23. - r
        || BLOCKS.iter().any(|&[cx, cz, w, d, h]| {
            h > y && (x - cx).abs() < w / 2. + r && (z - cz).abs() < d / 2. + r
        })
}

pub(super) fn floor(p: Pos) -> f32 {
    BLOCKS
        .iter()
        .filter_map(|&[x, z, w, d, h]| {
            (p.y > h && (p.x - x).abs() < w / 2. + 0.085 && (p.z - z).abs() < d / 2. + 0.085)
                .then_some(h + 0.095)
        })
        .fold(0.095, f32::max)
}
pub(super) fn forward(yaw: f32, pitch: f32) -> Pos {
    Pos {
        x: yaw.sin() * pitch.cos(),
        y: pitch.sin(),
        z: -yaw.cos() * pitch.cos(),
    }
}

// Slab intersection with positive ray distances only.
pub(super) fn hit(o: Pos, v: Pos, c: Pos, extent: [f32; 3]) -> f32 {
    let (mut a, mut b) = (0f32, f32::INFINITY);
    for (delta, dir, r) in [
        (c.x - o.x, v.x, extent[0]),
        (c.y - o.y, v.y, extent[1]),
        (c.z - o.z, v.z, extent[2]),
    ] {
        if dir.abs() < 1e-7 {
            if delta.abs() > r {
                return f32::INFINITY;
            }
            continue;
        }
        let l = (delta - r) / dir;
        let u = (delta + r) / dir;
        a = a.max(l.min(u));
        b = b.min(l.max(u));
        if a > b {
            return f32::INFINITY;
        }
    }
    a
}
pub(super) fn cover(o: Pos, v: Pos) -> f32 {
    let max = if v.y < 0. { -o.y / v.y } else { 100. };
    BLOCKS.iter().fold(max, |nearest, &[x, z, w, d, h]| {
        nearest.min(hit(
            o,
            v,
            Pos { x, y: h * 0.5, z },
            [w / 2., h / 2., d / 2.],
        ))
    })
}
pub(super) fn visible(o: Pos, p: Pos) -> bool {
    let v = Pos {
        x: p.x - o.x,
        y: p.y - o.y,
        z: p.z - o.z,
    };
    cover(o, v) >= 1.
}
