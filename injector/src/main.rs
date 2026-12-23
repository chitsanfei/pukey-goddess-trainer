//! Trainer entry point: CLI `inject`/`eject` commands and the Win32 GUI.
// Win32 FFI names keep SDK casing; some CLI helpers exist only for diagnostics.
#![allow(non_snake_case, dead_code)]
mod log_queue;
mod sprite;
mod win;

use log_queue::LogQueue;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use win::*;

const TARGET_EXE: &str = "PUKEY_GODDESS_SHOT_TRICK-Win64-Shipping.exe";
const STEAM_URL: &str = "steam://rungameid/4150720";
const WM_APP_CLOSE: u32 = 0x8001;
const TIMER_LOG_DRAIN: usize = 3;
const MB_ICONERROR: u32 = 0x00000010;

static EDIT_HWND: AtomicUsize = AtomicUsize::new(0);
static STATUS_HWND: AtomicUsize = AtomicUsize::new(0);
static SESSION_PID: AtomicU32 = AtomicU32::new(0);
static INJECTED: AtomicBool = AtomicBool::new(false);
static EXITING: AtomicBool = AtomicBool::new(false);
static LAST_WRITE: Mutex<String> = Mutex::new(String::new());
static PENDING_LOGS: Mutex<LogQueue> = Mutex::new(LogQueue::new());
static SPRITE_MEMDC: AtomicUsize = AtomicUsize::new(0);
static SPRITE_BITS: AtomicUsize = AtomicUsize::new(0);
static SPRITE_BMP: AtomicUsize = AtomicUsize::new(0);
static SPRITE_FRAME: AtomicUsize = AtomicUsize::new(0);
static SPRITE_DUE: AtomicU64 = AtomicU64::new(0);

const SPRITE_X: i32 = 672;
const SPRITE_Y: i32 = 120;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        gui();
        return;
    }
    match args[0].as_str() {
        "gui" => gui(),
        "inject" => match inject_flow() {
            Ok(pid) => println!("injected into pid {}", pid),
            Err(e) => println!("ERROR: {}", e),
        },
        "eject" => match eject_flow() {
            Ok(r) => println!("{}", r),
            Err(e) => println!("ERROR: {}", e),
        },
        "ping" | "info" | "dump" | "classes" | "inst" | "funcs" | "read" | "write" | "quit"
        | "win" | "freeze" | "unfreeze" | "locks" | "props" | "freezep" => {
            let cmd = args.join(" ");
            match send_cmd(&cmd) {
                Ok(r) => println!("{}", r),
                Err(e) => println!("ERROR: {}", e),
            }
        }
        "launch" => {
            launch_game();
            println!("launch requested: {}", STEAM_URL);
        }
        other => println!("usage: injector [inject|launch|ping|info|dump|classes <filter>|inst <class>|funcs <class>|read <addr> <len>|write <addr> <bytes...>|win|gui]\nunknown: {}", other),
    }
}

// ---------------------------------------------------------------------------
// process / injection
// ---------------------------------------------------------------------------

fn find_pid(exe_name: &str) -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let name = from_wide(&pe.szExeFile);
                if name.eq_ignore_ascii_case(exe_name) {
                    found = Some(pe.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

fn launch_game() {
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide("open").as_ptr(),
            wide(STEAM_URL).as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        );
    }
}

fn wait_for_pid(exe_name: &str, seconds: u32) -> Option<u32> {
    for _ in 0..seconds * 2 {
        if let Some(pid) = find_pid(exe_name) {
            return Some(pid);
        }
        unsafe { Sleep(500) };
    }
    None
}

fn resolve_dll() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("PUKEY_PAYLOAD_DLL") {
        let pb = PathBuf::from(&p);
        if pb.exists() {
            return Ok(pb);
        }
        return Err(format!("PUKEY_PAYLOAD_DLL does not exist: {}", p));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    for _ in 0..5 {
        let cand = dir.join("payload.dll");
        if cand.exists() {
            return Ok(cand);
        }
        let cand2 = dir.join("target").join("release").join("payload.dll");
        if cand2.exists() {
            return Ok(cand2);
        }
        match dir.parent() {
            Some(p) => dir = p.to_path_buf(),
            None => break,
        }
    }
    Err("payload.dll not found (build with: cargo build --release -p payload)".to_string())
}

fn inject(pid: u32, dll: &Path) -> Result<(), String> {
    let dll_abs = std::fs::canonicalize(dll).map_err(|e| format!("canonicalize: {}", e))?;
    // strip \\?\ prefix for the target process
    let mut s = dll_abs.to_string_lossy().to_string();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    let wpath = wide(&s);
    unsafe {
        let h = OpenProcess(PROCESS_ALL_ACCESS, 0, pid);
        if h.is_null() {
            return Err(format!(
                "OpenProcess failed, GetLastError={}",
                GetLastError()
            ));
        }
        let size = wpath.len() * 2;
        let remote = VirtualAllocEx(
            h,
            std::ptr::null_mut(),
            size,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote.is_null() {
            CloseHandle(h);
            return Err(format!(
                "VirtualAllocEx failed, GetLastError={}",
                GetLastError()
            ));
        }
        let mut written: usize = 0;
        if WriteProcessMemory(
            h,
            remote,
            wpath.as_ptr() as *const c_void,
            size,
            &mut written,
        ) == 0
        {
            CloseHandle(h);
            return Err(format!(
                "WriteProcessMemory failed, GetLastError={}",
                GetLastError()
            ));
        }
        let k32 = GetModuleHandleW(wide("kernel32.dll").as_ptr());
        let load = GetProcAddress(k32, c"LoadLibraryW".as_ptr().cast());
        if load.is_null() {
            CloseHandle(h);
            return Err("LoadLibraryW not found".to_string());
        }
        let start: Option<unsafe extern "system" fn(*mut c_void) -> u32> =
            Some(std::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(*mut c_void) -> u32,
            >(load));
        let t = CreateRemoteThread(
            h,
            std::ptr::null_mut(),
            0,
            start,
            remote,
            0,
            std::ptr::null_mut(),
        );
        if t.is_null() {
            CloseHandle(h);
            return Err(format!(
                "CreateRemoteThread failed, GetLastError={}",
                GetLastError()
            ));
        }
        WaitForSingleObject(t, 15_000);
        let mut code: u32 = 0;
        GetExitCodeThread(t, &mut code);
        CloseHandle(t);
        CloseHandle(h);
        if code == 0 {
            return Err(
                "LoadLibraryW returned NULL in target (check dll architecture)".to_string(),
            );
        }
        Ok(())
    }
}

fn find_module(pid: u32, module_name: &str) -> Option<(usize, u32)> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap as isize == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        let mut found = None;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                if from_wide(&me.szModule).eq_ignore_ascii_case(module_name) {
                    found = Some((me.modBaseAddr as usize, me.modBaseSize));
                    break;
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

/// Ask the payload to stop its threads, then unload payload.dll from the target
/// with a remote FreeLibrary. The game keeps running and the DLL file unlocks.
fn eject_flow() -> Result<String, String> {
    let pid = find_pid(TARGET_EXE).ok_or("game is not running")?;
    let mut stop = String::from("(pipe not available; freeing regardless)");
    if let Ok(r) = send_cmd_raw(pid, "quit") {
        stop = r;
    }
    unsafe { Sleep(600) };
    let (base, size) =
        find_module(pid, "payload.dll").ok_or("payload.dll is not loaded in the target")?;
    unsafe {
        let h = OpenProcess(PROCESS_ALL_ACCESS, 0, pid);
        if h.is_null() {
            return Err(format!(
                "OpenProcess failed, GetLastError={}",
                GetLastError()
            ));
        }
        let k32 = GetModuleHandleW(wide("kernel32.dll").as_ptr());
        let free = GetProcAddress(k32, c"FreeLibrary".as_ptr().cast());
        if free.is_null() {
            CloseHandle(h);
            return Err("FreeLibrary not found".to_string());
        }
        let start: Option<unsafe extern "system" fn(*mut c_void) -> u32> =
            Some(std::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(*mut c_void) -> u32,
            >(free));
        let t = CreateRemoteThread(
            h,
            std::ptr::null_mut(),
            0,
            start,
            base as *mut c_void,
            0,
            std::ptr::null_mut(),
        );
        if t.is_null() {
            let e = GetLastError();
            CloseHandle(h);
            return Err(format!("CreateRemoteThread failed, GetLastError={}", e));
        }
        WaitForSingleObject(t, 10_000);
        let mut code: u32 = 0;
        GetExitCodeThread(t, &mut code);
        CloseHandle(t);
        CloseHandle(h);
        if code == 0 {
            return Err(format!(
                "FreeLibrary({:#X}) failed in target (size={:#X})",
                base, size
            ));
        }
        Ok(format!(
            "quit: {}\nFreeLibrary 0x{:X} (size 0x{:X}) -> {}",
            stop, base, size, code
        ))
    }
}

fn inject_flow() -> Result<u32, String> {
    let pid = match find_pid(TARGET_EXE) {
        Some(p) => p,
        None => {
            launch_game();
            wait_for_pid(TARGET_EXE, 120).ok_or("game process not found (launch it, then retry)")?
        }
    };
    // Already injected (e.g. loaded earlier or by another trainer window)?
    if let Some(h) = try_connect(pid) {
        unsafe { CloseHandle(h) };
        return Ok(pid);
    }
    let dll = resolve_dll()?;
    inject(pid, &dll)?;
    // give the payload a moment to create its pipe
    unsafe { Sleep(300) };
    Ok(pid)
}

// ---------------------------------------------------------------------------
// pipe client
// ---------------------------------------------------------------------------

fn pipe_name(pid: u32) -> Vec<u16> {
    wide(&protocol::pipe_name(pid))
}

fn try_connect(pid: u32) -> Option<HANDLE> {
    unsafe {
        let h = CreateFileW(
            pipe_name(pid).as_ptr(),
            0x80000000 | 0x40000000,
            0,
            std::ptr::null_mut(),
            3,
            0x80,
            std::ptr::null_mut(),
        );
        if h as isize == INVALID_HANDLE_VALUE || h.is_null() {
            None
        } else {
            Some(h)
        }
    }
}

fn connect_retry(pid: u32) -> Option<HANDLE> {
    for _ in 0..50 {
        if let Some(h) = try_connect(pid) {
            return Some(h);
        }
        unsafe { Sleep(100) };
    }
    None
}

fn send_cmd_raw(pid: u32, cmd: &str) -> Result<String, String> {
    let h = connect_retry(pid).ok_or("payload pipe not available (not injected?)")?;
    unsafe {
        let mut buf = cmd.as_bytes().to_vec();
        buf.push(b'\n');
        let mut written: u32 = 0;
        if WriteFile(
            h,
            buf.as_ptr() as *const c_void,
            buf.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) == 0
        {
            CloseHandle(h);
            return Err(format!("WriteFile failed, GetLastError={}", GetLastError()));
        }
        let mut out: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 65536];
        loop {
            let mut read: u32 = 0;
            let ok = ReadFile(
                h,
                chunk.as_mut_ptr() as *mut c_void,
                chunk.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            );
            if ok == 0 || read == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..read as usize]);
            if out
                .windows(protocol::RESPONSE_END.len())
                .any(|w| w == protocol::RESPONSE_END.as_bytes())
            {
                break;
            }
        }
        CloseHandle(h);
        let s = String::from_utf8_lossy(&out).to_string();
        Ok(s.trim_end()
            .trim_end_matches(protocol::RESPONSE_END)
            .trim_end()
            .to_string())
    }
}

fn send_cmd(cmd: &str) -> Result<String, String> {
    let pid = find_pid(TARGET_EXE).ok_or("game is not running")?;
    match try_connect(pid) {
        Some(h) => {
            unsafe { CloseHandle(h) };
        }
        None => {
            inject_flow()?;
        }
    }
    send_cmd_raw(pid, cmd)
}

// ---------------------------------------------------------------------------
// GUI
// ---------------------------------------------------------------------------

/// Queue one log line for the UI thread. Background threads never touch
/// window handles: the UI timer drains the bounded queue in batches, so a
/// failed wake-up cannot strand lines and a destroyed window cannot receive
/// updates through a stale handle.
fn append_ui(text: &str) {
    PENDING_LOGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(text);
}

/// Append raw text to the edit control. Runs on the UI thread only.
fn append_edit_raw(text: &str) {
    let hwnd = EDIT_HWND.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    let w = wide(text);
    unsafe {
        let h = hwnd as *mut c_void;
        SendMessageW(h, EM_SETSEL, usize::MAX, -1);
        SendMessageW(h, EM_REPLACESEL, 0, w.as_ptr() as isize);
    }
}

/// Drain queued log lines into the edit control on the UI thread.
fn drain_pending_logs() {
    let batch = {
        let mut q = PENDING_LOGS.lock().unwrap_or_else(|e| e.into_inner());
        q.take_batch()
    };
    if !batch.is_empty() {
        append_edit_raw(&batch);
    }
}

fn run_async(label: &'static str, f: fn() -> Result<String, String>) {
    append_ui(&format!("> {}", label));
    std::thread::spawn(move || match f() {
        Ok(r) => append_ui(&r),
        Err(e) => append_ui(&format!("ERROR: {}", e)),
    });
}

fn set_status(text: &str) {
    let hwnd = STATUS_HWND.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    let w = wide(text);
    unsafe { SendMessageW(hwnd as *mut c_void, WM_SETTEXT, 0, w.as_ptr() as isize) };
}

fn set_last_write(s: &str) {
    if let Ok(mut v) = LAST_WRITE.lock() {
        *v = s.to_string();
    }
}

fn refresh_status() {
    let pid = find_pid(TARGET_EXE);
    let last = LAST_WRITE.lock().map(|v| v.clone()).unwrap_or_default();
    let text = match pid {
        None => "状态：游戏未运行".to_string(),
        Some(p) => {
            let injected =
                INJECTED.load(Ordering::SeqCst) && SESSION_PID.load(Ordering::SeqCst) == p;
            if injected {
                if last.is_empty() {
                    format!("状态：已附加 PID {} · 已注入 payload.dll", p)
                } else {
                    format!("状态：已附加 PID {} · 已注入 · {}", p, last)
                }
            } else {
                format!("状态：已找到 PID {} · 未注入", p)
            }
        }
    };
    set_status(&text);
}

fn mark_injected() {
    if let Some(pid) = find_pid(TARGET_EXE) {
        SESSION_PID.store(pid, Ordering::SeqCst);
    }
    INJECTED.store(true, Ordering::SeqCst);
}

/// If a payload is already loaded (e.g. injected by an earlier run), detect it
/// through its pipe so the status bar does not claim "未注入".
fn probe_existing() {
    if let Some(pid) = find_pid(TARGET_EXE) {
        if let Some(h) = try_connect(pid) {
            unsafe { CloseHandle(h) };
            SESSION_PID.store(pid, Ordering::SeqCst);
            INJECTED.store(true, Ordering::SeqCst);
            set_last_write("已注入");
        }
    }
}

fn run_cmd_async(label: &'static str, cmd: &'static str, on_ok: Option<&'static str>) {
    append_ui(&format!("> {}", label));
    std::thread::spawn(move || {
        match send_cmd(cmd) {
            Ok(r) => {
                append_ui(&r);
                if r.starts_with("OK") {
                    mark_injected();
                    if let Some(s) = on_ok {
                        set_last_write(s);
                    }
                }
            }
            Err(e) => append_ui(&format!("ERROR: {}", e)),
        }
        refresh_status();
    });
}

fn run_win_async() {
    append_ui("> win");
    std::thread::spawn(|| {
        match send_cmd(protocol::cmd::WIN) {
            Ok(r) => {
                append_ui(&r);
                if r.starts_with("OK win\n") {
                    mark_injected();
                    set_last_write("写入：FEMME=999 / YOU=0");
                } else if r.starts_with("OK") {
                    mark_injected();
                }
            }
            Err(e) => append_ui(&format!("ERROR: {}", e)),
        }
        refresh_status();
    });
}

/// Quit the payload (stop its threads + FreeLibrary), then close the window.
/// If the game is not running or the DLL is not loaded this still closes.
fn begin_exit(hwnd: *mut c_void) {
    if EXITING.swap(true, Ordering::SeqCst) {
        return;
    }
    append_ui("> exit");
    set_status("状态：正在退出…");
    let hw = hwnd as usize;
    std::thread::spawn(move || {
        match eject_flow() {
            Ok(s) => append_ui(&s),
            Err(e) => append_ui(&format!("exit: {}", e)),
        }
        INJECTED.store(false, Ordering::SeqCst);
        SESSION_PID.store(0, Ordering::SeqCst);
        set_last_write("");
        unsafe { PostMessageW(hw as *mut c_void, WM_APP_CLOSE, 0, 0) };
    });
}

/// Decode one RLE frame (u16 count + u32 pixel) into the DIB section.
fn decode_frame(idx: usize) {
    let bits = SPRITE_BITS.load(Ordering::SeqCst) as *mut u32;
    if bits.is_null() {
        return;
    }
    let data = sprite::DATA[idx % sprite::FRAMES];
    let total = (sprite::W * sprite::H) as usize;
    let mut p = 0usize;
    let mut i = 0usize;
    while i + 6 <= data.len() && p < total {
        let count = u16::from_le_bytes([data[i], data[i + 1]]) as usize;
        let px = u32::from_le_bytes([data[i + 2], data[i + 3], data[i + 4], data[i + 5]]);
        i += 6;
        let end = (p + count).min(total);
        unsafe {
            while p < end {
                *bits.add(p) = px;
                p += 1;
            }
        }
    }
}

fn setup_sprite() {
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if dc.is_null() {
            return;
        }
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = sprite::W;
        bi.bmiHeader.biHeight = -sprite::H;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = 0;
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bmp.is_null() {
            DeleteDC(dc);
            return;
        }
        SelectObject(dc, bmp);
        SPRITE_MEMDC.store(dc as usize, Ordering::SeqCst);
        SPRITE_BITS.store(bits as usize, Ordering::SeqCst);
        SPRITE_BMP.store(bmp as usize, Ordering::SeqCst);
        decode_frame(0);
        SPRITE_DUE.store(
            GetTickCount64() + sprite::DELAYS[0] as u64,
            Ordering::SeqCst,
        );
    }
}

fn animate(hwnd: *mut c_void) {
    let mem = SPRITE_MEMDC.load(Ordering::SeqCst);
    if mem == 0 {
        return;
    }
    let now = unsafe { GetTickCount64() };
    if now < SPRITE_DUE.load(Ordering::SeqCst) {
        return;
    }
    let f = (SPRITE_FRAME.load(Ordering::SeqCst) + 1) % sprite::FRAMES;
    SPRITE_FRAME.store(f, Ordering::SeqCst);
    decode_frame(f);
    SPRITE_DUE.store(now + sprite::DELAYS[f] as u64, Ordering::SeqCst);
    let rc = RECT {
        left: SPRITE_X,
        top: SPRITE_Y,
        right: SPRITE_X + sprite::W,
        bottom: SPRITE_Y + sprite::H,
    };
    unsafe { InvalidateRect(hwnd, &rc, 0) };
}

fn paint_sprite(hwnd: *mut c_void) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(hwnd, &mut ps);
        let rc = RECT {
            left: SPRITE_X,
            top: SPRITE_Y,
            right: SPRITE_X + sprite::W,
            bottom: SPRITE_Y + sprite::H,
        };
        FillRect(dc, &rc, GetSysColorBrush(COLOR_BTNFACE));
        let mem = SPRITE_MEMDC.load(Ordering::SeqCst) as HDC;
        if !mem.is_null() {
            let bf = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA,
            };
            AlphaBlend(
                dc,
                SPRITE_X,
                SPRITE_Y,
                sprite::W,
                sprite::H,
                mem,
                0,
                0,
                sprite::W,
                sprite::H,
                bf,
            );
        }
        EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn wndproc(
    hwnd: *mut c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u32;
            match id {
                101 => run_async("inject", || {
                    inject_flow().map(|p| {
                        SESSION_PID.store(p, Ordering::SeqCst);
                        INJECTED.store(true, Ordering::SeqCst);
                        set_last_write("");
                        refresh_status();
                        format!("injected into pid {}", p)
                    })
                }),
                102 => run_async("dump", || send_cmd("dump")),
                103 => run_win_async(),
                104 => run_async("info", || send_cmd("info")),
                105 => {
                    // Clear removes lines whose push completed before this
                    // lock; worker lines arriving afterwards are queued
                    // normally and shown on the next drain. Pre-clear
                    // truncation/drop notices are suppressed too.
                    PENDING_LOGS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    let hwnd = EDIT_HWND.load(Ordering::SeqCst) as *mut c_void;
                    if !hwnd.is_null() {
                        SendMessageW(hwnd, WM_SETTEXT, 0, wide("").as_ptr() as isize);
                    }
                }
                106 => run_cmd_async(
                    "freeze",
                    protocol::cmd::FREEZE_PLAYER,
                    Some("已锁定：YOU=0"),
                ),
                107 => run_cmd_async("unfreeze", protocol::cmd::UNFREEZE_ALL, Some("已解除锁定")),
                108 => begin_exit(hwnd),
                _ => {}
            }
            0
        }
        WM_TIMER => {
            match wparam {
                1 => refresh_status(),
                2 => animate(hwnd),
                TIMER_LOG_DRAIN => drain_pending_logs(),
                _ => {}
            }
            0
        }
        WM_PAINT => {
            paint_sprite(hwnd);
            0
        }
        WM_CLOSE => {
            begin_exit(hwnd);
            0
        }
        WM_APP_CLOSE => {
            unsafe { KillTimer(hwnd, 1) };
            unsafe { KillTimer(hwnd, TIMER_LOG_DRAIN) };
            // Stop accepting late worker logs first, then flush everything
            // already enqueued to the edit control while it is still alive.
            // Runs on the UI thread before DestroyWindow: no stale HWND, no
            // cross-thread wait, and the exit sequence is unchanged.
            PENDING_LOGS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .close();
            drain_pending_logs();
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // Any destroy path stops accepting logs; drop the handle so late
            // drains never reach a stale HWND and clear any remaining lines
            // (a normal close already drained them in WM_APP_CLOSE).
            EDIT_HWND.store(0, Ordering::SeqCst);
            let mut logs = PENDING_LOGS.lock().unwrap_or_else(|e| e.into_inner());
            logs.close();
            logs.clear();
            drop(logs);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn fail_log_timer(reason: &str, err: u32) -> ! {
    let text = wide(&format!("{}（GetLastError={}）。", reason, err));
    let caption = wide("PUKEY GODDESS SHOT TRICK - Trainer");
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_ICONERROR,
        );
    }
    std::process::exit(1);
}

fn gui() {
    unsafe {
        let con = GetConsoleWindow();
        if !con.is_null() {
            ShowWindow(con, SW_HIDE);
        }
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = wide("PukeyTrainerWnd");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = cls.as_ptr();
        wc.hCursor = std::ptr::null_mut();
        wc.hbrBackground = GetSysColorBrush(COLOR_BTNFACE);
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            wide("PUKEY GODDESS SHOT TRICK - Trainer").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            120,
            120,
            940,
            600,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );

        let btn = |text: &str, x: i32, y: i32, id: usize| -> *mut c_void {
            CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                wide(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
                x,
                y,
                110,
                30,
                hwnd,
                id as *mut c_void,
                hinst,
                std::ptr::null_mut(),
            )
        };
        btn("1. Inject", 12, 12, 101);
        btn("2. Dump", 132, 12, 102);
        btn("3. Win", 252, 12, 103);
        btn("Info", 372, 12, 104);
        btn("Clear", 492, 12, 105);
        btn("Freeze Alcohol", 12, 48, 106);
        btn("Unfreeze", 132, 48, 107);
        btn("4. Exit", 492, 48, 108);

        let edit = CreateWindowExW(
            0,
            wide("EDIT").as_ptr(),
            wide("").as_ptr(),
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_VSCROLL
                | ES_MULTILINE
                | ES_AUTOVSCROLL
                | ES_READONLY,
            12,
            88,
            636,
            384,
            hwnd,
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        EDIT_HWND.store(edit as usize, Ordering::SeqCst);

        let status = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide("状态：启动中…").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_BORDER,
            12,
            482,
            636,
            24,
            hwnd,
            1000 as *mut c_void,
            hinst,
            std::ptr::null_mut(),
        );
        STATUS_HWND.store(status as usize, Ordering::SeqCst);

        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide("PUKEY GODDESS").as_ptr(),
            WS_CHILD | WS_VISIBLE,
            SPRITE_X,
            SPRITE_Y - 26,
            sprite::W,
            22,
            hwnd,
            1001 as *mut c_void,
            hinst,
            std::ptr::null_mut(),
        );
        setup_sprite();
        SetTimer(hwnd, 1, 1000, std::ptr::null_mut());
        SetTimer(hwnd, 2, 15, std::ptr::null_mut());
        let drain_timer = SetTimer(hwnd, TIMER_LOG_DRAIN, 50, std::ptr::null_mut());
        let drain_timer_err = GetLastError();
        if let Err(reason) = log_queue::validate_drain_timer(drain_timer) {
            DestroyWindow(hwnd);
            fail_log_timer(&reason, drain_timer_err);
        }
        probe_existing();
        refresh_status();
        append_ui("PUKEY GODDESS SHOT TRICK trainer");
        append_ui("1) Start the game  2) Inject  3) Win");
        append_ui("in-game hotkeys: F8 = win, F9 = freeze your alcohol, F10 = unfreeze");
        append_ui("Win writes FEMME AlcoholCurrent=999 and YOU=0, then the game judges the loss.");
        append_ui("Exit unloads payload.dll and closes the trainer; the game keeps running.");
        append_ui(&format!("target: {}", TARGET_EXE));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
