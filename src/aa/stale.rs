//! Stale-table guard: is this script written for the game version that's
//! running? Downloaded tables often outlive game updates. When the code
//! pattern still matches but the game's data layout moved, a script writes
//! to the wrong fields (and can crash the game later). Three checks:
//!
//! 1. Dates: the script header's `Date:` vs. when the game exe was updated.
//! 2. Original code: CE's template records the instruction at each
//!    injection point ("INJECTING HERE"); if the game's instruction there has
//!    different bytes (e.g. `[rcx+920]` became `[rcx+8F0]`), the layout moved.
//! 3. Field names (Unreal games): authors comment their offsets
//!    (`movsd xmm1,[r14+A90] // max Hunger`). The game's reflection data says
//!    where `MaxHunger` really is; a mismatch is reported precisely.

use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub enum Level {
    /// Probably wrong for this game version: ask before enabling.
    Warn,
    /// Worth knowing, not alarming.
    Info,
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub level: Level,
    pub text: String,
}

fn warn(text: String) -> Finding {
    Finding { level: Level::Warn, text }
}

// ------------------------------------------------------------------ header

#[derive(Debug, Default, PartialEq)]
pub struct Header {
    pub game: Option<String>,
    pub version: Option<String>,
    pub date: Option<String>,
}

/// CE template header: `{ Game : X  Version: Y  Date : 2025-05-17  Author : Z }`.
pub fn header(src: &str) -> Header {
    let mut h = Header::default();
    for line in src.lines().take(40) {
        let Some((k, v)) = line.split_once(':') else { continue };
        let k = k.trim().trim_start_matches('{').trim().to_ascii_lowercase();
        let v = v.trim().trim_end_matches('}').trim();
        if v.is_empty() {
            continue;
        }
        match k.as_str() {
            "game" if h.game.is_none() => h.game = Some(v.to_string()),
            "version" if h.version.is_none() => h.version = Some(v.to_string()),
            "date" if h.date.is_none() => h.date = Some(v.to_string()),
            _ => {}
        }
    }
    h
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Parse "2025-05-17", "2025/05/17" or "17.05.2025" into days since epoch.
pub fn parse_date(s: &str) -> Option<i64> {
    let nums: Vec<i64> = s.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect();
    let (y, m, d) = match nums.as_slice() {
        [y, m, d, ..] if *y > 1900 => (*y, *m, *d),
        [d, m, y, ..] if *y > 1900 && s.contains('.') => (*y, *m, *d),
        _ => return None,
    };
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| days_from_civil(y, m, d))
}

pub fn fmt_days(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Check 1: game exe modified after the script's date.
/// `verified`: the script asserted the game's original bytes and they matched,
/// so the author's own check passed — then this is only informational.
pub fn check_dates(h: &Header, exe_days: Option<i64>, verified: bool) -> Option<Finding> {
    let made = parse_date(h.date.as_deref()?)?;
    let exe = exe_days?;
    (exe > made + 1).then(|| {
        if verified {
            return Finding {
                level: Level::Info,
                text: format!("The game was updated ({}) after this script was written ({}), but the script verifies the game's original code with assert() and it still matches.", fmt_days(exe), fmt_days(made)),
            };
        }
        warn(format!(
            "The game was updated on {} — after this script was written ({}{}). Scripts made for an older version can write to the wrong places.",
            fmt_days(exe),
            fmt_days(made),
            h.version.as_ref().map(|v| format!(", for version {v}")).unwrap_or_default()
        ))
    })
}

// ------------------------------------------------------------------ original code notes

#[derive(Debug, Clone, PartialEq)]
pub struct InjectNote {
    pub location: String,
    pub bytes: Vec<u8>,
    pub text: String,
}

/// The "INJECTING HERE" lines of CE's ORIGINAL CODE comment blocks:
/// `Module.Func+364: 48 8B 88 50 03 00 00  - mov rcx,[rax+00000350]`.
pub fn inject_notes(src: &str) -> Vec<InjectNote> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in src.lines() {
        if line.contains("INJECTING HERE") {
            inside = true;
            continue;
        }
        if line.contains("DONE INJECTING") {
            inside = false;
            continue;
        }
        if !inside {
            continue;
        }
        let Some((left, text)) = line.split_once(" - ") else { continue };
        let Some(k) = left.rfind(": ") else { continue };
        let bytes: Option<Vec<u8>> = left[k + 2..].split_whitespace().map(|b| u8::from_str_radix(b, 16).ok()).collect();
        if let Some(bytes) = bytes.filter(|b| !b.is_empty()) {
            out.push(InjectNote { location: left[..k].trim().to_string(), bytes, text: text.trim().to_string() });
        }
    }
    out
}

/// Check 2: for each patch (address, original game bytes), find the
/// author's recorded instruction that is the *same instruction with the same
/// registers* — if only its displacement differs, the data layout moved.
pub fn check_code(notes: &[InjectNote], originals: &[(u64, Vec<u8>)], bits: u32) -> Vec<Finding> {
    use iced_x86::{Decoder, DecoderOptions, Instruction, OpKind};
    let first = |b: &[u8], ip: u64| -> Option<Instruction> {
        let mut d = Decoder::with_ip(bits, b, ip, DecoderOptions::NONE);
        let i = d.decode();
        (!i.is_invalid()).then_some(i)
    };
    let regs = |i: &Instruction| -> Vec<iced_x86::Register> {
        (0..i.op_count()).filter(|&k| i.op_kind(k) == OpKind::Register).map(|k| i.op_register(k)).collect()
    };
    let mut out = Vec::new();
    for n in notes {
        if originals.iter().any(|(_, o)| o.starts_with(&n.bytes)) {
            continue; // identical to what the author saw
        }
        let Some(theirs) = first(&n.bytes, 0) else { continue };
        if theirs.memory_base() == iced_x86::Register::None {
            continue;
        }
        for (a, o) in originals {
            let Some(ours) = first(o, *a) else { continue };
            if ours.code() == theirs.code()
                && regs(&ours) == regs(&theirs)
                && ours.memory_base() == theirs.memory_base()
                && ours.memory_index() == theirs.memory_index()
                && ours.memory_displacement64() != theirs.memory_displacement64()
            {
                let ours_txt = super::live::disasm(&o[..ours.len()], *a, bits);
                out.push(warn(format!(
                    "At {}, the script's author had `{}` but your game has `{ours_txt}`: the same instruction with a different offset. The game's data layout changed, so this script's offsets are probably wrong.",
                    n.location, n.text
                )));
                break;
            }
        }
    }
    out
}

// ------------------------------------------------------------------ field-name notes

#[derive(Debug, Clone, PartialEq)]
pub struct FieldNote {
    pub line: usize,
    pub offset: u64,
    pub comment: String,
    pub code: String,
}

/// Instruction lines with `[reg+HEX]` and a `// comment` naming the field.
pub fn field_notes(src: &str) -> Vec<FieldNote> {
    let mut out = Vec::new();
    let mut in_block = false;
    for (i, raw) in src.lines().enumerate() {
        let t = raw.trim();
        // Skip { ... } comment blocks (ORIGINAL CODE dumps, headers).
        if t.starts_with('{') && !t.starts_with("{$") && !t.contains('}') {
            in_block = true;
            continue;
        }
        if in_block {
            if t.contains('}') {
                in_block = false;
            }
            continue;
        }
        let Some((code, comment)) = t.split_once("//") else { continue };
        let comment = comment.trim();
        if comment.is_empty() {
            continue;
        }
        let (Some(a), Some(b)) = (code.find('['), code.find(']')) else { continue };
        let inner = &code[a + 1..b.max(a + 1)];
        let Some((reg, off)) = inner.split_once('+') else { continue };
        if !super::check::is_register(reg.trim()) {
            continue;
        }
        let Ok(offset) = u64::from_str_radix(off.trim(), 16) else { continue };
        if offset < 0x10 {
            continue;
        }
        out.push(FieldNote { line: i + 1, offset, comment: comment.to_string(), code: code.trim().to_string() });
    }
    out
}

/// Lowercase alphanumerics only ("max Hunger" → "maxhunger").
pub fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// Every reflected property in the game: normalized name → (struct, name, offset, size).
#[derive(Default)]
pub struct FieldIndex {
    by_name: HashMap<String, Vec<(String, String, u64, u64)>>,
}

impl FieldIndex {
    pub fn insert(&mut self, owner: &str, name: &str, offset: u64, size: u64) {
        self.by_name.entry(norm(name)).or_default().push((owner.to_string(), name.to_string(), offset, size));
    }

    pub fn len(&self) -> usize {
        self.by_name.values().map(Vec::len).sum()
    }

    /// Build from the running game's Unreal reflection data.
    pub fn from_unreal(ue: &crate::ue::Ue) -> Self {
        let mut ix = FieldIndex::default();
        for i in 0..ue.num_objects() {
            let Some(o) = ue.object(i) else { continue };
            let k = ue.class_name(o);
            if !(k == "Class" || k == "ScriptStruct" || k.ends_with("GeneratedClass")) {
                continue;
            }
            let owner = ue.obj_name(o).unwrap_or_default();
            for p in ue.own_props(o) {
                ix.insert(&owner, &p.name, p.offset, p.elem_size as u64 * p.array_dim.max(1) as u64);
            }
        }
        ix
    }
}

/// Check 3: does the field the author named live at the offset they used?
pub fn check_fields(notes: &[FieldNote], ix: &FieldIndex) -> Vec<Finding> {
    let mut out = Vec::new();
    for n in notes {
        let first = n.comment.split_whitespace().next().unwrap_or("");
        // "CurrentInventory.ArrayNum": a member inside CurrentInventory — accept
        // any offset within that field's bytes.
        let dotted = first.split('.').count() > 1;
        let outer = norm(first.split('.').next().unwrap_or(""));
        let mut cands = vec![norm(&n.comment), norm(first), outer.clone()];
        cands.retain(|c| c.len() >= 4);
        cands.dedup();
        let mut mismatch: Option<(String, Vec<(String, String, u64, u64)>)> = None;
        let mut ok = false;
        for c in &cands {
            let Some(hits) = ix.by_name.get(c) else { continue };
            let mut offs: Vec<u64> = hits.iter().map(|h| h.2).collect();
            offs.sort();
            offs.dedup();
            if offs.len() > 8 {
                continue; // too generic a name to judge
            }
            let inside = |h: &(String, String, u64, u64)| dotted && *c == outer && n.offset > h.2 && n.offset < h.2 + h.3;
            if hits.iter().any(|h| h.2 == n.offset || inside(h)) {
                ok = true;
                break;
            }
            mismatch.get_or_insert((c.clone(), hits.clone()));
        }
        if ok {
            continue;
        }
        if let Some((_, hits)) = mismatch {
            let real: Vec<String> = hits.iter().take(3).map(|(owner, name, off, _)| format!("{name} is at +{off:X} ({owner})")).collect();
            out.push(warn(format!("Line {}: `{}` uses +{:X} for \"{}\", but in this game {}.", n.line, n.code, n.offset, n.comment, real.join("; "))));
        }
    }
    out
}

/// Exe modification time in days since the epoch.
pub fn file_days(path: &std::path::Path) -> Option<i64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(secs / 86400)
}
