//! Find Minecraft process and LoadLibraryW inject.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, OpenProcess, WaitForSingleObject, PROCESS_CREATE_THREAD,
    PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

pub fn find_mc_pid() -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut pe = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut best = 0u32;
        let mut best_ws = 0usize;
        if Process32FirstW(snap, &mut pe).is_ok() {
            loop {
                let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
                let name = String::from_utf16_lossy(&pe.szExeFile[..end]);
                let lower = name.to_ascii_lowercase();
                if lower == "javaw.exe" || lower == "java.exe" {
                    if let Ok(proc) = OpenProcess(
                        PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
                        false,
                        pe.th32ProcessID,
                    ) {
                        let mut pmc = PROCESS_MEMORY_COUNTERS {
                            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                            ..Default::default()
                        };
                        if GetProcessMemoryInfo(proc, &mut pmc, pmc.cb).is_ok() {
                            let ws = pmc.WorkingSetSize;
                            if ws > best_ws && ws > 512 * 1024 * 1024 {
                                best_ws = ws;
                                best = pe.th32ProcessID;
                            }
                        }
                        let _ = CloseHandle(proc);
                    }
                }
                if Process32NextW(snap, &mut pe).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        (best != 0).then_some(best)
    }
}

pub fn inject_dll(pid: u32, dll: &Path) -> bool {
    let dll_w: Vec<u16> = dll
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let bytes = dll_w.len() * 2;

    unsafe {
        let Ok(proc) = OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE
                | PROCESS_VM_READ,
            false,
            pid,
        ) else {
            return false;
        };

        let mem = VirtualAllocEx(
            proc,
            None,
            bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if mem.is_null() {
            let _ = CloseHandle(proc);
            return false;
        }

        let mut written = 0;
        if WriteProcessMemory(proc, mem, dll_w.as_ptr() as _, bytes, Some(&mut written)).is_err() {
            let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
            let _ = CloseHandle(proc);
            return false;
        }

        let Ok(k32) = GetModuleHandleW(windows::core::w!("kernel32.dll")) else {
            let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
            let _ = CloseHandle(proc);
            return false;
        };
        let Some(load) = GetProcAddress(k32, windows::core::s!("LoadLibraryW")) else {
            let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
            let _ = CloseHandle(proc);
            return false;
        };

        let Ok(thread) = CreateRemoteThread(
            proc,
            None,
            0,
            Some(std::mem::transmute(load)),
            Some(mem),
            0,
            None,
        ) else {
            let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
            let _ = CloseHandle(proc);
            return false;
        };

        let _ = WaitForSingleObject(thread, 20_000);
        let mut code = 0u32;
        let _ = GetExitCodeThread(thread, &mut code);
        let _ = CloseHandle(thread);
        let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
        let _ = CloseHandle(proc);
        code != 0
    }
}
