//! UE5 reflection helpers: FNamePool, UObject graph, fields and functions.
#![allow(dead_code)]
//! UE5 object/naming discovery for the in-process payload.
//! Layout assumption (stable since UE4, verified at runtime):
//!   UObjectBase: vtable @0x00, ObjectFlags @0x08, InternalIndex @0x0C,
//!                ClassPrivate @0x10, NamePrivate (FName) @0x18, OuterPrivate @0x20
//!
//! All memory access goes through ReadProcessMemory on the current process so a
//! stale / freed / bogus pointer returns an error instead of faulting the game.
//!
//! Discovery strategy (avoids version-specific GUObjectArray patterns):
//!  1. Locate FNamePool by finding the pool block whose entry 0 is "None" and
//!     following the Blocks[] array in the module's data section.
//!  2. Locate the UClass object representing the class "Class": it is the only
//!     UObject whose ClassPrivate points to itself.
//!  3. Enumerate all UClass objects as objects whose ClassPrivate == that anchor.
//!  4. Enumerate instances / UFunctions by pointer-value scans of the same kind.

use crate::win::*;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;

pub const CLASS_OFF: usize = 0x10;
pub const NAME_OFF: usize = 0x18;
pub const OUTER_OFF: usize = 0x20;
pub const INDEX_OFF: usize = 0x0C;

const NAME_BLOCK_MAX: usize = 8192;
const NAME_BLOCK_SIZE: usize = 0x20000;
const MAX_ENTRY_LEN: usize = 1023; // Len field is 10 bits: hdr >> 6
const CHUNK: usize = 1 << 20;
const PAGE: usize = 0x1000;

#[derive(Clone, Copy)]
pub struct Region {
    pub base: usize,
    pub end: usize,
    pub writable: bool,
    pub image: bool,
}

pub struct Mem {
    pub regions: Vec<Region>,
    pub module_base: usize,
    pub module_end: usize,
}

fn protect_readable(p: u32) -> bool {
    let p = p & 0xFF;
    matches!(
        p,
        PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY
    )
}

impl Mem {
    pub fn new() -> Mem {
        let mut regions = Vec::new();
        let mut addr: usize = 0;
        loop {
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
            let r = unsafe {
                VirtualQuery(
                    addr as *const c_void,
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if r == 0 {
                break;
            }
            let base = mbi.BaseAddress as usize;
            let size = mbi.RegionSize;
            if size == 0 {
                break;
            }
            let protect = mbi.Protect;
            if mbi.State & MEM_COMMIT != 0 && protect & PAGE_GUARD == 0 && protect_readable(protect)
            {
                regions.push(Region {
                    base,
                    end: base.saturating_add(size),
                    writable: protect
                        & (PAGE_READWRITE
                            | PAGE_WRITECOPY
                            | PAGE_EXECUTE_READWRITE
                            | PAGE_EXECUTE_WRITECOPY)
                        != 0,
                    image: mbi.Type & MEM_IMAGE != 0,
                });
            }
            let next = base.saturating_add(size);
            if next <= addr {
                break;
            }
            addr = next;
        }

        let h = unsafe { GetModuleHandleW(std::ptr::null()) };
        let module_base = h as usize;
        // Module end: walk regions whose AllocationBase is the module base.
        let mut module_end = module_base;
        if module_base != 0 {
            let mut a = module_base;
            loop {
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
                let r = unsafe {
                    VirtualQuery(
                        a as *const c_void,
                        &mut mbi,
                        std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                    )
                };
                if r == 0 {
                    break;
                }
                if mbi.AllocationBase as usize != module_base || mbi.RegionSize == 0 {
                    break;
                }
                module_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
                let next = mbi.BaseAddress as usize + mbi.RegionSize;
                if next <= a {
                    break;
                }
                a = next;
            }
        }
        Mem {
            regions,
            module_base,
            module_end,
        }
    }

    pub fn in_module(&self, addr: usize) -> bool {
        addr >= self.module_base && addr < self.module_end
    }

    pub fn readable(&self, addr: usize, len: usize) -> bool {
        if addr == 0 || len == 0 {
            return false;
        }
        let end = match addr.checked_add(len) {
            Some(e) => e,
            None => return false,
        };
        // binary search for the region containing addr
        let i = match self.regions.binary_search_by(|r| {
            if r.end <= addr {
                std::cmp::Ordering::Less
            } else if r.base > addr {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(i) => i,
            Err(_) => return false,
        };
        end <= self.regions[i].end
    }

    /// Fault-safe copy out of this process' address space.
    fn copy_out(&self, addr: usize, buf: &mut [u8]) -> bool {
        if addr == 0 || buf.is_empty() || !self.readable(addr, buf.len()) {
            return false;
        }
        let mut n: usize = 0;
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                addr as *const c_void,
                buf.as_mut_ptr() as *mut c_void,
                buf.len(),
                &mut n,
            )
        };
        ok != 0 && n == buf.len()
    }

    pub fn read_bytes(&self, addr: usize, len: usize) -> Option<Vec<u8>> {
        if len == 0 || len > (1 << 24) {
            return None;
        }
        let mut v = vec![0u8; len];
        if self.copy_out(addr, &mut v) {
            Some(v)
        } else {
            None
        }
    }

    pub fn rd_u8(&self, addr: usize) -> Option<u8> {
        let mut b = [0u8; 1];
        if self.copy_out(addr, &mut b) {
            Some(b[0])
        } else {
            None
        }
    }
    pub fn rd_u16(&self, addr: usize) -> Option<u16> {
        let mut b = [0u8; 2];
        if self.copy_out(addr, &mut b) {
            Some(u16::from_le_bytes(b))
        } else {
            None
        }
    }
    pub fn rd_u32(&self, addr: usize) -> Option<u32> {
        let mut b = [0u8; 4];
        if self.copy_out(addr, &mut b) {
            Some(u32::from_le_bytes(b))
        } else {
            None
        }
    }
    pub fn rd_u64(&self, addr: usize) -> Option<u64> {
        let mut b = [0u8; 8];
        if self.copy_out(addr, &mut b) {
            Some(u64::from_le_bytes(b))
        } else {
            None
        }
    }
    pub fn rd_ptr(&self, addr: usize) -> usize {
        self.rd_u64(addr).unwrap_or(0) as usize
    }

    /// Iterate committed memory in fault-safe chunks. A chunk that cannot be
    /// read is retried page by page; unreadable pages are skipped.
    pub fn for_each_chunk(&self, skip_images: bool, mut f: impl FnMut(usize, &[u8])) {
        let mut buf = vec![0u8; CHUNK];
        for r in &self.regions {
            if skip_images && r.image {
                continue;
            }
            let mut p = r.base;
            while p + 2 <= r.end {
                let n = (r.end - p).min(CHUNK);
                if self.copy_out(p, &mut buf[..n]) {
                    f(p, &buf[..n]);
                    p += n;
                } else {
                    let page = (r.end - p).min(PAGE);
                    if self.copy_out(p, &mut buf[..page]) {
                        f(p, &buf[..page]);
                    }
                    p += page;
                }
            }
        }
    }

    /// Iterate all 8-byte-aligned machine words of committed memory.
    pub fn for_each_word(&self, skip_images: bool, mut f: impl FnMut(usize, u64)) {
        self.for_each_chunk(skip_images, |base, bytes| {
            let mut i = 0usize;
            let mis = base & 7;
            if mis != 0 {
                i = 8 - mis;
            }
            while i + 8 <= bytes.len() {
                let mut w = [0u8; 8];
                w.copy_from_slice(&bytes[i..i + 8]);
                f(base + i, u64::from_le_bytes(w));
                i += 8;
            }
        });
    }
}

#[derive(Clone)]
pub struct NamePool {
    pub pool: usize,
    pub scheme: u8, // 0: offset = (id & 0xFFFF) * 2 ; 1: offset = id & 0xFFFF
    pub cur_block: usize,
    pub cur_cursor: usize,
}

impl NamePool {
    pub fn load(mem: &Mem, pool: usize, scheme: u8) -> Option<NamePool> {
        if !mem.readable(pool, 32) {
            return None;
        }
        let cur_block = mem.rd_u32(pool + 8)? as usize;
        let cur_cursor = mem.rd_u32(pool + 12)? as usize;
        if cur_block >= NAME_BLOCK_MAX || cur_cursor > NAME_BLOCK_SIZE {
            return None;
        }
        Some(NamePool {
            pool,
            scheme,
            cur_block,
            cur_cursor,
        })
    }

    pub fn block(&self, mem: &Mem, idx: usize) -> Option<usize> {
        if idx > self.cur_block || idx >= NAME_BLOCK_MAX {
            return None;
        }
        let p = mem.rd_u64(self.pool + 16 + idx * 8)? as usize;
        if p == 0 || !mem.readable(p, 64) {
            return None;
        }
        Some(p)
    }

    /// Resolve an FNameEntryId with a given scheme.
    pub fn resolve_scheme(&self, mem: &Mem, id: u32, scheme: u8) -> Option<String> {
        let blk = (id >> 16) as usize;
        let off = match scheme {
            0 => (id & 0xFFFF) as usize * 2,
            _ => (id & 0xFFFF) as usize,
        };
        if off >= NAME_BLOCK_SIZE {
            return None;
        }
        let base = self.block(mem, blk)?;
        read_entry(mem, base, off).map(|(s, _, _)| s)
    }

    pub fn resolve(&self, mem: &Mem, id: u32) -> Option<String> {
        self.resolve_scheme(mem, id, self.scheme)
    }

    pub fn first_names(&self, mem: &Mem, max: usize) -> Vec<String> {
        // Walk entries of block 0 in byte order (independent of id scheme).
        let mut out = Vec::new();
        let base = match self.block(mem, 0) {
            Some(b) => b,
            None => return out,
        };
        let mut off = 0usize;
        let limit = NAME_BLOCK_SIZE.min(self.cur_cursor.max(16));
        while out.len() < max && off + 2 < limit {
            match read_entry(mem, base, off) {
                Some((s, wide, len)) => {
                    out.push(s);
                    let size = 2 + len * if wide { 2 } else { 1 };
                    off = (off + size + 1) & !1;
                }
                None => break,
            }
        }
        out
    }
}

/// Parse one FNameEntry (UE5.8 layout: u16 header = bIsWide:1 | ProbeHash:5 |
/// Len:10, then `Len` characters packed at 2-byte alignment, no NUL).
/// Returns (string, is_wide, len).
fn read_entry(mem: &Mem, base: usize, off: usize) -> Option<(String, bool, usize)> {
    if off >= NAME_BLOCK_SIZE {
        return None;
    }
    let hdr = mem.rd_u16(base + off)?;
    let wide = hdr & 1 != 0;
    let len = (hdr >> 6) as usize;
    if len == 0 || len > MAX_ENTRY_LEN {
        return None;
    }
    let body = off + 2 + len * if wide { 2 } else { 1 };
    if body > NAME_BLOCK_SIZE {
        return None;
    }
    if wide {
        let raw = mem.read_bytes(base + off + 2, len * 2)?;
        let mut buf: Vec<u16> = Vec::with_capacity(len);
        for c in raw.as_chunks::<2>().0 {
            let v = u16::from_le_bytes([c[0], c[1]]);
            if v == 0 {
                return None;
            }
            buf.push(v);
        }
        let s = String::from_utf16_lossy(&buf);
        if s.chars().all(|c| !c.is_control()) {
            Some((s, true, len))
        } else {
            None
        }
    } else {
        let raw = mem.read_bytes(base + off + 2, len)?;
        if raw.iter().all(|&c| (0x20..=0x7E).contains(&c)) {
            String::from_utf8(raw).ok().map(|s| (s, false, len))
        } else {
            None
        }
    }
}

/// Find the FNamePool structurally: a module global laid out as
///   +0x08 CurrentBlock (u32), +0x0C CurrentCursor (u32), +0x10 Blocks[0] (u64)
/// whose block 0 starts with the "None" entry. This avoids depending on the
/// FNameEntry header encoding entirely.
pub fn find_name_pool(mem: &Mem) -> Option<NamePool> {
    let mut cands: Vec<(usize, usize)> = Vec::new();
    mem.for_each_word(false, |p, w| {
        if !mem.in_module(p) {
            return;
        }
        let blk = w as usize;
        if blk < 0x10000 || mem.in_module(blk) || !mem.readable(blk, 64) {
            return;
        }
        if p < 16 {
            return;
        }
        let pool = p - 16;
        let cur_block = match mem.rd_u32(pool + 8) {
            Some(v) => v,
            None => return,
        };
        let cur_cursor = match mem.rd_u32(pool + 12) {
            Some(v) => v,
            None => return,
        };
        if cur_block == 0
            || cur_block > 256
            || cur_cursor < 8
            || cur_cursor > NAME_BLOCK_SIZE as u32
        {
            return;
        }
        if mem.rd_u64(pool + 16) != Some(blk as u64) {
            return;
        }
        // The first entry must be "None" (header is 2 bytes in UE5.8).
        let ok = match mem.rd_u16(blk) {
            Some(hdr) => {
                let wide = hdr & 1 != 0;
                let len = (hdr >> 6) as usize;
                if !wide && len == 4 {
                    mem.read_bytes(blk + 2, 4).as_deref() == Some(b"None")
                } else {
                    nearby_has(mem, blk, b"None", 96)
                }
            }
            None => false,
        };
        if ok && !cands.contains(&(pool, blk)) {
            cands.push((pool, blk));
        }
    });
    log(&format!("FNamePool structural candidates: {}", cands.len()));
    for (pool, blk) in cands {
        let np = match NamePool::load(mem, pool, 0) {
            Some(n) => n,
            None => continue,
        };
        // verify Blocks[1..] when present
        let mut ok = true;
        let n = (np.cur_block + 1).min(4);
        for i in 1..n {
            let b = mem.rd_ptr(pool + 16 + i * 8);
            if b != 0 && !mem.readable(b, 8) {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        log(&format!(
            "FNamePool candidate: pool=0x{:X} blocks0=0x{:X} cur_block={} cursor={}",
            pool, blk, np.cur_block, np.cur_cursor
        ));
        let names = np.first_names(mem, 24);
        log(&format!("FNamePool first names: {:?}", names));
        if names.first().map(|s| s.as_str()) == Some("None")
            && names.iter().any(|s| s == "ByteProperty")
        {
            return Some(np);
        }
    }
    None
}

fn nearby_has(mem: &Mem, base: usize, needle: &[u8], span: usize) -> bool {
    match mem.read_bytes(base, span) {
        Some(buf) => buf.windows(needle.len()).any(|w| w == needle),
        None => false,
    }
}

#[derive(Clone)]
pub struct ClassInfo {
    pub addr: usize,
    pub name: String,
    pub outer: String,
}

#[derive(Clone)]
pub struct Discovery {
    pub pool: NamePool,
    pub anchor: usize, // UClass object of class "Class"
    pub classes: Vec<ClassInfo>,
    pub by_name: HashMap<String, usize>,
}

impl Discovery {
    pub fn name_of(&self, mem: &Mem, obj: usize) -> Option<String> {
        let id = mem.rd_u32(obj + NAME_OFF)?;
        self.pool.resolve(mem, id)
    }

    pub fn outer_of(&self, mem: &Mem, obj: usize) -> usize {
        mem.rd_ptr(obj + OUTER_OFF)
    }

    pub fn class_of(&self, mem: &Mem, obj: usize) -> usize {
        mem.rd_ptr(obj + CLASS_OFF)
    }

    pub fn path_of(&self, mem: &Mem, obj: usize) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut cur = obj;
        for _ in 0..8 {
            if cur == 0 {
                break;
            }
            match self.name_of(mem, cur) {
                Some(n) => parts.push(n),
                None => break,
            }
            cur = self.outer_of(mem, cur);
        }
        parts.join(".")
    }

    pub fn class_name(&self, mem: &Mem, obj: usize) -> Option<String> {
        let c = self.class_of(mem, obj);
        self.name_of(mem, c)
    }
}

/// Collect addresses of 8-aligned words whose value equals `target`.
fn word_hits(mem: &Mem, target: usize, limit: usize) -> Vec<usize> {
    let mut hits = Vec::new();
    mem.for_each_word(true, |p, w| {
        if w as usize == target && hits.len() < limit {
            hits.push(p);
        }
    });
    hits
}

fn looks_like_object(mem: &Mem, obj: usize) -> bool {
    if !mem.readable(obj, 0x28) {
        return false;
    }
    mem.in_module(mem.rd_ptr(obj))
}

/// Find the UClass anchor (the UObject for class "Class", whose ClassPrivate == itself).
pub fn discover(mem: &Mem, pool: &NamePool) -> Option<Discovery> {
    // A UObject starts with a vtable pointer into the module image. Find every
    // object start whose ClassPrivate field points back at itself; the Class
    // metaclass object is the only such native UClass.
    let mut cands: Vec<usize> = Vec::new();
    mem.for_each_chunk(true, |base, bytes| {
        let mut i = 0usize;
        let mis = base & 7;
        if mis != 0 {
            i = 8 - mis;
        }
        while i + 8 <= bytes.len() {
            let vt = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
            let obj = base + i;
            if mem.in_module(vt as usize) {
                let cp_off = obj + CLASS_OFF;
                let cp = if cp_off + 8 <= base + bytes.len() {
                    let j = cp_off - base;
                    u64::from_le_bytes(bytes[j..j + 8].try_into().unwrap())
                } else {
                    mem.rd_u64(cp_off).unwrap_or(0)
                };
                if cp == obj as u64 {
                    cands.push(obj);
                }
            }
            i += 8;
        }
    });
    log(&format!("self-referential candidates: {}", cands.len()));
    // The anchor's name is "Class". Try both id schemes, pick the one that resolves.
    let mut scheme = 0u8;
    let mut anchor = 0usize;
    for cand in &cands {
        let id = match mem.rd_u32(cand + NAME_OFF) {
            Some(i) => i,
            None => continue,
        };
        for s in [0u8, 1u8] {
            if let Some(n) = pool.resolve_scheme(mem, id, s) {
                if n == "Class" {
                    scheme = s;
                    anchor = *cand;
                }
            }
        }
        if anchor != 0 {
            break;
        }
    }
    if anchor == 0 {
        // log what the candidates look like to aid debugging
        for cand in cands.iter().take(8) {
            let id = mem.rd_u32(cand + NAME_OFF).unwrap_or(0);
            log(&format!(
                "cand 0x{:X} nameid=0x{:X} s0={:?} s1={:?}",
                cand,
                id,
                pool.resolve_scheme(mem, id, 0),
                pool.resolve_scheme(mem, id, 1)
            ));
        }
        return None;
    }
    let pool = NamePool {
        scheme,
        ..pool.clone()
    };
    log(&format!(
        "UClass anchor=0x{:X} name scheme={}",
        anchor, scheme
    ));

    // Enumerate UClass objects: objects whose ClassPrivate == anchor.
    let mut seen: HashSet<usize> = HashSet::new();
    let mut classes: Vec<ClassInfo> = Vec::new();
    for p in word_hits(mem, anchor, usize::MAX) {
        if p < CLASS_OFF {
            continue;
        }
        let obj = p - CLASS_OFF;
        if mem.rd_u64(obj + CLASS_OFF) != Some(anchor as u64) || !looks_like_object(mem, obj) {
            continue;
        }
        if !seen.insert(obj) {
            continue;
        }
        let id = match mem.rd_u32(obj + NAME_OFF) {
            Some(i) => i,
            None => continue,
        };
        if let Some(name) = pool.resolve(mem, id) {
            let outer = {
                let o = mem.rd_ptr(obj + OUTER_OFF);
                if o != 0 {
                    mem.rd_u32(o + NAME_OFF)
                        .and_then(|oid| pool.resolve(mem, oid))
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            };
            classes.push(ClassInfo {
                addr: obj,
                name,
                outer,
            });
        }
    }
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for c in &classes {
        by_name.insert(c.name.clone(), c.addr);
    }

    // Blueprint-generated classes are instances of UClass subclasses
    // (BlueprintGeneratedClass / WidgetBlueprintGeneratedClass / ...), so their
    // ClassPrivate does not equal the plain "Class" anchor. Enumerate objects
    // for each of those metaclasses too, so BP actors/widgets are discoverable.
    let meta_names = [
        "BlueprintGeneratedClass",
        "AnimBlueprintGeneratedClass",
        "WidgetBlueprintGeneratedClass",
        "DynamicClass",
    ];
    let metas: Vec<usize> = meta_names
        .iter()
        .filter_map(|n| by_name.get(*n).copied())
        .collect();
    log(&format!("secondary metaclasses: {:?}", metas));
    for m in metas {
        for p in word_hits(mem, m, usize::MAX) {
            if p < CLASS_OFF {
                continue;
            }
            let obj = p - CLASS_OFF;
            if mem.rd_u64(obj + CLASS_OFF) != Some(m as u64) || !looks_like_object(mem, obj) {
                continue;
            }
            if !seen.insert(obj) {
                continue;
            }
            let id = match mem.rd_u32(obj + NAME_OFF) {
                Some(i) => i,
                None => continue,
            };
            if let Some(name) = pool.resolve(mem, id) {
                let outer = {
                    let o = mem.rd_ptr(obj + OUTER_OFF);
                    if o != 0 {
                        mem.rd_u32(o + NAME_OFF)
                            .and_then(|oid| pool.resolve(mem, oid))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    }
                };
                by_name.insert(name.clone(), obj);
                classes.push(ClassInfo {
                    addr: obj,
                    name,
                    outer,
                });
            }
        }
    }

    classes.sort_by(|a, b| a.name.cmp(&b.name));
    log(&format!("discovered {} UClasses", classes.len()));
    Some(Discovery {
        pool,
        anchor,
        classes,
        by_name,
    })
}

/// Find instances of a class: objects whose ClassPrivate == class_addr.
pub fn find_instances(mem: &Mem, _disc: &Discovery, class_addr: usize, limit: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    for p in word_hits(mem, class_addr, usize::MAX) {
        if out.len() >= limit {
            break;
        }
        if p < CLASS_OFF {
            continue;
        }
        let obj = p - CLASS_OFF;
        if mem.rd_u64(obj + CLASS_OFF) != Some(class_addr as u64) || !looks_like_object(mem, obj) {
            continue;
        }
        if !seen.insert(obj) {
            continue;
        }
        out.push(obj);
    }
    out
}

/// Find UFunctions whose Outer is the given UClass.
pub fn find_functions(
    mem: &Mem,
    disc: &Discovery,
    ufunc_class: usize,
    owner_class: usize,
) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    for p in word_hits(mem, ufunc_class, usize::MAX) {
        if p < CLASS_OFF {
            continue;
        }
        let obj = p - CLASS_OFF;
        if mem.rd_u64(obj + CLASS_OFF) != Some(ufunc_class as u64) {
            continue;
        }
        if mem.rd_ptr(obj + OUTER_OFF) != owner_class || !looks_like_object(mem, obj) {
            continue;
        }
        if !seen.insert(obj) {
            continue;
        }
        if let Some(name) = disc.name_of(mem, obj) {
            out.push((obj, name));
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// Find UFunctions whose Outer is one of the given UClasses (single heap pass).
pub fn find_functions_multi(
    mem: &Mem,
    disc: &Discovery,
    ufunc_class: usize,
    owners: &HashMap<usize, String>,
) -> Vec<(String, usize, String)> {
    let mut out = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    for p in word_hits(mem, ufunc_class, usize::MAX) {
        if p < CLASS_OFF {
            continue;
        }
        let obj = p - CLASS_OFF;
        if mem.rd_u64(obj + CLASS_OFF) != Some(ufunc_class as u64) {
            continue;
        }
        let outer = mem.rd_ptr(obj + OUTER_OFF);
        let owner = match owners.get(&outer) {
            Some(n) => n.clone(),
            None => continue,
        };
        if !looks_like_object(mem, obj) {
            continue;
        }
        if !seen.insert(obj) {
            continue;
        }
        if let Some(name) = disc.name_of(mem, obj) {
            out.push((owner, obj, name));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));
    out
}

pub fn hexdump(mem: &Mem, addr: usize, len: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut a = addr;
    let end = addr.saturating_add(len);
    while a < end {
        let n = (end - a).min(16);
        match mem.read_bytes(a, n) {
            Some(bytes) => {
                let mut hex = String::new();
                let mut ascii = String::new();
                for &b in &bytes {
                    hex.push_str(&format!("{:02X} ", b));
                    ascii.push(if (0x20..=0x7E).contains(&b) {
                        b as char
                    } else {
                        '.'
                    });
                }
                lines.push(format!("{:016X}  {:<48} {}", a, hex, ascii));
                a += n;
            }
            None => {
                lines.push(format!("{:016X}  <unreadable>", a));
                break;
            }
        }
    }
    lines
}

pub fn log(msg: &str) {
    crate::logging::log_line(msg);
}
