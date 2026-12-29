//! Sinky hybrid INTERNAL DLL (sinky.dll).
//!
//! DllMain starts a worker thread on attach; detach requests unload.

mod jvmti;
mod mem;
mod w2s;
mod worker;

use once_cell::sync::OnceCell;
use parking_lot::Mutex;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use windows::Win32::Foundation::{BOOL, HMODULE, MAX_PATH, TRUE};
use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
use windows::Win32::System::Threading::{CreateThread, THREAD_CREATION_FLAGS};

pub(crate) static RUN: AtomicBool = AtomicBool::new(false);
pub(crate) static SELF_MODULE: AtomicUsize = AtomicUsize::new(0);
pub(crate) static SHARED_PTR: AtomicUsize = AtomicUsize::new(0);

static LOG_PATH: OnceCell<PathBuf> = OnceCell::new();
static LOG_LOCK: Mutex<()> = Mutex::new(());

fn module_dir(module: HMODULE) -> PathBuf {
    let mut buf = [0u16; MAX_PATH as usize];
    let n = unsafe { GetModuleFileNameW(module, &mut buf) } as usize;
    let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    let pb = PathBuf::from(path);
    pb.parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn log_info(msg: &str) {
    let _g = LOG_LOCK.lock();
    let path = LOG_PATH.get_or_init(|| PathBuf::from("SinkyInternal.log"));
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

unsafe extern "system" fn boot(_param: *mut std::ffi::c_void) -> u32 {
    let module = HMODULE(SELF_MODULE.load(Ordering::SeqCst) as _);
    let dir = module_dir(module);
    let _ = LOG_PATH.set(dir.join("SinkyInternal.log"));
    log_info("Sinky INTERNAL (hybrid) 0.2.0");
    worker::start(module);
    0
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(
    module: HMODULE,
    reason: u32,
    _reserved: *mut std::ffi::c_void,
) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        SELF_MODULE.store(module.0 as usize, Ordering::SeqCst);
        let _ = DisableThreadLibraryCalls(module);
        let _ = CreateThread(None, 0, Some(boot), None, THREAD_CREATION_FLAGS(0), None);
    } else if reason == DLL_PROCESS_DETACH {
        worker::stop(None);
    }
    TRUE
}
