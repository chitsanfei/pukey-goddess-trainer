//! Named-pipe command server: discovery, win, freeze and diagnostic commands.
#![allow(dead_code)]
use crate::ue::{self, Discovery, Mem};
use crate::win::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub struct Ctx {
    pub pid: u32,
    pub dir: std::path::PathBuf,
    pub disc: Mutex<Option<Discovery>>,
    pub win_req: AtomicBool,
}

fn invalid_handle(h: HANDLE) -> bool {
    h.is_null() || h as isize == -1
}

pub fn serve(ctx: *const Ctx) -> u32 {
    unsafe {
        let ctx = &*ctx;
        let name = wide(&protocol::pipe_name(ctx.pid));
        let connect_event = CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null());
        loop {
            if crate::QUIT.load(Ordering::SeqCst) {
                break;
            }
            let h = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                1 << 20,
                1 << 20,
                0,
                std::ptr::null_mut(),
            );
            if invalid_handle(h) {
                ue::log("CreateNamedPipeW failed");
                Sleep(1000);
                continue;
            }
            // Overlapped connect so the quit signal is observed even when no
            // client is attached; the thread must never block the unload.
            ue::log("pipe: waiting for client");
            let mut connected = false;
            while !crate::QUIT.load(Ordering::SeqCst) {
                let mut ov: OVERLAPPED = std::mem::zeroed();
                ov.hEvent = connect_event;
                ResetEvent(connect_event);
                let ok = ConnectNamedPipe(h, &mut ov as *mut OVERLAPPED as *mut c_void);
                if ok != 0 {
                    connected = true;
                    break;
                }
                let err = GetLastError();
                if err == ERROR_PIPE_CONNECTED {
                    connected = true;
                    break;
                }
                if err == ERROR_IO_PENDING {
                    let w = WaitForSingleObject(connect_event, 150);
                    if w == WAIT_OBJECT_0 {
                        let mut n: u32 = 0;
                        if GetOverlappedResult(h, &mut ov, &mut n, 1) != 0 {
                            connected = true;
                            break;
                        }
                    }
                }
                Sleep(10);
            }
            if !connected {
                DisconnectNamedPipe(h);
                CloseHandle(h);
                break;
            }
            ue::log("pipe: client connected");
            let mut line_buf: Vec<u8> = Vec::new();
            loop {
                let mut buf = [0u8; 8192];
                let mut read: u32 = 0;
                let ok = ReadFile(
                    h,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read,
                    std::ptr::null_mut(),
                );
                if ok == 0 || read == 0 {
                    break;
                }
                line_buf.extend_from_slice(&buf[..read as usize]);
                while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = line_buf.drain(..=pos).collect();
                    let text = String::from_utf8_lossy(&line);
                    let cmd = text.trim();
                    if cmd.is_empty() {
                        continue;
                    }
                    ue::log(&format!("pipe cmd: {}", cmd));
                    let mut resp =
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            handle(ctx, cmd)
                        })) {
                            Ok(r) => r,
                            Err(_) => "ERR: panic in handler".to_string(),
                        };
                    resp.push_str(&format!("\n{}\n", protocol::RESPONSE_END));
                    let mut written: u32 = 0;
                    let _ = WriteFile(
                        h,
                        resp.as_ptr() as *const c_void,
                        resp.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    );
                    if crate::QUIT.load(Ordering::SeqCst) {
                        break;
                    }
                }
                if crate::QUIT.load(Ordering::SeqCst) {
                    break;
                }
            }
            DisconnectNamedPipe(h);
            CloseHandle(h);
            ue::log("pipe: client disconnected");
        }
        if !connect_event.is_null() {
            CloseHandle(connect_event);
        }
        ue::log("pipe thread exited");
        0
    }
}

pub fn handle(ctx: &Ctx, cmd: &str) -> String {
    let mut it = cmd.split_whitespace();
    let verb = it.next().unwrap_or("").to_ascii_lowercase();
    match verb.as_str() {
        "ping" => format!("PONG pid={}", ctx.pid),
        "info" => {
            let mem = Mem::new();
            format!(
                "pid={}\nmodule_base=0x{:X}\nmodule_end=0x{:X}\nmodule_size=0x{:X}\nregions={}\ndll_dir={}",
                ctx.pid,
                mem.module_base,
                mem.module_end,
                mem.module_end.saturating_sub(mem.module_base),
                mem.regions.len(),
                ctx.dir.display()
            )
        }
        "dump" => dump(ctx),
        "classes" => {
            let filter = it.next().unwrap_or("").to_ascii_lowercase();
            let disc = match ensure_discovery(ctx) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let mut out = String::new();
            let mut n = 0;
            for c in &disc.classes {
                if filter.is_empty() || c.name.to_ascii_lowercase().contains(&filter) {
                    out.push_str(&format!("0x{:X} {} [{}]\n", c.addr, c.name, c.outer));
                    n += 1;
                    if n >= 2000 {
                        out.push_str("... (truncated)\n");
                        break;
                    }
                }
            }
            out.push_str(&format!("total_matching={}", n));
            out
        }
        "inst" => {
            let class_name = it.next().unwrap_or("");
            if class_name.is_empty() {
                return "ERR: usage: inst <ClassName>".to_string();
            }
            let disc = match ensure_discovery(ctx) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let cls = match disc.by_name.get(class_name) {
                Some(c) => *c,
                None => return format!("ERR: class not found: {}", class_name),
            };
            let mem = Mem::new();
            let objs = ue::find_instances(&mem, &disc, cls, 2000);
            let mut out = format!("class={} 0x{:X} count={}\n", class_name, cls, objs.len());
            for o in objs.iter().take(2000) {
                out.push_str(&format!("0x{:X} {}\n", o, disc.path_of(&mem, *o)));
            }
            out
        }
        "props" => {
            // props <ClassName>: walk the FField property chains of a UStruct.
            // FField layout in this build: Next +0x18, FName +0x20,
            // ElementSize +0x34, Offset_Internal +0x44, FFieldClass +0x08 (name +0x08).
            let class_name = it.next().unwrap_or("");
            let filter = it.next().unwrap_or("").to_ascii_lowercase();
            let disc = match ensure_discovery(ctx) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let cls = match disc.by_name.get(class_name) {
                Some(c) => *c,
                None => return format!("ERR: class not found: {}", class_name),
            };
            let mem = Mem::new();
            let mut out = format!("class={} 0x{:X}\n", class_name, cls);
            let mut visited: std::collections::HashSet<usize> = std::collections::HashSet::new();
            let mut total = 0usize;
            for head_off in [0x70usize, 0x78, 0x80, 0x88, 0x90, 0x98] {
                let mut p = mem.rd_ptr(cls + head_off);
                if p == 0 || visited.contains(&p) || !mem.readable(p, 0x80) {
                    continue;
                }
                out.push_str(&format!("-- chain @cls+0x{:X} 0x{:X}\n", head_off, p));
                let mut n = 0usize;
                while p != 0 && n < 500 && mem.readable(p, 0x80) && !visited.contains(&p) {
                    visited.insert(p);
                    let id = mem.rd_u32(p + 0x20).unwrap_or(0);
                    let name = disc
                        .pool
                        .resolve(&mem, id)
                        .unwrap_or_else(|| "?".to_string());
                    let elem = mem.rd_u32(p + 0x34).unwrap_or(0);
                    let off = mem.rd_u32(p + 0x44).unwrap_or(0);
                    let fc = mem.rd_ptr(p + 0x08);
                    let fcn = mem
                        .rd_u32(fc + 0x08)
                        .and_then(|id| disc.pool.resolve(&mem, id))
                        .unwrap_or_else(|| "?".to_string());
                    if filter.is_empty() || name.to_ascii_lowercase().contains(&filter) {
                        out.push_str(&format!(
                            "0x{:X} +0x{:X} size={} {} {}\n",
                            p, off, elem, fcn, name
                        ));
                    }
                    total += 1;
                    p = mem.rd_ptr(p + 0x18);
                    n += 1;
                }
            }
            out.push_str(&format!("total_fields={}\n", total));
            out
        }
        "funcs" => {
            let class_name = it.next().unwrap_or("");
            let disc = match ensure_discovery(ctx) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let cls = match disc.by_name.get(class_name) {
                Some(c) => *c,
                None => return format!("ERR: class not found: {}", class_name),
            };
            let ufunc = match disc.by_name.get("Function") {
                Some(c) => *c,
                None => return "ERR: UFunction class not found".to_string(),
            };
            let mem = Mem::new();
            let fns = ue::find_functions(&mem, &disc, ufunc, cls);
            let mut out = format!("class={} functions={}\n", class_name, fns.len());
            for (a, n) in fns {
                out.push_str(&format!("0x{:X} {}\n", a, n));
            }
            out
        }
        "read" => {
            let addr = parse_hex(it.next().unwrap_or("0")).unwrap_or(0);
            let len = parse_hex(it.next().unwrap_or("64"))
                .unwrap_or(64)
                .min(0x10000);
            let mem = Mem::new();
            ue::hexdump(&mem, addr, len).join("\n")
        }
        "write" => {
            let addr = match parse_hex(it.next().unwrap_or("")) {
                Some(a) => a,
                None => return "ERR: usage: write <hexaddr> <hexbytes...>".to_string(),
            };
            let mut bytes: Vec<u8> = Vec::new();
            for tok in it {
                match parse_hex(tok) {
                    Some(v) if v <= 0xFF => bytes.push(v as u8),
                    _ => return format!("ERR: bad byte: {}", tok),
                }
            }
            if bytes.is_empty() {
                return "ERR: no bytes".to_string();
            }
            write_mem(addr, &bytes)
        }
        "freeze" => {
            // freeze <addr> <value_hex> [size=4]
            let addr = match parse_hex(it.next().unwrap_or("")) {
                Some(a) => a,
                None => return "ERR: usage: freeze <addr> <value> [size]".to_string(),
            };
            let val = parse_hex(it.next().unwrap_or("")).unwrap_or(0) as u64;
            let size = parse_hex(it.next().unwrap_or("4")).unwrap_or(4).min(8) as u8;
            lock_value(addr, val, size)
        }
        "unfreeze" => {
            let addr = parse_hex(it.next().unwrap_or("")).unwrap_or(0);
            unlock_value(addr)
        }
        "freezep" => {
            // freezep [value] : lock the player's AlcoholCurrent (default 0)
            let val = parse_hex(it.next().unwrap_or("0")).unwrap_or(0) as u64;
            freeze_player(ctx, val)
        }
        "locks" => match LOCKS.lock() {
            Ok(v) => {
                let mut out = format!("locks={}\n", v.len());
                for e in v.iter() {
                    out.push_str(&format!("0x{:X} = {} ({} bytes)\n", e.addr, e.val, e.size));
                }
                out
            }
            Err(_) => "ERR: lock table poisoned".to_string(),
        },
        "quit" => {
            crate::QUIT.store(true, Ordering::SeqCst);
            let tid = crate::HOTKEY_TID.load(Ordering::SeqCst);
            if tid != 0 {
                unsafe {
                    PostThreadMessageW(tid, WM_QUIT, 0, 0);
                }
            }
            "OK: worker threads exiting; run `injector eject` to FreeLibrary".to_string()
        }
        "win" => win(ctx),
        _ => "ERR: unknown command".to_string(),
    }
}

fn ensure_discovery(ctx: &Ctx) -> Result<Discovery, String> {
    {
        let guard = ctx
            .disc
            .lock()
            .map_err(|_| "ERR: discovery lock poisoned".to_string())?;
        if let Some(d) = guard.as_ref() {
            return Ok(d.clone());
        }
    }
    let d = capture_discovery()?;
    {
        let mut guard = ctx
            .disc
            .lock()
            .map_err(|_| "ERR: discovery lock poisoned".to_string())?;
        *guard = Some(d.clone());
    }
    Ok(d)
}

fn capture_discovery() -> Result<Discovery, String> {
    let mem = Mem::new();
    let pool = match ue::find_name_pool(&mem) {
        Some(p) => p,
        None => return Err("ERR: FNamePool not found".to_string()),
    };
    match ue::discover(&mem, &pool) {
        Some(d) => Ok(d),
        None => Err("ERR: UClass anchor not found".to_string()),
    }
}

fn dump(ctx: &Ctx) -> String {
    let t0 = unsafe { GetTickCount64() };
    let mem = Mem::new();
    let disc = match ensure_discovery(ctx) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let mut out = String::new();
    out.push_str(&format!(
        "module 0x{:X}-0x{:X} pool=0x{:X} scheme={} anchor=0x{:X} classes={}\n",
        mem.module_base,
        mem.module_end,
        disc.pool.pool,
        disc.pool.scheme,
        disc.anchor,
        disc.classes.len()
    ));

    // --- classes of interest ---
    let patterns = [
        "BCS_",
        "GameMode",
        "GameState",
        "PlayerController",
        "GameInstance",
        "World",
        "Subsystem",
        "SaveGame",
        "PlayerProgress",
        "Ability",
        "LevelRound",
        "Challenge",
        "Drinker",
        "StatusCheck",
        "Director",
        "MainGame",
        "Phase",
        "Board",
        "Drink",
    ];
    let mut target: HashMap<usize, String> = HashMap::new();
    for c in &disc.classes {
        if patterns.iter().any(|p| c.name.contains(p)) {
            target.insert(c.addr, c.name.clone());
        }
    }

    // --- one pass: instances of all target classes + engine singletons ---
    let mut hits: Vec<(usize, usize)> = Vec::new();
    mem.for_each_word(true, |p, w| {
        if target.contains_key(&(w as usize)) {
            hits.push((p, w as usize));
        }
    });
    let mut inst: Vec<(String, usize, String)> = Vec::new();
    for (p, cls) in hits {
        if p < ue::CLASS_OFF {
            continue;
        }
        let obj = p - ue::CLASS_OFF;
        if !mem.readable(obj, 0x28) {
            continue;
        }
        if mem.rd_u64(obj + ue::CLASS_OFF) != Some(cls as u64) {
            continue;
        }
        if !mem.in_module(mem.rd_ptr(obj)) {
            continue;
        }
        if let Some(name) = target.get(&cls) {
            inst.push((name.clone(), obj, disc.path_of(&mem, obj)));
        }
    }
    inst.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

    // --- function lists for key classes (single pass) ---
    let mut funcs_out = String::new();
    if let Some(ufunc) = disc.by_name.get("Function").copied() {
        let key_classes = [
            "BCS_MainGameSubsystem",
            "BCS_GameModeBase",
            "BCS_PlayerController",
            "BCS_GamePhaseSubsystem",
            "BCS_PlayerProgressSubsystem",
            "BCS_MainGameStateAbility",
            "BCS_SaveGame",
            "BCS_SystemSaveGame",
            "BCS_ChobiContext",
            "BCS_StatusCheckSubsystem",
            "BCS_LevelRoundBannerWidget",
            "BCS_GameLevelRoundData",
        ];
        let mut owners: HashMap<usize, String> = HashMap::new();
        for kc in key_classes {
            if let Some(cls) = disc.by_name.get(kc).copied() {
                owners.insert(cls, kc.to_string());
            }
        }
        let fns = ue::find_functions_multi(&mem, &disc, ufunc, &owners);
        let mut by_owner: HashMap<String, Vec<(usize, String)>> = HashMap::new();
        for (owner, addr, name) in fns {
            by_owner.entry(owner).or_default().push((addr, name));
        }
        for kc in key_classes {
            if let Some(list) = by_owner.get(kc) {
                funcs_out.push_str(&format!("\n== FUNCS {} count={}\n", kc, list.len()));
                for (a, n) in list {
                    funcs_out.push_str(&format!("0x{:X} {}\n", a, n));
                }
            }
        }
    }

    out.push_str(&format!("instances={}\n", inst.len()));
    for (cls, addr, path) in inst.iter() {
        out.push_str(&format!("INST 0x{:X} {} :: {}\n", addr, cls, path));
    }
    out.push_str("\n== CLASSES (BCS/engine subset) ==\n");
    for c in &disc.classes {
        if patterns.iter().any(|p| c.name.contains(p)) {
            out.push_str(&format!("CLS 0x{:X} {} [{}]\n", c.addr, c.name, c.outer));
        }
    }
    out.push_str(&funcs_out);

    let path = ctx.dir.join("dump.txt");
    let _ = std::fs::write(&path, out.as_bytes());

    // full class list (every reflected native class)
    let mut all = String::new();
    for c in &disc.classes {
        all.push_str(&format!("0x{:X}\t{}\t[{}]\n", c.addr, c.name, c.outer));
    }
    let all_path = ctx.dir.join("classes_all.txt");
    let _ = std::fs::write(&all_path, all.as_bytes());

    let t1 = unsafe { GetTickCount64() };
    format!(
        "OK dump written: {}\nclasses_all: {}\nclasses={} instances={} elapsed_ms={}",
        path.display(),
        all_path.display(),
        disc.classes.len(),
        inst.len(),
        t1.saturating_sub(t0)
    )
}

#[derive(Clone, Copy)]
pub struct LockEntry {
    pub addr: usize,
    pub val: u64,
    pub size: u8,
}

static LOCKS: Mutex<Vec<LockEntry>> = Mutex::new(Vec::new());

fn lock_value(addr: usize, val: u64, size: u8) -> String {
    let mem = Mem::new();
    if !mem.readable(addr, size as usize) {
        return format!("ERR: 0x{:X} is not readable", addr);
    }
    match LOCKS.lock() {
        Ok(mut v) => {
            v.retain(|e| e.addr != addr);
            v.push(LockEntry { addr, val, size });
            format!("OK locked 0x{:X} = {} ({} bytes)", addr, val, size)
        }
        Err(_) => "ERR: lock table poisoned".to_string(),
    }
}

fn unlock_value(addr: usize) -> String {
    match LOCKS.lock() {
        Ok(mut v) => {
            if addr == 0 {
                let n = v.len();
                v.clear();
                format!("OK cleared {} locks", n)
            } else {
                v.retain(|e| e.addr != addr);
                format!("OK unlocked 0x{:X}", addr)
            }
        }
        Err(_) => "ERR: lock table poisoned".to_string(),
    }
}

fn page_writable(addr: usize, size: usize) -> bool {
    if addr == 0 {
        return false;
    }
    unsafe {
        let mut mbi = MEMORY_BASIC_INFORMATION {
            BaseAddress: std::ptr::null_mut(),
            AllocationBase: std::ptr::null_mut(),
            AllocationProtect: 0,
            _pad1: 0,
            RegionSize: 0,
            State: 0,
            Protect: 0,
            Type: 0,
            _pad2: 0,
        };
        if VirtualQuery(
            addr as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        ) == 0
        {
            return false;
        }
        let base = mbi.BaseAddress as usize;
        if mbi.State & MEM_COMMIT == 0
            || base > addr
            || addr.saturating_add(size) > base.saturating_add(mbi.RegionSize)
        {
            return false;
        }
        let p = mbi.Protect & 0xFF;
        p == PAGE_READWRITE
            || p == PAGE_WRITECOPY
            || p == PAGE_EXECUTE_READWRITE
            || p == PAGE_EXECUTE_WRITECOPY
    }
}

/// Applies every registered lock. Called from a dedicated thread.
pub fn apply_locks() {
    let locks: Vec<LockEntry> = match LOCKS.lock() {
        Ok(v) => v.clone(),
        Err(_) => return,
    };
    for e in locks {
        if !page_writable(e.addr, e.size as usize) {
            continue;
        }
        unsafe {
            match e.size {
                1 => std::ptr::write_unaligned(e.addr as *mut u8, e.val as u8),
                2 => std::ptr::write_unaligned(e.addr as *mut u16, e.val as u16),
                8 => std::ptr::write_unaligned(e.addr as *mut u64, e.val),
                _ => std::ptr::write_unaligned(e.addr as *mut u32, e.val as u32),
            }
        }
    }
}

fn parse_hex(s: &str) -> Option<usize> {
    let s = s.trim();
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    usize::from_str_radix(s, 16).ok()
}

fn write_mem(addr: usize, bytes: &[u8]) -> String {
    unsafe {
        let mut old: u32 = 0;
        if VirtualProtect(
            addr as *mut c_void,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return format!(
                "ERR: VirtualProtect failed (0x{:X}) last_error={}",
                addr,
                GetLastError()
            );
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
        let mut tmp: u32 = 0;
        let _ = VirtualProtect(addr as *mut c_void, bytes.len(), old, &mut tmp);
    }
    format!("OK wrote {} bytes at 0x{:X}", bytes.len(), addr)
}

fn find_drinker_instances(disc: &Discovery, mem: &Mem) -> Vec<(usize, String)> {
    let cls = match disc.by_name.get("BCS_DrinkerStatusComponent") {
        Some(c) => *c,
        None => return Vec::new(),
    };
    let objs = ue::find_instances(mem, disc, cls, 4000);
    let mut out = Vec::new();
    for o in objs {
        let p = disc.path_of(mem, o);
        let up = p.to_ascii_uppercase();
        if up.contains("DEFAULT__") || !up.contains("PERSISTENTLEVEL") {
            continue;
        }
        out.push((o, p));
    }
    out
}

fn call_process_event(mem: &Mem, obj: usize, fun: usize, args: &mut [u8]) -> Result<(), String> {
    let vt = mem.rd_ptr(obj);
    if vt == 0 {
        return Err("object vtable unreadable".to_string());
    }
    let fp = mem
        .rd_u64(vt + 0x4A * 8)
        .ok_or("ProcessEvent slot unreadable")?;
    if fp == 0 || !mem.in_module(fp as usize) {
        return Err(format!(
            "ProcessEvent slot 0x{:X} is not a module function",
            fp
        ));
    }
    let mut buf = [0u8; 64];
    let n = args.len().min(buf.len());
    buf[..n].copy_from_slice(&args[..n]);
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(fp);
        f(
            obj as *mut c_void,
            fun as *mut c_void,
            buf.as_mut_ptr() as *mut c_void,
        );
    }
    Ok(())
}

fn set_alcohol(
    mem: &Mem,
    obj: usize,
    value: i32,
    setter: Option<usize>,
) -> Result<&'static str, String> {
    if let Some(f) = setter {
        let mut args = [0u8; 5];
        args[..4].copy_from_slice(&value.to_le_bytes());
        call_process_event(mem, obj, f, &mut args)?;
        return Ok("SetCurrentAlcohol");
    }
    let wr = write_mem(obj + 0x124, &value.to_le_bytes());
    if wr.starts_with("ERR") {
        return Err(wr);
    }
    Ok("raw write")
}

fn win(ctx: &Ctx) -> String {
    let disc = match ensure_discovery(ctx) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let cls = match disc.by_name.get("BCS_DrinkerStatusComponent") {
        Some(c) => *c,
        None => return "ERR: BCS_DrinkerStatusComponent class not found".to_string(),
    };
    let ufunc = match disc.by_name.get("Function") {
        Some(c) => *c,
        None => return "ERR: UFunction class not found".to_string(),
    };
    let mem = Mem::new();
    let fns = ue::find_functions(&mem, &disc, ufunc, cls);
    let bust = match fns.iter().find(|(_, n)| n == "Bust") {
        Some((a, _)) => *a,
        None => return "ERR: Bust() UFunction not found on BCS_DrinkerStatusComponent".to_string(),
    };
    // AlcoholCurrent is an int32 (IntProperty, size 4) in this build; the value is
    // the raw internal unit, not the 0-100 HUD percentage.
    let set_cur = fns
        .iter()
        .find(|(_, n)| n == "SetCurrentAlcohol")
        .map(|(a, _)| *a);

    let mut enemy: Option<(usize, String)> = None;
    let mut player: Option<(usize, String)> = None;
    for (o, p) in find_drinker_instances(&disc, &mem) {
        let up = p.to_ascii_uppercase();
        if enemy.is_none() && (up.contains("BP_BT") || up.contains("BT0000")) {
            enemy = Some((o, p));
        } else if player.is_none() && (up.contains("BP_PL") || up.contains("PL0000")) {
            player = Some((o, p));
        }
    }
    let (eobj, epath) = match enemy {
        Some(v) => v,
        None => {
            return "ERR: enemy (BP_BT0000) DrinkerStatus instance not found - are you in a match?"
                .to_string()
        }
    };

    // æˆ‘æ–¹ -> 0, so the HUD shows YOU 0 and there is no chance of losing first.
    let pnote = match &player {
        Some((pobj, _)) => match set_alcohol(&mem, *pobj, protocol::WIN_PLAYER_ALCOHOL, set_cur) {
            Ok(how) => format!("player 0x{:X} AlcoholCurrent -> 0 ({})", pobj, how),
            Err(e) => format!("player 0x{:X} failed: {}", pobj, e),
        },
        None => "player instance not found (skipped)".to_string(),
    };

    if let Some(b) = mem.rd_u8(eobj + 0x120) {
        if b != 0 {
            return format!(
                "OK win: enemy already busted (0x{:X})\n  {}\n  bBusted=1, AlcoholCurrent={}",
                eobj,
                pnote,
                mem.rd_u32(eobj + 0x124).unwrap_or(0)
            );
        }
    }

    let max = mem.rd_u32(eobj + 0x12C).unwrap_or(0);
    let cur = mem.rd_u32(eobj + 0x124).unwrap_or(0);
    let over = if max < protocol::WIN_ENEMY_ALCOHOL as u32 {
        protocol::WIN_ENEMY_ALCOHOL
    } else {
        max.saturating_add(2) as i32
    };
    if let Err(e) = set_alcohol(&mem, eobj, over, set_cur) {
        return format!("ERR: could not raise enemy alcohol: {}", e);
    }
    // SetCurrentAlcohol normally busts by itself once the value passes AlcoholMax.
    // If it did not, drive the component's own Bust() so the game runs its
    // match-over / settlement path.
    let mut trigger = "SetCurrentAlcohol already busted";
    if mem.rd_u8(eobj + 0x120).unwrap_or(0) == 0 {
        if let Err(e) = call_process_event(&mem, eobj, bust, &mut []) {
            return format!("ERR: {}", e);
        }
        trigger = "Bust() called";
    }
    let now = mem.rd_u32(eobj + 0x124).unwrap_or(over as u32);
    format!(
        "OK win\n  enemy 0x{:X} AlcoholCurrent {} -> {} (max {})\n  {}\n  {}\n  path={}",
        eobj, cur, now, max, pnote, trigger, epath
    )
}

fn freeze_player(ctx: &Ctx, value: u64) -> String {
    let disc = match ensure_discovery(ctx) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let mem = Mem::new();
    let mut target: Option<(usize, String)> = None;
    for (o, p) in find_drinker_instances(&disc, &mem) {
        let up = p.to_ascii_uppercase();
        if up.contains("BP_PL") || up.contains("PL0000") {
            target = Some((o, p));
            break;
        }
    }
    let (obj, path) = match target {
        Some(v) => v,
        None => {
            return "ERR: player (BP_PL0000) DrinkerStatus instance not found - are you in a match?"
                .to_string()
        }
    };
    let cur = obj + 0x124;
    let max = obj + 0x12C;
    let cmax = mem.rd_u32(max).unwrap_or(0);
    let res = lock_value(cur, value, 4);
    format!(
        "OK freeze: player AlcoholCurrent locked at {}\n  {}\n  addr=0x{:X} AlcoholMax={} path={}",
        value, res, cur, cmax, path
    )
}
