//! Shared memory layout — must match C++ SinkyShared exactly (pack(1)).

use std::ffi::c_char;

pub const MAGIC: u32 = 0x594B_4E53; // 'SNKY'
pub const MAPPING_NAME: &str = "Local\\SinkyHybridShared";

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SinkyChest {
    pub sx: f32,
    pub sy: f32,
    pub ok: u8,
    pub pad: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SinkyPlayer {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub hp: f32,
    pub max_hp: f32,
    pub ok: u8,
    pub pad: [u8; 3],
}

#[repr(C)]
pub struct SinkyShared {
    pub magic: u32,
    pub ready: u32,
    pub jni_ok: u32,
    pub enable_airjump: u32,
    pub enable_chest_esp: u32,
    pub enable_player_esp: u32,
    pub enable_hitbox: u32,
    pub unload: u32,
    pub chest_count: i32,
    pub chest_onscreen: i32,
    pub player_count: i32,
    pub player_onscreen: i32,
    pub hitbox_players: i32,
    pub fb_w: i32,
    pub fb_h: i32,
    pub hitbox_expand: f32,

    // --- movement ---
    pub enable_flight: u32,
    pub flight_hspeed: f32,
    pub flight_vspeed: f32,
    pub enable_nofall: u32,
    pub enable_timer: u32,
    pub timer_speed: f32,
    pub enable_freecam: u32,
    pub freecam_hspeed: f32,
    pub freecam_vspeed: f32,
    pub freecam_active: u32,
    pub freecam_dist: f32,

    // --- fastbreak ---
    pub enable_fastbreak: u32,
    pub fastbreak_mult: f32,
    pub fastbreak_key: u32,
    pub mc_version: [c_char; 32],

    pub chests: [SinkyChest; 256],
    pub players: [SinkyPlayer; 64],
    pub status: [c_char; 128],
}

impl Default for SinkyShared {
    fn default() -> Self {
        Self {
            magic: MAGIC,
            ready: 0,
            jni_ok: 0,
            enable_airjump: 1,
            enable_chest_esp: 1,
            enable_player_esp: 1,
            enable_hitbox: 1,
            unload: 0,
            chest_count: 0,
            chest_onscreen: 0,
            player_count: 0,
            player_onscreen: 0,
            hitbox_players: 0,
            fb_w: 0,
            fb_h: 0,
            hitbox_expand: 0.5,
            enable_flight: 0,
            flight_hspeed: 11.0,
            flight_vspeed: 0.5,
            enable_nofall: 0,
            enable_timer: 0,
            timer_speed: 1.0,
            enable_freecam: 0,
            freecam_hspeed: 8.0,
            freecam_vspeed: 4.0,
            freecam_active: 0,
            freecam_dist: 0.0,
            enable_fastbreak: 0,
            fastbreak_mult: 4.0,
            fastbreak_key: 0,
            mc_version: [0; 32],
            chests: [SinkyChest::default(); 256],
            players: [SinkyPlayer::default(); 64],
            status: [0; 128],
        }
    }
}

impl SinkyShared {
    pub fn set_status(&mut self, s: &str) {
        self.status = [0; 128];
        for (i, b) in s.bytes().take(127).enumerate() {
            self.status[i] = b as c_char;
        }
    }

    pub fn status_str(&self) -> String {
        let bytes: Vec<u8> = self
            .status
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn set_version(&mut self, s: &str) {
        self.mc_version = [0; 32];
        for (i, b) in s.bytes().take(31).enumerate() {
            self.mc_version[i] = b as c_char;
        }
    }

    pub fn version_str(&self) -> String {
        let bytes: Vec<u8> = self
            .mc_version
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn layout_nonzero() {
        assert!(size_of::<SinkyShared>() > 1000);
    }

    #[test]
    fn movement_defaults_sane() {
        let s = SinkyShared::default();
        assert_eq!(s.enable_flight, 0);
        assert_eq!(s.enable_freecam, 0);
        assert!((s.timer_speed - 1.0).abs() < f32::EPSILON);
        assert!(s.flight_hspeed > 0.0 && s.freecam_hspeed > 0.0);
    }
}
