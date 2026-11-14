//! Function names from a game's PDB (debug symbols), for scripts that say
//! `Module.Class::Function+87` or `aobscanfunction(x, Module.Class::Fn, …)`.
//!
//! - The exe's CodeView record (GUID + age) must match the PDB, so a stale
//!   PDB can never give wrong addresses.
//! - Public symbols are undecorated with a small MSVC demangler that handles
//!   the common `?Name@Scope@Scope@@…` shape (functions and data); operators,
//!   constructors and template scopes are skipped.
//! - The resulting name → RVA table is cached per GUID/age, so a 1.8 GB PDB
//!   is read once (seconds) and later loads take a fraction of a second.

use super::pe::Image;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

/// The exe/dll's link to its PDB.
#[derive(Clone, Debug, PartialEq)]
pub struct CodeView {
    pub guid: String,
    pub age: u32,
    pub pdb_path: String,
}

fn u32_at(m: &[u8], o: usize) -> Option<u32> {
    m.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()))
}

/// Read the CodeView (RSDS) debug record from a mapped image.
pub fn codeview(img: &Image) -> Option<CodeView> {
    let m = &img.mem;
    let pe = u32_at(m, 0x3C)? as usize;
    let opt = pe + 24;
    let dirs = opt + if img.bits == 64 { 112 } else { 96 };
    let (rva, size) = (u32_at(m, dirs + 6 * 8)? as usize, u32_at(m, dirs + 6 * 8 + 4)? as usize);
    for e in (rva..rva + size).step_by(28) {
        if u32_at(m, e + 12)? != 2 {
            continue; // not IMAGE_DEBUG_TYPE_CODEVIEW
        }
        let data = u32_at(m, e + 20)? as usize; // AddressOfRawData (RVA)
        if m.get(data..data + 4)? != b"RSDS" {
            continue;
        }
        let g = m.get(data + 4..data + 20)?;
        let guid = format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{}",
            u32::from_le_bytes(g[0..4].try_into().unwrap()),
            u16::from_le_bytes(g[4..6].try_into().unwrap()),
            u16::from_le_bytes(g[6..8].try_into().unwrap()),
            g[8],
            g[9],
            g[10..16].iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let age = u32_at(m, data + 20)?;
        let rest = m.get(data + 24..)?;
        let end = rest.iter().position(|&b| b == 0).unwrap_or(0);
        let pdb_path = String::from_utf8_lossy(&rest[..end]).into_owned();
        return Some(CodeView { guid, age, pdb_path });
    }
    None
}

/// `?FireAmmunition@AFGWeapon@@QEAAXXZ` → `AFGWeapon::FireAmmunition`.
/// Plain C names pass through. Returns None for shapes we don't handle.
pub fn undecorate(m: &str) -> Option<String> {
    let Some(s) = m.strip_prefix('?') else {
        return (!m.is_empty()).then(|| m.to_string());
    };
    if s.starts_with(['?', '$']) {
        return None; // operators, constructors, templates
    }
    let end = s.find("@@")?;
    let parts: Vec<&str> = s[..end].split('@').collect();
    if parts.iter().any(|p| p.is_empty() || p.starts_with(['?', '$']) || p.starts_with(|c: char| c.is_ascii_digit())) {
        return None; // template scopes, anonymous namespaces, back-references
    }
    Some(parts.iter().rev().cloned().collect::<Vec<_>>().join("::"))
}

pub struct Symbols {
    /// Lowercased undecorated name → RVA.
    names: HashMap<String, u32>,
    /// Sorted RVAs of all symbols, to estimate where a function ends.
    rvas: Vec<u32>,
}

impl Symbols {
    pub fn lookup(&self, name: &str) -> Option<u32> {
        self.names.get(&name.to_ascii_lowercase()).copied()
    }

    /// End of the function starting at `rva`: the next symbol (capped at 1 MB).
    pub fn function_end(&self, rva: u32) -> u32 {
        let i = self.rvas.partition_point(|&r| r <= rva);
        self.rvas.get(i).copied().unwrap_or(u32::MAX).min(rva.saturating_add(1 << 20))
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }
}

fn cache_path(cv: &CodeView) -> PathBuf {
    crate::platform::state_dir().join("pdb-cache").join(format!("{}-{}.txt", cv.guid, cv.age))
}

/// The PDB next to the module (same name, .pdb), or the path baked into the exe.
fn find_pdb(module_path: &Path, cv: &CodeView) -> Option<PathBuf> {
    let beside = module_path.with_extension("pdb");
    if beside.exists() {
        return Some(beside);
    }
    let baked = PathBuf::from(cv.pdb_path.replace('\\', "/"));
    let name = baked.file_name()?;
    let alt = module_path.parent()?.join(name);
    alt.exists().then_some(alt)
}

/// Symbols for the module at `module_path` (whose mapped image is `img`).
pub fn load(module_path: &Path, img: &Image) -> Result<Symbols, String> {
    let cv = codeview(img).ok_or("the game binary has no debug-info link (no PDB)")?;
    let cache = cache_path(&cv);
    if let Ok(f) = std::fs::File::open(&cache) {
        if let Some(s) = read_cache(f) {
            return Ok(s);
        }
    }
    let pdb_path = find_pdb(module_path, &cv).ok_or_else(|| format!("no PDB found next to {} (the game doesn't ship debug symbols)", module_path.display()))?;
    let (names, raw) = read_pdb(&pdb_path, &cv)?;
    // Write the cache (best effort).
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
        if let Ok(f) = std::fs::File::create(&cache) {
            let mut w = std::io::BufWriter::new(f);
            let _ = writeln!(w, "memtamer-pdb-cache 2");
            for (n, r) in &raw {
                let _ = writeln!(w, "{r:x} {n}");
            }
        }
    }
    Ok(build(names))
}

fn build(names: HashMap<String, u32>) -> Symbols {
    let mut rvas: Vec<u32> = names.values().copied().collect();
    rvas.sort_unstable();
    rvas.dedup();
    Symbols { names, rvas }
}

fn read_cache(f: std::fs::File) -> Option<Symbols> {
    let mut lines = std::io::BufReader::new(f).lines();
    if lines.next()?.ok()? != "memtamer-pdb-cache 2" {
        return None;
    }
    let mut names = HashMap::new();
    for l in lines {
        let l = l.ok()?;
        let (r, n) = l.split_once(' ')?;
        names.entry(n.to_ascii_lowercase()).or_insert(u32::from_str_radix(r, 16).ok()?);
    }
    Some(build(names))
}

/// Returns (lowercased lookup table, (display name, rva) list for the cache).
fn read_pdb(path: &Path, cv: &CodeView) -> Result<(HashMap<String, u32>, Vec<(String, u32)>), String> {
    use pdb::FallibleIterator;
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut p = pdb::PDB::open(f).map_err(|e| format!("{}: {e}", path.display()))?;
    let info = p.pdb_information().map_err(|e| e.to_string())?;
    let dbi_age = p.debug_information().ok().and_then(|d| d.age());
    if info.guid.to_string() != cv.guid || (info.age != cv.age && dbi_age != Some(cv.age)) {
        return Err(format!("{} belongs to a different build of the game (PDB is stale)", path.display()));
    }
    let map = p.address_map().map_err(|e| e.to_string())?;
    let globals = p.global_symbols().map_err(|e| e.to_string())?;
    let mut it = globals.iter();
    let mut names: HashMap<String, u32> = HashMap::new();
    let mut raw = Vec::new();
    while let Some(sym) = it.next().map_err(|e| e.to_string())? {
        let Ok(pdb::SymbolData::Public(p)) = sym.parse() else { continue };
        let Some(rva) = p.offset.to_rva(&map) else { continue };
        let mangled = p.name.to_string();
        let mut add = |n: &str| {
            let k = n.to_ascii_lowercase();
            if !names.contains_key(&k) {
                names.insert(k, rva.0);
                raw.push((n.to_string(), rva.0));
            }
        };
        if let Some(u) = undecorate(&mangled) {
            add(&u);
        }
    }
    Ok((names, raw))
}

/// Split `Module.Symbol` where Module is the file name without extension
/// (CE style). Returns (module stem, symbol).
pub fn split_module(name: &str, module_stems: &[&str]) -> Option<(usize, String)> {
    let lower = name.to_ascii_lowercase();
    for (i, stem) in module_stems.iter().enumerate() {
        let st = stem.to_ascii_lowercase();
        for prefix in [format!("{st}.exe."), format!("{st}.dll."), format!("{st}.")] {
            if lower.starts_with(&prefix) && lower.len() > prefix.len() {
                return Some((i, name[prefix.len()..].to_string()));
            }
        }
    }
    None
}
