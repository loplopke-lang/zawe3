//! Matrix / manual world-to-screen (yaw −90 offset for manual path).

use std::f64::consts::PI;

/// Column-major JOML layout (16 floats).
#[derive(Clone, Copy, Default)]
pub struct Mat4 {
    pub m: [f32; 16],
}

pub fn mul_mat4(m: &[f32; 16], x: f32, y: f32, z: f32, w: f32) -> (f32, f32, f32, f32) {
    let ox = m[0] * x + m[4] * y + m[8] * z + m[12] * w;
    let oy = m[1] * x + m[5] * y + m[9] * z + m[13] * w;
    let oz = m[2] * x + m[6] * y + m[10] * z + m[14] * w;
    let ow = m[3] * x + m[7] * y + m[11] * z + m[15] * w;
    (ox, oy, oz, ow)
}

pub fn world_to_screen_matrix(
    view: &Mat4,
    proj: &Mat4,
    dx: f64,
    dy: f64,
    dz: f64,
    width: i32,
    height: i32,
) -> Option<(f32, f32)> {
    let (vx, vy, vz, vw) = mul_mat4(
        &view.m,
        dx as f32,
        dy as f32,
        dz as f32,
        1.0,
    );
    let (cx, cy, _cz, cw) = mul_mat4(&proj.m, vx, vy, vz, vw);
    if cw <= 0.001 {
        return None;
    }
    let ndc_x = cx / cw;
    let ndc_y = cy / cw;
    let sx = (ndc_x + 1.0) * 0.5 * width as f32;
    let sy = (1.0 - ndc_y) * 0.5 * height as f32;
    if sx > -200.0 && sy > -200.0 && sx < width as f32 + 200.0 && sy < height as f32 + 200.0 {
        Some((sx, sy))
    } else {
        None
    }
}

/// Manual W2S. MC yaw 0 = +Z (south); apply −90° so camera forward maps correctly.
pub fn world_to_screen(
    wx: f64,
    wy: f64,
    wz: f64,
    cx: f64,
    cy: f64,
    cz: f64,
    yaw: f32,
    pitch: f32,
    fov: f32,
    width: i32,
    height: i32,
) -> Option<(f32, f32)> {
    let dx = wx - cx;
    let dy = wy - cy;
    let dz = wz - cz;

    let yaw_r = (-(yaw as f64) - 90.0) * PI / 180.0;
    let pitch_r = (-(pitch as f64)) * PI / 180.0;

    let x1 = dx * yaw_r.cos() + dz * yaw_r.sin();
    let z1 = dz * yaw_r.cos() - dx * yaw_r.sin();
    let y1 = dy * pitch_r.cos() - z1 * pitch_r.sin();
    let z2 = z1 * pitch_r.cos() + dy * pitch_r.sin();
    if z2 < 0.05 {
        return None;
    }

    let h = if height > 0 { height as f64 } else { 1.0 };
    let f = h / (2.0 * ((fov as f64 * PI / 180.0) / 2.0).tan());
    let sx = (width as f64 / 2.0 + x1 * f / z2) as f32;
    let sy = (height as f64 / 2.0 - y1 * f / z2) as f32;
    if sx > -200.0 && sy > -200.0 && sx < width as f32 + 200.0 && sy < height as f32 + 200.0 {
        Some((sx, sy))
    } else {
        None
    }
}

#[derive(Clone, Copy, Default)]
pub struct EspCam {
    pub view: Mat4,
    pub proj: Mat4,
    pub cx: f64,
    pub cy: f64,
    pub cz: f64,
    pub yaw: f32,
    pub pitch: f32,
    pub fov: f32,
    pub width: i32,
    pub height: i32,
    pub use_matrix: bool,
    pub ok: bool,
}

impl EspCam {
    pub fn project(&self, wx: f64, wy: f64, wz: f64) -> Option<(f32, f32)> {
        if self.use_matrix {
            world_to_screen_matrix(
                &self.view,
                &self.proj,
                wx - self.cx,
                wy - self.cy,
                wz - self.cz,
                self.width,
                self.height,
            )
        } else {
            world_to_screen(
                wx,
                wy,
                wz,
                self.cx,
                self.cy,
                self.cz,
                self.yaw,
                self.pitch,
                self.fov,
                self.width,
                self.height,
            )
        }
    }
}

/// Project AABB corners; returns screen min/max if enough hits.
pub fn aabb_corners_to_screen(
    xs: [f64; 2],
    ys: [f64; 2],
    zs: [f64; 2],
    cam: &EspCam,
) -> Option<(f32, f32, f32, f32)> {
    let mut min_sx = 1e9f32;
    let mut min_sy = 1e9f32;
    let mut max_sx = -1e9f32;
    let mut max_sy = -1e9f32;
    let mut hits = 0;
    for &x in &xs {
        for &y in &ys {
            for &z in &zs {
                if let Some((sx, sy)) = cam.project(x, y, z) {
                    min_sx = min_sx.min(sx);
                    min_sy = min_sy.min(sy);
                    max_sx = max_sx.max(sx);
                    max_sy = max_sy.max(sy);
                    hits += 1;
                }
            }
        }
    }
    if hits < 2 {
        return None;
    }
    let (x1, y1, x2, y2) = (min_sx, min_sy, max_sx, max_sy);
    if (x2 - x1) > 1.0 && (y2 - y1) > 1.0 {
        Some((x1, y1, x2, y2))
    } else {
        None
    }
}
