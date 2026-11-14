//! Cheat Engine Auto Assembler (AA) scripts.
//!
//! - this file: preprocessing (comments, `{$lua}` blocks, `define`) and
//!   parsing each line into a statement
//! - `lua`: the small Lua subset tables embed (`writeByte("flag",1)` etc.)
//! - `check`: per-script support report for a whole table (`--aa-check`)
//!
//! Assembling and injecting come in later steps; this only understands
//! the text.

pub mod asm;
pub mod check;
pub mod live;
pub mod lua;
pub mod offline;
pub mod pe;
pub mod stale;
pub mod symbols;

use std::collections::HashMap;

/// One parsed AA statement.
#[derive(Clone, Debug, PartialEq)]
pub enum Stmt {
    /// `name:` or `"Module.Func"+87:` — sets the current address / defines a label.
    LabelDef(String),
    /// `name(arg, arg, ...)`; name lowercased.
    Directive { name: String, args: Vec<String> },
    /// `db` / `dw` / `dd` / `dq` with their items (width in bytes).
    Data { width: u8, items: Vec<String> },
    /// `nop` or `nop 3` (count is a hex expression, empty = 1).
    Nop(String),
    /// An x86 instruction: lowercased mnemonic (with prefixes like `lock`) and operand text.
    Instr { mnemonic: String, operands: String },
    /// A `{$lua}` … `{$asm}` block: source and parse result.
    Lua { src: String, parsed: Result<Vec<lua::Stmt>, String> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// 1-based line number in the script text.
    pub no: usize,
    pub stmt: Stmt,
}

#[derive(Clone, Debug, Default)]
pub struct Script {
    pub enable: Vec<Line>,
    pub disable: Vec<Line>,
    /// False for scripts without [ENABLE]/[DISABLE] (everything is in `enable`; can't be disabled).
    pub has_sections: bool,
    /// Lines we couldn't parse, and unsupported preprocessor blocks.
    pub errors: Vec<(usize, String)>,
}

const LUA_MARK: char = '\u{1}';

/// Remove comments, pull out `{$lua}` blocks (replaced by a marker that
/// keeps line numbers intact) and note unsupported `{$...}` blocks.
fn preprocess(src: &str) -> (String, Vec<String>, Vec<(usize, String)>) {
    let mut out = String::with_capacity(src.len());
    let mut luas = Vec::new();
    let mut errors = Vec::new();
    let b = src.as_bytes();
    let lower = src.to_ascii_lowercase();
    let mut i = 0;
    let mut line = 1;
    let starts = |i: usize, pat: &str| lower[i..].starts_with(pat);
    while i < b.len() {
        let c = b[i];
        if c == b'{' && starts(i, "{$lua}") {
            let body_start = i + 6;
            let end = lower[body_start..].find("{$asm}").map(|e| body_start + e);
            let body = &src[body_start..end.unwrap_or(src.len())];
            out.push(LUA_MARK);
            out.push_str(&luas.len().to_string());
            out.push(LUA_MARK);
            let nl = body.matches('\n').count();
            luas.push(body.to_string());
            for _ in 0..nl {
                out.push('\n');
            }
            line += nl;
            i = end.map(|e| e + 6).unwrap_or(src.len());
            continue;
        }
        if c == b'{' && starts(i, "{$") {
            let end = src[i..].find('}').map(|e| i + e + 1).unwrap_or(src.len());
            let tag = src[i..end].to_ascii_lowercase();
            if tag.starts_with("{$c") {
                // {$c} / {$ccode}: C code compiled by CE's tcc — skip to the closing {$asm}.
                let close = lower[end..].find("{$asm}").map(|e| end + e + 6).unwrap_or(src.len());
                errors.push((line, "C code blocks ({$c}) aren't supported".into()));
                let nl = src[i..close].matches('\n').count();
                for _ in 0..nl {
                    out.push('\n');
                }
                line += nl;
                i = close;
                continue;
            }
            // {$asm}, {$strict}, {$try}… — harmless markers here.
            i = end;
            continue;
        }
        if c == b'{' {
            // Block comment; keep its newlines so line numbers stay right.
            let end = src[i..].find('}').map(|e| i + e + 1).unwrap_or(src.len());
            let nl = src[i..end].matches('\n').count();
            for _ in 0..nl {
                out.push('\n');
            }
            line += nl;
            i = end;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'\'' || c == b'"' {
            let end = src[i + 1..].find(c as char).map(|e| i + 1 + e + 1).unwrap_or(src.len());
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        if c == b'\n' {
            line += 1;
        }
        // Copy one UTF-8 character.
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, luas, errors)
}

/// Split at top-level commas (outside quotes, (), []).
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut cur = String::new();
    for ch in s.chars() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
                continue;
            }
            None => {}
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                cur.push(ch);
            }
            '(' | '[' => {
                depth += 1;
                cur.push(ch);
            }
            ')' | ']' => {
                depth -= 1;
                cur.push(ch);
            }
            ',' if depth == 0 => out.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() || !out.is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// Data items: separated by commas and/or spaces, quotes kept whole.
fn split_items(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        if let Some(q) = quote {
            cur.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                cur.push(ch);
            }
            ',' | ' ' | '\t' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

/// Replace whole-word `define`d names (case-insensitive), outside quotes.
fn substitute(line: &str, defines: &HashMap<String, String>) -> String {
    if defines.is_empty() {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' {
            let start = i;
            i += 1;
            while i < chars.len() && chars[i] != c {
                i += 1;
            }
            i = (i + 1).min(chars.len());
            out.extend(&chars[start..i]);
            continue;
        }
        let prev_word = i > 0 && (chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_');
        if is_ident_start(c) && !prev_word {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            match defines.get(&word.to_ascii_lowercase()) {
                Some(v) => out.push_str(v),
                None => out.push_str(&word),
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Every x86 mnemonic iced-x86 knows, lowercased (plus CE's `retn`).
pub fn mnemonics() -> &'static std::collections::HashSet<String> {
    static M: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    M.get_or_init(|| iced_x86::Mnemonic::values().map(|m| format!("{m:?}").to_ascii_lowercase()).chain(["retn".to_string()]).collect())
}

/// Parse one comment-free, non-empty line.
pub fn parse_line(l: &str) -> Result<Stmt, String> {
    let l = l.trim();
    // Label / address line: a single token ending in ':' (spaces only inside quotes).
    if let Some(head) = l.strip_suffix(':') {
        let mut in_q = None;
        let single = head.chars().all(|c| {
            match in_q {
                Some(q) if c == q => in_q = None,
                Some(_) => {}
                None if c == '"' || c == '\'' => in_q = Some(c),
                None if c.is_whitespace() => return false,
                None => {}
            }
            true
        });
        if single && !head.is_empty() {
            return Ok(Stmt::LabelDef(head.to_string()));
        }
    }
    // Directive: identifier immediately (or after spaces) followed by '('.
    let ident_len = l.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(l.len());
    if ident_len > 0 && is_ident_start(l.chars().next().unwrap()) {
        let rest = l[ident_len..].trim_start();
        let name = l[..ident_len].to_ascii_lowercase();
        // `dq (double)1` and `push (float)1` are data/instructions, not directive calls.
        let not_directive = matches!(name.as_str(), "db" | "dw" | "dd" | "dq") || (rest.len() < l.len() - ident_len && mnemonics().contains(&name));
        if rest.starts_with('(') && !not_directive {
            // Find the matching ')'.
            let mut depth = 0;
            let mut quote = None;
            let mut close = None;
            for (k, ch) in rest.char_indices() {
                if let Some(q) = quote {
                    if ch == q {
                        quote = None;
                    }
                    continue;
                }
                match ch {
                    '"' | '\'' => quote = Some(ch),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(k);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let close = close.ok_or_else(|| format!("missing ')' in {l}"))?;
            return Ok(Stmt::Directive { name, args: split_args(&rest[1..close]) });
        }
    }
    let (first, rest) = match l.find(char::is_whitespace) {
        Some(k) => (&l[..k], l[k..].trim()),
        None => (l, ""),
    };
    let m = first.to_ascii_lowercase();
    let width = match m.as_str() {
        "db" => Some(1),
        "dw" => Some(2),
        "dd" => Some(4),
        "dq" => Some(8),
        _ => None,
    };
    if let Some(width) = width {
        if rest.is_empty() {
            return Err(format!("'{first}' without data"));
        }
        return Ok(Stmt::Data { width, items: split_items(rest) });
    }
    if m == "nop" {
        return Ok(Stmt::Nop(rest.to_string()));
    }
    // Keep prefixes with the mnemonic: "lock xadd", "rep movsb".
    if matches!(m.as_str(), "lock" | "rep" | "repe" | "repz" | "repne" | "repnz") && !rest.is_empty() {
        let (m2, r2) = match rest.find(char::is_whitespace) {
            Some(k) => (&rest[..k], rest[k..].trim()),
            None => (rest, ""),
        };
        return Ok(Stmt::Instr { mnemonic: format!("{m} {}", m2.to_ascii_lowercase()), operands: r2.to_string() });
    }
    if !first.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!("can't parse '{l}'"));
    }
    Ok(Stmt::Instr { mnemonic: m, operands: rest.to_string() })
}

/// Parse a whole AA script.
pub fn parse(src: &str) -> Script {
    let (text, luas, mut errors) = preprocess(src);
    let mut script = Script::default();
    #[derive(PartialEq)]
    enum Sec {
        Common,
        Enable,
        Disable,
    }
    let mut sec = Sec::Common;
    let mut common: Vec<Line> = Vec::new();
    let mut common_defines: HashMap<String, String> = HashMap::new();
    let mut defines: HashMap<String, String> = HashMap::new();

    for (idx, raw) in text.lines().enumerate() {
        let no = idx + 1;
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        match t.to_ascii_uppercase().as_str() {
            "[ENABLE]" => {
                if sec == Sec::Common {
                    common_defines = defines.clone();
                }
                sec = Sec::Enable;
                script.has_sections = true;
                defines = common_defines.clone();
                continue;
            }
            "[DISABLE]" => {
                if sec == Sec::Common {
                    common_defines = defines.clone();
                }
                sec = Sec::Disable;
                script.has_sections = true;
                defines = common_defines.clone();
                continue;
            }
            _ => {}
        }
        // Split out Lua markers; text around them is parsed as AA.
        let mut stmts = Vec::new();
        let mut rest = t;
        while let Some(a) = rest.find(LUA_MARK) {
            let before = rest[..a].trim();
            let after = &rest[a + 1..];
            let b = after.find(LUA_MARK).unwrap_or(after.len());
            if !before.is_empty() {
                stmts.push(Err(before.to_string()));
            }
            if let Ok(n) = after[..b].parse::<usize>() {
                let src = luas[n].clone();
                let parsed = lua::parse(&src);
                stmts.push(Ok(Stmt::Lua { src, parsed }));
            }
            rest = after.get(b + 1..).unwrap_or("");
        }
        if !rest.trim().is_empty() {
            stmts.push(Err(rest.trim().to_string()));
        }
        for s in stmts {
            let stmt = match s {
                Ok(lua) => lua,
                Err(aa) => match parse_line(&substitute(&aa, &defines)) {
                    Ok(st) => st,
                    Err(e) => {
                        errors.push((no, e));
                        continue;
                    }
                },
            };
            if let Stmt::Directive { name, args } = &stmt {
                if name == "define" && args.len() >= 2 {
                    defines.insert(args[0].to_ascii_lowercase(), args[1].clone());
                }
            }
            let line = Line { no, stmt };
            match sec {
                Sec::Common => common.push(line),
                Sec::Enable => script.enable.push(line),
                Sec::Disable => script.disable.push(line),
            }
        }
    }
    // Statements before [ENABLE] run in both sections (CE semantics).
    if script.has_sections {
        let mut e = common.clone();
        e.append(&mut script.enable);
        script.enable = e;
        let mut d = common;
        d.append(&mut script.disable);
        script.disable = d;
    } else {
        script.enable = common;
    }
    errors.sort();
    script.errors = errors;
    script
}

/// AOB pattern bytes: `Some(b)` must match, `None` is a wildcard.
/// Accepts "4C 8B ?? 33", "4C8B??33", `*`/`x` wildcards; a half wildcard
/// like "4?" is treated as a full wildcard.
pub fn parse_aob(s: &str) -> Result<Vec<Option<u8>>, String> {
    let s = s.trim().trim_matches('"');
    let tokens: Vec<String> = if s.contains(char::is_whitespace) {
        s.split_whitespace().map(str::to_string).collect()
    } else {
        s.as_bytes().chunks(2).map(|c| String::from_utf8_lossy(c).into_owned()).collect()
    };
    tokens
        .iter()
        .map(|t| {
            if t.chars().any(|c| matches!(c, '?' | '*' | 'x' | 'X')) {
                Ok(None)
            } else {
                u8::from_str_radix(t, 16).map(Some).map_err(|_| format!("bad AOB byte '{t}'"))
            }
        })
        .collect::<Result<Vec<_>, _>>()
        .and_then(|v| if v.is_empty() { Err("empty AOB pattern".into()) } else { Ok(v) })
}
