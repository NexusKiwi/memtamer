//! Unity reader (IL2CPP, and Mono through `mono.rs`).
//!
//! IL2CPP games compile their C# to native code in `GameAssembly.dll`, but the
//! runtime still keeps full reflection data in memory: every class has a name,
//! a namespace, a field list (name, type, offset) and a block of static fields.
//! This module reads that live, with no metadata-file parsing (the
//! `global-metadata.dat` format changes between Unity versions and is
//! sometimes encrypted), and walks objects by name like the Unreal reader.
//!
//! Classes are found through the pointers to them that `GameAssembly.dll`'s
//! data section keeps (one per class the code uses). The class layout is
//! detected at attach time: name/namespace sit at fixed offsets in every
//! version, the field-array and static-field offsets move between versions.
//! Mono games differ in how classes are found, how an object names its class
//! and where statics live; the rest (types, arrays, strings, paths) is shared.
//!
//! Paths start with a class (its static fields: `GameRoot.Instance._data.money`,
//! namespace optional), `<ClassName>` (a live instance found by a heap scan,
//! `<ClassName|field.path=Value>` to pick one) or `@<hex address>` (an object).
//! Then `.field` (auto-property backing fields can be written without the
//! `<…>k__BackingField` wrapping), `[i]` for arrays and `List<T>`, and
//! `[field.path=Value]` to pick the first element whose field shows Value.

use crate::mem::Process;
use crate::mono::Mono;
use crate::value::ValueType;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Field records (name and type first, in either order): parent, offset (i32).
const FI_SIZE: u64 = 0x20;
const FI_PARENT: u64 = 0x10;
const FI_OFFSET: u64 = 0x18;
// Il2CppType: data, then attrs:16 | kind:8 | flags.
const T_BITS: u64 = 0x08;
// Objects: klass, monitor, then fields at their FieldInfo offsets.
const ARR_LEN: u64 = 0x18;
const ARR_DATA: u64 = 0x20;
const STR_LEN: u64 = 0x10;
const STR_CHARS: u64 = 0x14;

const FIELD_STATIC: u16 = 0x10;
const FIELD_LITERAL: u16 = 0x40;

// Il2CppTypeEnum
const T_BOOL: u8 = 0x02;
const T_CHAR: u8 = 0x03;
const T_I1: u8 = 0x04;
const T_U1: u8 = 0x05;
const T_I2: u8 = 0x06;
const T_U2: u8 = 0x07;
const T_I4: u8 = 0x08;
const T_U4: u8 = 0x09;
const T_I8: u8 = 0x0a;
const T_U8: u8 = 0x0b;
const T_R4: u8 = 0x0c;
const T_R8: u8 = 0x0d;
const T_STRING: u8 = 0x0e;
const T_PTR: u8 = 0x0f;
const T_VALUETYPE: u8 = 0x11;
const T_CLASS: u8 = 0x12;
const T_VAR: u8 = 0x13;
const T_ARRAY: u8 = 0x14;
const T_GENERICINST: u8 = 0x15;
const T_I: u8 = 0x18;
const T_U: u8 = 0x19;
const T_OBJECT: u8 = 0x1c;
const T_SZARRAY: u8 = 0x1d;
const T_MVAR: u8 = 0x1e;

pub fn valid_ptr(v: u64) -> bool {
    v > 0x10000 && v < (1 << 47) && v % 8 == 0
}

fn prim_size(kind: u8) -> Option<u64> {
    Some(match kind {
        T_BOOL | T_I1 | T_U1 => 1,
        T_CHAR | T_I2 | T_U2 => 2,
        T_I4 | T_U4 | T_R4 => 4,
        T_I8 | T_U8 | T_R8 | T_I | T_U | T_PTR => 8,
        _ => return None,
    })
}

fn prim_name(kind: u8) -> Option<&'static str> {
    Some(match kind {
        T_BOOL => "bool",
        T_CHAR => "char",
        T_I1 => "sbyte",
        T_U1 => "byte",
        T_I2 => "short",
        T_U2 => "ushort",
        T_I4 => "int",
        T_U4 => "uint",
        T_I8 => "long",
        T_U8 => "ulong",
        T_R4 => "float",
        T_R8 => "double",
        T_I => "nint",
        T_U => "nuint",
        T_PTR => "pointer",
        T_STRING => "string",
        T_OBJECT => "object",
        _ => return None,
    })
}

/// Table value type for a primitive kind.
fn value_type(kind: u8) -> Option<ValueType> {
    Some(match kind {
        T_BOOL | T_I1 | T_U1 => ValueType::Byte,
        T_CHAR | T_I2 | T_U2 => ValueType::I16,
        T_I4 | T_U4 => ValueType::I32,
        T_I8 | T_U8 | T_I | T_U => ValueType::I64,
        T_R4 => ValueType::F32,
        T_R8 => ValueType::F64,
        _ => return None,
    })
}

/// `<Money>k__BackingField` → `Money`.
pub fn pretty(name: &str) -> &str {
    name.strip_prefix('<').and_then(|s| s.strip_suffix(">k__BackingField")).unwrap_or(name)
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub name: u64,
    pub ns: u64,
    pub image: u64,
    /// Element class of arrays.
    pub element: u64,
    /// The class's own type record.
    pub byval: u64,
    pub fi_name: u64,
    pub fi_type: u64,
    pub fields: u64,
    pub statics: u64,
    pub parent: Option<u64>,
}

impl Layout {
    // Il2CppClass offsets that have been stable since IL2CPP's early versions;
    // the last three are detected.
    const IL2CPP: Layout = Layout {
        image: 0x00,
        name: 0x10,
        ns: 0x18,
        byval: 0x20,
        element: 0x40,
        fi_name: 0x00,
        fi_type: 0x08,
        fields: 0x80,
        statics: 0xB8,
        parent: Some(0x58),
    };
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub off: u32,
    pub kind: u8,
    pub attrs: u16,
    pub ty: u64,
}

impl Field {
    fn is_static(&self) -> bool {
        self.attrs & FIELD_STATIC != 0
    }
    fn is_literal(&self) -> bool {
        self.attrs & FIELD_LITERAL != 0
    }
}

#[derive(Clone, Debug)]
pub struct Class {
    pub addr: u64,
    pub ns: String,
    pub name: String,
    /// Address in GameAssembly.dll that points at this class (restart-proof root).
    pub slot: Option<u64>,
    /// Mono: chain offsets from the runtime DLL to this class.
    pub route: Vec<u64>,
    pub image: String,
}

impl Class {
    pub fn full(&self) -> String {
        if self.ns.is_empty() { self.name.clone() } else { format!("{}.{}", self.ns, self.name) }
    }
}

/// What a path points at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Node {
    /// A class's static fields (`klass`).
    Statics(u64),
    /// A managed object (reference type) at this address.
    Obj(u64),
    /// An inline struct: data address and its class.
    Struct(u64, u64),
    /// A primitive at this address.
    Leaf(u64, u8),
    /// A null reference.
    Null,
}

/// How to reach the current node with a Cheat Engine pointer chain: address
/// expression, then "read pointer, add offset" per offset. For Statics/Obj
/// nodes the chain ends at the pointer slot holding them; for Struct/Leaf at
/// the data itself.
#[derive(Clone, Debug)]
struct Chain {
    base: String,
    offsets: Vec<u64>,
    /// Extra bytes to add to the base (only while `offsets` is empty).
    base_add: u64,
}

impl Chain {
    fn deref_add(&mut self, off: u64) {
        self.offsets.push(off);
    }
    fn add(&mut self, off: u64) {
        match self.offsets.last_mut() {
            Some(o) => *o += off,
            None => self.base_add += off,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Resolved {
    pub node: Node,
    pub path: String,
    chain: Option<Chain>,
}

pub struct Child {
    /// Path segment, e.g. `.money` or `[3]`.
    pub seg: String,
    pub type_name: String,
    pub node: Node,
}

thread_local! {
    static NO_SCAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` without heap scans for `<Class>` roots (UI/freezer threads).
pub fn without_scan<T>(f: impl FnOnce() -> T) -> T {
    NO_SCAN.with(|c| c.set(true));
    let r = f();
    NO_SCAN.with(|c| c.set(false));
    r
}

pub struct Unity {
    pub proc: Process,
    mono: Option<Mono>,
    /// GameAssembly.dll (or Mono's DLL) in memory.
    pub ga_base: u64,
    pub ga_end: u64,
    pub layout: Layout,
    classes: Vec<Class>,
    by_name: HashMap<String, Vec<usize>>,
    by_addr: Mutex<HashMap<u64, Option<Arc<Class>>>>,
    /// Il2CppType data → class, for inline structs and enums.
    type_class: HashMap<u64, u64>,
    fields: Mutex<HashMap<u64, Arc<Vec<Field>>>>,
    /// `<Class…>` root → (object, last full scan).
    inst: Mutex<HashMap<String, (u64, Instant)>>,
}

impl Unity {
    // ------------------------------------------------------------ raw reads
    pub fn q(&self, a: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.proc.read(a, &mut b).ok()?;
        Some(u64::from_le_bytes(b))
    }
    fn u32(&self, a: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.proc.read(a, &mut b).ok()?;
        Some(u32::from_le_bytes(b))
    }
    fn cstr(&self, a: u64) -> Option<String> {
        if !valid_ptr(a & !7) {
            return None;
        }
        let mut b = [0u8; 128];
        if self.proc.read(a, &mut b).is_err() && self.proc.read(a, &mut b[..32]).is_err() {
            return None;
        }
        let end = b.iter().position(|&c| c == 0)?;
        let s = std::str::from_utf8(&b[..end]).ok()?;
        s.chars().all(|c| c.is_ascii_graphic() || c == ' ').then(|| s.to_string())
    }
    fn ident(&self, a: u64) -> Option<String> {
        let s = self.cstr(a)?;
        (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_<>`.,=|+-[]$@ ".contains(c))).then_some(s)
    }

    // ------------------------------------------------------------ discovery
    pub fn attach(proc: Process) -> Result<Unity, String> {
        let Some(ga_base) = proc.module_base("GameAssembly.dll") else { return Self::attach_mono(proc) };
        let rd32 = |a: u64| -> Option<u32> {
            let mut b = [0u8; 4];
            proc.read(a, &mut b).ok()?;
            Some(u32::from_le_bytes(b))
        };
        let pe = ga_base + rd32(ga_base + 0x3c).ok_or("can't read GameAssembly.dll header")? as u64;
        let size = rd32(pe + 0x50).ok_or("can't read GameAssembly.dll header")? as u64;
        let ga_end = ga_base + size;
        let mut me = Unity {
            proc,
            mono: None,
            ga_base,
            ga_end,
            layout: Layout::IL2CPP,
            classes: Vec::new(),
            by_name: HashMap::new(),
            by_addr: Mutex::new(HashMap::new()),
            type_class: HashMap::new(),
            fields: Mutex::new(HashMap::new()),
            inst: Mutex::new(HashMap::new()),
        };
        me.find_classes()?;
        me.detect_layout()?;
        // byval_arg data → class (struct/enum field types point at it).
        for c in &me.classes {
            if let Some(d) = me.q(c.addr + me.layout.byval) {
                let kind = me.u32(c.addr + me.layout.byval + T_BITS).map(|b| (b >> 16) as u8);
                if d != 0 && matches!(kind, Some(T_VALUETYPE | T_CLASS | T_GENERICINST)) {
                    me.type_class.entry(d).or_insert(c.addr);
                }
            }
        }
        crate::log!(
            "Unity IL2CPP: {} classes, fields +{:#x}, statics +{:#x}, parent {:?}",
            me.classes.len(),
            me.layout.fields,
            me.layout.statics,
            me.layout.parent
        );
        Ok(me)
    }

    fn attach_mono(proc: Process) -> Result<Unity, String> {
        let (mono, layout, classes) = Mono::attach(&proc)?;
        crate::log!("Unity Mono: {} classes, layout {layout:x?}", classes.len());
        let mut me = Unity {
            proc,
            ga_base: mono.base,
            ga_end: mono.end,
            mono: Some(mono),
            layout,
            classes,
            by_name: HashMap::new(),
            by_addr: Mutex::new(HashMap::new()),
            type_class: HashMap::new(),
            fields: Mutex::new(HashMap::new()),
            inst: Mutex::new(HashMap::new()),
        };
        me.reindex();
        Ok(me)
    }

    /// "IL2CPP" or "Mono".
    pub fn backend(&self) -> &'static str {
        if self.mono.is_some() { "Mono" } else { "IL2CPP" }
    }

    /// Mono loads classes on first use: has the game loaded more since attach?
    fn outdated(&self) -> bool {
        self.mono.as_ref().is_some_and(|m| m.count_loaded(&self.proc) > m.loaded)
    }

    /// Every class pointer in GameAssembly.dll's writable sections.
    fn find_classes(&mut self) -> Result<(), String> {
        let regions = self.proc.regions().map_err(|e| e.to_string())?;
        let mut cand: HashMap<u64, u64> = HashMap::new(); // class → first slot
        for r in regions.iter().filter(|r| r.writable && r.readable && r.start >= self.ga_base && r.end <= self.ga_end) {
            let mut buf = vec![0u8; r.len() as usize];
            if self.proc.read(r.start, &mut buf).is_err() {
                continue;
            }
            for (i, ch) in buf.chunks_exact(8).enumerate() {
                let v = u64::from_le_bytes(ch.try_into().unwrap());
                if valid_ptr(v) && !(self.ga_base..self.ga_end).contains(&v) {
                    cand.entry(v).or_insert(r.start + i as u64 * 8);
                }
            }
        }
        if cand.is_empty() {
            return Err("GameAssembly.dll has no readable data section".into());
        }
        let mut keys: Vec<u64> = cand.keys().copied().collect();
        keys.sort_unstable();
        let mut found = Vec::new();
        // A class: readable name/namespace strings and a pointer to itself
        // (element_class/castClass/klass) among its first fields.
        let mut buf = [0u8; 0x80];
        for k in keys {
            if self.proc.read(k, &mut buf).is_err() {
                continue;
            }
            let at = |o: usize| u64::from_le_bytes(buf[o..o + 8].try_into().unwrap());
            if ![0x40, 0x48, 0x78].iter().any(|&o| at(o) == k) || !valid_ptr(at(0)) {
                continue;
            }
            let Some(name) = self.ident(at(self.layout.name as usize)) else { continue };
            let ns_ptr = at(self.layout.ns as usize);
            let ns = if ns_ptr == 0 { Some(String::new()) } else { self.cstr(ns_ptr) };
            let Some(ns) = ns else { continue };
            let image = self.q(at(self.layout.image as usize)).and_then(|p| self.cstr(p)).unwrap_or_default();
            found.push(Class { addr: k, ns, name, slot: cand.get(&k).copied(), route: Vec::new(), image });
        }
        if found.len() < 20 {
            return Err(format!("only {} IL2CPP classes found; unsupported Unity version?", found.len()));
        }
        self.classes = found;
        self.reindex();
        Ok(())
    }

    fn reindex(&mut self) {
        self.by_name.clear();
        for (i, c) in self.classes.iter().enumerate() {
            self.by_name.entry(c.name.to_lowercase()).or_default().push(i);
            self.by_name.entry(c.full().to_lowercase()).or_default().push(i);
        }
        let map = self.classes.iter().map(|c| (c.addr, Some(Arc::new(c.clone())))).collect();
        *self.by_addr.lock().unwrap() = map;
    }

    /// Field array, static-field block and parent offsets differ between versions.
    fn detect_layout(&mut self) -> Result<(), String> {
        let sample: Vec<u64> = self.classes.iter().map(|c| c.addr).take(4000).collect();
        // fields: an array of FieldInfo whose parent points back at the class.
        let mut votes: HashMap<u64, usize> = HashMap::new();
        for &k in &sample {
            for o in (0x60..=0xE0).step_by(8) {
                if let Some(p) = self.q(k + o) {
                    if valid_ptr(p) && self.q(p + FI_PARENT) == Some(k) && self.ident(self.q(p).unwrap_or(0)).is_some() {
                        *votes.entry(o).or_default() += 1;
                    }
                }
            }
        }
        let fields = votes.iter().max_by_key(|(_, v)| **v).map(|(o, _)| *o).ok_or("can't find the class field list")?;
        self.layout.fields = fields;
        // statics: non-null for classes with (initialised) static fields, null for classes without.
        let mut score: HashMap<u64, i64> = HashMap::new();
        for &k in sample.iter().take(1500) {
            let fs = self.read_fields(k);
            let has = fs.iter().any(|f| f.is_static() && !f.is_literal());
            for o in (0x88..=0x118).step_by(8) {
                let v = self.q(k + o).unwrap_or(1);
                let s = score.entry(o).or_default();
                if has && valid_ptr(v) && !(self.ga_base..self.ga_end).contains(&v) && self.q(v).is_some() {
                    *s += 2;
                } else if !has && v == 0 {
                    *s += 1;
                } else if !has {
                    *s -= 1;
                }
            }
        }
        self.layout.statics = score.iter().max_by_key(|(_, v)| **v).map(|(o, _)| *o).ok_or("can't find static fields")?;
        // parent: another known class (System.Object has none).
        let known: HashSet<u64> = self.classes.iter().map(|c| c.addr).collect();
        let mut best = (0usize, None);
        for o in (0x48..=0x70).step_by(8) {
            let n = sample.iter().filter(|&&k| self.q(k + o).is_some_and(|p| p != k && known.contains(&p))).count();
            if n > best.0 {
                best = (n, Some(o));
            }
        }
        self.layout.parent = if best.0 > sample.len() / 3 { best.1 } else { None };
        self.fields.lock().unwrap().clear();
        Ok(())
    }

    fn read_fields(&self, k: u64) -> Vec<Field> {
        let mut out = Vec::new();
        let Some(p) = self.q(k + self.layout.fields).filter(|p| valid_ptr(*p)) else { return out };
        for i in 0..4096u64 {
            let fi = p + i * FI_SIZE;
            if self.q(fi + FI_PARENT) != Some(k) {
                break;
            }
            let Some(name) = self.q(fi + self.layout.fi_name).and_then(|a| self.ident(a)) else { break };
            let ty = self.q(fi + self.layout.fi_type).unwrap_or(0);
            let bits = self.u32(ty + T_BITS).unwrap_or(0);
            let off = self.u32(fi + FI_OFFSET).unwrap_or(0);
            out.push(Field { name, off, kind: (bits >> 16) as u8, attrs: bits as u16, ty });
        }
        out
    }

    /// Own fields of a class (cached).
    fn own_fields(&self, k: u64) -> Arc<Vec<Field>> {
        if let Some(f) = self.fields.lock().unwrap().get(&k) {
            return f.clone();
        }
        let f = Arc::new(self.read_fields(k));
        if f.is_empty() && self.mono.is_some() {
            return f; // Mono fills the list in later
        }
        self.fields.lock().unwrap().insert(k, f.clone());
        f
    }

    /// Instance fields including inherited ones, base class first.
    pub fn instance_fields(&self, k: u64) -> Vec<Field> {
        let mut chain = vec![k];
        if let Some(po) = self.layout.parent {
            let mut c = k;
            while let Some(p) = self.q(c + po).filter(|p| valid_ptr(*p) && !chain.contains(p)) {
                if self.class(p).is_none() || chain.len() > 32 {
                    break;
                }
                chain.push(p);
                c = p;
            }
        }
        let mut out = Vec::new();
        for c in chain.iter().rev() {
            out.extend(self.own_fields(*c).iter().filter(|f| !f.is_static()).cloned());
        }
        out
    }

    pub fn static_fields(&self, k: u64) -> Vec<Field> {
        self.own_fields(k).iter().filter(|f| f.is_static() && !f.is_literal() && f.off != u32::MAX).cloned().collect()
    }

    /// Class info for a class pointer (also classes not listed at attach, e.g. generics).
    pub fn class(&self, k: u64) -> Option<Arc<Class>> {
        if let Some(c) = self.by_addr.lock().unwrap().get(&k) {
            return c.clone();
        }
        let c = (|| {
            if !valid_ptr(k) {
                return None;
            }
            let name = self.ident(self.q(k + self.layout.name)?)?;
            let nsp = self.q(k + self.layout.ns)?;
            let ns = if nsp == 0 { String::new() } else { self.cstr(nsp)? };
            let image = if let Some(m) = &self.mono {
                if !m.is_class(&self.proc, k, &self.layout) {
                    return None;
                }
                m.image_name(self.q(k + self.layout.image)?)
            } else {
                if ![0x40u64, 0x48, 0x78].iter().any(|&o| self.q(k + o) == Some(k)) && !name.ends_with("[]") {
                    return None;
                }
                self.q(self.q(k + self.layout.image)?).and_then(|p| self.cstr(p)).unwrap_or_default()
            };
            Some(Arc::new(Class { addr: k, ns, name, slot: None, route: Vec::new(), image }))
        })();
        self.by_addr.lock().unwrap().insert(k, c.clone());
        c
    }

    pub fn class_name(&self, k: u64) -> String {
        self.class(k).map(|c| c.name.clone()).unwrap_or_else(|| format!("?{k:X}"))
    }

    fn is_subclass_of(&self, k: u64, ns: &str, name: &str) -> bool {
        let Some(po) = self.layout.parent else { return false };
        let mut c = k;
        for _ in 0..32 {
            match self.class(c) {
                Some(cl) if cl.ns == ns && cl.name == name => return true,
                Some(_) => {}
                None => return false,
            }
            match self.q(c + po) {
                Some(p) if valid_ptr(p) => c = p,
                _ => return false,
            }
        }
        false
    }

    fn is_valuetype(&self, k: u64) -> bool {
        self.is_subclass_of(k, "System", "ValueType")
    }

    fn is_enum(&self, k: u64) -> bool {
        self.is_subclass_of(k, "System", "Enum")
    }

    /// Class of a field's declared type, when known.
    fn field_class(&self, f: &Field) -> Option<u64> {
        let d = self.q(f.ty)?;
        if let Some(m) = &self.mono {
            return match f.kind {
                T_VALUETYPE | T_CLASS | T_GENERICINST => m.type_class(&self.proc, d, f.kind == T_GENERICINST, &self.layout),
                _ => None,
            };
        }
        self.type_class.get(&d).copied()
    }

    /// Size of an inline struct (no object header).
    fn struct_size(&self, k: u64, depth: usize) -> u64 {
        if let Some(s) = self.mono.as_ref().and_then(|m| m.struct_size(&self.proc, k)) {
            return s;
        }
        let mut end = 0;
        let mut align = 1;
        for f in self.instance_fields(k) {
            let (sz, al) = match prim_size(f.kind) {
                Some(s) => (s, s),
                None if f.kind == T_VALUETYPE || f.kind == T_GENERICINST => match self.field_class(&f) {
                    Some(c) if depth < 8 && self.is_valuetype(c) => (self.struct_size(c, depth + 1), 8),
                    _ => (8, 8),
                },
                None => (8, 8),
            };
            end = end.max((f.off as u64).saturating_sub(0x10) + sz);
            align = align.max(al);
        }
        end.div_ceil(align) * align
    }

    // ------------------------------------------------------------ nodes
    /// Node for a reference stored at `slot`.
    fn obj_at_slot(&self, slot: u64) -> Node {
        match self.q(slot) {
            Some(0) | None => Node::Null,
            Some(o) => Node::Obj(o),
        }
    }

    /// Node for a field of a node, and how far the chain moves.
    fn field_node(&self, base: Node, f: &Field) -> Option<(Node, u64, bool)> {
        // (child node, offset, deref?) — deref=true means the chain reads the
        // pointer of the current slot first.
        let (loc, off, deref) = match base {
            Node::Statics(k) => {
                let sf = match &self.mono {
                    Some(m) => m.statics(&self.proc, k)?.0,
                    None => self.q(k + self.layout.statics).filter(|p| valid_ptr(*p))?,
                };
                (sf + f.off as u64, f.off as u64, true)
            }
            Node::Obj(o) => (o + f.off as u64, f.off as u64, true),
            Node::Struct(a, _) => {
                let rel = (f.off as u64).checked_sub(0x10)?;
                (a + rel, rel, false)
            }
            _ => return None,
        };
        let node = if prim_size(f.kind).is_some() {
            Node::Leaf(loc, f.kind)
        } else if f.kind == T_VALUETYPE || f.kind == T_GENERICINST {
            match self.field_class(f) {
                Some(c) if self.is_enum(c) => {
                    let k = self.instance_fields(c).iter().find(|x| x.name == "value__").map(|x| x.kind).unwrap_or(T_I4);
                    Node::Leaf(loc, k)
                }
                Some(c) if self.is_valuetype(c) => Node::Struct(loc, c),
                Some(_) => self.obj_at_slot(loc),
                None if f.kind == T_VALUETYPE => Node::Struct(loc, 0),
                None => self.obj_at_slot(loc),
            }
        } else {
            self.obj_at_slot(loc)
        };
        Some((node, off, deref))
    }

    fn klass_of(&self, o: u64) -> Option<u64> {
        let h = self.q(o)?;
        let k = match &self.mono {
            Some(m) => m.vtable_class(&self.proc, h)?,
            None => h,
        };
        self.class(k).map(|_| k)
    }

    fn is_string(&self, o: u64) -> bool {
        self.klass_of(o).and_then(|k| self.class(k)).is_some_and(|c| c.name == "String" && c.ns == "System")
    }

    /// Element class and size of an array object.
    fn array_info(&self, o: u64) -> Option<(u64, u64, u8)> {
        let k = self.klass_of(o)?;
        if !self.class(k)?.name.ends_with("[]") {
            return None;
        }
        let ek = self.q(k + self.layout.element)?;
        let kind = self.u32(ek + self.layout.byval + T_BITS).map(|b| (b >> 16) as u8)?;
        let size = match prim_size(kind) {
            Some(s) => s,
            None if self.is_enum(ek) => {
                let vk = self.instance_fields(ek).iter().find(|x| x.name == "value__").map(|x| x.kind).unwrap_or(T_I4);
                return Some((ek, prim_size(vk).unwrap_or(4), vk));
            }
            None if self.is_valuetype(ek) => self.struct_size(ek, 0),
            None => 8,
        };
        Some((ek, size, kind))
    }

    pub fn array_len(&self, o: u64) -> Option<u64> {
        self.array_info(o)?;
        self.q(o + ARR_LEN).filter(|n| *n < 1 << 28)
    }

    fn element(&self, o: u64, i: u64) -> Option<(Node, u64)> {
        let (ek, size, kind) = self.array_info(o)?;
        if i >= self.array_len(o)? {
            return None;
        }
        let off = ARR_DATA + i * size;
        let a = o + off;
        let node = if prim_size(kind).is_some() {
            Node::Leaf(a, kind)
        } else if size != 8 || (self.is_valuetype(ek) && !self.is_enum(ek)) {
            Node::Struct(a, ek)
        } else if self.is_enum(ek) {
            Node::Leaf(a, if size == 8 { T_I8 } else { T_I4 })
        } else {
            self.obj_at_slot(a)
        };
        Some((node, off))
    }

    /// `List<T>`: (items array, count).
    fn list_parts(&self, o: u64) -> Option<(u64, u64, u64)> {
        let k = self.klass_of(o)?;
        let fs = self.instance_fields(k);
        let items = fs.iter().find(|f| f.name == "_items")?;
        let size = fs.iter().find(|f| f.name == "_size")?;
        let arr = self.q(o + items.off as u64).filter(|p| valid_ptr(*p))?;
        let n = self.u32(o + size.off as u64)? as u64;
        Some((arr, n, items.off as u64))
    }

    // ------------------------------------------------------------ display
    pub fn string_value(&self, o: u64) -> Option<String> {
        let n = self.u32(o + STR_LEN)? as usize;
        if n > 4096 {
            return None;
        }
        let mut b = vec![0u8; n * 2];
        self.proc.read(o + STR_CHARS, &mut b).ok()?;
        let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Some(String::from_utf16_lossy(&u))
    }

    fn leaf_text(&self, a: u64, kind: u8) -> String {
        let Some(vt) = value_type(kind) else { return "?".into() };
        let mut b = [0u8; 8];
        if self.proc.read(a, &mut b[..vt.size()]).is_err() {
            return "?".into();
        }
        match kind {
            T_BOOL => (if b[0] != 0 { "true" } else { "false" }).into(),
            T_I1 => (b[0] as i8).to_string(),
            T_U2 | T_CHAR => u16::from_le_bytes([b[0], b[1]]).to_string(),
            T_U4 => u32::from_le_bytes(b[..4].try_into().unwrap()).to_string(),
            T_U8 | T_U => u64::from_le_bytes(b).to_string(),
            _ => vt.format(&b[..vt.size()]),
        }
    }

    pub fn short(&self, n: Node) -> String {
        match n {
            Node::Null => "null".into(),
            Node::Leaf(a, k) => self.leaf_text(a, k),
            Node::Statics(k) => format!("static {}", self.class_name(k)),
            Node::Struct(a, k) => {
                if k == 0 {
                    return "struct".into();
                }
                let fs = self.instance_fields(k);
                if !fs.is_empty() && fs.len() <= 4 && fs.iter().all(|f| prim_size(f.kind).is_some()) {
                    let parts: Vec<String> = fs.iter().map(|f| self.leaf_text(a + f.off as u64 - 0x10, f.kind)).collect();
                    format!("{} ({})", self.class_name(k), parts.join(", "))
                } else {
                    format!("{} {{…}}", self.class_name(k))
                }
            }
            Node::Obj(o) => {
                if self.is_string(o) {
                    return format!("{:?}", self.string_value(o).unwrap_or_default());
                }
                let name = self.klass_of(o).map(|k| self.class_name(k)).unwrap_or_else(|| "?".into());
                if let Some(n) = self.array_len(o) {
                    return format!("{} ({n})", name);
                }
                if let Some((_, n, _)) = self.list_parts(o) {
                    return format!("{name} (count {n})");
                }
                format!("{name} @{o:X}")
            }
        }
    }

    fn type_name(&self, f: &Field) -> String {
        if let Some(n) = prim_name(f.kind) {
            return n.into();
        }
        match f.kind {
            T_SZARRAY | T_ARRAY => "array".into(),
            T_VAR | T_MVAR => "T".into(),
            _ => self.field_class(f).map(|c| self.class_name(c)).unwrap_or_else(|| "class".into()),
        }
    }

    /// Children of a node: all fields, plus up to `limit` array/list elements.
    pub fn children(&self, n: Node, limit: usize) -> Vec<Child> {
        let mut out = Vec::new();
        let fields_of = |k: u64, statics: bool| if statics { self.static_fields(k) } else { self.instance_fields(k) };
        match n {
            Node::Statics(k) | Node::Struct(_, k) | Node::Obj(k) if k == 0 => {}
            Node::Statics(_) | Node::Struct(..) => {
                let (k, st) = match n {
                    Node::Statics(k) => (k, true),
                    Node::Struct(_, k) => (k, false),
                    _ => unreachable!(),
                };
                for f in fields_of(k, st).iter() {
                    if let Some((node, _, _)) = self.field_node(n, f) {
                        out.push(Child { seg: format!(".{}", pretty(&f.name)), type_name: self.type_name(f), node });
                    }
                }
            }
            Node::Obj(o) => {
                if self.is_string(o) {
                    return out;
                }
                if let Some(len) = self.array_len(o) {
                    for i in 0..len.min(limit as u64) {
                        if let Some((node, _)) = self.element(o, i) {
                            out.push(Child { seg: format!("[{i}]"), type_name: String::new(), node });
                        }
                    }
                    return out;
                }
                if let Some((arr, cnt, _)) = self.list_parts(o) {
                    for i in 0..cnt.min(limit as u64) {
                        if let Some((node, _)) = self.element(arr, i) {
                            out.push(Child { seg: format!("[{i}]"), type_name: String::new(), node });
                        }
                    }
                }
                let Some(k) = self.klass_of(o) else { return out };
                for f in self.instance_fields(k).iter() {
                    if let Some((node, _, _)) = self.field_node(n, f) {
                        out.push(Child { seg: format!(".{}", pretty(&f.name)), type_name: self.type_name(f), node });
                    }
                }
            }
            _ => {}
        }
        out
    }

    // ------------------------------------------------------------ classes
    pub fn classes(&self) -> &[Class] {
        &self.classes
    }

    /// The game's own classes (not the .NET/Unity libraries).
    pub fn game_classes(&self) -> Vec<&Class> {
        const LIBS: [&str; 6] = ["mscorlib", "System", "Unity", "Mono", "netstandard", "Microsoft"];
        self.classes.iter().filter(|c| !LIBS.iter().any(|l| c.image.starts_with(l)) && !c.name.contains('`') && !c.name.starts_with('<')).collect()
    }

    pub fn find_class(&self, name: &str) -> Result<&Class, String> {
        let key = name.trim().to_lowercase();
        match self.by_name.get(&key) {
            Some(v) if !v.is_empty() => {
                // Prefer a class the code references, or on Mono the game's own assembly.
                let rank = |c: &Class| c.slot.is_some() || c.image == "Assembly-CSharp";
                let mut best = &self.classes[v[0]];
                for &i in v {
                    let c = &self.classes[i];
                    if rank(c) > rank(best) {
                        best = c;
                    }
                }
                Ok(best)
            }
            _ => Err(format!("no class named '{name}' (use unity_classes to search)")),
        }
    }

    pub fn search_classes(&self, q: &str, limit: usize) -> Vec<&Class> {
        let q = q.trim().to_lowercase();
        let mut v: Vec<&Class> = self.classes.iter().filter(|c| c.full().to_lowercase().contains(&q)).collect();
        v.sort_by_key(|c| (c.name.to_lowercase() != q, c.full().len()));
        v.dedup_by_key(|c| c.full());
        v.truncate(limit);
        v
    }

    // ------------------------------------------------------------ instances
    /// Live objects of a class, found by scanning writable memory for its header.
    pub fn instances(&self, k: u64, limit: usize) -> Vec<u64> {
        let Ok(regions) = self.proc.regions() else { return Vec::new() };
        let mut out = Vec::new();
        // What an object of this class starts with.
        let heads: Vec<u64> = match &self.mono {
            Some(m) => m.vtables(&self.proc, k).into_iter().map(|(_, v)| v).collect(),
            None => vec![k],
        };
        if heads.is_empty() {
            return out; // never instantiated
        }
        let mut buf = Vec::new();
        for r in regions.iter().filter(|r| r.writable && r.readable && !(r.start >= self.ga_base && r.end <= self.ga_end) && r.len() < 1 << 31) {
            buf.resize(r.len() as usize, 0);
            if self.proc.read(r.start, &mut buf).is_err() {
                continue;
            }
            for (i, ch) in buf.chunks_exact(8).enumerate() {
                if heads.contains(&u64::from_le_bytes(ch.try_into().unwrap())) {
                    let o = r.start + i as u64 * 8;
                    // Monitor slot: null or a pointer.
                    let mon = buf.get(i * 8 + 8..i * 8 + 16).map(|b| u64::from_le_bytes(b.try_into().unwrap())).unwrap_or(1);
                    if (mon == 0 || valid_ptr(mon)) && !(k..k + 0x200).contains(&o) && self.plausible(o, k) {
                        out.push(o);
                        if out.len() >= limit {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }

    /// Does memory at `o` look like a live object of class `k`? References must
    /// be null or real objects, bools 0/1 (metadata that merely mentions the
    /// class fails this).
    fn plausible(&self, o: u64, k: u64) -> bool {
        for f in self.instance_fields(k).iter().take(48) {
            let a = o + f.off as u64;
            match f.kind {
                T_BOOL => {
                    let mut b = [0u8; 1];
                    if self.proc.read(a, &mut b).is_err() || b[0] > 1 {
                        return false;
                    }
                }
                T_STRING | T_CLASS | T_SZARRAY | T_OBJECT | T_ARRAY => match self.q(a) {
                    Some(0) => {}
                    Some(v) if valid_ptr(v) && self.klass_of(v).is_some() => {}
                    _ => return false,
                },
                _ => {}
            }
        }
        true
    }

    fn instance_root(&self, spec: &str) -> Result<u64, String> {
        let (cls, filter) = match spec.split_once('|') {
            Some((c, f)) => (c.trim(), Some(f.trim())),
            None => (spec.trim(), None),
        };
        let k = self.find_class(cls)?.addr;
        let ok = |o: u64| self.klass_of(o) == Some(k) && filter.is_none_or(|f| self.matches(Node::Obj(o), f));
        if let Some((o, _)) = self.inst.lock().unwrap().get(spec).copied() {
            if ok(o) {
                return Ok(o);
            }
        }
        if NO_SCAN.with(|c| c.get()) {
            // Background threads only reuse a recent scan; rescans happen on demand.
            let recent = self.inst.lock().unwrap().get(spec).is_some_and(|(_, t)| t.elapsed() < Duration::from_secs(5));
            if recent {
                return Err(format!("<{spec}>: instance gone, rescanning"));
            }
        }
        let found = self.instances(k, 4096).into_iter().find(|&o| ok(o));
        let mut g = self.inst.lock().unwrap();
        match found {
            Some(o) => {
                g.insert(spec.to_string(), (o, Instant::now()));
                Ok(o)
            }
            None => {
                g.insert(spec.to_string(), (0, Instant::now()));
                Err(format!("no live {cls}{}", filter.map(|f| format!(" where {f}")).unwrap_or_default()))
            }
        }
    }

    // ------------------------------------------------------------ paths
    /// `[Field.Sub=Value]`: does the node's relative path show this value?
    fn matches(&self, n: Node, cond: &str) -> bool {
        let Some((p, want)) = cond.split_once('=') else { return false };
        let mut r = Resolved { node: n, path: String::new(), chain: None };
        for seg in split_path(p.trim()).unwrap_or_default() {
            if self.step(&mut r, &seg).is_err() {
                return false;
            }
        }
        let got = self.short(r.node);
        let want = want.trim().trim_matches('"');
        got.trim_matches('"') == want || got.split(" @").next() == Some(want)
    }

    fn elements(&self, n: Node) -> Vec<(Node, u64, Option<u64>)> {
        // (node, offset within array, List _items offset)
        let Node::Obj(o) = n else { return Vec::new() };
        if let Some(len) = self.array_len(o) {
            return (0..len.min(1 << 16)).filter_map(|i| self.element(o, i).map(|(e, off)| (e, off, None))).collect();
        }
        if let Some((arr, cnt, items_off)) = self.list_parts(o) {
            return (0..cnt.min(1 << 16)).filter_map(|i| self.element(arr, i).map(|(e, off)| (e, off, Some(items_off)))).collect();
        }
        Vec::new()
    }

    fn step(&self, r: &mut Resolved, seg: &Seg) -> Result<(), String> {
        match seg {
            Seg::Field(name) => {
                let fields = match r.node {
                    Node::Statics(k) => self.static_fields(k),
                    Node::Struct(_, k) if k != 0 => self.instance_fields(k),
                    Node::Obj(o) => self.instance_fields(self.klass_of(o).ok_or_else(|| format!("{}: not an object", r.path))?),
                    Node::Null => return Err(format!("{} is null", r.path)),
                    _ => return Err(format!("{} has no fields", r.path)),
                };
                let lname = name.to_lowercase();
                let f = fields
                    .iter()
                    .find(|f| f.name == *name || pretty(&f.name) == name)
                    .or_else(|| fields.iter().find(|f| pretty(&f.name).to_lowercase() == lname))
                    .ok_or_else(|| format!("{} has no field '{name}'", if r.path.is_empty() { "this" } else { &r.path }))?;
                let (node, off, deref) = self.field_node(r.node, f).ok_or_else(|| format!("{}: static fields not initialised yet", r.path))?;
                if let Some(c) = r.chain.as_mut() {
                    if deref { c.deref_add(off) } else { c.add(off) }
                }
                r.node = node;
                r.path.push('.');
                r.path.push_str(pretty(&f.name));
            }
            Seg::Index(sel) => {
                let els = self.elements(r.node);
                if els.is_empty() && !matches!(r.node, Node::Obj(_)) {
                    return Err(format!("{} is not an array or list", r.path));
                }
                let (i, (node, off, items)) = if let Ok(i) = sel.trim().parse::<usize>() {
                    (i, els.get(i).copied().ok_or_else(|| format!("{}[{i}]: index out of range ({} items)", r.path, els.len()))?)
                } else {
                    els.iter()
                        .copied()
                        .enumerate()
                        .find(|(_, (e, _, _))| self.matches(*e, sel))
                        .ok_or_else(|| format!("{}: no element with {sel}", r.path))?
                };
                let _ = i;
                if let Some(c) = r.chain.as_mut() {
                    if let Some(io) = items {
                        c.deref_add(io);
                    }
                    c.deref_add(off);
                }
                r.node = node;
                r.path.push_str(&format!("[{sel}]"));
            }
        }
        Ok(())
    }

    pub fn resolve(&self, path: &str) -> Result<Resolved, String> {
        let path = path.trim();
        if path.is_empty() {
            return Err("empty path".into());
        }
        let (mut r, rest) = if let Some(s) = path.strip_prefix('<') {
            let end = s.find('>').ok_or("missing '>' after <Class")?;
            let o = self.instance_root(&s[..end])?;
            let root = format!("<{}>", &s[..end]);
            (Resolved { node: Node::Obj(o), path: root, chain: None }, &s[end + 1..])
        } else if let Some(s) = path.strip_prefix('@') {
            let end = s.find(['.', '[']).unwrap_or(s.len());
            let a = u64::from_str_radix(s[..end].trim_start_matches("0x"), 16).map_err(|_| "bad @address")?;
            let node = if self.klass_of(a).is_some() { Node::Obj(a) } else { return Err(format!("@{a:X} is not an object")) };
            (Resolved { node, path: format!("@{a:X}"), chain: None }, &s[end..])
        } else {
            // Longest dotted prefix that names a class.
            let head_end = path.find('[').unwrap_or(path.len());
            let parts: Vec<&str> = path[..head_end].split('.').collect();
            let mut hit = None;
            for n in (1..=parts.len()).rev() {
                if let Ok(c) = self.find_class(&parts[..n].join(".")) {
                    hit = Some((c, parts[..n].join(".").len()));
                    break;
                }
            }
            let (c, used) = hit.ok_or_else(|| format!("'{}' doesn't start with a class name (use unity_classes)", parts[0]))?;
            let mono_chain = self.mono.as_ref().and_then(|m| {
                let mut offsets = c.route.clone();
                offsets.extend(m.statics(&self.proc, c.addr)?.1);
                Some(Chain { base: m.chain_base(), offsets, base_add: 0 })
            });
            let chain = mono_chain.or(c.slot.map(|s| Chain { base: format!("\"GameAssembly.dll\"+{:X}", s - self.ga_base), offsets: vec![self.layout.statics], base_add: 0 }));
            (Resolved { node: Node::Statics(c.addr), path: c.name.clone(), chain }, &path[used..])
        };
        for seg in split_path(rest)? {
            self.step(&mut r, &seg)?;
        }
        Ok(r)
    }

    /// Primitive at a path: (table type, address).
    pub fn leaf(&self, path: &str) -> Result<(ValueType, u64), String> {
        match self.resolve(path)?.node {
            Node::Leaf(a, k) => Ok((value_type(k).ok_or("not a number")?, a)),
            n => Err(format!("{path} is {} — not a number", self.short(n))),
        }
    }

    /// Cheat-Engine style entry: (type, address expression, offsets).
    pub fn table_entry(&self, path: &str) -> Result<(ValueType, String, Vec<String>), String> {
        let r = self.resolve(path)?;
        let Node::Leaf(a, k) = r.node else { return Err(format!("{path} is not a number")) };
        let ty = value_type(k).ok_or("not a number")?;
        match r.chain {
            Some(c) => {
                let base = if c.base_add != 0 { format!("{}+{:X}", c.base, c.base_add) } else { c.base };
                Ok((ty, base, c.offsets.iter().map(|o| format!("{o:X}")).collect()))
            }
            None => Ok((ty, format!("{a:X}"), Vec::new())),
        }
    }

    // ------------------------------------------------------------ agent text
    pub fn roots_text(&self) -> String {
        let mut lines = vec![format!(
            "Unity {}: {} classes ({} from the game). Paths start with a class name (its static fields), '<Class>' (a live instance) or '@address'.",
            self.backend(),
            self.classes.len(),
            self.game_classes().len()
        )];
        lines.push("Game classes with live static references (good roots):".into());
        let mut n = 0;
        for c in self.game_classes() {
            for f in self.static_fields(c.addr) {
                if let Some((node @ Node::Obj(_), _, _)) = self.field_node(Node::Statics(c.addr), &f) {
                    lines.push(format!("  {}.{} = {}", c.name, pretty(&f.name), self.short(node)));
                    n += 1;
                }
            }
            if n > 150 {
                lines.push("  …".into());
                break;
            }
        }
        if n == 0 {
            lines.push("  (none yet: try unity_classes / unity_find)".into());
        }
        lines.join("\n")
    }

    pub fn classes_text(&self, q: &str, limit: usize) -> String {
        let v = self.search_classes(q, limit);
        if v.is_empty() {
            return format!("No class matching '{q}'.");
        }
        v.iter()
            .map(|c| {
                let st = self.static_fields(c.addr).len();
                format!("{}  [{}]{}", c.full(), c.image, if st > 0 { format!("  {st} static") } else { String::new() })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn list(&self, path: &str, filter: &str, limit: usize) -> Result<String, String> {
        let r = self.resolve(path)?;
        let f = filter.to_lowercase();
        let mut lines = vec![format!("{} = {}", r.path, self.short(r.node))];
        for c in self.children(r.node, 1 << 14) {
            if !f.is_empty() && !c.seg.to_lowercase().contains(&f) {
                continue;
            }
            let ty = if c.type_name.is_empty() { String::new() } else { format!(" : {}", c.type_name) };
            lines.push(format!("  {}{} = {}", c.seg, ty, self.short(c.node)));
            if lines.len() > limit {
                lines.push("  …".into());
                break;
            }
        }
        Ok(lines.join("\n"))
    }

    pub fn search(&self, path: &str, query: &str, max_depth: usize, max_hits: usize) -> Result<String, String> {
        let r = self.resolve(path)?;
        let q = query.to_lowercase();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([(r.path.clone(), r.node, 0usize)]);
        let mut hits = Vec::new();
        let mut visited = 0;
        while let Some((p, n, d)) = queue.pop_front() {
            visited += 1;
            if visited > 20000 {
                break;
            }
            for c in self.children(n, 64) {
                let cp = format!("{p}{}", c.seg);
                if c.seg.to_lowercase().contains(&q) {
                    hits.push(format!("{cp} = {}", self.short(c.node)));
                    if hits.len() >= max_hits {
                        return Ok(hits.join("\n"));
                    }
                }
                if d + 1 < max_depth {
                    let key = match c.node {
                        Node::Obj(o) => Some(o),
                        Node::Struct(a, _) => Some(a),
                        _ => None,
                    };
                    if let Some(k) = key {
                        if seen.insert(k) && !matches!(c.node, Node::Obj(o) if self.is_string(o)) {
                            queue.push_back((cp, c.node, d + 1));
                        }
                    }
                }
            }
        }
        Ok(if hits.is_empty() { format!("No field names containing '{query}' within {max_depth} levels.") } else { hits.join("\n") })
    }

    pub fn find_text(&self, class: &str, filter: &str, limit: usize) -> Result<String, String> {
        let c = self.find_class(class)?;
        let mut lines = Vec::new();
        for o in self.instances(c.addr, 4096) {
            if !filter.trim().is_empty() && !self.matches(Node::Obj(o), filter) {
                continue;
            }
            lines.push(format!("@{o:X}  {}", self.short(Node::Obj(o))));
            if lines.len() >= limit {
                break;
            }
        }
        Ok(if lines.is_empty() {
            format!("No live {} found.", c.full())
        } else {
            format!("Live {} (use '<{}>' as a path root; '@addr' roots die with the object):\n{}", c.full(), c.name, lines.join("\n"))
        })
    }
}

#[derive(Debug, PartialEq)]
pub enum Seg {
    Field(String),
    Index(String),
}

/// `.a.b[3].c[x.y=5]` → segments.
pub fn split_path(s: &str) -> Result<Vec<Seg>, String> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'.' => i += 1,
            b'[' => {
                let mut depth = 0;
                let mut j = i;
                loop {
                    match b.get(j) {
                        Some(b'[') => depth += 1,
                        Some(b']') => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        None => return Err(format!("missing ']' in {s}")),
                        _ => {}
                    }
                    j += 1;
                }
                out.push(Seg::Index(s[i + 1..j].to_string()));
                i = j + 1;
            }
            _ => {
                let j = s[i..].find(['.', '[']).map(|x| i + x).unwrap_or(b.len());
                let name = s[i..j].trim();
                if !name.is_empty() {
                    out.push(Seg::Field(name.to_string()));
                }
                i = j;
            }
        }
    }
    Ok(out)
}

#[derive(Clone)]
pub struct UnityCtx(pub Arc<Unity>);

#[derive(Default)]
pub struct UnityState {
    pid: i32,
    loaded: Option<UnityCtx>,
    checked: Option<Instant>,
    error: Option<(String, Instant)>,
}

impl UnityState {
    pub fn engine(&mut self, proc: &Process) -> Result<UnityCtx, String> {
        if self.pid != proc.pid {
            *self = UnityState { pid: proc.pid, ..Default::default() };
        }
        if let Some(l) = self.loaded.clone() {
            // Pick up classes a Mono game has loaded since; keep the old list if that fails.
            if self.checked.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
                if l.0.outdated() {
                    if let Ok(u) = Unity::attach(proc.clone()) {
                        *u.inst.lock().unwrap() = l.0.inst.lock().unwrap().clone();
                        self.loaded = Some(UnityCtx(Arc::new(u)));
                    }
                }
                self.checked = Some(Instant::now());
            }
            return Ok(self.loaded.clone().unwrap_or(l));
        }
        // A game still starting up may not have its classes yet: retry now and then.
        if let Some((e, t)) = &self.error {
            if t.elapsed() < Duration::from_secs(10) {
                return Err(e.clone());
            }
        }
        match Unity::attach(proc.clone()) {
            Ok(u) => {
                let c = UnityCtx(Arc::new(u));
                self.loaded = Some(c.clone());
                self.error = None;
                Ok(c)
            }
            Err(e) => {
                self.error = Some((e.clone(), Instant::now()));
                Err(e)
            }
        }
    }

    pub fn reset(&mut self) {
        self.loaded = None;
        self.error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_paths() {
        assert_eq!(
            split_path(".Instance._data[3].meta[name=Bob].x").unwrap(),
            vec![
                Seg::Field("Instance".into()),
                Seg::Field("_data".into()),
                Seg::Index("3".into()),
                Seg::Field("meta".into()),
                Seg::Index("name=Bob".into()),
                Seg::Field("x".into()),
            ]
        );
        assert_eq!(split_path("[a[1].b=2]").unwrap(), vec![Seg::Index("a[1].b=2".into())]);
        assert!(split_path("[oops").is_err());
    }

    #[test]
    fn pretty_backing_fields() {
        assert_eq!(pretty("<Instance>k__BackingField"), "Instance");
        assert_eq!(pretty("_data"), "_data");
    }

    #[test]
    fn chain_offsets() {
        let mut c = Chain { base: "x".into(), offsets: vec![0x98], base_add: 0 };
        c.deref_add(0x28);
        c.deref_add(0x5e0);
        c.add(0x8);
        assert_eq!(c.offsets, vec![0x98, 0x28, 0x5e8]);
    }
}
