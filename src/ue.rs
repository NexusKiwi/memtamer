//! Unreal Engine (4.23+ / 5.x) object reader.
//!
//! Locates the engine's global name pool (FNamePool) and object array
//! (FUObjectArray) by structure, without per-game signatures, then reads
//! object names, classes and reflected properties.

use crate::mem::Process;
use anyhow::{anyhow, bail, Result};
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::Mutex;

pub struct Ue {
    pub proc: Process,
    /// Address of FNamePool::Blocks[0] (array of block pointers).
    pub name_blocks: u64,
    /// Address of FChunkedFixedUObjectArray (Objects** at +0, NumElements at +0x14).
    pub obj_array: u64,
    pub item_size: u64,
    pub main_base: u64,
    pub main_module: String,
    pub layout: Layout,
    name_cache: Mutex<HashMap<u32, String>>,
    /// Live instances per class name (lower-case), with when they were listed.
    inst_cache: Mutex<HashMap<String, (std::time::Instant, Vec<u64>)>>,
    /// Class-root selector -> (object it picked, when last checked).
    pub root_cache: Mutex<HashMap<String, (u64, std::time::Instant)>>,
    /// Struct -> (its first child property, its own properties). Reflection
    /// data doesn't change at runtime; the child pointer guards reuse.
    props_cache: Mutex<HashMap<u64, (u64, std::sync::Arc<Vec<Prop>>)>>,
}


/// Offsets that differ between engine versions/builds; probed at startup.
#[derive(Clone, Debug)]
pub struct Layout {
    // UObject
    pub obj_class: u64,
    pub obj_name: u64,
    pub obj_outer: u64,
    // UStruct
    pub struct_super: u64,
    pub struct_child_props: u64,
    pub struct_size: u64,
    // FField / FProperty
    pub field_class: u64,
    pub field_next: u64,
    pub field_name: u64,
    pub prop_array_dim: u64,
    pub prop_elem_size: u64,
    pub prop_offset: u64,
    /// First type-specific member (PropertyClass / Struct / Inner ...).
    pub prop_extra: u64,
}

impl Default for Layout {
    fn default() -> Self {
        Layout {
            obj_class: 0x10,
            obj_name: 0x18,
            obj_outer: 0x20,
            struct_super: 0x40,
            struct_child_props: 0x50,
            struct_size: 0x58,
            field_class: 0x08,
            field_next: 0x20,
            field_name: 0x28,
            prop_array_dim: 0x38,
            prop_elem_size: 0x3C,
            prop_offset: 0x4C,
            prop_extra: 0x78,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Prop {
    pub name: String,
    pub kind: String, // FFieldClass name: IntProperty, ObjectProperty, ArrayProperty, ...
    pub offset: u64,
    pub elem_size: u32,
    pub array_dim: u32,
    pub addr: u64, // address of the FProperty itself, for type-specific info
}

/// Layout of a TMap/TSet property: key (or set element), value, and the
/// byte size of one sparse-array element.
#[derive(Clone, Debug)]
pub struct Container {
    pub key: Prop,
    pub value: Option<Prop>,
    pub value_offset: u64,
    pub stride: u64,
}

fn find_all(hay: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        match hay[i..].iter().position(|&b| b == needle[0]) {
            None => break,
            Some(p) => {
                let j = i + p;
                if j + needle.len() <= hay.len() && &hay[j..j + needle.len()] == needle {
                    out.push(j);
                }
                i = j + 1;
            }
        }
    }
    out
}

impl Ue {
    pub fn attach(proc: Process) -> Result<Self> {
        let main_module = crate::mem::main_exe_name(proc.pid).ok_or_else(|| anyhow!("no exe"))?;
        let main_base = proc.module_base(&main_module).ok_or_else(|| anyhow!("main module not mapped"))?;
        let image = image_range(&proc, main_base).ok_or_else(|| anyhow!("can't read PE header"))?;

        let name_blocks = find_name_pool(&proc, image)?;
        let (obj_array, item_size) = find_object_array(&proc, image)?;
        let mut ue = Ue {
            proc,
            name_blocks,
            obj_array,
            item_size,
            main_base,
            main_module,
            layout: Layout::default(),
            name_cache: Mutex::new(HashMap::new()),
            inst_cache: Mutex::new(HashMap::new()),
            root_cache: Mutex::new(HashMap::new()),
            props_cache: Mutex::new(HashMap::new()),
        };
        ue.layout = ue.detect_layout()?;
        Ok(ue)
    }

    /// FField layout differs: UE 4.25–5.3 store FFieldVariant Owner as 16 bytes,
    /// newer builds as an 8-byte tagged pointer. Probe using Actor's first property,
    /// whose Owner must point back at the Actor class.
    fn detect_layout(&self) -> Result<Layout> {
        let actor = self
            .find_by_name("Actor")
            .into_iter()
            .find(|&o| self.class_name(o) == "Class")
            .ok_or_else(|| anyhow!("Actor class not found"))?;
        let l = Layout::default();
        let f = self.proc.read_ptr(actor + l.struct_child_props)?;
        if f == 0 {
            bail!("Actor has no properties");
        }
        let owner8 = self.proc.read_ptr(f + 0x10)? & !1;
        if owner8 == actor {
            // Compact layout: Owner is 8 bytes, so everything after shifts by -8.
            let compact = Layout {
                field_next: 0x18,
                field_name: 0x20,
                prop_array_dim: 0x30,
                prop_elem_size: 0x34,
                prop_offset: 0x44,
                prop_extra: 0x70,
                ..l.clone()
            };
            if self.fname(f + compact.field_name).is_some_and(|n| n == "PrimaryActorTick") {
                return Ok(compact);
            }
        }
        if self.fname(f + l.field_name).is_some_and(|n| n == "PrimaryActorTick") {
            return Ok(l);
        }
        bail!("unrecognised FField layout (first Actor property name unreadable)")
    }

    // ------------------------------------------------------------ names

    pub fn name(&self, idx: u32) -> Option<String> {
        if let Some(s) = self.name_cache.lock().unwrap().get(&idx) {
            return Some(s.clone());
        }
        let block = (idx >> 16) as u64;
        let off = ((idx & 0xFFFF) as u64) * 2;
        let bp = self.proc.read_ptr(self.name_blocks + block * 8).ok()?;
        if bp == 0 {
            return None;
        }
        let mut h = [0u8; 2];
        self.proc.read(bp + off, &mut h).ok()?;
        let header = u16::from_le_bytes(h);
        let wide = header & 1 != 0;
        let len = (header >> 6) as usize;
        if len == 0 || len > 1024 {
            return None;
        }
        let s = if wide {
            let mut b = vec![0u8; len * 2];
            self.proc.read(bp + off + 2, &mut b).ok()?;
            let u: Vec<u16> = b.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&u)
        } else {
            let mut b = vec![0u8; len];
            self.proc.read(bp + off + 2, &mut b).ok()?;
            String::from_utf8_lossy(&b).into_owned()
        };
        self.name_cache.lock().unwrap().insert(idx, s.clone());
        Some(s)
    }

    /// Read an FName (ComparisonIndex, Number) at `addr`.
    pub fn fname(&self, addr: u64) -> Option<String> {
        let mut b = [0u8; 8];
        self.proc.read(addr, &mut b).ok()?;
        let idx = u32::from_le_bytes(b[0..4].try_into().unwrap());
        let num = u32::from_le_bytes(b[4..8].try_into().unwrap());
        let base = self.name(idx)?;
        Some(if num > 0 { format!("{base}_{}", num - 1) } else { base })
    }

    // ------------------------------------------------------------ objects

    pub fn num_objects(&self) -> u32 {
        let mut b = [0u8; 4];
        self.proc.read(self.obj_array + 0x14, &mut b).map(|_| u32::from_le_bytes(b)).unwrap_or(0)
    }

    pub fn object(&self, i: u32) -> Option<u64> {
        let objects = self.proc.read_ptr(self.obj_array).ok()?;
        let chunk = self.proc.read_ptr(objects + (i as u64 / 65536) * 8).ok()?;
        if chunk == 0 {
            return None;
        }
        let o = self.proc.read_ptr(chunk + (i as u64 % 65536) * self.item_size).ok()?;
        (o != 0).then_some(o)
    }

    pub fn obj_name(&self, o: u64) -> Option<String> {
        self.fname(o + self.layout.obj_name)
    }

    pub fn obj_class(&self, o: u64) -> Option<u64> {
        self.proc.read_ptr(o + self.layout.obj_class).ok().filter(|&c| c != 0)
    }

    pub fn obj_outer(&self, o: u64) -> Option<u64> {
        self.proc.read_ptr(o + self.layout.obj_outer).ok().filter(|&c| c != 0)
    }

    pub fn class_name(&self, o: u64) -> String {
        self.obj_class(o).and_then(|c| self.obj_name(c)).unwrap_or_else(|| "?".into())
    }

    /// "Outermost.Outer.Name" path.
    pub fn path_name(&self, o: u64) -> String {
        let mut parts = Vec::new();
        let mut cur = Some(o);
        let mut guard = 0;
        while let Some(c) = cur {
            parts.push(self.obj_name(c).unwrap_or_else(|| "?".into()));
            cur = self.obj_outer(c);
            guard += 1;
            if guard > 32 {
                break;
            }
        }
        parts.reverse();
        parts.join(".")
    }

    pub fn full_name(&self, o: u64) -> String {
        format!("{} {}", self.class_name(o), self.path_name(o))
    }

    /// All objects whose short name equals `name` (case-insensitive).
    pub fn find_by_name(&self, name: &str) -> Vec<u64> {
        let n = self.num_objects();
        (0..n)
            .into_par_iter()
            .filter_map(|i| {
                let o = self.object(i)?;
                self.obj_name(o).filter(|s| s.eq_ignore_ascii_case(name)).map(|_| o)
            })
            .collect()
    }

    /// All live instances whose class (exactly) has the given name.
    /// Every live object pointer, read a whole chunk of the object array at a time.
    pub fn all_objects(&self) -> Vec<u64> {
        let n = self.num_objects() as u64;
        let Ok(objects) = self.proc.read_ptr(self.obj_array) else { return vec![] };
        let mut out = Vec::with_capacity(n as usize);
        for c in 0..n.div_ceil(65536) {
            let Ok(chunk) = self.proc.read_ptr(objects + c * 8) else { continue };
            if chunk == 0 {
                continue;
            }
            let count = (n - c * 65536).min(65536) as usize;
            let mut buf = vec![0u8; count * self.item_size as usize];
            if self.proc.read(chunk, &mut buf).is_err() {
                continue;
            }
            out.extend(buf.chunks_exact(self.item_size as usize).map(|it| u64::from_le_bytes(it[..8].try_into().unwrap())).filter(|&o| o != 0));
        }
        out
    }

    /// Objects whose class is named `class`. Batched reads: a few hundred
    /// syscalls for the whole object array, and each distinct class's name
    /// is looked up once.
    pub fn find_by_class(&self, class: &str) -> Vec<u64> {
        let objs = self.all_objects();
        let addrs: Vec<u64> = objs.iter().map(|o| o + self.layout.obj_class).collect();
        let classes = self.proc.read_qwords(&addrs);
        let mut verdict: HashMap<u64, bool> = HashMap::new();
        objs.into_iter()
            .zip(classes)
            .filter(|&(_, c)| c != 0 && *verdict.entry(c).or_insert_with(|| self.obj_name(c).is_some_and(|s| s.eq_ignore_ascii_case(class))))
            .map(|(o, _)| o)
            .collect()
    }

    /// Live instances of a class (exact class name, class defaults skipped).
    /// A full object-array scan is expensive (hundreds of thousands of
    /// objects), so listings are cached for 30 s and `refresh` (the cached
    /// ones went stale / nothing matched) rescans at most every 5 s.
    pub fn instances(&self, class: &str, refresh: bool) -> Vec<u64> {
        use std::time::Duration;
        let key = class.to_ascii_lowercase();
        if let Some((t, v)) = self.inst_cache.lock().unwrap().get(&key) {
            let max_age = if refresh { Duration::from_secs(5) } else { Duration::from_secs(30) };
            if t.elapsed() < max_age {
                return v.clone();
            }
        }
        let found = self.find_by_class(class);
        let mut v: Vec<u64> = found
            .into_iter()
            .filter(|&o| !self.obj_name(o).is_some_and(|n| n.starts_with("Default__")))
            .collect();
        v.sort_unstable();
        self.inst_cache.lock().unwrap().insert(key, (std::time::Instant::now(), v.clone()));
        v
    }

    /// True while `o` is still a live object of class `class`.
    pub fn is_instance(&self, o: u64, class: &str) -> bool {
        self.obj_class(o).and_then(|c| self.obj_name(c)).is_some_and(|n| n.eq_ignore_ascii_case(class))
    }

    /// The object-array slot holding `o` (a static-ish address CE can deref).
    pub fn object_slot(&self, o: u64) -> Option<u64> {
        let mut b = [0u8; 4];
        self.proc.read(o + 0xC, &mut b).ok()?;
        let i = u32::from_le_bytes(b) as u64;
        let objects = self.proc.read_ptr(self.obj_array).ok()?;
        let chunk = self.proc.read_ptr(objects + (i / 65536) * 8).ok().filter(|&c| c != 0)?;
        let slot = chunk + (i % 65536) * self.item_size;
        (self.proc.read_ptr(slot).ok()? == o).then_some(slot)
    }

    /// Every static slot in the exe that holds a pointer to `target`.
    pub fn static_refs(&self, target: u64) -> Vec<u64> {
        let Some(image) = image_range(&self.proc, self.main_base) else { return vec![] };
        let mut out = Vec::new();
        for (s, e) in image_data_regions(&self.proc, image) {
            let mut buf = vec![0u8; (e - s) as usize];
            if self.proc.read(s, &mut buf).is_err() {
                continue;
            }
            for i in (0..buf.len().saturating_sub(8)).step_by(8) {
                if u64::from_le_bytes(buf[i..i + 8].try_into().unwrap()) == target {
                    out.push(s + i as u64);
                }
            }
        }
        out
    }

    /// GWorld: the exe's static pointer to the current UWorld. We pick the world
    /// that has an OwningGameInstance (the one being played), then look for a
    /// pointer to it in the exe's data sections.
    pub fn find_gworld(&self) -> Option<(u64, u64)> {
        let worlds: Vec<u64> = self
            .find_by_class("World")
            .into_iter()
            .filter(|&w| !self.obj_name(w).unwrap_or_default().starts_with("Default__"))
            .filter(|&w| {
                self.obj_class(w).is_some_and(|c| {
                    self.all_props(c).iter().any(|p| {
                        p.name == "OwningGameInstance" && self.proc.read_ptr(w + p.offset).is_ok_and(|g| g != 0)
                    })
                })
            })
            .collect();
        // Several statics can briefly hold the world (e.g. while sub-levels
        // tick). The real GWorld is the one that stays set: sample ~0.5 s.
        let mut best: Option<(u32, u64, u64)> = None;
        for &w in &worlds {
            for slot in self.static_refs(w) {
                let mut hits = 0;
                for _ in 0..50 {
                    if self.proc.read_ptr(slot).ok() == Some(w) {
                        hits += 1;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if best.is_none_or(|b| hits > b.0) {
                    best = Some((hits, slot, w));
                }
            }
        }
        best.filter(|b| b.0 >= 45).map(|b| (b.1, b.2))
    }

    // ------------------------------------------------------------ reflection

    pub fn super_struct(&self, s: u64) -> Option<u64> {
        self.proc.read_ptr(s + self.layout.struct_super).ok().filter(|&p| p != 0)
    }

    pub fn struct_size(&self, s: u64) -> u32 {
        let mut b = [0u8; 4];
        self.proc.read(s + self.layout.struct_size, &mut b).map(|_| u32::from_le_bytes(b)).unwrap_or(0)
    }

    /// Read the FProperty at address `f`.
    pub fn prop_at(&self, f: u64) -> Prop {
        let l = &self.layout;
        let kind = self
            .proc
            .read_ptr(f + l.field_class)
            .ok()
            .and_then(|fc| self.fname(fc)) // FFieldClass starts with its FName
            .unwrap_or_else(|| "?".into());
        let name = self.fname(f + l.field_name).unwrap_or_else(|| "?".into());
        let rd = |off: u64| {
            let mut b = [0u8; 4];
            self.proc.read(f + off, &mut b).map(|_| u32::from_le_bytes(b)).unwrap_or(0)
        };
        Prop {
            name,
            kind,
            offset: rd(l.prop_offset) as u64,
            elem_size: rd(l.prop_elem_size),
            array_dim: rd(l.prop_array_dim),
            addr: f,
        }
    }

    /// Properties declared directly on struct/class `s` (not inherited).
    pub fn own_props(&self, s: u64) -> Vec<Prop> {
        self.own_props_arc(s).as_ref().clone()
    }

    /// Own properties of a struct, shared from the cache (no copying).
    pub fn own_props_arc(&self, s: u64) -> std::sync::Arc<Vec<Prop>> {
        let first = self.proc.read_ptr(s + self.layout.struct_child_props).unwrap_or(0);
        if let Some((f0, v)) = self.props_cache.lock().unwrap().get(&s) {
            if *f0 == first {
                return v.clone();
            }
        }
        let v = std::sync::Arc::new(self.own_props_uncached(s, first));
        if first != 0 {
            self.props_cache.lock().unwrap().insert(s, (first, v.clone()));
        }
        v
    }

    /// The property called `name` on a struct or any of its supers (cached).
    pub fn struct_prop(&self, mut s: u64, name: &str) -> Option<Prop> {
        for _ in 0..64 {
            if let Some(p) = self.own_props_arc(s).iter().find(|p| p.name.eq_ignore_ascii_case(name)) {
                return Some(p.clone());
            }
            s = self.super_struct(s)?;
        }
        None
    }

    fn own_props_uncached(&self, _s: u64, first: u64) -> Vec<Prop> {
        let l = &self.layout;
        let mut out = Vec::new();
        let mut f = first;
        let mut guard = 0;
        while f != 0 && guard < 4096 {
            out.push(self.prop_at(f));
            f = self.proc.read_ptr(f + l.field_next).unwrap_or(0);
            guard += 1;
        }
        out
    }

    pub fn find_prop(&self, obj: u64, name: &str) -> Option<Prop> {
        let c = self.obj_class(obj)?;
        self.all_props(c).into_iter().find(|p| p.name == name)
    }

    /// Element property of an ArrayProperty/SetProperty. Its position varies by
    /// build, so pick the candidate whose Owner points back at the array property.
    pub fn array_inner(&self, p: &Prop) -> Option<Prop> {
        for off in [0x70u64, 0x78, 0x80] {
            let Ok(c) = self.proc.read_ptr(p.addr + off) else { continue };
            if c > 0x10000 && self.proc.read_ptr(c + 0x10).is_ok_and(|o| o & !1 == p.addr) {
                return Some(self.prop_at(c));
            }
        }
        None
    }

    /// Key/value (MapProperty) or element (SetProperty) properties and the
    /// element layout of the backing sparse array.
    pub fn container_info(&self, p: &Prop) -> Option<Container> {
        let is_map = p.kind == "MapProperty";
        if !is_map && p.kind != "SetProperty" {
            return None;
        }
        let owned = |c: u64| c > 0x10000 && self.proc.read_ptr(c + 0x10).is_ok_and(|o| o & !1 == p.addr);
        let rd = |a: u64| {
            let mut b = [0u8; 4];
            self.proc.read(a, &mut b).ok().map(|_| i32::from_le_bytes(b))
        };
        for off in [0x70u64, 0x78, 0x80] {
            let Ok(k) = self.proc.read_ptr(p.addr + off) else { continue };
            if !owned(k) {
                continue;
            }
            let key = self.prop_at(k);
            let ks = key.elem_size.max(1) as u64;
            if is_map {
                let v = self.proc.read_ptr(p.addr + off + 8).ok().filter(|&v| owned(v))?;
                let value = self.prop_at(v);
                let vs = value.elem_size.max(1) as u64;
                // FScriptMapLayout { ValueOffset, SetLayout { HashNextIdOffset, HashIndexOffset, Size } }
                let l = p.addr + off + 16;
                let (vo, size) = (rd(l), rd(l + 12));
                let ok = |vo: i32, size: i32| vo as u64 == value.offset && vo as u64 >= ks && (size as u64) >= vo as u64 + vs + 8 && size <= 0x10000 && size % 4 == 0;
                let (value_offset, stride) = match (vo, size) {
                    (Some(vo), Some(size)) if ok(vo, size) => (vo as u64, size as u64),
                    _ => {
                        let al = if ks % 8 == 0 && vs % 8 == 0 { 8 } else { 4 };
                        let vo = if value.offset >= ks { value.offset } else { ks.next_multiple_of(al) };
                        (vo, ((vo + vs).next_multiple_of(4) + 8).next_multiple_of(al))
                    }
                };
                return Some(Container { key, value: Some(value), value_offset, stride });
            }
            // FScriptSetLayout { HashNextIdOffset, HashIndexOffset, Size }
            let size = rd(p.addr + off + 16).filter(|&s| s as u64 >= ks + 8 && s <= 0x10000 && s % 4 == 0);
            let stride = match size {
                Some(s) => s as u64,
                None => {
                    let al = if ks % 8 == 0 { 8 } else { 4 };
                    (ks.next_multiple_of(4) + 8).next_multiple_of(al)
                }
            };
            return Some(Container { key, value: None, value_offset: 0, stride });
        }
        None
    }

    /// The UEnum behind an EnumProperty / ByteProperty, if any.
    pub fn prop_enum(&self, p: &Prop) -> Option<u64> {
        if p.kind != "EnumProperty" && p.kind != "ByteProperty" {
            return None;
        }
        [0x70u64, 0x78, 0x80].into_iter().filter_map(|o| self.proc.read_ptr(p.addr + o).ok()).find(|&e| e > 0x10000 && matches!(self.class_name(e).as_str(), "Enum" | "UserDefinedEnum"))
    }

    /// Name of `value` in enum `e` ("EBodyLimbs::Head" → "Head").
    /// UEnum::Names is a TArray<TPair<FName, int64>> at +0x40.
    pub fn enum_name(&self, e: u64, value: i64) -> Option<String> {
        let data = self.proc.read_ptr(e + 0x40).ok().filter(|&d| d != 0)?;
        let mut nb = [0u8; 4];
        self.proc.read(e + 0x48, &mut nb).ok()?;
        let n = i32::from_le_bytes(nb).clamp(0, 4096) as usize;
        let mut buf = vec![0u8; n * 16];
        self.proc.read(data, &mut buf).ok()?;
        buf.chunks(16).find(|c| i64::from_le_bytes(c[8..16].try_into().unwrap()) == value).and_then(|c| {
            let name = self.name(u32::from_le_bytes(c[0..4].try_into().unwrap()))?;
            Some(name.rsplit("::").next().unwrap_or(&name).to_string())
        })
    }

    /// Live slots of a TSet/TMap at `loc`: (slot index, element address).
    /// Removed entries leave holes, so the allocation bit array decides.
    pub fn sparse_slots(&self, loc: u64, stride: u64, limit: usize) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let Ok(data) = self.proc.read_ptr(loc) else { return out };
        let mut nb = [0u8; 4];
        if data == 0 || self.proc.read(loc + 8, &mut nb).is_err() {
            return out;
        }
        let num = i32::from_le_bytes(nb).clamp(0, 1 << 20) as u64;
        // TBitArray<TInlineAllocator<4>>: 16 inline bytes, heap pointer, NumBits.
        let heap = self.proc.read_ptr(loc + 0x20).unwrap_or(0);
        let bits_at = if heap != 0 { heap } else { loc + 0x10 };
        let mut bits = vec![0u8; num.div_ceil(8) as usize];
        if self.proc.read(bits_at, &mut bits).is_err() {
            return out;
        }
        for i in 0..num {
            if bits[(i / 8) as usize] >> (i % 8) & 1 != 0 {
                out.push((i, data + i * stride));
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    /// Number of live entries in a TSet/TMap (slots minus free-list length).
    pub fn sparse_len(&self, loc: u64) -> u64 {
        let mut b = [0u8; 4];
        let mut f = [0u8; 4];
        if self.proc.read(loc + 8, &mut b).is_err() || self.proc.read(loc + 0x34, &mut f).is_err() {
            return 0;
        }
        (i32::from_le_bytes(b).max(0) - i32::from_le_bytes(f).max(0)).max(0) as u64
    }

    /// BoolProperty bitfield info: (byte offset within the field, bit mask).
    pub fn bool_info(&self, p: &Prop) -> (u64, u8) {
        let mut b = [0u8; 4];
        if self.proc.read(p.addr + self.layout.prop_extra, &mut b).is_ok() && b[3] != 0 {
            (b[1] as u64, b[3]) // FieldSize, ByteOffset, ByteMask, FieldMask
        } else {
            (0, 0xFF)
        }
    }

    /// Read an FString (TArray<TCHAR>) at `addr`.
    pub fn fstring(&self, addr: u64) -> Option<String> {
        let data = self.proc.read_ptr(addr).ok()?;
        let mut n = [0u8; 4];
        self.proc.read(addr + 8, &mut n).ok()?;
        let len = i32::from_le_bytes(n);
        if data == 0 || len <= 0 {
            return Some(String::new());
        }
        let len = (len as usize).min(512);
        let mut b = vec![0u8; len * 2];
        self.proc.read(data, &mut b).ok()?;
        let u: Vec<u16> = b.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
        Some(String::from_utf16_lossy(&u))
    }

    /// Properties including inherited ones, sorted by offset.
    pub fn all_props(&self, mut s: u64) -> Vec<Prop> {
        let mut out = Vec::new();
        let mut guard = 0;
        loop {
            out.extend(self.own_props(s));
            match self.super_struct(s) {
                Some(p) if guard < 64 => {
                    s = p;
                    guard += 1;
                }
                _ => break,
            }
        }
        out.sort_by_key(|p| p.offset);
        out
    }

    /// For ObjectProperty / StructProperty / ArrayProperty etc: the first
    /// type-specific pointer (PropertyClass, Struct, Inner property).
    pub fn prop_extra(&self, p: &Prop) -> Option<u64> {
        self.proc.read_ptr(p.addr + self.layout.prop_extra).ok().filter(|&x| x != 0)
    }
}

fn image_range(proc: &Process, base: u64) -> Option<(u64, u64)> {
    let mut b4 = [0u8; 4];
    proc.read(base + 0x3c, &mut b4).ok()?;
    let pe = base + u32::from_le_bytes(b4) as u64;
    proc.read(pe + 24 + 56, &mut b4).ok()?;
    Some((base, base + u32::from_le_bytes(b4) as u64))
}

/// Writable regions inside the exe image (its .data/.bss sections).
fn image_data_regions(proc: &Process, image: (u64, u64)) -> Vec<(u64, u64)> {
    proc.regions()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.readable && r.writable && r.start >= image.0 && r.end <= image.1)
        .map(|r| (r.start, r.end))
        .collect()
}

/// FNamePool's first block begins with the entries "None" then "ByteProperty".
/// Find that block in the heap, then the static pointer to it in the exe.
fn find_name_pool(proc: &Process, image: (u64, u64)) -> Result<u64> {
    let regions: Vec<_> = proc
        .regions()?
        .into_iter()
        .filter(|r| r.readable && r.writable && !r.path.starts_with("/dev/") && r.len() < (4u64 << 30))
        .collect();
    let candidates: Vec<u64> = regions
        .par_iter()
        .flat_map_iter(|r| {
            let mut found = Vec::new();
            let mut buf = vec![0u8; r.len() as usize];
            if proc.read(r.start, &mut buf).is_ok() {
                for i in find_all(&buf, b"None") {
                    if i < 2 || i + 18 > buf.len() {
                        continue;
                    }
                    let h0 = u16::from_le_bytes([buf[i - 2], buf[i - 1]]);
                    let h1 = u16::from_le_bytes([buf[i + 4], buf[i + 5]]);
                    if h0 >> 6 == 4 && h1 >> 6 == 12 && h0 & 1 == 0 && &buf[i + 6..i + 18] == b"ByteProperty" {
                        found.push(r.start + i as u64 - 2);
                    }
                }
            }
            found
        })
        .collect();
    if candidates.is_empty() {
        bail!("FNamePool block 0 not found");
    }
    for (s, e) in image_data_regions(proc, image) {
        let mut buf = vec![0u8; (e - s) as usize];
        if proc.read(s, &mut buf).is_err() {
            continue;
        }
        for i in (0..buf.len().saturating_sub(8)).step_by(8) {
            let v = u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
            if candidates.contains(&v) {
                return Ok(s + i as u64);
            }
        }
    }
    let list: Vec<String> = candidates.iter().map(|c| format!("{c:X}")).collect();
    bail!("name block candidates [{}] but no static pointer to any", list.join(", "))
}

/// FChunkedFixedUObjectArray { Objects**, PreAllocated*, Max, Num, MaxChunks, NumChunks }
/// inside the exe's data. Validated by object InternalIndex == its slot.
fn find_object_array(proc: &Process, image: (u64, u64)) -> Result<(u64, u64)> {
    const CHUNK: i64 = 65536;
    for (s, e) in image_data_regions(proc, image) {
        let mut buf = vec![0u8; (e - s) as usize];
        if proc.read(s, &mut buf).is_err() {
            continue;
        }
        let mut i = 0;
        while i + 0x20 <= buf.len() {
            let rd32 = |o: usize| i32::from_le_bytes(buf[i + o..i + o + 4].try_into().unwrap()) as i64;
            let (max, num, maxc, numc) = (rd32(0x10), rd32(0x14), rd32(0x18), rd32(0x1C));
            if num > 1000
                && max >= num
                && max <= 0x4000000
                && maxc == (max + CHUNK - 1) / CHUNK
                && numc == (num + CHUNK - 1) / CHUNK
            {
                let objects = u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
                for item in [0x18u64, 0x10, 0x20, 0x28] {
                    if validate_objects(proc, objects, item) {
                        return Ok((s + i as u64, item));
                    }
                }
            }
            i += 8;
        }
    }
    bail!("FUObjectArray not found")
}

fn validate_objects(proc: &Process, objects: u64, item: u64) -> bool {
    let Ok(chunk0) = proc.read_ptr(objects) else { return false };
    let mut good = 0;
    for idx in [1u64, 2, 3, 10, 100, 500, 1000] {
        let Ok(o) = proc.read_ptr(chunk0 + idx * item) else { return false };
        let mut b = [0u8; 4];
        if o != 0 && proc.read(o + 0xC, &mut b).is_ok() && u32::from_le_bytes(b) as u64 == idx {
            good += 1;
        }
    }
    good >= 6
}
