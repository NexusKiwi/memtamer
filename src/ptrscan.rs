//! Pointer scanner: finds chains `"Module"+base -> +o1 -> +o2 ... -> target`
//! that survive game restarts, like Cheat Engine's pointer scan.

use crate::mem::{Process, PtrSize};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

/// Every pointer-looking value in writable memory, sorted by the value it holds.
pub struct PtrMap {
    /// (value, location) pairs sorted by value.
    entries: Vec<(u64, u64)>,
    /// Static ranges: (start, end, module name). A chain must start in one.
    statics: Vec<(u64, u64, String)>,
    pub main_module: String,
}

impl PtrMap {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// All (value, location) pairs whose value lies in [t - max_off, t].
    pub fn refs(&self, t: u64, max_off: u64) -> Vec<(u64, u64)> {
        let lo = t.saturating_sub(max_off);
        let start = self.entries.partition_point(|e| e.0 < lo);
        self.entries[start..].iter().take_while(|e| e.0 <= t).copied().collect()
    }

    pub fn static_name(&self, a: u64) -> Option<String> {
        self.static_at(a).map(|(m, o)| format!("{m}+{o:X}"))
    }

    fn static_at(&self, a: u64) -> Option<(&str, u64)> {
        let i = self.statics.partition_point(|s| s.0 <= a);
        if i == 0 {
            return None;
        }
        let s = &self.statics[i - 1];
        (a < s.1).then(|| (s.2.as_str(), a - s.0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PtrPath {
    pub module: String,
    pub base_off: u64,
    /// Applied in order: addr = [addr] + off.
    pub offsets: Vec<u64>,
}

impl PtrPath {
    pub fn address_expr(&self) -> String {
        format!("\"{}\"+{:X}", self.module, self.base_off)
    }

    pub fn offsets_hex(&self) -> Vec<String> {
        self.offsets.iter().map(|o| format!("{o:X}")).collect()
    }

    pub fn display(&self) -> String {
        let mut s = self.address_expr();
        for o in &self.offsets {
            s.push_str(&format!(" → +{o:X}"));
        }
        s
    }

    /// Text form used in saved pointer lists: "Module.exe"+1A2B,30,1F0
    pub fn to_line(&self) -> String {
        let mut s = self.address_expr();
        for o in &self.offsets {
            s.push_str(&format!(",{o:X}"));
        }
        s
    }

    pub fn from_line(l: &str) -> Option<Self> {
        let mut parts = l.trim().split(',');
        let head = parts.next()?;
        let (m, b) = head.rsplit_once('+')?;
        let module = m.trim().trim_matches('"').to_string();
        let base_off = u64::from_str_radix(b.trim(), 16).ok()?;
        let offsets = parts.map(|o| u64::from_str_radix(o.trim(), 16).ok()).collect::<Option<Vec<_>>>()?;
        (!module.is_empty()).then_some(PtrPath { module, base_off, offsets })
    }

    /// Follow the chain in the live process.
    pub fn resolve(&self, proc: &Process, bases: &HashMap<String, u64>) -> Option<u64> {
        let mut a = bases.get(&self.module.to_ascii_lowercase())?.wrapping_add(self.base_off);
        for o in &self.offsets {
            a = proc.read_ptr(a).ok()?.wrapping_add(*o);
        }
        Some(a)
    }
}

/// Lower-cased module name -> base, for fast repeated resolving.
pub fn module_bases(proc: &Process) -> HashMap<String, u64> {
    proc.modules().into_iter().map(|(n, b)| (n.to_ascii_lowercase(), b)).collect()
}

fn size_of_image(proc: &Process, base: u64) -> Option<u64> {
    let mut b4 = [0u8; 4];
    proc.read(base + 0x3c, &mut b4).ok()?;
    let pe = base + u32::from_le_bytes(b4) as u64;
    let mut sig = [0u8; 4];
    proc.read(pe, &mut sig).ok()?;
    if &sig != b"PE\0\0" {
        return None;
    }
    // OptionalHeader starts at pe+24; SizeOfImage is at +56 for both PE32 and PE32+.
    proc.read(pe + 24 + 56, &mut b4).ok()?;
    Some(u32::from_le_bytes(b4) as u64)
}

pub fn build_map(proc: &Process, main_module: &str, progress: &AtomicU64) -> anyhow::Result<PtrMap> {
    let regions = proc.regions()?;
    let writable: Vec<(u64, u64)> = regions
        .iter()
        .filter(|r| r.readable && r.writable && !r.path.starts_with("/dev/") && !r.path.starts_with("[v"))
        .map(|r| (r.start, r.end))
        .collect();
    // Valid pointer targets: writable memory (game objects live on the heap
    // and in module data sections). Merge adjacent ranges for fast lookup.
    let mut targets: Vec<(u64, u64)> = Vec::new();
    for &(s, e) in &writable {
        match targets.last_mut() {
            Some(last) if last.1 == s => last.1 = e,
            _ => targets.push((s, e)),
        }
    }
    let (lo, hi) = (targets.first().map(|t| t.0).unwrap_or(0), targets.last().map(|t| t.1).unwrap_or(0));

    let mut statics: Vec<(u64, u64, String)> = proc
        .modules()
        .into_iter()
        .filter_map(|(name, base)| size_of_image(proc, base).map(|sz| (base, base + sz, name)))
        .collect();
    statics.sort_by_key(|s| s.0);

    const CHUNK: u64 = 16 << 20;
    let mut chunks = Vec::new();
    for &(s, e) in &writable {
        let mut a = s;
        while a < e {
            let end = (a + CHUNK).min(e);
            chunks.push((a, end));
            a = end;
        }
    }
    let total = chunks.len().max(1) as u64;
    let done = AtomicU64::new(0);
    let psize = if proc.ptr == PtrSize::P64 { 8 } else { 4 };

    let mut entries: Vec<(u64, u64)> = chunks
        .par_iter()
        .flat_map_iter(|&(s, e)| {
            let mut buf = vec![0u8; (e - s) as usize];
            let mut out = Vec::new();
            if proc.read(s, &mut buf).is_ok() {
                let mut i = 0;
                while i + psize <= buf.len() {
                    let v = if psize == 8 {
                        u64::from_le_bytes(buf[i..i + 8].try_into().unwrap())
                    } else {
                        u32::from_le_bytes(buf[i..i + 4].try_into().unwrap()) as u64
                    };
                    // Cheap range + alignment reject first; most qwords aren't pointers.
                    if v >= lo && v < hi && v % 4 == 0 {
                        let k = targets.partition_point(|t| t.0 <= v);
                        if k > 0 && v < targets[k - 1].1 {
                            out.push((v, s + i as u64));
                        }
                    }
                    i += psize;
                }
            }
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress.store(d * 1000 / total, Ordering::Relaxed);
            out
        })
        .collect();
    entries.par_sort_unstable();
    Ok(PtrMap { entries, statics, main_module: main_module.to_string() })
}

pub struct FindOpts {
    pub max_level: usize,
    pub max_offset: u64,
    pub main_only: bool,
    pub max_results: usize,
}

struct Node {
    off: u64,
    parent: u32, // u32::MAX = parent is the target itself
}

const NONE: u32 = u32::MAX;

pub fn find_paths(map: &PtrMap, target: u64, o: &FindOpts, progress: &AtomicU64) -> Vec<PtrPath> {
    const FRONTIER_CAP: usize = 1_000_000;
    const BATCH: usize = 32_768;
    let mut nodes: Vec<Node> = Vec::new();
    let mut visited: HashSet<u64> = HashSet::new();
    visited.insert(target);
    let mut results: Vec<PtrPath> = Vec::new();
    let mut frontier: Vec<(u64, u32)> = vec![(target, NONE)]; // (address reached, node idx)

    let build = |nodes: &Vec<Node>, idx: u32, module: &str, base_off: u64| {
        let mut offsets = Vec::new();
        let mut i = idx;
        while i != NONE {
            offsets.push(nodes[i as usize].off);
            i = nodes[i as usize].parent;
        }
        PtrPath { module: module.to_string(), base_off, offsets }
    };
    let wanted_static = |a: u64| -> bool {
        match map.static_at(a) {
            Some((m, _)) => !o.main_only || m.eq_ignore_ascii_case(&map.main_module),
            None => false,
        }
    };

    for level in 1..=o.max_level {
        let last = level == o.max_level;
        let mut next: Vec<(u64, u32)> = Vec::new();
        let nb = frontier.len().div_ceil(BATCH).max(1);
        for (bi, batch) in frontier.chunks(BATCH).enumerate() {
            let p = ((level - 1) * nb + bi) as u64 * 1000 / (o.max_level * nb) as u64;
            progress.store(p, Ordering::Relaxed);
            // On the last level (or once the frontier is full) only chain heads
            // that start in a static module matter, so drop everything else early.
            let statics_only = last || next.len() >= FRONTIER_CAP;
            let children: Vec<(u64, u64, u32)> = batch
                .par_iter()
                .flat_map_iter(|&(t, parent)| {
                    let lo = t.saturating_sub(o.max_offset);
                    let start = map.entries.partition_point(|e| e.0 < lo);
                    map.entries[start..]
                        .iter()
                        .take_while(move |e| e.0 <= t)
                        .filter(move |e| !statics_only || wanted_static(e.1))
                        .map(move |&(v, a)| (a, t - v, parent))
                })
                .collect();

            for (a, off, parent) in children {
                if !visited.insert(a) {
                    continue;
                }
                if let Some((module, base_off)) = map.static_at(a) {
                    if wanted_static(a) {
                        nodes.push(Node { off, parent });
                        results.push(build(&nodes, (nodes.len() - 1) as u32, module, base_off));
                        if results.len() >= o.max_results {
                            progress.store(1000, Ordering::Relaxed);
                            return sorted(results);
                        }
                    }
                    continue; // never walk past a static base
                }
                if next.len() < FRONTIER_CAP {
                    nodes.push(Node { off, parent });
                    next.push((a, (nodes.len() - 1) as u32));
                }
            }
        }
        crate::log!(
            "  ptr level {level}: frontier in={} next={} results={} {}",
            frontier.len(),
            next.len(),
            results.len(),
            if next.len() >= FRONTIER_CAP { "(FRONTIER CAPPED)" } else { "" }
        );
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    progress.store(1000, Ordering::Relaxed);
    sorted(results)
}

/// Shortest chains with the smallest offsets first: those are the most stable.
fn sorted(mut v: Vec<PtrPath>) -> Vec<PtrPath> {
    v.sort_by_key(|p| (p.offsets.len(), p.offsets.iter().copied().max().unwrap_or(0), p.base_off));
    v
}

/// Keep paths that currently resolve to an address holding `want` (raw bytes),
/// or, if `want_addr` is set, that resolve to exactly that address.
pub fn rescan(proc: &Process, paths: &[PtrPath], want: Option<&[u8]>, want_addr: Option<u64>) -> Vec<PtrPath> {
    let bases = module_bases(proc);
    paths
        .par_iter()
        .filter(|p| {
            let Some(a) = p.resolve(proc, &bases) else { return false };
            if let Some(w) = want_addr {
                return a == w;
            }
            if let Some(bytes) = want {
                let mut b = vec![0u8; bytes.len()];
                return proc.read(a, &mut b).is_ok() && b == bytes;
            }
            true
        })
        .cloned()
        .collect()
}
