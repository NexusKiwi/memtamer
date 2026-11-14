//! `--aa-asm`: assemble a table's scripts against the game exe on disk.
//!
//! Enables every script in table order (so dependencies register their
//! symbols first), then disables them in reverse, simulating all writes. It
//! checks that each patch into game code ends on an instruction boundary,
//! shows original and new instructions, and verifies that disabling restored
//! every original byte.

use super::asm::{self, Env, Output};
use super::pe::{self, Image};
use super::{Stmt, parse};
use crate::ct::{CtEntry, Kind};
use iced_x86::{Decoder, DecoderOptions, Formatter, IntelFormatter};
use std::collections::HashMap;

pub struct FileEnv {
    pub img: Image,
    pub symbols: HashMap<String, u64>,
    allocs: Vec<(u64, Vec<u8>)>,
    next: u64,
}

impl FileEnv {
    pub fn new(img: Image) -> Self {
        let next = (img.base + img.mem.len() as u64 + 0xFFFF) & !0xFFFF;
        FileEnv { img, symbols: HashMap::new(), allocs: Vec::new(), next }
    }

    fn in_image(&self, a: u64, len: usize) -> Option<usize> {
        let o = a.checked_sub(self.img.base)? as usize;
        (o + len <= self.img.mem.len()).then_some(o)
    }

    pub fn write(&mut self, a: u64, b: &[u8]) -> Result<(), String> {
        if let Some(o) = self.in_image(a, b.len()) {
            self.img.mem[o..o + b.len()].copy_from_slice(b);
            return Ok(());
        }
        for (base, m) in &mut self.allocs {
            if a >= *base && a + b.len() as u64 <= *base + m.len() as u64 {
                let o = (a - *base) as usize;
                m[o..o + b.len()].copy_from_slice(b);
                return Ok(());
            }
        }
        Err(format!("write outside the game image and allocations at {a:X}"))
    }

    fn scan(&self, pat: &[Option<u8>], what: &str) -> Result<u64, String> {
        let hits = pe::find(&self.img.mem, pat, 2);
        match hits.first() {
            None => Err("pattern not found (game updated?)".into()),
            Some(&o) => {
                if hits.len() > 1 {
                    eprintln!("      note: {what} pattern isn't unique; using the first match");
                }
                Ok(self.img.base + o as u64)
            }
        }
    }
}

impl Env for FileEnv {
    fn bitness(&self) -> u32 {
        self.img.bits
    }
    fn read(&self, a: u64, len: usize) -> Result<Vec<u8>, String> {
        if let Some(o) = self.in_image(a, len) {
            return Ok(self.img.mem[o..o + len].to_vec());
        }
        for (base, m) in &self.allocs {
            if a >= *base && a + len as u64 <= *base + m.len() as u64 {
                let o = (a - *base) as usize;
                return Ok(m[o..o + len].to_vec());
            }
        }
        Err(format!("can't read {a:X}"))
    }
    fn symbol(&self, name: &str) -> Option<u64> {
        let k = name.to_ascii_lowercase();
        if let Some(v) = self.symbols.get(&k) {
            return Some(*v);
        }
        (k == self.img.name.to_ascii_lowercase()).then_some(self.img.base)
    }
    fn aob_scan_module(&self, module: &str, pat: &[Option<u8>]) -> Result<u64, String> {
        if !module.eq_ignore_ascii_case(&self.img.name) {
            return Err(format!("module {module} isn't the file being checked ({})", self.img.name));
        }
        self.scan(pat, "aobscanmodule")
    }
    fn aob_scan(&self, pat: &[Option<u8>]) -> Result<u64, String> {
        self.scan(pat, "aobscan")
    }
    fn aob_scan_region(&self, start: u64, end: u64, pat: &[Option<u8>]) -> Result<u64, String> {
        let s = self.in_image(start, 0).ok_or("region outside the image")?;
        let e = self.in_image(end, 0).unwrap_or(self.img.mem.len());
        pe::find(&self.img.mem[s..e.max(s)], pat, 1).first().map(|&o| start + o as u64).ok_or_else(|| "pattern not found in region".into())
    }
    fn aob_scan_function(&self, func: &str, pat: &[Option<u8>]) -> Result<u64, String> {
        // No debug symbols yet: scan the whole module instead of just the function.
        eprintln!("      note: no PDB support yet; scanning all of {} for {func}'s pattern", self.img.name);
        self.scan(pat, "aobscanfunction")
    }
    fn alloc(&mut self, size: u64, near: Option<u64>) -> Result<u64, String> {
        let a = self.next;
        if let Some(n) = near {
            if a.abs_diff(n) > 0x7FFF_0000 {
                return Err("no free memory within 2 GB".into());
            }
        }
        self.next = (a + size + 0xFFFF) & !0xFFFF;
        self.allocs.push((a, vec![0; size as usize]));
        Ok(a)
    }
}

fn disasm(bytes: &[u8], ip: u64, bits: u32) -> Vec<String> {
    let mut d = Decoder::with_ip(bits, bytes, ip, DecoderOptions::NONE);
    let mut f = IntelFormatter::new();
    f.options_mut().set_hex_suffix("");
    f.options_mut().set_hex_prefix("");
    f.options_mut().set_uppercase_hex(true);
    let mut out = Vec::new();
    while d.can_decode() {
        let ins = d.decode();
        let mut s = String::new();
        f.format(&ins, &mut s);
        out.push(s);
    }
    out
}

/// Length of whole instructions covering at least `n` bytes at `ip`.
fn boundary(bytes: &[u8], ip: u64, bits: u32, n: usize) -> usize {
    let mut d = Decoder::with_ip(bits, bytes, ip, DecoderOptions::NONE);
    let mut len = 0;
    while len < n && d.can_decode() {
        len += d.decode().len();
    }
    len
}

pub fn run(entries: &[CtEntry], img: Image) -> String {
    let mut s = String::new();
    let bits = img.bits;
    let original = img.mem.clone();
    let base = img.base;
    let modname = img.name.clone();
    let mut env = FileEnv::new(img);
    let mut done: Vec<(String, super::Script, Output)> = Vec::new();
    let mut ok_count = 0;
    let mut total = 0;
    let rva = |a: u64| format!("{modname}+{:X}", a - base);
    let in_img = |a: u64| a >= base && a < base + original.len() as u64;

    s.push_str(&format!("{} ({}-bit, base {base:X})\n", modname, bits));
    for e in entries.iter().filter(|e| matches!(e.kind, Kind::Script)) {
        let script = parse(e.script.as_deref().unwrap_or(""));
        let has_code = script.enable.iter().any(|l| !matches!(l.stmt, Stmt::Lua { .. }));
        total += 1;
        if !has_code {
            // Lua-only toggle: just check the symbols it pokes exist.
            let mut missing = Vec::new();
            for l in &script.enable {
                if let Stmt::Lua { parsed: Ok(p), .. } = &l.stmt {
                    for sym in super::lua::uses(p).symbols {
                        if !env.symbols.contains_key(&sym.to_ascii_lowercase()) {
                            missing.push(sym);
                        }
                    }
                }
            }
            if missing.is_empty() {
                ok_count += 1;
                s.push_str(&format!("\n  ✓ {}  (Lua toggle)\n", e.desc));
            } else {
                s.push_str(&format!("\n  ✗ {}  (Lua toggle): symbols not registered: {}\n", e.desc, missing.join(", ")));
            }
            continue;
        }
        let out = match asm::assemble(&script.enable, &mut env, &HashMap::new()) {
            Ok(o) => o,
            Err(err) => {
                s.push_str(&format!("\n  ✗ {}\n      {err}\n", e.desc));
                continue;
            }
        };
        let mut lines = Vec::new();
        let mut good = true;
        let alloc_bytes: u64 = out.allocs.iter().map(|a| a.2).sum();
        let code_bytes: usize = out.writes.iter().filter(|w| !in_img(w.0)).map(|w| w.1.len()).sum();
        for (a, b, _no) in &out.writes {
            if !in_img(*a) {
                continue;
            }
            let o = (*a - base) as usize;
            let orig = &original[o..(o + b.len() + 16).min(original.len())];
            let cover = boundary(orig, *a, bits, b.len());
            let mark = if cover == b.len() { "✓" } else { "✗" };
            if cover != b.len() {
                good = false;
            }
            lines.push(format!(
                "      {mark} patch {} ({} bytes{})\n          was: {}\n          now: {}",
                rva(*a),
                b.len(),
                if cover == b.len() { String::new() } else { format!(", but the instructions there are {cover} bytes — ends mid-instruction") },
                disasm(&orig[..cover], *a, bits).join(" ; "),
                disasm(b, *a, bits).join(" ; ")
            ));
        }
        if std::env::var_os("MEMTAMER_AA_VERBOSE").is_some() {
            for (a, b, no) in &out.writes {
                if !in_img(*a) {
                    lines.push(format!("      new code at {a:X} (script line {no}):"));
                    let mut d = Decoder::with_ip(bits, b, *a, DecoderOptions::NONE);
                    let mut f = IntelFormatter::new();
                    while d.can_decode() {
                        let ins = d.decode();
                        let mut t = String::new();
                        f.format(&ins, &mut t);
                        lines.push(format!("          {:X}  {t}", ins.ip()));
                    }
                }
            }
        }
        for (a, b, _) in &out.writes {
            if let Err(err) = env.write(*a, b) {
                lines.push(format!("      ✗ {err}"));
                good = false;
            }
        }
        for (n, a) in &out.register {
            env.symbols.insert(n.clone(), *a);
        }
        if good {
            ok_count += 1;
        }
        s.push_str(&format!(
            "\n  {} {}  ({} alloc, {code_bytes} bytes of new code/data, {} symbols registered)\n{}\n",
            if good { "✓" } else { "✗" },
            e.desc,
            out.allocs.len(),
            out.register.len(),
            lines.join("\n")
        ));
        let _ = alloc_bytes;
        done.push((e.desc.clone(), script, out));
    }

    // Disable everything in reverse and check the game code is back to normal.
    s.push_str("\n  Disabling all scripts in reverse order…\n");
    let mut restore_ok = true;
    for (desc, script, en) in done.iter().rev() {
        if !script.has_sections {
            continue;
        }
        let prior: HashMap<String, u64> = en.allocs.iter().map(|(n, a, _)| (n.clone(), *a)).collect();
        match asm::assemble(&script.disable, &mut env, &prior) {
            Ok(out) => {
                for (a, b, _) in &out.writes {
                    if let Err(err) = env.write(*a, b) {
                        s.push_str(&format!("      ✗ {desc}: {err}\n"));
                        restore_ok = false;
                    }
                }
                for n in &out.unregister {
                    env.symbols.remove(n);
                }
            }
            Err(err) => {
                s.push_str(&format!("      ✗ {desc} [DISABLE]: {err}\n"));
                restore_ok = false;
            }
        }
    }
    let diffs: Vec<usize> = env.img.mem.iter().zip(&original).enumerate().filter(|(_, (a, b))| a != b).map(|(i, _)| i).collect();
    if diffs.is_empty() && restore_ok {
        s.push_str("  ✓ every original byte of the game code is restored\n");
    } else if !diffs.is_empty() {
        s.push_str(&format!("  ✗ {} bytes differ after disabling, first at {}\n", diffs.len(), rva(base + diffs[0] as u64)));
    }
    s.push_str(&format!("\n  {ok_count}/{total} scripts assembled cleanly\n"));
    s
}
