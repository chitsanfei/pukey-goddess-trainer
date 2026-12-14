//! DLL entry point and worker threads (pipe server, freeze lock, hotkeys).
// Win32 FFI names keep SDK casing; some diagnostic helpers are not on hot paths.
#![allow(non_snake_case, dead_code)]
mod ipc;
mod logging;
mod ue;
mod win;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use win::*;

static HINSTANCE: AtomicUsize = AtomicUsize::new(0);

/// Set by the `quit` IPC command; worker threads observe it and exit.
pub static QUIT: AtomicBool = AtomicBool::new(false);
/// Thread id of the hotkey message loop (for PostThreadMessageW(WM_QUIT)).
pub static HOTKEY_TID: AtomicU32 = AtomicU32::new(0);

#[no_mangle]
pub extern "system" fn DllMain(hinst: HMODULE, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == 1 {
        // DLL_PROCESS_ATTACH
        HINSTANCE.store(hinst as usize, Ordering::SeqCst);
        unsafe {
            CreateThread(
                std::ptr::null_mut(),
                0,
                Some(start_thread),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
            );
        }
    } else if reason == 0 {
        // DLL_PROCESS_DETACH: only signal the worker threads (never join or do
        // any heavy work here, the loader lock is held).
        QUIT.store(true, Ordering::SeqCst);
    }
    1
}

unsafe extern "system" fn start_thread(_p: *mut c_void) -> u32 {
    let hinst = HINSTANCE.load(Ordering::SeqCst) as HMODULE;
    let mut buf = [0u16; 1024];
    let n = GetModuleFileNameW(hinst, buf.as_mut_ptr(), buf.len() as u32);
    let dll_path = if n > 0 {
        std::path::PathBuf::from(from_wide(&buf[..n as usize]))
    } else {
        std::path::PathBuf::from(".")
    };
    let dir = dll_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    logging::set_dir(dir.clone());
    ue::log("payload loaded");
    let pid = GetCurrentProcessId();
    ue::log(&format!("pid={} dll={}", pid, dll_path.display()));

    let ctx = Box::new(ipc::Ctx {
        pid,
        dir,
        disc: std::sync::Mutex::new(None),
        win_req: std::sync::atomic::AtomicBool::new(false),
    });
    let ctx_ptr = Box::into_raw(ctx) as *mut c_void;

    CreateThread(
        std::ptr::null_mut(),
        0,
        Some(pipe_thread),
        ctx_ptr,
        0,
        std::ptr::null_mut(),
    );
    CreateThread(
        std::ptr::null_mut(),
        0,
        Some(lock_thread),
        std::ptr::null_mut(),
        0,
        std::ptr::null_mut(),
    );
    CreateThread(
        std::ptr::null_mut(),
        0,
        Some(hotkey_thread),
        ctx_ptr,
        0,
        std::ptr::null_mut(),
    );
    0
}

unsafe extern "system" fn lock_thread(_p: *mut c_void) -> u32 {
    while !QUIT.load(Ordering::SeqCst) {
        ipc::apply_locks();
        Sleep(8);
    }
    0
}

unsafe extern "system" fn pipe_thread(p: *mut c_void) -> u32 {
    ipc::serve(p as *const ipc::Ctx)
}

unsafe extern "system" fn hotkey_thread(p: *mut c_void) -> u32 {
    let ctx = &*(p as *const ipc::Ctx);
    HOTKEY_TID.store(GetCurrentThreadId(), Ordering::SeqCst);
    let hotkeys: [(i32, u32, &str); 3] = [
        (0xB001, VK_F8, "F8 win"),
        (0xB002, VK_F9, "F9 freeze alcohol"),
        (0xB003, VK_F10, "F10 unfreeze"),
    ];
    for (id, vk, label) in hotkeys {
        if RegisterHotKey(std::ptr::null_mut(), id, 0, vk) == 0 {
            ue::log(&format!("RegisterHotKey({}) failed", label));
        } else {
            ue::log(&format!("hotkey {} registered", label));
        }
    }
    let mut msg: MSG = std::mem::zeroed();
    loop {
        let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
        if r <= 0 {
            break;
        }
        if msg.message == WM_QUIT {
            break;
        }
        if msg.message == WM_HOTKEY {
            let (cmd, label) = match msg.wParam as i32 {
                0xB001 => (protocol::cmd::WIN, "F8 win"),
                0xB002 => (protocol::cmd::FREEZE_PLAYER, "F9 freeze alcohol"),
                0xB003 => (protocol::cmd::UNFREEZE_ALL, "F10 unfreeze"),
                _ => ("", ""),
            };
            if !cmd.is_empty() {
                ue::log(&format!("hotkey {} pressed", label));
                ctx.win_req.store(true, Ordering::SeqCst);
                let r = ipc::handle(ctx, cmd);
                ue::log(&format!("{} -> {}", cmd, r));
                ctx.win_req.store(false, Ordering::SeqCst);
                if r.starts_with("OK") {
                    let (f1, f2) = match cmd {
                        protocol::cmd::WIN => (988u32, 1319u32),
                        protocol::cmd::FREEZE_PLAYER => (660, 880),
                        _ => (440, 330),
                    };
                    Beep(f1, 120);
                    Beep(f2, 120);
                } else {
                    Beep(220, 250);
                }
            }
        } else {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
    for (id, _, _) in hotkeys {
        UnregisterHotKey(std::ptr::null_mut(), id);
    }
    ue::log("hotkey thread exited");
    0
}
