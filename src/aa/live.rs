//! Running Auto Assembler scripts in the attached game.
//!
//! `LiveEnv` is the assembler's view of the live process (memory, modules,
//! AOB scans, debug symbols, code-cave allocation). `Runtime` enables and
//! disables table scripts: Lua blocks first (as in CE), then assembly, then
//! writes (caves before the jumps into them). Safety nets:
//! - original game bytes under every patch are saved; if a script's
//!   [DISABLE] can't be assembled, they're written back directly
//! - caves are freed 2 s after the jump into them is removed, so no game
//!   thread is still running inside freed memory
//! - all writes go through `Process`, so the anti-cheat lockdown applies

use super::asm::{self, Env};
use super::lua::{self, Host};
use super::symbols::{self, Symbols};
use super::{Script, Stmt, parse, pe};
use crate::mem::Process;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// Debug symbols per module file, shared across scripts and attaches.
fn symbol_cache() -> &'static Mutex<HashMap<PathBuf, Arc<Result<Symbols, String>>>> {
    static C: OnceLock<Mutex<HashMap<PathBuf, Arc<Result<Symbols, String>>>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

fn module_symbols(path: &str) -> Arc<Result<Symbols, String>> {
    let key = PathBuf::from(path);
    if let Some(s) = symbol_cache().lock().unwrap().get(&key) {
        return s.clone();
    }
    let t = std::time::Instant::now();
    let r = pe::load(&key).and_then(|img| symbols::load(&key, &img));
    match &r {
        Ok(s) => crate::log!("debug symbols for {path}: {} names in {:.1?}", s.len(), t.elapsed()),
        Err(e) => crate::log!("debug symbols for {path}: {e}"),
    }
    let r = Arc::new(r);
    symbol_cache().lock().unwrap().insert(key, r.clone());
    r
}

struct Module {
    name: String,
    start: u64,
    end: u64,
    path: String,
}

pub struct LiveEnv<'a> {
    pub proc: &'a Process,
    pub registered: &'a HashMap<String, u64>,
    modules: Vec<Module>,
    /// Allocations made while assembling (freed again if the script fails).
    pub allocated: Vec<(u64, u64)>,
    /// Dry run (stale-table preflight): fake cave addresses, nothing allocated.
    pub dry: bool,
}

impl<'a> LiveEnv<'a> {
    pub fn new(proc: &'a Process, registered: &'a HashMap<String, u64>) -> Self {
        // Modules = mapped files, grouped by path (works for Wine and Windows).
        let mut by_path: HashMap<String, Module> = HashMap::new();
        for r in proc.regions().unwrap_or_default() {
            if r.path.is_empty() || r.path.starts_with('[') {
                continue;
            }
            let name = r.path.rsplit(['/', '\\']).next().unwrap_or("").to_string();
            by_path
                .entry(r.path.clone())
                .and_modify(|m| {
                    m.start = m.start.min(r.start);
                    m.end = m.end.max(r.end);
                })
                .or_insert(Module { name, start: r.start, end: r.end, path: r.path.clone() });
        }
        let mut modules: Vec<Module> = by_path.into_values().collect();
        // The game exe first (bare `Class::Fn` names resolve there).
        let main = crate::mem::main_exe_name(proc.pid).unwrap_or_default().to_ascii_lowercase();
        modules.sort_by_key(|m| (m.name.to_ascii_lowercase() != main, m.start));
        LiveEnv { proc, registered, modules, allocated: Vec::new(), dry: false }
    }

    fn module(&self, name: &str) -> Option<&Module> {
        self.modules.iter().find(|m| m.name.eq_ignore_ascii_case(name))
    }

    fn debug_symbol(&self, name: &str) -> Option<u64> {
        let stems: Vec<&str> = self.modules.iter().map(|m| m.name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&m.name)).collect();
        let (m, sym) = match symbols::split_module(name, &stems) {
            Some((i, s)) => (&self.modules[i], s),
            None if name.contains("::") => (self.modules.first()?, name.to_string()),
            None => return None,
        };
        let syms = module_symbols(&m.path);
        let s = syms.as_ref().as_ref().ok()?;
        s.lookup(&sym).map(|rva| m.start + rva as u64)
    }

    /// First match in [start, end). Executable memory is searched first: patterns
    /// are almost always code, and an ELF maps its first code page twice (a
    /// read-only alias that never runs).
    fn scan_range(&self, start: u64, end: u64, pat: &[Option<u8>]) -> Option<u64> {
        const CHUNK: u64 = 4 << 20;
        let overlap = pat.len() as u64;
        let mut regions: Vec<crate::mem::Region> = self.proc.regions().ok()?.into_iter().filter(|r| r.readable && r.end > start && r.start < end).collect();
        regions.sort_by_key(|r| (!r.executable, r.start));
        for r in regions {
            let (s, e) = (r.start.max(start), r.end.min(end));
            let mut a = s;
            while a < e {
                let len = (e - a).min(CHUNK + overlap) as usize;
                let mut buf = vec![0u8; len];
                if self.proc.read(a, &mut buf).is_ok() {
                    if let Some(&o) = pe::find(&buf, pat, 1).first() {
                        return Some(a + o as u64);
                    }
                }
                a += CHUNK;
            }
        }
        None
    }
}

impl Env for LiveEnv<'_> {
    fn bitness(&self) -> u32 {
        if self.proc.ptr == crate::mem::PtrSize::P64 { 64 } else { 32 }
    }
    fn read(&self, addr: u64, len: usize) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; len];
        self.proc.read(addr, &mut b).map_err(|e| e.to_string())?;
        Ok(b)
    }
    fn symbol(&self, name: &str) -> Option<u64> {
        let k = name.to_ascii_lowercase();
        if let Some(v) = self.registered.get(&k) {
            return Some(*v);
        }
        if let Some(m) = self.module(name) {
            return Some(m.start);
        }
        self.debug_symbol(name)
    }
    fn aob_scan_module(&self, module: &str, pat: &[Option<u8>]) -> Result<u64, String> {
        let m = self.module(module).ok_or_else(|| format!("module {module} isn't loaded"))?;
        self.scan_range(m.start, m.end, pat).ok_or_else(|| "pattern not found (game updated?)".into())
    }
    fn aob_scan(&self, pat: &[Option<u8>]) -> Result<u64, String> {
        self.scan_range(0, u64::MAX, pat).ok_or_else(|| "pattern not found".into())
    }
    fn aob_scan_region(&self, start: u64, end: u64, pat: &[Option<u8>]) -> Result<u64, String> {
        self.scan_range(start, end, pat).ok_or_else(|| "pattern not found in region".into())
    }
    fn aob_scan_function(&self, func: &str, pat: &[Option<u8>]) -> Result<u64, String> {
        let start = self.debug_symbol(func).ok_or_else(|| format!("function {func} not found (does the game ship a PDB?)"))?;
        let stems: Vec<&str> = self.modules.iter().map(|m| m.name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&m.name)).collect();
        let m = symbols::split_module(func, &stems).map(|(i, _)| &self.modules[i]).or(self.modules.first()).ok_or("no module")?;
        let syms = module_symbols(&m.path);
        let s = syms.as_ref().as_ref().map_err(|e| e.clone())?;
        let end = m.start + s.function_end((start - m.start) as u32) as u64;
        self.scan_range(start, end, pat).ok_or_else(|| format!("pattern not found inside {func}"))
    }
    fn alloc(&mut self, size: u64, near: Option<u64>) -> Result<u64, String> {
        if self.dry {
            let base = near.or(self.modules.first().map(|m| m.start)).unwrap_or(0x1000_0000) & !0xFFFF;
            let a = base.wrapping_sub(0x1000_0000).wrapping_add(self.allocated.len() as u64 * 0x10000);
            self.allocated.push((a, size));
            return Ok(a);
        }
        let a = self.proc.alloc_near(size, near).map_err(|e| e.to_string())?;
        self.allocated.push((a, size));
        Ok(a)
    }
}

// ------------------------------------------------------------------ runtime

struct Active {
    script: Script,
    allocs: Vec<(String, u64, u64)>,
    /// Game bytes under each patch, before enabling (emergency restore).
    originals: Vec<(u64, Vec<u8>)>,
}

/// Script state for one attached process.
#[derive(Default)]
pub struct Runtime {
    pub registered: HashMap<String, u64>,
    active: HashMap<u64, Active>,
    /// Activation order, for disabling in reverse on detach.
    order: Vec<u64>,
}

/// Table entries as the Lua `getAddressList()` sees them.
pub struct Records {
    /// CE ID → (description, active)
    pub by_id: HashMap<u32, (String, bool)>,
}

/// Extra effects a script asked for (Lua setting `record.Active`).
#[derive(Default, Debug)]
pub struct Effects {
    pub set_active: Vec<(u32, bool)>,
    pub messages: Vec<String>,
}

struct LuaHost<'a> {
    proc: &'a Process,
    registered: &'a HashMap<String, u64>,
    records: &'a Records,
    fx: Effects,
}

impl Host for LuaHost<'_> {
    fn address(&mut self, s: &str) -> Option<u64> {
        if let Some(v) = self.registered.get(&s.to_ascii_lowercase()) {
            return Some(*v);
        }
        let env = LiveEnv::new(self.proc, self.registered);
        let res = |n: &str, local_only: bool| if local_only { None } else { env.symbol(n) };
        let rd = |a: u64| -> Result<u64, String> {
            let mut b = [0u8; 8];
            self.proc.read(a, &mut b).map_err(|e| e.to_string())?;
            Ok(u64::from_le_bytes(b))
        };
        asm::eval(s, &res, &rd).ok()
    }
    fn read(&mut self, addr: u64, len: usize) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; len];
        self.proc.read(addr, &mut b).map_err(|e| e.to_string())?;
        Ok(b)
    }
    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), String> {
        self.proc.write(addr, bytes).map_err(|e| e.to_string())
    }
    fn record_exists(&self, id: u32) -> bool {
        self.records.by_id.contains_key(&id)
    }
    fn record_by_description(&self, d: &str) -> Option<u32> {
        self.records.by_id.iter().find(|(_, (desc, _))| desc == d).map(|(id, _)| *id)
    }
    fn record_active(&self, id: u32) -> bool {
        self.records.by_id.get(&id).is_some_and(|r| r.1)
    }
    fn set_record_active(&mut self, id: u32, on: bool) {
        self.fx.set_active.push((id, on));
    }
    fn print(&mut self, msg: &str) {
        self.fx.messages.push(msg.to_string());
    }
}

fn run_lua(lines: &[super::Line], host: &mut LuaHost) -> Result<(), String> {
    for l in lines {
        if let Stmt::Lua { parsed, .. } = &l.stmt {
            let p = parsed.as_ref().map_err(|e| format!("line {}: Lua: {e}", l.no))?;
            lua::exec(p, host).map_err(|e| format!("line {}: {e}", l.no))?;
        }
    }
    Ok(())
}

fn asm_lines(lines: &[super::Line]) -> Vec<super::Line> {
    lines.iter().filter(|l| !matches!(l.stmt, Stmt::Lua { .. })).cloned().collect()
}

/// Write caves/data first, then patches into existing code (so a jump never
/// points at code that isn't there yet).
fn apply(proc: &Process, writes: &[(u64, Vec<u8>, usize)], ours: &[(u64, u64)]) -> Result<(), String> {
    let mine = |a: u64| ours.iter().any(|(s, n)| a >= *s && a < s + n);
    for (a, b, no) in writes.iter().filter(|w| mine(w.0)).chain(writes.iter().filter(|w| !mine(w.0))) {
        proc.write(*a, b).map_err(|e| format!("line {no}: write to {a:X} failed: {e}"))?;
    }
    Ok(())
}

fn free_later(proc: &Process, allocs: Vec<(u64, u64)>) {
    if allocs.is_empty() {
        return;
    }
    let p = proc.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        for (a, n) in allocs {
            match p.free(a, n) {
                Ok(()) => crate::log!("freed script memory {a:X}"),
                Err(e) => crate::log!("couldn't free script memory {a:X}: {e}"),
            }
        }
    });
}

/// Instructions as text, for messages.
pub fn disasm(bytes: &[u8], ip: u64, bits: u32) -> String {
    use iced_x86::{Decoder, DecoderOptions, Formatter, IntelFormatter};
    let mut d = Decoder::with_ip(bits, bytes, ip, DecoderOptions::NONE);
    let mut f = IntelFormatter::new();
    f.options_mut().set_hex_prefix("");
    f.options_mut().set_hex_suffix("");
    let mut parts = Vec::new();
    while d.can_decode() {
        let mut s = String::new();
        f.format(&d.decode(), &mut s);
        parts.push(s);
    }
    parts.join(" ; ")
}

/// Stale-table preflight for one script: dry-assembles [ENABLE] (no
/// allocation, no writes) and runs the date / original-code / field-name
/// checks. `fields` is the game's Unreal reflection index, if available.
pub fn preflight(proc: &Process, registered: &HashMap<String, u64>, src: &str, fields: Option<&super::stale::FieldIndex>) -> Vec<super::stale::Finding> {
    use super::stale;
    let mut out = Vec::new();
    let h = stale::header(src);
    let env = LiveEnv::new(proc, registered);
    let exe_days = env.modules.first().and_then(|m| stale::file_days(std::path::Path::new(&m.path)));
    drop(env);
    let script = parse(src);
    let lines = asm_lines(&script.enable);
    let has_assert = lines.iter().any(|l| matches!(&l.stmt, Stmt::Directive { name, .. } if name == "assert"));
    let mut assembled = false;
    if !lines.is_empty() {
        let mut env = LiveEnv::new(proc, registered);
        env.dry = true;
        if let Ok(o) = asm::assemble(&lines, &mut env, &HashMap::new()) {
            assembled = true;
            let fake = env.allocated.clone();
            let bits = env.bitness();
            let mine = |a: u64| fake.iter().any(|(s, n)| a >= *s && a < s + n);
            let originals: Vec<(u64, Vec<u8>)> = o
                .writes
                .iter()
                .filter(|w| !mine(w.0))
                .filter_map(|(a, b, _)| {
                    let mut buf = vec![0u8; b.len() + 16];
                    proc.read(*a, &mut buf).ok().map(|_| (*a, buf))
                })
                .collect();
            out.extend(stale::check_code(&stale::inject_notes(src), &originals, bits));
        }
    }
    out.extend(stale::check_dates(&h, exe_days, has_assert && assembled));
    if let Some(ix) = fields {
        out.extend(stale::check_fields(&stale::field_notes(src), ix));
    }
    out
}

impl Runtime {
    pub fn active_ids(&self) -> Vec<u64> {
        self.order.clone()
    }

    pub fn enable(&mut self, proc: &Process, id: u64, src: &str, records: &Records) -> Result<Effects, String> {
        if self.active.contains_key(&id) {
            return Ok(Effects::default());
        }
        let script = parse(src);
        if let Some((no, e)) = script.errors.first() {
            return Err(format!("line {no}: {e}"));
        }
        let mut host = LuaHost { proc, registered: &self.registered, records, fx: Effects::default() };
        run_lua(&script.enable, &mut host)?;
        let fx = host.fx;
        let lines = asm_lines(&script.enable);
        let mut allocs = Vec::new();
        let mut originals = Vec::new();
        if !lines.is_empty() {
            let mut env = LiveEnv::new(proc, &self.registered);
            let out = match asm::assemble(&lines, &mut env, &HashMap::new()) {
                Ok(o) => o,
                Err(e) => {
                    let a = std::mem::take(&mut env.allocated);
                    free_later(proc, a);
                    return Err(e);
                }
            };
            let ours = std::mem::take(&mut env.allocated);
            drop(env);
            let mine = |a: u64| ours.iter().any(|(s, n)| a >= *s && a < s + n);
            for (a, b, _) in out.writes.iter().filter(|w| !mine(w.0)) {
                let mut orig = vec![0u8; b.len()];
                proc.read(*a, &mut orig).map_err(|e| format!("can't read original bytes at {a:X}: {e}"))?;
                originals.push((*a, orig));
            }
            if let Err(e) = apply(proc, &out.writes, &ours) {
                // Undo whatever landed.
                for (a, b) in originals.iter().rev() {
                    let _ = proc.write(*a, b);
                }
                free_later(proc, ours);
                return Err(e);
            }
            for (n, a) in &out.register {
                self.registered.insert(n.clone(), *a);
            }
            allocs = out.allocs;
            crate::log!(
                "script {id} enabled: {} writes, {} allocs, registered {:?}",
                out.writes.len(),
                allocs.len(),
                out.register.iter().map(|r| &r.0).collect::<Vec<_>>()
            );
        }
        self.active.insert(id, Active { script, allocs, originals });
        self.order.push(id);
        Ok(fx)
    }

    pub fn disable(&mut self, proc: &Process, id: u64, records: &Records) -> Result<Effects, String> {
        let Some(act) = self.active.remove(&id) else { return Ok(Effects::default()) };
        self.order.retain(|&x| x != id);
        let mut host = LuaHost { proc, registered: &self.registered, records, fx: Effects::default() };
        let lua_res = run_lua(&act.script.disable, &mut host);
        let fx = host.fx;
        let restore_originals = |why: &str| {
            crate::log!("script {id}: {why}; restoring the original game bytes directly");
            for (a, b) in act.originals.iter().rev() {
                let _ = proc.write(*a, b);
            }
        };
        let lines = asm_lines(&act.script.disable);
        if !act.script.has_sections {
            restore_originals("no [DISABLE] section");
        } else if !lines.is_empty() {
            let prior: HashMap<String, u64> = act.allocs.iter().map(|(n, a, _)| (n.clone(), *a)).collect();
            let mut env = LiveEnv::new(proc, &self.registered);
            match asm::assemble(&lines, &mut env, &prior) {
                Ok(out) => {
                    if let Err(e) = apply(proc, &out.writes, &[]) {
                        restore_originals(&e);
                    }
                    for n in &out.unregister {
                        self.registered.remove(n);
                    }
                    let freed: Vec<(u64, u64)> = act.allocs.iter().filter(|(n, _, _)| out.dealloc.contains(n)).map(|(_, a, s)| (*a, *s)).collect();
                    free_later(proc, freed);
                }
                Err(e) => restore_originals(&format!("[DISABLE] failed to assemble: {e}")),
            }
        }
        crate::log!("script {id} disabled");
        lua_res.map(|_| fx)
    }

    /// Disable everything, newest first (detach / game switch).
    pub fn disable_all(&mut self, proc: &Process, records: &Records) {
        for id in self.order.clone().into_iter().rev() {
            if let Err(e) = self.disable(proc, id, records) {
                crate::log!("script {id}: disable on detach: {e}");
            }
        }
    }
}
