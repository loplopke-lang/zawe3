//! Shared-memory mapping for Local\\SinkyHybridShared.

use shared::{SinkyShared, MAGIC, MAPPING_NAME};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[inline]
pub unsafe fn packed_read<T: Copy>(p: *const T) -> T {
    p.read_unaligned()
}

#[inline]
pub unsafe fn packed_write<T: Copy>(p: *mut T, val: T) {
    p.write_unaligned(val)
}

pub struct SharedMap {
    handle: HANDLE,
    pub ptr: *mut SinkyShared,
}

impl SharedMap {
    pub fn open() -> Option<Self> {
        let name = to_wide(MAPPING_NAME);
        let name_pc = PCWSTR(name.as_ptr());

        let handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, name_pc) }
            .ok()
            .filter(|h| !h.is_invalid())
            .or_else(|| {
                unsafe {
                    CreateFileMappingW(
                        INVALID_HANDLE_VALUE,
                        None,
                        PAGE_READWRITE,
                        0,
                        std::mem::size_of::<SinkyShared>() as u32,
                        name_pc,
                    )
                }
                .ok()
                .filter(|h| !h.is_invalid())
            })?;

        let view = unsafe {
            MapViewOfFile(
                handle,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                std::mem::size_of::<SinkyShared>(),
            )
        };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(handle) };
            return None;
        }

        let ptr = view.Value as *mut SinkyShared;
        unsafe {
            let magic = packed_read(ptr::addr_of!((*ptr).magic));
            if magic != MAGIC {
                ptr.write_bytes(0, 1);
                packed_write(ptr::addr_of_mut!((*ptr).magic), MAGIC);
                packed_write(ptr::addr_of_mut!((*ptr).enable_airjump), 1);
                packed_write(ptr::addr_of_mut!((*ptr).enable_chest_esp), 0);
                packed_write(ptr::addr_of_mut!((*ptr).enable_player_esp), 1);
                packed_write(ptr::addr_of_mut!((*ptr).enable_hitbox), 1);
                packed_write(ptr::addr_of_mut!((*ptr).hitbox_expand), 0.5f32);
                packed_write(ptr::addr_of_mut!((*ptr).enable_flight), 0);
                packed_write(ptr::addr_of_mut!((*ptr).flight_hspeed), 11.0f32);
                packed_write(ptr::addr_of_mut!((*ptr).flight_vspeed), 0.5f32);
                packed_write(ptr::addr_of_mut!((*ptr).enable_nofall), 0);
                packed_write(ptr::addr_of_mut!((*ptr).enable_timer), 0);
                packed_write(ptr::addr_of_mut!((*ptr).timer_speed), 1.0f32);
                packed_write(ptr::addr_of_mut!((*ptr).enable_freecam), 0);
                packed_write(ptr::addr_of_mut!((*ptr).freecam_hspeed), 8.0f32);
                packed_write(ptr::addr_of_mut!((*ptr).freecam_vspeed), 4.0f32);
                packed_write(ptr::addr_of_mut!((*ptr).freecam_active), 0);
                packed_write(ptr::addr_of_mut!((*ptr).freecam_dist), 0.0f32);
            }
            packed_write(ptr::addr_of_mut!((*ptr).ready), 1);
        }
        set_status(ptr, "internal ready");
        Some(Self { handle, ptr })
    }

    pub fn close(self) {
        unsafe {
            if !self.ptr.is_null() {
                packed_write(ptr::addr_of_mut!((*self.ptr).ready), 0);
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr as *mut _,
                });
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn set_status(shared: *mut SinkyShared, s: &str) {
    if shared.is_null() {
        return;
    }
    unsafe {
        let status = ptr::addr_of_mut!((*shared).status);
        *status = [0; 128];
        for (i, b) in s.bytes().take(127).enumerate() {
            (*status)[i] = b as std::ffi::c_char;
        }
    }
}
