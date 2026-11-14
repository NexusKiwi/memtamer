//! `--aa-check`: what memtamer can and can't do with a table's scripts.
//!
//! Pure text analysis (no game needed): parses every Auto Assembler entry,
//! then lists unsupported directives/instructions/Lua, which symbols a
//! script needs from other scripts, and which need the game's debug
//! symbols (PDB) to resolve `Module.Class::Function` names.

use super::{Stmt, lua, mnemonics, parse, parse_aob};
use crate::ct::{CtEntry, Kind};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Debug, Default)]
pub struct Report {
    pub desc: String,
    pub id: Option<u32>,
    /// Things memtamer can't do (the script won't run).
    pub problems: Vec<String>,
    /// Resolved at run time; listed so the user knows what's involved.
    pub needs: BTreeSet<String>,
    /// Scripts that must be enabled first (they register symbols this one uses).
    pub deps: BTreeSet<String>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Directives memtamer will support (assembler steps 2–4).
const DIRECTIVES: &[&str] = &[
    "aobscan", "aobscanmodule", "aobscanregion", "aobscanfunction", "alloc", "globalalloc", "dealloc", "label", "registersymbol",
    "unregistersymbol", "define", "assert", "readmem", "fullaccess",
];

/// Lua functions/methods memtamer's Lua subset provides.
const LUA_CALLS: &[&str] = &[
    "writeByte", "writeBytes", "writeSmallInteger", "writeInteger", "writeQword", "writeFloat", "writeDouble", "readByte",
    "readSmallInteger", "readInteger", "readQword", "readFloat", "readDouble", "readPointer", "getAddress", "getAddressSafe", "error",
    "print", "showMessage", "getAddressList", ".getMemoryRecordByID", ".getMemoryRecordByDescription",
];

const KEYWORDS: &[&str] = &[
    "byte", "word", "dword", "qword", "tword", "xmmword", "ymmword", "zmmword", "ptr", "far", "short", "near", "float", "double", "int",
];

pub fn is_register(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    const FIXED: &[&str] = &[
        "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rsp", "rbp", "eax", "ebx", "ecx", "edx", "esi", "edi", "esp", "ebp", "ax", "bx", "cx", "dx",
        "si", "di", "sp", "bp", "al", "bl", "cl", "dl", "ah", "bh", "ch", "dh", "sil", "dil", "spl", "bpl", "rip", "eip", "cs", "ds", "es", "fs",
        "gs", "ss", "st",
    ];
    if FIXED.contains(&s.as_str()) {
        return true;
    }
    // r8..r15 with optional d/w/b/l suffix
    if let Some(rest) = s.strip_prefix('r') {
        let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let suf = &rest[num.len()..];
        if let Ok(n) = num.parse::<u32>() {
            return (8..=15).contains(&n) && ["", "d", "w", "b", "l"].contains(&suf);
        }
    }
    for p in ["xmm", "ymm", "zmm", "mm", "st", "cr", "dr", "k"] {
        if let Some(n) = s.strip_prefix(p) {
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

/// A number as CE writes them: hex by default, `$hex`, `0xhex`, `#decimal`, floats.
pub fn is_number(s: &str) -> bool {
    let t = s.trim_start_matches(['$', '#']);
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    !t.is_empty() && (t.chars().all(|c| c.is_ascii_hexdigit()) || (t.chars().all(|c| c.is_ascii_digit() || c == '.') && t.chars().any(|c| c.is_ascii_digit())))
}

/// Identifier-like tokens in an operand/address expression. Quoted names
/// ("Module.Func::X") come back without quotes. Module names keep their
/// dashes (AbioticFactor-Win64-Shipping.exe); `rbp-27` still splits.
pub fn idents(expr: &str) -> Vec<String> {
    let mut e = expr.to_string();
    for cast in ["(float)", "(double)", "(int)", "(byte)", "(word)", "(dword)", "(qword)"] {
        while let Some(k) = e.to_ascii_lowercase().find(cast) {
            e.replace_range(k..k + cast.len(), " ");
        }
    }
    let c: Vec<char> = e.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let word = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '@' | '$' | '#' | '?');
    while i < c.len() {
        if c[i] == '"' || c[i] == '\'' {
            let q = c[i];
            let s = i + 1;
            i += 1;
            while i < c.len() && c[i] != q {
                i += 1;
            }
            out.push(c[s..i.min(c.len())].iter().collect());
            i += 1;
        } else if word(c[i]) {
            let s = i;
            while i < c.len() && (word(c[i]) || (c[i] == '-' && i > s && c.get(i + 1).is_some_and(|n| n.is_ascii_alphabetic()))) {
                i += 1;
            }
            out.push(c[s..i].iter().collect());
        } else {
            i += 1;
        }
    }
    out
}

#[derive(Debug, PartialEq)]
enum Ref {
    Module,
    DebugSymbol,
    Name,
}

fn classify(tok: &str) -> Option<Ref> {
    let l = tok.to_ascii_lowercase();
    if is_number(&l) || is_register(&l) || KEYWORDS.contains(&l.as_str()) {
        return None;
    }
    if l.ends_with(".exe") || l.ends_with(".dll") {
        return Some(Ref::Module);
    }
    if l.contains('.') || l.contains("::") {
        return Some(Ref::DebugSymbol);
    }
    Some(Ref::Name)
}

/// Analyze every script entry in a table.
pub fn analyze(entries: &[CtEntry]) -> Vec<Report> {
    let scripts: Vec<(&CtEntry, super::Script)> =
        entries.iter().filter(|e| matches!(e.kind, Kind::Script)).map(|e| (e, parse(e.script.as_deref().unwrap_or("")))).collect();

    // Who registers what (table-wide), for dependencies between scripts.
    let mut provider: HashMap<String, String> = HashMap::new();
    for (e, s) in &scripts {
        for l in &s.enable {
            if let Stmt::Directive { name, args } = &l.stmt {
                if name == "registersymbol" {
                    for a in args {
                        provider.entry(a.to_ascii_lowercase()).or_insert_with(|| e.desc.clone());
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for (e, s) in &scripts {
        let mut r = Report { desc: e.desc.clone(), id: e.id, ..Default::default() };
        for (no, msg) in &s.errors {
            r.problems.push(format!("line {no}: {msg}"));
        }
        if !s.has_sections {
            r.needs.insert("no [ENABLE]/[DISABLE] sections (runs once, can't be turned off)".into());
        }
        // Names this script defines itself.
        let mut defined: HashSet<String> = HashSet::new();
        let mut refs: Vec<(usize, String)> = Vec::new();
        for l in s.enable.iter().chain(&s.disable) {
            match &l.stmt {
                Stmt::Directive { name, args } => {
                    let n = name.as_str();
                    let need = |k: usize, r: &mut Report| {
                        if args.len() < k {
                            r.problems.push(format!("line {}: {n} needs {k} arguments", l.no));
                            false
                        } else {
                            true
                        }
                    };
                    if !DIRECTIVES.contains(&n) {
                        r.problems.push(format!("line {}: {n}() isn't supported", l.no));
                        continue;
                    }
                    match n {
                        "aobscanmodule" | "aobscan" | "aobscanregion" | "aobscanfunction" => {
                            let k = match n {
                                "aobscan" => 2,
                                "aobscanregion" => 4,
                                _ => 3,
                            };
                            if !need(k, &mut r) {
                                continue;
                            }
                            defined.insert(args[0].to_ascii_lowercase());
                            if let Err(m) = parse_aob(&args[k - 1]) {
                                r.problems.push(format!("line {}: {m}", l.no));
                            }
                            match n {
                                "aobscanfunction" => {
                                    r.needs.insert(format!("debug symbols: {}", args[1].trim_matches('"')));
                                }
                                "aobscanregion" => {
                                    refs.push((l.no, args[1].clone()));
                                    refs.push((l.no, args[2].clone()));
                                }
                                _ => {}
                            }
                        }
                        "alloc" | "globalalloc" => {
                            if !need(2, &mut r) {
                                continue;
                            }
                            defined.insert(args[0].to_ascii_lowercase());
                            if let Some(near) = args.get(2) {
                                refs.push((l.no, near.clone()));
                            }
                        }
                        "label" | "define" => {
                            let names = if n == "define" { &args[..1.min(args.len())] } else { &args[..] };
                            defined.extend(names.iter().map(|a| a.to_ascii_lowercase()));
                        }
                        "assert" => {
                            if need(2, &mut r) {
                                refs.push((l.no, args[0].clone()));
                                if let Err(m) = parse_aob(&args[1]) {
                                    r.problems.push(format!("line {}: {m}", l.no));
                                }
                            }
                        }
                        "readmem" | "fullaccess" => {
                            if need(2, &mut r) {
                                refs.push((l.no, args[0].clone()));
                            }
                        }
                        _ => {} // registersymbol, unregistersymbol, dealloc
                    }
                }
                Stmt::LabelDef(x) => refs.push((l.no, x.clone())),
                Stmt::Data { items, .. } => {
                    for it in items {
                        if !(it.starts_with('\'') || it.starts_with('"') || it.contains('?')) {
                            refs.push((l.no, it.clone()));
                        }
                    }
                }
                Stmt::Nop(_) => {}
                Stmt::Instr { mnemonic, operands } => {
                    let base = mnemonic.rsplit(' ').next().unwrap_or(mnemonic);
                    if !mnemonics().contains(base) {
                        r.problems.push(format!("line {}: unknown instruction '{mnemonic}'", l.no));
                    }
                    refs.push((l.no, operands.clone()));
                }
                Stmt::Lua { parsed, .. } => match parsed {
                    Err(m) => r.problems.push(format!("line {}: Lua: {m}", l.no)),
                    Ok(stmts) => {
                        let u = lua::uses(stmts);
                        for c in u.calls {
                            if !LUA_CALLS.contains(&c.as_str()) {
                                r.problems.push(format!("line {}: Lua function {} isn't supported", l.no, c.trim_start_matches('.')));
                            }
                        }
                        for sym in u.symbols {
                            refs.push((l.no, format!("\"{sym}\"")));
                        }
                    }
                },
            }
        }
        for (_no, expr) in refs {
            for tok in idents(&expr) {
                let low = tok.to_ascii_lowercase();
                if defined.contains(&low) {
                    continue;
                }
                match classify(&tok) {
                    None => {}
                    Some(Ref::Module) => {
                        r.needs.insert(format!("module: {tok}"));
                    }
                    Some(Ref::DebugSymbol) => {
                        r.needs.insert(format!("debug symbols: {tok}"));
                    }
                    Some(Ref::Name) => match provider.get(&low) {
                        Some(p) if *p != e.desc => {
                            r.deps.insert(p.clone());
                        }
                        Some(_) => {}
                        None => {
                            r.needs.insert(format!("symbol from outside the table: {tok}"));
                        }
                    },
                }
            }
        }
        r.problems.dedup();
        out.push(r);
    }
    out
}

/// Text report for the CLI.
pub fn render(path: &str, reports: &[Report]) -> String {
    let ok = reports.iter().filter(|r| r.ok()).count();
    let mut s = format!("{path}\n  {} scripts: {ok} supported, {} not\n", reports.len(), reports.len() - ok);
    for r in reports {
        s.push_str(&format!("\n  {} {}{}\n", if r.ok() { "✓" } else { "✗" }, r.desc, r.id.map(|i| format!("  (id {i})")).unwrap_or_default()));
        for p in &r.problems {
            s.push_str(&format!("      ✗ {p}\n"));
        }
        if !r.deps.is_empty() {
            s.push_str(&format!("      ↳ enable first: {}\n", r.deps.iter().cloned().collect::<Vec<_>>().join(", ")));
        }
        for n in &r.needs {
            s.push_str(&format!("      · {n}\n"));
        }
    }
    s
}
