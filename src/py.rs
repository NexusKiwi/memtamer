//! Embedded CPython reader.
//!
//! Some games run their gameplay logic on an embedded Python (Gunfire Reborn:
//! a CPython 3.6 build inside `m1logic4.dll`). Every value there is a Python
//! object reached through dicts, so this module finds the interpreter by
//! structure (no symbols needed) and walks objects by name, like the Unreal
//! reader does with reflection.
//!
//! Paths start with a module name from `sys.modules` (or `@<hex address>`),
//! then `.attr` for attributes/dict keys and `[key]` for dict keys / list
//! indices. `[Field=Value]` picks the first element whose `Field` (a relative
//! path) shows `Value`, e.g. `cl_hero.g_Heroes[m_Attr=HPMax].m_CurValue`.
//!
//! Writes never modify a number object in place: small ints are shared by the
//! whole interpreter. Instead the slot (dict entry / list item) is pointed at
//! another object holding the new value — the interpreter's cached small int,
//! or an immortal object memtamer allocates in the game.

use crate::mem::Process;
use anyhow::{anyhow, bail, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

// CPython 3.6, 64-bit layouts.
const TP_NAME: u64 = 0x18;
const TP_BASE: u64 = 0x100;
const TP_DICT: u64 = 0x108;
const TP_DICTOFFSET: u64 = 0x120;
const DICT_USED: u64 = 0x10;
const DICT_KEYS: u64 = 0x20;
const DICT_VALUES: u64 = 0x28;
const KEYS_SIZE: u64 = 0x08;
const KEYS_NENTRIES: u64 = 0x20;
const KEYS_INDICES: u64 = 0x28;
const VAR_SIZE: u64 = 0x10;
const LIST_ITEMS: u64 = 0x18;
const TUPLE_ITEMS: u64 = 0x18;
const INT_DIGITS: u64 = 0x18;
const FLOAT_VAL: u64 = 0x10;
const MODULE_DICT: u64 = 0x10;
/// Refcount given to objects memtamer creates: never reaches zero, never freed.
const IMMORTAL: u64 = 1 << 40;
const SMALL_STRIDE: u64 = 0x20;

#[derive(Default, Clone, Copy, Debug)]
pub struct Types {
    pub ty: u64,
    pub dict: u64,
    pub str_: u64,
    pub int: u64,
    pub float: u64,
    pub list: u64,
    pub tuple: u64,
    pub bool_: u64,
    pub none: u64,
    pub module: u64,
}

#[derive(Default)]
struct Pool {
    chunks: Vec<(u64, u64)>, // (base, used)
    ints: HashMap<i64, u64>,
    floats: HashMap<u64, u64>,
}

pub struct Py {
    pub proc: Process,
    pub dll: String,
    pub interp: u64,
    pub t: Types,
    pub none_obj: u64,
    pub true_obj: u64,
    pub false_obj: u64,
    /// The cached small int 0; -5..=256 follow at 0x20 strides.
    pub small0: u64,
    tnames: Mutex<HashMap<u64, String>>,
    pool: Mutex<Pool>,
    classes: Mutex<HashMap<String, u64>>,
    inst_cache: Mutex<HashMap<String, u64>>,
    inst_meta: Mutex<HashMap<String, (u64, ())>>,
    /// Last background lookup per instance root.
    bg: Mutex<HashMap<String, std::time::Instant>>,
    me: std::sync::Weak<Py>,
}

thread_local! {
    static NO_SCAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` without memory-wide scans (for UI/freezer threads).
pub fn without_scan<T>(f: impl FnOnce() -> T) -> T {
    NO_SCAN.with(|c| c.set(true));
    let r = f();
    NO_SCAN.with(|c| c.set(false));
    r
}

/// One child of an object: how to write it in a path, the object, and the
/// address of the pointer slot that holds it (for writes).
#[derive(Clone, Debug)]
pub struct Child {
    pub seg: String,
    pub obj: u64,
    pub slot: u64,
}

#[derive(Clone, Debug)]
pub struct Resolved {
    pub obj: u64,
    /// Pointer slot holding `obj` (0 for roots).
    pub slot: u64,
    /// Canonical path (selectors kept as written).
    pub path: String,
}

fn valid_ptr(v: u64) -> bool {
    v > 0x10000 && v < (1 << 47) && v % 8 == 0
}

impl Py {
    // ------------------------------------------------------------ raw reads
    fn q(&self, a: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.proc.read(a, &mut b).ok()?;
        Some(u64::from_le_bytes(b))
    }
    fn i64(&self, a: u64) -> Option<i64> {
        self.q(a).map(|v| v as i64)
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
        let mut b = [0u8; 96];
        // Strings can sit near the end of a mapping: fall back to a shorter read.
        if self.proc.read(a, &mut b).is_err() && self.proc.read(a, &mut b[..24]).is_err() {
            return None;
        }
        let end = b.iter().position(|&c| c == 0)?;
        let s = std::str::from_utf8(&b[..end]).ok()?;
        (!s.is_empty() && s.chars().all(|c| !c.is_control())).then(|| s.to_string())
    }

    // ------------------------------------------------------------ discovery
    pub fn attach(proc: Process) -> Result<Py> {
        let regions = proc.regions()?;
        for (name, base) in proc.modules() {
            let Some(size) = image_size(&proc, base) else { continue };
            let datas: Vec<_> = regions.iter().filter(|r| r.readable && r.writable && r.start >= base && r.end <= base + size).collect();
            for r in &datas {
                if r.len() > 64 << 20 {
                    continue;
                }
                let mut buf = vec![0u8; r.len() as usize];
                if proc.read(r.start, &mut buf).is_err() {
                    continue;
                }
                let qw = |i: usize| u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
                // PyType_Type is the one object whose type is itself.
                for i in (0..buf.len().saturating_sub(0x20)).step_by(8) {
                    let addr = r.start + i as u64;
                    if qw(i + 8) != addr {
                        continue;
                    }
                    let probe = Py::bare(proc.clone(), name.clone());
                    if probe.cstr(qw(i + TP_NAME as usize)).as_deref() != Some("type") {
                        continue;
                    }
                    if let Ok(py) = Py::finish(proc.clone(), name.clone(), addr, &datas) {
                        crate::log!("python: {} interp {:X} (type {:X}, small0 {:X})", py.dll, py.interp, addr, py.small0);
                        return Ok(py);
                    }
                }
            }
        }
        bail!("no embedded Python interpreter found")
    }

    fn bare(proc: Process, dll: String) -> Py {
        Py {
            proc,
            dll,
            interp: 0,
            t: Types::default(),
            none_obj: 0,
            true_obj: 0,
            false_obj: 0,
            small0: 0,
            tnames: Default::default(),
            pool: Default::default(),
            classes: Default::default(),
            inst_cache: Default::default(),
            inst_meta: Default::default(),
            bg: Default::default(),
            me: std::sync::Weak::new(),
        }
    }

    fn finish(proc: Process, dll: String, ty: u64, datas: &[&crate::mem::Region]) -> Result<Py> {
        let mut py = Py::bare(proc, dll);
        py.t.ty = ty;
        // Static type objects live next to PyType_Type in the DLL's data.
        let mut bufs = Vec::new();
        for r in datas {
            if r.len() > 64 << 20 {
                continue;
            }
            let mut b = vec![0u8; r.len() as usize];
            if py.proc.read(r.start, &mut b).is_ok() {
                bufs.push((r.start, b));
            }
        }
        for (start, b) in &bufs {
            for i in (0..b.len().saturating_sub(0x20)).step_by(8) {
                if u64::from_le_bytes(b[i + 8..i + 16].try_into().unwrap()) != ty {
                    continue;
                }
                let addr = start + i as u64;
                let Some(n) = py.cstr(u64::from_le_bytes(b[i + 0x18..i + 0x20].try_into().unwrap())) else { continue };
                let slot = match n.as_str() {
                    "dict" => &mut py.t.dict,
                    "str" => &mut py.t.str_,
                    "int" => &mut py.t.int,
                    "float" => &mut py.t.float,
                    "list" => &mut py.t.list,
                    "tuple" => &mut py.t.tuple,
                    "bool" => &mut py.t.bool_,
                    "NoneType" => &mut py.t.none,
                    "module" => &mut py.t.module,
                    _ => continue,
                };
                if *slot == 0 {
                    *slot = addr;
                }
            }
        }
        let t = py.t;
        if [t.dict, t.str_, t.int, t.float, t.list, t.tuple, t.bool_, t.none, t.module].contains(&0) {
            bail!("incomplete type table {t:X?}");
        }
        // Singletons, small ints and the interpreter pointer, all in .data.
        let mut interp_best = (0u64, 0i64);
        for (start, b) in &bufs {
            let qw = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
            for i in (0..b.len().saturating_sub(0x40)).step_by(8) {
                let addr = start + i as u64;
                let tp = qw(i + 8);
                if tp == t.none && py.none_obj == 0 {
                    py.none_obj = addr;
                } else if tp == t.bool_ {
                    match (qw(i + 0x10), qw(i + 0x18) as u32) {
                        (1, 1) if py.true_obj == 0 => py.true_obj = addr,
                        (0, _) if py.false_obj == 0 => py.false_obj = addr,
                        _ => {}
                    }
                } else if tp == t.int && py.small0 == 0 && qw(i + 0x10) == 0 && i >= 0x20 {
                    let prev_ok = qw(i - 0x20 + 8) == t.int && qw(i - 0x20 + 0x10) as i64 == -1 && qw(i - 0x20 + 0x18) as u32 == 1;
                    let next_ok = qw(i + 0x20 + 8) == t.int && qw(i + 0x20 + 0x10) == 1 && qw(i + 0x20 + 0x18) as u32 == 1;
                    if prev_ok && next_ok {
                        py.small0 = addr;
                    }
                }
                // interp_head: PyInterpreterState {next, tstate_head, modules, modules_by_index, sysdict, builtins}
                let v = qw(i);
                if valid_ptr(v) && interp_best.0 != v {
                    if let Some(n) = py.check_interp(v) {
                        if n > interp_best.1 {
                            interp_best = (v, n);
                        }
                    }
                }
            }
        }
        if py.small0 == 0 || py.none_obj == 0 {
            bail!("small ints / None not found");
        }
        if interp_best.0 == 0 {
            bail!("interpreter state not found");
        }
        py.interp = interp_best.0;
        Ok(py)
    }

    /// If `v` looks like a PyInterpreterState, the number of loaded modules.
    fn check_interp(&self, v: u64) -> Option<i64> {
        let m = self.q(v + 0x10)?;
        if !valid_ptr(m) || self.q(m + 8)? != self.t.dict {
            return None;
        }
        let ml = self.q(v + 0x18)?;
        let sd = self.q(v + 0x20)?;
        let bi = self.q(v + 0x28)?;
        if !valid_ptr(ml) || self.q(ml + 8)? != self.t.list || self.q(sd + 8)? != self.t.dict || self.q(bi + 8)? != self.t.dict {
            return None;
        }
        let has_sys = self.dict_items(m).iter().any(|c| self.str_val(c.0).as_deref() == Some("sys"));
        has_sys.then(|| self.i64(m + DICT_USED).unwrap_or(0))
    }

    // ------------------------------------------------------------ object model
    pub fn type_of(&self, o: u64) -> Option<u64> {
        if !valid_ptr(o) {
            return None;
        }
        self.q(o + 8).filter(|&t| valid_ptr(t))
    }

    pub fn type_name_of_type(&self, t: u64) -> Option<String> {
        if let Some(n) = self.tnames.lock().unwrap().get(&t) {
            return Some(n.clone());
        }
        // A type's own type is `type` or a metaclass whose type is `type`.
        let meta = self.q(t + 8)?;
        if meta != self.t.ty && !self.derives_from_type(meta) {
            return None;
        }
        let n = self.cstr(self.q(t + TP_NAME)?)?;
        self.tnames.lock().unwrap().insert(t, n.clone());
        Some(n)
    }

    /// True for metaclasses: classes whose base chain reaches `type`.
    fn derives_from_type(&self, meta: u64) -> bool {
        if self.q(meta + 8) != Some(self.t.ty) {
            return false;
        }
        let mut b = meta;
        for _ in 0..16 {
            match self.q(b + TP_BASE) {
                Some(n) if n == self.t.ty => return true,
                Some(n) if valid_ptr(n) => b = n,
                _ => return false,
            }
        }
        false
    }

    pub fn tname(&self, o: u64) -> Option<String> {
        self.type_name_of_type(self.type_of(o)?)
    }

    pub fn is_live(&self, o: u64) -> bool {
        valid_ptr(o) && self.q(o).is_some_and(|rc| rc > 0 && rc < 1 << 48) && self.tname(o).is_some()
    }

    pub fn str_val(&self, o: u64) -> Option<String> {
        if self.type_of(o)? != self.t.str_ {
            return None;
        }
        let n = self.i64(o + 0x10)?;
        if !(0..=4096).contains(&n) {
            return None;
        }
        let st = self.u32(o + 0x20)?;
        let (kind, compact, ascii) = ((st >> 2) & 7, (st >> 5) & 1, (st >> 6) & 1);
        if compact == 0 || !matches!(kind, 1 | 2 | 4) {
            return None;
        }
        let off = if ascii == 1 { 0x30 } else { 0x48 };
        let mut b = vec![0u8; n as usize * kind as usize];
        self.proc.read(o + off, &mut b).ok()?;
        Some(match kind {
            1 => b.iter().map(|&c| c as char).collect(),
            2 => String::from_utf16_lossy(&b.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
            _ => b.chunks(4).filter_map(|c| char::from_u32(u32::from_le_bytes([c[0], c[1], c[2], c[3]]))).collect(),
        })
    }

    pub fn int_val(&self, o: u64) -> Option<i64> {
        let t = self.type_of(o)?;
        if t != self.t.int && t != self.t.bool_ {
            return None;
        }
        let sz = self.i64(o + VAR_SIZE)?;
        if sz.unsigned_abs() > 2 {
            return None; // beyond 60 bits: not a game counter
        }
        let mut v: i64 = 0;
        for i in 0..sz.unsigned_abs() {
            v |= (self.u32(o + INT_DIGITS + 4 * i)? as i64) << (30 * i);
        }
        Some(if sz < 0 { -v } else { v })
    }

    pub fn float_val(&self, o: u64) -> Option<f64> {
        if self.type_of(o)? != self.t.float {
            return None;
        }
        self.q(o + FLOAT_VAL).map(f64::from_bits)
    }

    fn var_len(&self, o: u64) -> usize {
        self.i64(o + VAR_SIZE).unwrap_or(0).clamp(0, 1 << 20) as usize
    }

    /// (key, value, value slot) for each entry of a dict object.
    pub fn dict_items(&self, d: u64) -> Vec<(u64, u64, u64)> {
        let mut out = Vec::new();
        let (Some(keys), Some(vals)) = (self.q(d + DICT_KEYS), self.q(d + DICT_VALUES)) else { return out };
        if !valid_ptr(keys) {
            return out;
        }
        let (Some(size), Some(n)) = (self.i64(keys + KEYS_SIZE), self.i64(keys + KEYS_NENTRIES)) else { return out };
        if size <= 0 || size > 1 << 24 || size & (size - 1) != 0 || n < 0 || n > size {
            return out;
        }
        let isz: u64 = if size <= 0xff { 1 } else if size <= 0xffff { 2 } else if size <= 0xffff_ffff { 4 } else { 8 };
        let ent = keys + KEYS_INDICES + size as u64 * isz;
        let mut b = vec![0u8; 24 * n as usize];
        if self.proc.read(ent, &mut b).is_err() {
            return out;
        }
        let split = valid_ptr(vals);
        let mut vb = vec![0u8; if split { 8 * n as usize } else { 0 }];
        if split && self.proc.read(vals, &mut vb).is_err() {
            return out;
        }
        for i in 0..n as usize {
            let k = u64::from_le_bytes(b[24 * i + 8..24 * i + 16].try_into().unwrap());
            let (v, slot) = if split {
                (u64::from_le_bytes(vb[8 * i..8 * i + 8].try_into().unwrap()), vals + 8 * i as u64)
            } else {
                (u64::from_le_bytes(b[24 * i + 16..24 * i + 24].try_into().unwrap()), ent + 24 * i as u64 + 16)
            };
            if k != 0 && v != 0 {
                out.push((k, v, slot));
            }
        }
        out
    }

    /// The attribute dict of an object (module dict, class dict, instance __dict__).
    pub fn attr_dict(&self, o: u64) -> Option<u64> {
        let t = self.type_of(o)?;
        let d = if t == self.t.module {
            self.q(o + MODULE_DICT)?
        } else if self.type_name_of_type(o).is_some() {
            self.q(o + TP_DICT)? // o is a class
        } else {
            let off = self.i64(t + TP_DICTOFFSET)?;
            if off <= 0 || off > 0x1000 {
                return None;
            }
            self.q(o + off as u64)?
        };
        (self.type_of(d)? == self.t.dict).then_some(d)
    }

    pub fn key_text(&self, k: u64) -> String {
        if let Some(s) = self.str_val(k) {
            return s;
        }
        if let Some(i) = self.int_val(k) {
            return i.to_string();
        }
        format!("<{}@{k:X}>", self.tname(k).unwrap_or_else(|| "?".into()))
    }

    /// Short display of a value.
    pub fn short(&self, o: u64) -> String {
        let Some(t) = self.type_of(o) else { return "??".into() };
        if t == self.t.str_ {
            return format!("{:?}", self.str_val(o).unwrap_or_default());
        }
        if t == self.t.bool_ {
            return if self.int_val(o) == Some(1) { "True".into() } else { "False".into() };
        }
        if t == self.t.int {
            return self.int_val(o).map(|v| v.to_string()).unwrap_or_else(|| "<big int>".into());
        }
        if t == self.t.float {
            return self.float_val(o).map(|v| format!("{v}")).unwrap_or_default();
        }
        if t == self.t.none {
            return "None".into();
        }
        if t == self.t.dict {
            return format!("dict[{}]", self.i64(o + DICT_USED).unwrap_or(0));
        }
        if t == self.t.list || t == self.t.tuple {
            return format!("{}[{}]", if t == self.t.list { "list" } else { "tuple" }, self.var_len(o));
        }
        if t == self.t.module {
            return "<module>".into();
        }
        if let Some(r) = self.weak_target(o) {
            return format!("<{} → {}>", self.tname(o).unwrap_or_default(), self.short(r));
        }
        if self.type_name_of_type(o).is_some() {
            return format!("<class {}>", self.type_name_of_type(o).unwrap_or_default());
        }
        format!("<{}>", self.tname(o).unwrap_or_else(|| "?".into()))
    }

    /// True for values worth listing (data), false for functions & descriptors.
    pub fn is_data(&self, o: u64) -> bool {
        let n = self.tname(o).unwrap_or_default();
        !matches!(
            n.as_str(),
            "function" | "builtin_function_or_method" | "method_descriptor" | "getset_descriptor" | "wrapper_descriptor"
                | "member_descriptor" | "classmethod_descriptor" | "code" | "cell" | "classmethod" | "staticmethod"
                | "property" | "method" | "module"
        )
    }

    /// Referent of a weakref/weakproxy, if `o` is one.
    pub fn weak_target(&self, o: u64) -> Option<u64> {
        let n = self.tname(o)?;
        if !matches!(n.as_str(), "weakref" | "weakproxy" | "weakcallableproxy") {
            return None;
        }
        self.q(o + 0x10).filter(|&r| self.is_live(r))
    }

    pub fn children(&self, o: u64, limit: usize) -> Vec<Child> {
        if let Some(r) = self.weak_target(o) {
            return self.children(r, limit);
        }
        let Some(t) = self.type_of(o) else { return vec![] };
        let seg_key = |k: u64| {
            let s = self.key_text(k);
            if self.str_val(k).is_some() && is_ident(&s) { format!(".{s}") } else { format!("[{s}]") }
        };
        if t == self.t.dict {
            return self.dict_items(o).into_iter().take(limit).map(|(k, v, slot)| Child { seg: seg_key(k), obj: v, slot }).collect();
        }
        if t == self.t.list || t == self.t.tuple {
            let n = self.var_len(o).min(limit);
            let base = if t == self.t.list { self.q(o + LIST_ITEMS).unwrap_or(0) } else { o + TUPLE_ITEMS };
            if !valid_ptr(base) {
                return vec![];
            }
            let mut b = vec![0u8; 8 * n];
            if self.proc.read(base, &mut b).is_err() {
                return vec![];
            }
            return (0..n)
                .map(|i| Child { seg: format!("[{i}]"), obj: u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap()), slot: base + 8 * i as u64 })
                .filter(|c| c.obj != 0)
                .collect();
        }
        if t == self.t.str_ || t == self.t.int || t == self.t.float || t == self.t.bool_ || t == self.t.none {
            return vec![];
        }
        match self.attr_dict(o) {
            Some(d) => self.dict_items(d).into_iter().take(limit).map(|(k, v, slot)| Child { seg: seg_key(k), obj: v, slot }).collect(),
            None => vec![],
        }
    }

    pub fn modules(&self) -> Vec<(String, u64)> {
        let Some(m) = self.q(self.interp + 0x10) else { return vec![] };
        self.dict_items(m).into_iter().filter_map(|(k, v, _)| Some((self.str_val(k)?, v))).collect()
    }

    // ------------------------------------------------------------ paths
    pub fn resolve(&self, path: &str) -> Result<Resolved, String> {
        let path = path.trim();
        let (mut obj, mut rest) = self.root(path)?;
        let mut slot = 0;
        let mut canon = path[..path.len() - rest.len()].to_string();
        while !rest.is_empty() {
            let (seg, after) = split_seg(rest)?;
            let (o, s) = self.step(obj, &seg).map_err(|e| format!("{canon}{}: {e}", seg_text(&seg)))?;
            canon.push_str(&seg_text(&seg));
            obj = o;
            slot = s;
            rest = after;
        }
        Ok(Resolved { obj, slot, path: canon })
    }

    fn root<'a>(&self, path: &'a str) -> Result<(u64, &'a str), String> {
        if let Some(r) = path.strip_prefix('<') {
            let end = r.find('>').ok_or("missing '>' after class name")?;
            return Ok((self.instance_root(&r[..end])?, &r[end + 1..]));
        }
        if let Some(h) = path.strip_prefix('@') {
            let end = h.find(['.', '[']).unwrap_or(h.len());
            let a = u64::from_str_radix(h[..end].trim_start_matches("0x"), 16).map_err(|_| "bad @address".to_string())?;
            if !self.is_live(a) {
                return Err(format!("@{a:X} is not a live Python object"));
            }
            return Ok((a, &h[end..]));
        }
        // Longest module name that prefixes the path at a segment boundary.
        let mods = self.modules();
        let best = mods
            .iter()
            .filter(|(n, _)| path.starts_with(n.as_str()) && matches!(path.as_bytes().get(n.len()), None | Some(b'.') | Some(b'[')))
            .max_by_key(|(n, _)| n.len());
        match best {
            Some((n, m)) => Ok((*m, &path[n.len()..])),
            None => Err(format!("no module '{}' in sys.modules (use py_roots / py_modules)", path.split(['.', '[']).next().unwrap_or(""))),
        }
    }

    fn step(&self, obj: u64, seg: &Seg) -> Result<(u64, u64), String> {
        let kids = self.children(obj, 1 << 20);
        match seg {
            Seg::Name(n) => kids
                .iter()
                .find(|c| c.seg.strip_prefix('.').or_else(|| c.seg.strip_prefix('[').and_then(|s| s.strip_suffix(']'))) == Some(n.as_str()))
                .map(|c| (c.obj, c.slot))
                .ok_or_else(|| format!("no '{n}' here ({})", self.short(obj))),
            Seg::Sel(field, want) => {
                for c in &kids {
                    let path = format!("@{:X}{}", c.obj, if field.starts_with('[') { field.clone() } else { format!(".{field}") });
                    if let Ok(r) = self.resolve(&path) {
                        let v = self.short(r.obj);
                        if v == *want || v.trim_matches('"') == want {
                            return Ok((c.obj, c.slot));
                        }
                    }
                }
                Err(format!("no element with {field}={want}"))
            }
        }
    }

    // ------------------------------------------------------------ listing & search
    pub fn list(&self, path: &str, filter: &str, limit: usize) -> Result<String, String> {
        let r = self.resolve(path)?;
        let f = filter.to_lowercase();
        let mut out = vec![format!("{} = {}  @{:X}", r.path, self.short(r.obj), r.obj)];
        let kids = self.children(r.obj, 1 << 16);
        let total = kids.len();
        let mut shown = 0;
        for c in kids {
            if !f.is_empty() && !c.seg.to_lowercase().contains(&f) {
                continue;
            }
            if !self.is_data(c.obj) && f.is_empty() {
                continue;
            }
            if shown >= limit {
                out.push(format!("  … more (of {total}); use filter"));
                break;
            }
            out.push(format!("  {:32} = {}", c.seg, self.short(c.obj)));
            shown += 1;
        }
        Ok(out.join("\n"))
    }

    pub fn search(&self, path: &str, query: &str, max_depth: usize, max_hits: usize) -> Result<String, String> {
        let r = self.resolve(path)?;
        let q = query.to_lowercase();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([(r.path.clone(), r.obj, 0usize)]);
        let mut hits = Vec::new();
        let mut visited = 0;
        while let Some((p, o, d)) = queue.pop_front() {
            if !seen.insert(o) || visited > 200_000 {
                continue;
            }
            visited += 1;
            for c in self.children(o, 2000) {
                if !self.is_data(c.obj) {
                    continue;
                }
                let cp = format!("{p}{}", c.seg);
                if c.seg.to_lowercase().contains(&q) {
                    hits.push(format!("{cp} = {}", self.short(c.obj)));
                    if hits.len() >= max_hits {
                        hits.push("… (hit limit)".into());
                        return Ok(hits.join("\n"));
                    }
                }
                if d + 1 < max_depth && !self.type_of(c.obj).is_some_and(|t| t == self.t.str_ || t == self.t.int || t == self.t.float) {
                    queue.push_back((cp, c.obj, d + 1));
                }
            }
        }
        Ok(if hits.is_empty() { format!("no field containing '{query}' within {max_depth} levels ({visited} objects)") } else { hits.join("\n") })
    }

    // ------------------------------------------------------------ memory-wide scans
    /// Every aligned location in writable memory holding one of `targets`.
    pub fn scan_refs(&self, targets: &HashSet<u64>) -> Vec<(u64, u64)> {
        if targets.is_empty() {
            return Vec::new();
        }
        let (lo, hi) = (*targets.iter().min().unwrap(), *targets.iter().max().unwrap());
        let Ok(regions) = self.proc.regions() else { return Vec::new() };
        // Split writable memory into 16 MiB jobs shared by a few threads.
        const JOB: u64 = 16 << 20;
        let jobs: Vec<(u64, u64)> = regions
            .iter()
            .filter(|r| r.readable && r.writable)
            .flat_map(|r| (r.start..r.end).step_by(JOB as usize).map(move |a| (a, (a + JOB).min(r.end))))
            .collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
        let mut out: Vec<(u64, u64)> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..threads)
                .map(|_| {
                    sc.spawn(|| {
                        let mut buf = vec![0u8; JOB as usize];
                        let mut found = Vec::new();
                        loop {
                            let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&(a, e)) = jobs.get(k) else { break };
                            let n = (e - a) as usize;
                            if self.proc.read(a, &mut buf[..n]).is_err() {
                                continue;
                            }
                            for (i, c) in buf[..n].chunks_exact(8).enumerate() {
                                let v = u64::from_le_bytes(c.try_into().unwrap());
                                if v >= lo && v <= hi && targets.contains(&v) {
                                    found.push((v, a + 8 * i as u64));
                                }
                            }
                        }
                        found
                    })
                })
                .collect();
            hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        });
        out.sort_by_key(|x| x.1);
        out
    }

    /// Live objects whose type is `ty` (instances of a class).
    pub fn instances(&self, ty: u64, limit: usize) -> Vec<u64> {
        let mut out: Vec<u64> = self
            .scan_refs(&HashSet::from([ty]))
            .into_iter()
            .map(|(_, at)| at - 8)
            .filter(|&o| self.q(o).is_some_and(|rc| rc > 0 && rc < 1 << 32) && self.instance_ok(o, ty))
            .collect();
        out.dedup();
        out.truncate(limit);
        out
    }

    /// `o` is a live instance of class `ty` with a usable attribute dict.
    pub fn instance_ok(&self, o: u64, ty: u64) -> bool {
        self.type_of(o) == Some(ty)
            && self.q(o).is_some_and(|rc| rc > 0 && rc < 1 << 32)
            && self.attr_dict(o).is_some_and(|d| self.q(d).is_some_and(|rc| rc > 0) && self.i64(d + DICT_USED).is_some_and(|n| n > 0))
    }

    /// A class by name: looked up in every module's globals (cached).
    pub fn class_by_name(&self, name: &str) -> Option<u64> {
        if let Some(&c) = self.classes.lock().unwrap().get(name) {
            if self.type_name_of_type(c).as_deref() == Some(name.rsplit('.').next().unwrap_or(name)) {
                return Some(c);
            }
        }
        // "pkg.mod.Class" → exact; "Class" → first module defining it.
        let found = if name.contains('.') {
            self.resolve(name).ok().map(|r| r.obj).filter(|&c| self.type_name_of_type(c).is_some())
        } else {
            self.modules().into_iter().find_map(|(_, m)| {
                let d = self.attr_dict(m)?;
                self.dict_items(d).into_iter().find_map(|(k, v, _)| {
                    (self.str_val(k).as_deref() == Some(name) && self.type_name_of_type(v).as_deref() == Some(name)).then_some(v)
                })
            })
        };
        if let Some(c) = found {
            self.classes.lock().unwrap().insert(name.to_string(), c);
        }
        found
    }

    /// `<Class>` / `<Class|Field=Value>` root: the live instance, cached until it dies.
    fn instance_root(&self, spec: &str) -> Result<u64, String> {
        if let Some(&o) = self.inst_cache.lock().unwrap().get(spec) {
            if let Some(&(c, _)) = self.inst_meta.lock().unwrap().get(spec) {
                if self.instance_ok(o, c) {
                    return Ok(o);
                }
            }
        }
        if !self.allow_scan() {
            // Look it up on a worker thread (at most every 3 s per root).
            let mut bg = self.bg.lock().unwrap();
            if bg.get(spec).is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(3)) {
                bg.insert(spec.to_string(), std::time::Instant::now());
                if let Some(me) = self.me.upgrade() {
                    let s = spec.to_string();
                    std::thread::spawn(move || {
                        let _ = me.instance_root(&s);
                    });
                }
            }
            return Err(format!("<{spec}>: looking for the object…"));
        }
        let (cls, filter) = match spec.split_once('|') {
            Some((c, f)) => (c.trim(), Some(f.trim())),
            None => (spec.trim(), None),
        };
        let c = self.class_by_name(cls).ok_or_else(|| format!("no class named {cls} in any module"))?;
        let mut pick = None;
        for o in self.instances(c, 10_000) {
            if let Some(f) = filter {
                let Some((field, want)) = f.split_once('=') else { return Err("filter must be Field=Value".into()) };
                let p = format!("@{o:X}{}", if field.starts_with('[') { field.to_string() } else { format!(".{field}") });
                match self.resolve(&p) {
                    Ok(v) if self.short(v.obj).trim_matches('"') == want.trim() => {}
                    _ => continue,
                }
            }
            pick = Some(o);
            break;
        }
        let o = pick.ok_or_else(|| format!("no live {cls} object right now (not in a run/level?)"))?;
        crate::log!("python: <{spec}> = {o:X}");
        self.inst_cache.lock().unwrap().insert(spec.to_string(), o);
        self.inst_meta.lock().unwrap().insert(spec.to_string(), (c, ()));
        Ok(o)
    }

    /// Instance roots may need a multi-second memory scan; UI threads disable
    /// that and get "looking…" until a background lookup fills the cache.
    fn allow_scan(&self) -> bool {
        !NO_SCAN.with(|f| f.get())
    }

    /// Objects (dicts, lists, tuples, instances) that hold a pointer to `target`,
    /// as (container object, path segment from container to target).
    fn holders(&self, targets: &HashSet<u64>) -> Vec<(u64, u64, String)> {
        let refs = self.scan_refs(targets);
        let mut out = Vec::new();
        // Second pass: the containers of raw slots (dict key tables, split
        // value arrays, list item arrays) are found by who points at them.
        let mut want: HashMap<u64, Vec<(u64, u64)>> = HashMap::new(); // candidate array start -> (target, slot)
        for &(t, at) in &refs {
            // Instance __dict__ pointer: target is a dict, owner = at - dictoffset.
            for off in (0x10..=0x40).step_by(8) {
                let o = at - off;
                if let Some(ty) = self.type_of(o) {
                    if self.i64(ty + TP_DICTOFFSET) == Some(off as i64) && self.tname(o).is_some() && self.type_of(t) == Some(self.t.dict) {
                        out.push((o, t, "__dict__".into()));
                    }
                }
            }
            // Tuple items are inline.
            for i in 0..64u64 {
                let o = at - TUPLE_ITEMS - 8 * i;
                if self.type_of(o) == Some(self.t.tuple) && (self.var_len(o) as u64) > i {
                    out.push((o, t, format!("[{i}]")));
                    break;
                }
            }
            // Combined dict entry (hash, key, value) or list/split-values array.
            if let Some(ks) = self.keys_header_before(at) {
                want.entry(ks).or_default().push((t, at));
            }
            for i in 0..256u64 {
                want.entry(at - 8 * i).or_default().push((t, at));
            }
        }
        let starts: HashSet<u64> = want.keys().copied().collect();
        for (start, at) in self.scan_refs(&starts) {
            for &(t, slot) in &want[&start] {
                // dict whose keys table is `start` (combined) or whose values array is `start` (split)
                for (field, base) in [(DICT_KEYS, at.wrapping_sub(DICT_KEYS)), (DICT_VALUES, at.wrapping_sub(DICT_VALUES))] {
                    if self.type_of(base) == Some(self.t.dict) && self.q(base + field) == Some(start) {
                        if let Some((k, _, _)) = self.dict_items(base).into_iter().find(|e| e.2 == slot) {
                            let s = self.key_text(k);
                            out.push((base, t, if self.str_val(k).is_some() && is_ident(&s) { format!(".{s}") } else { format!("[{s}]") }));
                        }
                    }
                }
                let l = at.wrapping_sub(LIST_ITEMS);
                if self.type_of(l) == Some(self.t.list) && self.q(l + LIST_ITEMS) == Some(start) {
                    let i = (slot - start) / 8;
                    if (i as usize) < self.var_len(l) {
                        out.push((l, t, format!("[{i}]")));
                    }
                }
            }
        }
        out.retain(|(h, _, _)| self.is_live(*h));
        out.sort();
        out.dedup();
        out
    }

    /// Start of the PyDictKeysObject whose entry table contains `slot`, if any.
    fn keys_header_before(&self, slot: u64) -> Option<u64> {
        let span = 0x30000u64.min(slot);
        let mut b = vec![0u8; span as usize];
        let base = slot - span;
        if self.proc.read(base, &mut b).is_err() {
            // Near a region start: retry with a small window.
            let small = 0x2000u64.min(slot);
            b.truncate(small as usize);
            self.proc.read(slot - small, &mut b).ok()?;
            return self.keys_scan(&b, slot - small, slot);
        }
        self.keys_scan(&b, base, slot)
    }

    fn keys_scan(&self, b: &[u8], base: u64, slot: u64) -> Option<u64> {
        let qw = |a: u64| -> i64 { let i = (a - base) as usize; i64::from_le_bytes(b[i..i + 8].try_into().unwrap()) };
        let mut h = slot.checked_sub(0x28 + 16)? & !7;
        while h >= base {
            let (rc, size, nent) = (qw(h), qw(h + KEYS_SIZE), qw(h + KEYS_NENTRIES));
            if size > 0 && size & (size - 1) == 0 && size < 1 << 22 && (1..=size).contains(&nent) && (1..1 << 24).contains(&rc) {
                let isz: u64 = if size <= 0xff { 1 } else if size <= 0xffff { 2 } else { 4 };
                let ent = h + KEYS_INDICES + size as u64 * isz;
                let rel = slot.wrapping_sub(ent + 16);
                if slot >= ent + 16 && rel % 24 == 0 && rel / 24 < nent as u64 {
                    return Some(h);
                }
            }
            if h < base + 8 {
                break;
            }
            h -= 8;
        }
        None
    }

    /// Reverse search: name paths from a module down to `target`.
    pub fn paths_to(&self, target: u64, max_depth: usize, max_paths: usize) -> Vec<String> {
        let module_names: HashMap<u64, String> = self.modules().into_iter().map(|(n, m)| (m, n)).collect();
        let module_dicts: HashMap<u64, u64> = module_names.keys().filter_map(|&m| Some((self.q(m + MODULE_DICT)?, m))).collect();
        // child -> (parent, segment)
        let mut parent: HashMap<u64, Vec<(u64, String)>> = HashMap::new();
        let mut frontier: HashSet<u64> = HashSet::from([target]);
        let mut seen: HashSet<u64> = frontier.clone();
        let mut found = Vec::new();
        let sys_modules = self.q(self.interp + 0x10).unwrap_or(0);
        for _ in 0..max_depth {
            let mut next = HashSet::new();
            let verbose = std::env::var_os("MEMTAMER_PY_VERBOSE").is_some();
            for (holder, child, seg) in self.holders(&frontier) {
                if verbose {
                    eprintln!("  {child:X} <- {holder:X} {} via {seg}", self.short(holder));
                }
                if holder == sys_modules {
                    continue;
                }
                parent.entry(child).or_default().push((holder, seg));
                if module_dicts.contains_key(&holder) || module_names.contains_key(&holder) {
                    found.push(holder);
                }
                if seen.insert(holder) {
                    next.insert(holder);
                }
            }
            if !found.is_empty() || next.is_empty() {
                break;
            }
            frontier = next;
        }
        // Walk each found root back down to the target.
        let mut out = Vec::new();
        for root in found {
            let name = module_names.get(&root).or_else(|| module_dicts.get(&root).and_then(|m| module_names.get(m))).cloned().unwrap_or_default();
            let mut paths = vec![(target, String::new())];
            let mut done = Vec::new();
            for _ in 0..max_depth + 1 {
                let mut np = Vec::new();
                for (node, suffix) in paths {
                    if node == root {
                        done.push(suffix);
                        continue;
                    }
                    for (p, seg) in parent.get(&node).into_iter().flatten() {
                        let seg = if seg == "__dict__" { String::new() } else { seg.clone() };
                        np.push((*p, format!("{seg}{suffix}")));
                    }
                }
                paths = np;
                paths.truncate(64);
            }
            for s in done {
                out.push(format!("{name}{s}"));
            }
            if out.len() >= max_paths {
                break;
            }
        }
        out.sort_by_key(|s| s.len());
        out.dedup();
        out.truncate(max_paths);
        out
    }

    // ------------------------------------------------------------ table support & writes
    /// Value type and address to show a number at `path` in the table.
    pub fn leaf(&self, path: &str) -> Result<(crate::value::ValueType, u64), String> {
        let r = self.resolve(path)?;
        self.leaf_of(r.obj).ok_or_else(|| format!("not a number (or too large for 4 Bytes): {}", self.short(r.obj)))
    }

    /// Value type and address of a number object's payload.
    pub fn leaf_of(&self, o: u64) -> Option<(crate::value::ValueType, u64)> {
        let t = self.type_of(o)?;
        if t == self.t.float {
            Some((crate::value::ValueType::F64, o + FLOAT_VAL))
        } else if (t == self.t.int || t == self.t.bool_) && self.i64(o + VAR_SIZE)? .unsigned_abs() <= 1 {
            Some((crate::value::ValueType::I32, o + INT_DIGITS))
        } else {
            None
        }
    }

    /// Point the slot at `path` to an object holding `value` (same Python type
    /// as the current one). Returns a description.
    pub fn write(&self, path: &str, value: &str) -> Result<String> {
        let r = self.resolve(path).map_err(|e| anyhow!(e))?;
        if r.slot == 0 {
            bail!("can't replace a root");
        }
        let t = self.type_of(r.obj).ok_or_else(|| anyhow!("dangling object"))?;
        let new = if t == self.t.float {
            let v: f64 = value.trim().parse().map_err(|_| anyhow!("'{value}' is not a number"))?;
            if self.float_val(r.obj) == Some(v) {
                return Ok(format!("{} already {v}", r.path));
            }
            self.make_float(v)?
        } else if t == self.t.int {
            let v: i64 = parse_num(value).ok_or_else(|| anyhow!("'{value}' is not an integer"))?;
            if self.int_val(r.obj) == Some(v) {
                return Ok(format!("{} already {v}", r.path));
            }
            self.make_int(v)?
        } else if t == self.t.bool_ {
            match value.trim().to_lowercase().as_str() {
                "1" | "true" => self.true_obj,
                "0" | "false" => self.false_obj,
                _ => bail!("bool needs true/false"),
            }
        } else {
            bail!("only int, float and bool values can be written ({} is {})", r.path, self.short(r.obj));
        };
        if new == 0 {
            bail!("no object for that value");
        }
        // Re-check the slot still holds what we resolved (the game may have moved on).
        if self.q(r.slot) != Some(r.obj) {
            bail!("value changed while writing; try again");
        }
        self.proc.write(r.slot, &new.to_le_bytes())?;
        // The old reference is deliberately leaked (never decref'd from outside the GIL).
        Ok(format!("{} = {value}", r.path))
    }

    fn make_int(&self, v: i64) -> Result<u64> {
        if (-5..=256).contains(&v) {
            let o = self.small0.wrapping_add((v * SMALL_STRIDE as i64) as u64);
            if self.int_val(o) != Some(v) {
                bail!("small int table mismatch");
            }
            // Keep its refcount honest: the game will decref it when it replaces it.
            let rc = self.q(o).unwrap_or(0);
            self.proc.write(o, &(rc + 1).to_le_bytes())?;
            return Ok(o);
        }
        let mut pool = self.pool.lock().unwrap();
        if let Some(&o) = pool.ints.get(&v) {
            return Ok(o);
        }
        let mag = v.unsigned_abs();
        let digits: Vec<u32> = if mag < 1 << 30 { vec![mag as u32] } else { vec![(mag & 0x3fff_ffff) as u32, (mag >> 30) as u32] };
        if mag >= 1 << 60 {
            bail!("integer too large");
        }
        let size: i64 = if v < 0 { -(digits.len() as i64) } else { digits.len() as i64 };
        let mut b = Vec::with_capacity(0x20);
        b.extend_from_slice(&IMMORTAL.to_le_bytes());
        b.extend_from_slice(&self.t.int.to_le_bytes());
        b.extend_from_slice(&size.to_le_bytes());
        for d in &digits {
            b.extend_from_slice(&d.to_le_bytes());
        }
        b.resize(0x20, 0);
        let o = self.alloc_obj(&mut pool, &b)?;
        pool.ints.insert(v, o);
        Ok(o)
    }

    fn make_float(&self, v: f64) -> Result<u64> {
        let mut pool = self.pool.lock().unwrap();
        if let Some(&o) = pool.floats.get(&v.to_bits()) {
            return Ok(o);
        }
        let mut b = Vec::with_capacity(0x20);
        b.extend_from_slice(&IMMORTAL.to_le_bytes());
        b.extend_from_slice(&self.t.float.to_le_bytes());
        b.extend_from_slice(&v.to_le_bytes());
        b.resize(0x20, 0);
        let o = self.alloc_obj(&mut pool, &b)?;
        pool.floats.insert(v.to_bits(), o);
        Ok(o)
    }

    fn alloc_obj(&self, pool: &mut Pool, bytes: &[u8]) -> Result<u64> {
        const CHUNK: u64 = 0x10000;
        if pool.chunks.last().is_none_or(|c| c.1 + 0x20 > CHUNK) {
            let a = self.proc.alloc_near(CHUNK, None)?;
            pool.chunks.push((a, 0));
        }
        let c = pool.chunks.last_mut().unwrap();
        let o = c.0 + c.1;
        c.1 += 0x20;
        self.proc.write(o, bytes)?;
        Ok(o)
    }

    // ------------------------------------------------------------ agent text helpers
    pub fn roots_text(&self) -> String {
        let mut mods = self.modules();
        mods.sort();
        let std = ["encodings", "importlib", "json", "typing", "collections", "os", "sys", "builtins", "_", "zipimport", "codecs", "abc", "io", "re", "sre", "enum", "functools", "operator", "keyword", "heapq", "reprlib", "weakref", "copy", "types", "struct", "random", "math", "time", "traceback", "linecache", "tokenize", "token", "warnings", "string", "bisect", "hashlib", "base64", "binascii", "itertools", "genericpath", "posixpath", "ntpath", "stat", "errno", "marshal", "signal", "threading", "datetime", "pickle", "copyreg", "locale", "inspect", "dis", "opcode", "ast", "contextlib", "textwrap", "fnmatch", "glob", "shutil", "tempfile", "uuid", "zlib", "select", "socket", "selectors", "subprocess", "platform", "ctypes", "unittest", "logging", "pprint", "decimal", "numbers", "fractions", "array", "gc", "atexit", "nt", "winreg", "msvcrt", "site", "sysconfig"];
        let game: Vec<&str> = mods.iter().map(|(n, _)| n.as_str()).filter(|n| !std.iter().any(|s| *n == *s || n.starts_with(&format!("{s}.")) || n.starts_with('_'))).collect();
        let tops: std::collections::BTreeMap<&str, usize> = game.iter().fold(Default::default(), |mut m, n| {
            *m.entry(n.split('.').next().unwrap()).or_insert(0) += 1;
            m
        });
        format!(
            "Embedded Python in {} — interpreter @{:X}, {} modules ({} game modules).\nPaths start with a module name (e.g. 'cl_hero') or '@<hex address>' of any live object.\nTop-level game packages (count of submodules):\n{}",
            self.dll,
            self.interp,
            mods.len(),
            game.len(),
            tops.iter().map(|(k, v)| if *v > 1 { format!("  {k} ({v})") } else { format!("  {k}") }).collect::<Vec<_>>().join("\n")
        )
    }

    /// Instances of the class at `type_path`, optionally filtered by `where`
    /// ("Field=Value", Field a relative path).
    pub fn find_instances(&self, type_path: &str, filter: &str, limit: usize) -> Result<String, String> {
        let r = self.resolve(type_path)?;
        if self.type_name_of_type(r.obj).is_none() {
            return Err(format!("{type_path} is not a class ({})", self.short(r.obj)));
        }
        let all = self.instances(r.obj, 100_000);
        let (field, want) = match filter.split_once('=') {
            Some((f, v)) => (Some(f.trim().to_string()), v.trim().to_string()),
            None => (None, String::new()),
        };
        let mut out = Vec::new();
        for o in &all {
            if let Some(f) = &field {
                let p = format!("@{o:X}{}", if f.starts_with('[') { f.clone() } else { format!(".{f}") });
                match self.resolve(&p) {
                    Ok(v) if self.short(v.obj).trim_matches('"') == want => {}
                    _ => continue,
                }
            }
            let preview: Vec<String> = self.children(*o, 400).into_iter().filter(|c| self.is_data(c.obj)).take(6).map(|c| format!("{}={}", c.seg, self.short(c.obj))).collect();
            out.push(format!("@{o:X}  {}", preview.join(" ")));
            if out.len() >= limit {
                out.push("… (limit)".into());
                break;
            }
        }
        Ok(format!("{} live instance(s) of {}; {} shown{}\n{}", all.len(), self.short(r.obj), out.len().min(limit), if field.is_some() { " after filter" } else { "" }, out.join("\n")))
    }
}

fn image_size(proc: &Process, base: u64) -> Option<u64> {
    let mut b = [0u8; 4];
    proc.read(base + 0x3c, &mut b).ok()?;
    let pe = base + u32::from_le_bytes(b) as u64;
    let mut sig = [0u8; 4];
    proc.read(pe, &mut sig).ok()?;
    if &sig != b"PE\0\0" {
        return None;
    }
    proc.read(pe + 0x50, &mut b).ok()?;
    Some(u32::from_le_bytes(b) as u64)
}

fn is_ident(s: &str) -> bool {
    !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_digit()) && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn parse_num(s: &str) -> Option<i64> {
    let s = s.trim();
    s.parse::<i64>().ok().or_else(|| s.parse::<f64>().ok().filter(|f| f.fract() == 0.0).map(|f| f as i64))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Seg {
    Name(String),
    /// [Field=Value]
    Sel(String, String),
}

fn seg_text(s: &Seg) -> String {
    match s {
        Seg::Name(n) if is_ident(n) => format!(".{n}"),
        Seg::Name(n) => format!("[{n}]"),
        Seg::Sel(f, v) => format!("[{f}={v}]"),
    }
}

/// Split the first segment off a path remainder.
pub fn split_seg(s: &str) -> Result<(Seg, &str), String> {
    if let Some(r) = s.strip_prefix('.') {
        let end = r.find(['.', '[']).unwrap_or(r.len());
        if end == 0 {
            return Err("empty name in path".into());
        }
        return Ok((Seg::Name(r[..end].to_string()), &r[end..]));
    }
    if let Some(r) = s.strip_prefix('[') {
        // Brackets may nest inside a selector field: find the matching ']'.
        let mut depth = 1;
        let mut end = None;
        for (i, c) in r.char_indices() {
            match c {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end.ok_or("missing ']'")?;
        let inner = r[..end].trim();
        let inner_unq = inner.trim_matches(|c| c == '\'' || c == '"');
        let seg = match inner.split_once('=') {
            Some((f, v)) if !inner.starts_with(['\'', '"']) => Seg::Sel(f.trim().to_string(), v.trim().trim_matches(|c| c == '\'' || c == '"').to_string()),
            _ => Seg::Name(inner_unq.to_string()),
        };
        return Ok((seg, &r[end + 1..]));
    }
    Err(format!("expected '.' or '[' at '{s}'"))
}

// ---------------------------------------------------------------- shared handle

/// Loaded once per attached process; cheap to clone.
#[derive(Clone)]
pub struct PyCtx(pub Arc<Py>);

#[derive(Default)]
pub struct PyState {
    pid: i32,
    loaded: Option<PyCtx>,
    error: Option<String>,
}

impl PyState {
    pub fn engine(&mut self, proc: &Process) -> Result<PyCtx, String> {
        if self.pid != proc.pid {
            *self = PyState { pid: proc.pid, ..Default::default() };
        }
        if let Some(l) = &self.loaded {
            if l.0.is_live(l.0.interp) || l.0.q(l.0.interp + 0x10).is_some() {
                return Ok(l.clone());
            }
        }
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        match Py::attach(proc.clone()) {
            Ok(p) => {
                let c = PyCtx(Arc::new_cyclic(|w| Py { me: w.clone(), ..p }));
                self.loaded = Some(c.clone());
                Ok(c)
            }
            Err(e) => {
                let msg = format!("No embedded Python found in this game ({e}).");
                self.error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    pub fn reset(&mut self) {
        *self = PyState::default();
    }
}

#[cfg(test)]
mod t {
    use super::*;
    #[test]
    fn segs() {
        assert_eq!(split_seg(".a.b").unwrap(), (Seg::Name("a".into()), ".b"));
        assert_eq!(split_seg("[12][x]").unwrap(), (Seg::Name("12".into()), "[x]"));
        assert_eq!(split_seg("['a.b']").unwrap(), (Seg::Name("a.b".into()), ""));
        assert_eq!(split_seg("[m_Attr=HPMax].m_CurValue").unwrap(), (Seg::Sel("m_Attr".into(), "HPMax".into()), ".m_CurValue"));
        assert_eq!(split_seg("[x[0]=3]").unwrap(), (Seg::Sel("x[0]".into(), "3".into()), ""));
    }
}
