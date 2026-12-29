//! Sinky EXTERNAL — shared mem, inject sinky.dll, ImGui color-key overlay.

mod inject;
mod overlay;

use shared::{SinkyShared, MAGIC, MAPPING_NAME};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn main() {
    unsafe {
        let name = wide(MAPPING_NAME);
        let map = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            0,
            std::mem::size_of::<SinkyShared>() as u32,
            PCWSTR(name.as_ptr()),
        )
        .expect("CreateFileMappingW failed");

        let view = MapViewOfFile(
            map,
            FILE_MAP_ALL_ACCESS,
            0,
            0,
            std::mem::size_of::<SinkyShared>(),
        );
        if view.Value.is_null() {
            let _ = CloseHandle(map);
            eprintln!("MapViewOfFile failed");
            std::process::exit(1);
        }

        let shared = &mut *(view.Value as *mut SinkyShared);
        *shared = SinkyShared::default();
        shared.magic = MAGIC;
        shared.enable_airjump = 1;
        shared.enable_chest_esp = 0; // heavy JNI — off by default
        shared.enable_player_esp = 1;
        shared.enable_hitbox = 1;
        shared.hitbox_expand = 0.5;
        shared.enable_flight = 0;
        shared.flight_hspeed = 11.0;
        shared.flight_vspeed = 0.5;
        shared.enable_nofall = 0;
        shared.enable_timer = 0;
        shared.timer_speed = 1.0;
        shared.enable_freecam = 0;
        shared.freecam_hspeed = 8.0;
        shared.freecam_vspeed = 4.0;

        let exe = std::env::current_exe().expect("exe path");
        let dll = exe.with_file_name("sinky.dll");
        if !dll.exists() {
            eprintln!("sinky.dll not found next to exe: {}", dll.display());
            cleanup(view, map);
            std::process::exit(2);
        }

        let pid = match inject::find_mc_pid() {
            Some(p) => p,
            None => {
                eprintln!("Start Fabric 26.1.x first (javaw with >512MB WS)");
                cleanup(view, map);
                std::process::exit(1);
            }
        };
        println!("Injecting into PID {pid}...");
        if !inject::inject_dll(pid, &dll) {
            eprintln!("Inject failed");
            cleanup(view, map);
            std::process::exit(2);
        }
        println!("Injected. Overlay starting...");

        let shared_ptr = shared as *mut SinkyShared;
        if let Err(e) = overlay::run(shared_ptr, pid) {
            eprintln!("overlay error: {e}");
        }

        (*shared_ptr).unload = 1;
        cleanup(view, map);
    }
}

unsafe fn cleanup(view: MEMORY_MAPPED_VIEW_ADDRESS, map: HANDLE) {
    if !view.Value.is_null() {
        let _ = UnmapViewOfFile(view);
    }
    let _ = CloseHandle(map);
}
