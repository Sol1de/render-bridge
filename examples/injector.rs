//! REN-7 injector: launches an OpenGL host and injects `inject_payload.dll` into it
//! with `CreateRemoteThread(LoadLibraryW)`, the way a client DLL is loaded in production.
//!
//! ```text
//! cargo build --examples
//! target\debug\examples\injector.exe [host.exe]
//! ```
//! Exit code 0 = every check passed. Per-check log: `target\debug\examples\inject_payload.log`,
//! window captures: `target\debug\examples\inject_shots\`.
//!
//! Default host: the in-repo `opengl_test` example (no external app needed). Any other x64
//! OpenGL app can be passed instead, e.g. Dear ImGui's `example_glfw_opengl3` (GLFW, like
//! LWJGL/Minecraft); the payload's host-presents check expects a (0.45, 0.55, 0.60) clear color.
//! Each run injects the DLL, waits for it to finish its scenario and unload itself, and
//! reads its verdict from `inject_payload.log`; the second run proves a fresh load works after
//! a full unload. At the end the host is closed with `WM_CLOSE` and must exit with code 0.

mod common;

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::Duration;

use common::{find_window, wait_for};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, OpenProcess, PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION,
    PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

const DEFAULT_HOST: &str = "opengl_test.exe";
const DLL_NAME: &str = "inject_payload.dll";
const RUNS: usize = 2;

fn main() -> ExitCode {
    match run() {
        Ok(true) => {
            println!("REN-7: ALL RUNS PASSED");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("REN-7: FAILED (see log above)");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("injector error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool, String> {
    let dir = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = dir.parent().ok_or("no exe dir")?;
    let host = std::env::args()
        .nth(1)
        .map_or_else(|| dir.join(DEFAULT_HOST), PathBuf::from);

    let dll = dir.join(DLL_NAME);
    if !dll.is_file() {
        return Err(format!(
            "{} missing, run `cargo build --examples`",
            dll.display()
        ));
    }
    let log_path = dir.join("inject_payload.log");
    let _ = std::fs::remove_file(&log_path);
    let _ = std::fs::remove_dir_all(dir.join("inject_shots"));

    println!("host: {}", host.display());
    let mut cmd = Command::new(&host);
    // A bare file name has an empty parent, which CreateProcess rejects as a directory.
    if let Some(d) = host.parent().filter(|d| !d.as_os_str().is_empty()) {
        cmd.current_dir(d);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start host: {e}"))?;
    let result = drive(&mut child, &dll, &log_path);
    if result.is_err() {
        let _ = child.kill(); // a dropped `Child` keeps running
    }
    result
}

/// Injects every run into the running host, then closes it with `WM_CLOSE`.
fn drive(child: &mut Child, dll: &Path, log_path: &Path) -> Result<bool, String> {
    let pid = child.id();
    let hwnd = wait_for(Duration::from_secs(10), || find_window(pid))
        .ok_or("host window never appeared")?;
    std::thread::sleep(Duration::from_secs(1)); // let the host present a few frames first

    let mut all_ok = true;
    for run in 1..=RUNS {
        println!("--- run {run}: injecting {} into pid {pid}", dll.display());
        inject(pid, dll)?;
        let unloaded = wait_for(Duration::from_secs(60), || {
            let host_dead = child.try_wait().ok().flatten().is_some();
            (host_dead || !module_loaded(pid)).then_some(())
        });
        if child.try_wait().ok().flatten().is_some() {
            println!("FAIL run {run}: host process died");
            return Ok(false);
        }
        let log = std::fs::read_to_string(log_path).unwrap_or_default();
        let section = log.rsplit("=== injection").next().unwrap_or("");
        print!("=== injection{section}");
        // A run that logged nothing must not reuse the previous run's verdict.
        let passed = log.matches("=== injection").count() == run && section.contains("RESULT PASS");
        all_ok &= passed;
        if unloaded.is_none() {
            // LoadLibraryW on a loaded DLL only bumps its refcount: a further run would not start.
            println!("FAIL run {run}: DLL still loaded after 60s, skipping remaining runs");
            all_ok = false;
            break;
        }
    }

    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    let status = wait_for(Duration::from_secs(10), || child.try_wait().ok().flatten());
    match status {
        Some(s) if s.success() => println!("PASS host exited cleanly after unload ({s})"),
        Some(s) => {
            println!("FAIL host exit status {s}");
            all_ok = false;
        }
        None => {
            println!("FAIL host did not exit after WM_CLOSE, killing it");
            let _ = child.kill();
            all_ok = false;
        }
    }
    Ok(all_ok)
}

/// Classic remote LoadLibraryW: kernel32 is mapped at the same address in every process.
fn inject(pid: u32, dll: &Path) -> Result<(), String> {
    let wide: Vec<u16> = dll.as_os_str().encode_wide().chain(Some(0)).collect();
    let bytes = wide.len() * 2;
    unsafe {
        let access = PROCESS_CREATE_THREAD
            | PROCESS_QUERY_INFORMATION
            | PROCESS_VM_OPERATION
            | PROCESS_VM_WRITE
            | PROCESS_VM_READ;
        let process = OpenProcess(access, 0, pid);
        if process.is_null() {
            return Err(format!("OpenProcess({pid}) failed"));
        }
        let result = inject_into(process, pid, &wide, bytes);
        CloseHandle(process);
        result
    }
}

unsafe fn inject_into(process: HANDLE, pid: u32, wide: &[u16], bytes: usize) -> Result<(), String> {
    unsafe {
        let remote = VirtualAllocEx(
            process,
            std::ptr::null(),
            bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote.is_null() {
            return Err("VirtualAllocEx failed".into());
        }
        let mut free_remote = true;
        let result = (|| {
            if WriteProcessMemory(
                process,
                remote,
                wide.as_ptr().cast(),
                bytes,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err("WriteProcessMemory failed".to_string());
            }
            let kernel32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
            let load_library = GetProcAddress(kernel32, c"LoadLibraryW".as_ptr().cast())
                .ok_or("LoadLibraryW not found")?;
            let start: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(load_library);
            let thread = CreateRemoteThread(
                process,
                std::ptr::null(),
                0,
                Some(start),
                remote,
                0,
                std::ptr::null_mut(),
            );
            if thread.is_null() {
                return Err("CreateRemoteThread failed".to_string());
            }
            if WaitForSingleObject(thread, 10_000) != WAIT_OBJECT_0 {
                CloseHandle(thread);
                // LoadLibraryW may still read the path: leak it rather than crash the host.
                free_remote = false;
                return Err("remote LoadLibraryW did not finish within 10s".to_string());
            }
            CloseHandle(thread);
            // The thread exit code only holds the low 32 bits of the HMODULE: ask the module list.
            if !module_loaded(pid) {
                Err("remote LoadLibraryW returned NULL".to_string())
            } else {
                Ok(())
            }
        })();
        if free_remote {
            VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        }
        result
    }
}

fn module_loaded(pid: u32) -> bool {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid);
        if snapshot == INVALID_HANDLE_VALUE {
            return true; // transient (ERROR_BAD_LENGTH): ask again on next poll
        }
        let mut entry: MODULEENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<MODULEENTRY32W>() as u32;
        let mut found = false;
        let mut ok = Module32FirstW(snapshot, &mut entry);
        while ok != 0 && !found {
            let len = entry
                .szModule
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szModule.len());
            found = String::from_utf16_lossy(&entry.szModule[..len]).eq_ignore_ascii_case(DLL_NAME);
            ok = Module32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        found
    }
}
