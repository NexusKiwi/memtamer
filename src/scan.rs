//! Cheat-Engine-style value scanner.

use crate::mem::{Process, Region};
use crate::value::ValueType;
use rayon::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp {
    Exact,
    Bigger,
    Smaller,
    Unknown, // first scan only: snapshot everything
    Increased,
    Decreased,
    Changed,
    Unchanged,
}

impl Cmp {
    pub const FIRST: [Cmp; 4] = [Cmp::Exact, Cmp::Bigger, Cmp::Smaller, Cmp::Unknown];
    pub const NEXT: [Cmp; 7] =
        [Cmp::Exact, Cmp::Bigger, Cmp::Smaller, Cmp::Increased, Cmp::Decreased, Cmp::Changed, Cmp::Unchanged];

    pub fn label(self) -> &'static str {
        match self {
            Cmp::Exact => "Exact value",
            Cmp::Bigger => "Bigger than",
            Cmp::Smaller => "Smaller than",
            Cmp::Unknown => "Unknown initial value",
            Cmp::Increased => "Increased",
            Cmp::Decreased => "Decreased",
            Cmp::Changed => "Changed",
            Cmp::Unchanged => "Unchanged",
        }
    }

    pub fn needs_value(self) -> bool {
        matches!(self, Cmp::Exact | Cmp::Bigger | Cmp::Smaller)
    }
}

#[derive(Clone, Copy)]
pub struct Hit {
    pub addr: u64,
    pub prev: [u8; 8],
}

pub enum Results {
    /// Raw copy of all writable memory, from an "unknown initial value" scan.
    Snapshot { blocks: Vec<(u64, Vec<u8>)> },
    Hits(Vec<Hit>),
}

impl Results {
    pub fn count_label(&self, ty: ValueType) -> String {
        match self {
            Results::Snapshot { blocks } => {
                let bytes: usize = blocks.iter().map(|(_, b)| b.len()).sum();
                format!("~{} candidates (snapshot, {} MiB)", bytes / step(ty), bytes >> 20)
            }
            Results::Hits(h) => format!("{} results", h.len()),
        }
    }
}

pub struct Query {
    pub ty: ValueType,
    pub cmp: Cmp,
    pub value: f64,
    pub tol: f64,
}

impl Query {
    /// Floats match within half a unit of the last typed decimal, like CE's "rounded" mode.
    pub fn new(ty: ValueType, cmp: Cmp, text: &str) -> Option<Self> {
        let t = text.trim();
        let value = if cmp.needs_value() { t.parse::<f64>().ok()? } else { 0.0 };
        let tol = if ty.is_float() {
            let decimals = t.split_once('.').map(|(_, d)| d.len()).unwrap_or(0);
            0.5 * 10f64.powi(-(decimals as i32))
        } else {
            0.0
        };
        Some(Query { ty, cmp, value, tol })
    }

    fn test(&self, cur: f64, prev: f64) -> bool {
        match self.cmp {
            Cmp::Exact => (cur - self.value).abs() <= self.tol,
            Cmp::Bigger => cur > self.value,
            Cmp::Smaller => cur < self.value,
            Cmp::Unknown => true,
            Cmp::Increased => cur > prev,
            Cmp::Decreased => cur < prev,
            Cmp::Changed => cur != prev,
            Cmp::Unchanged => cur == prev,
        }
    }
}

/// Values are assumed naturally aligned (CE's default "fast scan").
fn step(ty: ValueType) -> usize {
    ty.size().min(4)
}

fn scannable(r: &Region) -> bool {
    r.readable
        && r.writable
        && !r.path.starts_with("/dev/")
        && !r.path.starts_with("[v")
        && r.len() < (8u64 << 30)
}

const CHUNK: u64 = 16 << 20;

/// Split regions into chunks so rayon can spread a single huge heap across cores.
fn chunks(proc: &Process) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for r in proc.regions().unwrap_or_default().iter().filter(|r| scannable(r)) {
        let mut a = r.start;
        while a < r.end {
            let e = (a + CHUNK).min(r.end);
            out.push((a, e));
            a = e;
        }
    }
    out
}

pub fn first_scan(proc: &Process, q: &Query, progress: &AtomicU64) -> Results {
    let chunks = chunks(proc);
    progress.store(0, Ordering::Relaxed);
    let total = chunks.len().max(1) as u64;
    let done = AtomicU64::new(0);
    let tick = || {
        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
        progress.store(d * 1000 / total, Ordering::Relaxed);
    };

    if q.cmp == Cmp::Unknown {
        let blocks = chunks
            .par_iter()
            .filter_map(|&(s, e)| {
                let mut buf = vec![0u8; (e - s) as usize];
                let ok = proc.read(s, &mut buf).is_ok();
                tick();
                ok.then_some((s, buf))
            })
            .collect();
        return Results::Snapshot { blocks };
    }

    let size = q.ty.size();
    let st = step(q.ty);
    let mut hits: Vec<Hit> = chunks
        .par_iter()
        .flat_map_iter(|&(s, e)| {
            let mut buf = vec![0u8; (e - s) as usize];
            let mut found = Vec::new();
            if proc.read(s, &mut buf).is_ok() {
                let mut i = 0;
                while i + size <= buf.len() {
                    let v = q.ty.decode(&buf[i..]);
                    if q.test(v, 0.0) {
                        let mut prev = [0u8; 8];
                        prev[..size].copy_from_slice(&buf[i..i + size]);
                        found.push(Hit { addr: s + i as u64, prev });
                    }
                    i += st;
                }
            }
            tick();
            found
        })
        .collect();
    hits.sort_unstable_by_key(|h| h.addr);
    Results::Hits(hits)
}

pub fn next_scan(proc: &Process, q: &Query, prev: &Results, progress: &AtomicU64) -> Results {
    let size = q.ty.size();
    progress.store(0, Ordering::Relaxed);
    let done = AtomicU64::new(0);

    match prev {
        Results::Snapshot { blocks } => {
            let st = step(q.ty);
            let total = blocks.len().max(1) as u64;
            let mut hits: Vec<Hit> = blocks
                .par_iter()
                .flat_map_iter(|(s, old)| {
                    let mut cur = vec![0u8; old.len()];
                    let mut found = Vec::new();
                    if proc.read(*s, &mut cur).is_ok() {
                        let mut i = 0;
                        while i + size <= cur.len() {
                            if q.test(q.ty.decode(&cur[i..]), q.ty.decode(&old[i..])) {
                                let mut p = [0u8; 8];
                                p[..size].copy_from_slice(&cur[i..i + size]);
                                found.push(Hit { addr: s + i as u64, prev: p });
                            }
                            i += st;
                        }
                    }
                    let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                    progress.store(d * 1000 / total, Ordering::Relaxed);
                    found
                })
                .collect();
            hits.sort_unstable_by_key(|h| h.addr);
            Results::Hits(hits)
        }
        Results::Hits(old) => {
            // Group nearby addresses into windows so millions of hits cost
            // thousands of syscalls, not millions.
            const WIN: u64 = 64 << 10;
            let mut groups: Vec<&[Hit]> = Vec::new();
            let mut start = 0;
            for i in 1..=old.len() {
                if i == old.len() || old[i].addr + size as u64 - old[start].addr > WIN {
                    groups.push(&old[start..i]);
                    start = i;
                }
            }
            let total = groups.len().max(1) as u64;
            let hits = groups
                .par_iter()
                .flat_map_iter(|g| {
                    let base = g[0].addr;
                    let len = (g[g.len() - 1].addr - base) as usize + size;
                    let mut buf = vec![0u8; len];
                    let mut found = Vec::new();
                    let whole = proc.read(base, &mut buf).is_ok();
                    for h in g.iter() {
                        let off = (h.addr - base) as usize;
                        let mut tmp = [0u8; 8];
                        let cur: &[u8] = if whole {
                            &buf[off..off + size]
                        } else if proc.read(h.addr, &mut tmp[..size]).is_ok() {
                            &tmp[..size]
                        } else {
                            continue;
                        };
                        if q.test(q.ty.decode(cur), q.ty.decode(&h.prev)) {
                            let mut p = [0u8; 8];
                            p[..size].copy_from_slice(cur);
                            found.push(Hit { addr: h.addr, prev: p });
                        }
                    }
                    let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                    progress.store(d * 1000 / total, Ordering::Relaxed);
                    found
                })
                .collect();
            Results::Hits(hits)
        }
    }
}
