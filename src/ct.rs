//! Cheat Engine .CT table loading and address-expression evaluation.
//!
//! Supported: plain/pointer entries whose address is an expression like
//! `"Game.exe"+1A2B3C`, `[Game.exe+10]+8`, or a raw hex address, with offsets.
//! Not (yet) supported: Auto Assembler scripts and the symbols they register,
//! Lua, strings/AOB value types.

use crate::mem::Process;
use crate::value::ValueType;
use anyhow::{anyhow, bail, Result};

#[derive(Clone, Debug)]
pub enum Kind {
    Value(ValueType),
    Group,
    Script,
    Unsupported(String),
}

#[derive(Clone, Debug)]
pub struct CtEntry {
    pub desc: String,
    pub kind: Kind,
    pub address: String,
    /// Offsets in the order they are applied (CE stores them last-first in XML).
    pub offsets: Vec<String>,
    pub depth: usize,
    /// Original XML of entries we can't run (scripts etc.), written back
    /// verbatim on save so nothing from a downloaded table is lost.
    pub raw: Option<String>,
    pub hotkeys: Vec<CtHotkey>,
    /// memtamer extension: name-based Unreal path (CE ignores unknown tags).
    pub ue_path: Option<String>,
    /// CE's entry ID (scripts look entries up with getMemoryRecordByID).
    pub id: Option<u32>,
    /// Auto Assembler source of script entries.
    pub script: Option<String>,
}

/// A Cheat Engine hotkey: action name, Windows virtual-key codes, optional values.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CtHotkey {
    pub action: String,
    pub keys: Vec<u32>,
    pub value: Option<String>,
    pub value_b: Option<String>,
}

fn parse_hotkeys(e: roxmltree::Node) -> Vec<CtHotkey> {
    let Some(hs) = child(e, "Hotkeys") else { return vec![] };
    hs.children()
        .filter(|h| h.has_tag_name("Hotkey"))
        .map(|h| CtHotkey {
            action: text_of(h, "Action"),
            keys: child(h, "Keys")
                .map(|k| k.children().filter(|c| c.has_tag_name("Key")).filter_map(|c| c.text()?.trim().parse().ok()).collect())
                .unwrap_or_default(),
            value: child(h, "Value").and_then(|v| v.text()).map(|t| t.trim().to_string()),
            value_b: child(h, "ValueB").and_then(|v| v.text()).map(|t| t.trim().to_string()),
        })
        .collect()
}

pub fn load(path: &std::path::Path) -> Result<Vec<CtEntry>> {
    let text = std::fs::read_to_string(path)?;
    parse(&text)
}

pub fn parse(text: &str) -> Result<Vec<CtEntry>> {
    let doc = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
    )?;
    let root = doc.root_element();
    if !root.has_tag_name("CheatTable") {
        bail!("not a Cheat Engine table (root is <{}>)", root.tag_name().name());
    }
    let mut out = Vec::new();
    if let Some(entries) = child(root, "CheatEntries") {
        walk(text, entries, 0, &mut out);
    }
    Ok(out)
}

fn child<'a>(n: roxmltree::Node<'a, 'a>, tag: &str) -> Option<roxmltree::Node<'a, 'a>> {
    n.children().find(|c| c.has_tag_name(tag))
}

fn text_of(n: roxmltree::Node, tag: &str) -> String {
    child(n, tag).and_then(|c| c.text()).unwrap_or("").trim().to_string()
}

fn walk(src: &str, list: roxmltree::Node, depth: usize, out: &mut Vec<CtEntry>) {
    for e in list.children().filter(|c| c.has_tag_name("CheatEntry")) {
        let desc = text_of(e, "Description").trim_matches('"').to_string();
        let vt = text_of(e, "VariableType");
        let address = text_of(e, "Address");
        let mut offsets: Vec<String> = child(e, "Offsets")
            .map(|o| {
                o.children()
                    .filter(|c| c.has_tag_name("Offset"))
                    .map(|c| c.text().unwrap_or("0").trim().to_string())
                    .collect()
            })
            .unwrap_or_default();
        offsets.reverse();

        let kind = if vt.eq_ignore_ascii_case("Auto Assembler Script") {
            Kind::Script
        } else if let Some(t) = ValueType::from_ce(&vt) {
            if address.is_empty() { Kind::Group } else { Kind::Value(t) }
        } else if address.is_empty() || text_of(e, "GroupHeader") == "1" {
            Kind::Group
        } else {
            Kind::Unsupported(vt)
        };
        let raw = matches!(kind, Kind::Script | Kind::Unsupported(_)).then(|| src[e.range()].to_string());
        let hotkeys = parse_hotkeys(e);
        let ue_path = Some(text_of(e, "memtamerUePath")).filter(|s| !s.is_empty());
        let id = text_of(e, "ID").parse().ok();
        let script = matches!(kind, Kind::Script).then(|| child(e, "AssemblerScript").and_then(|s| s.text()).unwrap_or("").to_string());
        out.push(CtEntry { desc, kind, address, offsets, depth, raw, hotkeys, ue_path, id, script });
        if let Some(kids) = child(e, "CheatEntries") {
            walk(src, kids, depth + 1, out);
        }
    }
}

/// Resolve base expression then follow the pointer chain.
pub fn resolve(proc: &Process, address: &str, offsets: &[String]) -> Result<u64> {
    let mut a = eval(proc, address)?;
    for off in offsets {
        let o = eval(proc, off)?;
        a = proc.read_ptr(a)?.wrapping_add(o);
    }
    Ok(a)
}

/// Evaluate a CE address expression: hex numbers, module names, [deref], + - *.
pub fn eval(proc: &Process, expr: &str) -> Result<u64> {
    let toks = tokenize(expr)?;
    let mut p = Parser { toks: &toks, i: 0, proc };
    let v = p.sum()?;
    if p.i != toks.len() {
        bail!("unexpected '{}' in address", expr);
    }
    Ok(v)
}

#[derive(Debug, Clone)]
enum Tok {
    Word(String),
    Op(char),
}

fn tokenize(s: &str) -> Result<Vec<Tok>> {
    let mut out = Vec::new();
    let mut cs = s.chars().peekable();
    while let Some(&c) = cs.peek() {
        match c {
            ' ' | '\t' => {
                cs.next();
            }
            '+' | '-' | '*' | '[' | ']' => {
                out.push(Tok::Op(c));
                cs.next();
            }
            '"' => {
                cs.next();
                let w: String = cs.by_ref().take_while(|&c| c != '"').collect();
                out.push(Tok::Word(w));
            }
            _ => {
                let mut w = String::new();
                while let Some(&c) = cs.peek() {
                    if c == '-' {
                        // Unquoted module names may contain '-' (Foo-Win64-Shipping.exe).
                        let rest: String = cs.clone().take_while(|c| !" \t+*[]\"".contains(*c)).collect();
                        let l = rest.to_ascii_lowercase();
                        if !(l.contains(".exe") || l.contains(".dll")) {
                            break;
                        }
                    } else if " \t+*[]\"".contains(c) {
                        break;
                    }
                    w.push(c);
                    cs.next();
                }
                out.push(Tok::Word(w));
            }
        }
    }
    Ok(out)
}

struct Parser<'a> {
    toks: &'a [Tok],
    i: usize,
    proc: &'a Process,
}

impl Parser<'_> {
    fn peek_op(&self) -> Option<char> {
        match self.toks.get(self.i) {
            Some(Tok::Op(c)) => Some(*c),
            _ => None,
        }
    }

    fn sum(&mut self) -> Result<u64> {
        let mut v = self.product()?;
        while let Some(op @ ('+' | '-')) = self.peek_op() {
            self.i += 1;
            let r = self.product()?;
            v = if op == '+' { v.wrapping_add(r) } else { v.wrapping_sub(r) };
        }
        Ok(v)
    }

    fn product(&mut self) -> Result<u64> {
        let mut v = self.atom()?;
        while self.peek_op() == Some('*') {
            self.i += 1;
            v = v.wrapping_mul(self.atom()?);
        }
        Ok(v)
    }

    fn atom(&mut self) -> Result<u64> {
        let t = self.toks.get(self.i).cloned().ok_or_else(|| anyhow!("address ends early"))?;
        self.i += 1;
        match t {
            Tok::Op('[') => {
                let inner = self.sum()?;
                if self.peek_op() != Some(']') {
                    bail!("missing ]");
                }
                self.i += 1;
                self.proc.read_ptr(inner)
            }
            Tok::Op('-') => Ok(0u64.wrapping_sub(self.atom()?)),
            Tok::Op(c) => bail!("unexpected '{c}'"),
            Tok::Word(w) => {
                let hex = w.strip_prefix("0x").or_else(|| w.strip_prefix("0X")).unwrap_or(&w);
                if let Ok(v) = u64::from_str_radix(hex, 16) {
                    return Ok(v);
                }
                if let Some(b) = self.proc.module_base(&w) {
                    return Ok(b);
                }
                if w.contains('.') {
                    bail!("module '{w}' not loaded");
                }
                bail!("symbol '{w}' comes from a script (not supported yet)")
            }
        }
    }
}

// ------------------------------------------------------------------ saving

pub enum SaveKind<'a> {
    Value { ty: ValueType, address: &'a str, offsets: &'a [String] },
    Group,
    /// Verbatim XML of an entry we loaded but can't run; includes its children.
    Raw(&'a str),
}

pub struct SaveEntry<'a> {
    pub desc: &'a str,
    pub depth: usize,
    pub kind: SaveKind<'a>,
    pub hotkeys: Vec<CtHotkey>,
    pub ue_path: Option<&'a str>,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Serialise a flat, depth-annotated list into Cheat Engine table XML.
pub fn to_xml(list: &[SaveEntry]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<CheatTable CheatEngineTableVersion=\"45\">\n  <CheatEntries>\n",
    );
    let mut id = 0usize;
    let mut i = 0usize;
    write_level(list, &mut i, 0, 2, &mut id, &mut out);
    out.push_str("  </CheatEntries>\n</CheatTable>\n");
    out
}

fn write_level(list: &[SaveEntry], i: &mut usize, depth: usize, ind: usize, id: &mut usize, out: &mut String) {
    let pad = "  ".repeat(ind);
    while *i < list.len() && list[*i].depth >= depth {
        let e = &list[*i];
        *i += 1;
        if let SaveKind::Raw(xml) = e.kind {
            out.push_str(&pad);
            out.push_str(xml.trim());
            out.push('\n');
            // Its children are already inside the raw XML.
            while *i < list.len() && list[*i].depth > e.depth {
                *i += 1;
            }
            continue;
        }
        out.push_str(&format!("{pad}  <CheatEntry>\n"));
        out.push_str(&format!("{pad}    <ID>{id}</ID>\n"));
        *id += 1;
        out.push_str(&format!("{pad}    <Description>\"{}\"</Description>\n", esc(e.desc)));
        match &e.kind {
            SaveKind::Value { ty, address, offsets } => {
                out.push_str(&format!("{pad}    <VariableType>{}</VariableType>\n", ty.label()));
                out.push_str(&format!("{pad}    <Address>{}</Address>\n", esc(address)));
                if !offsets.is_empty() {
                    out.push_str(&format!("{pad}    <Offsets>\n"));
                    // CE stores offsets last-applied first.
                    for o in offsets.iter().rev() {
                        out.push_str(&format!("{pad}      <Offset>{}</Offset>\n", esc(o)));
                    }
                    out.push_str(&format!("{pad}    </Offsets>\n"));
                }
                if let Some(p) = e.ue_path {
                    out.push_str(&format!("{pad}    <memtamerUePath>{}</memtamerUePath>\n", esc(p)));
                }
            }
            SaveKind::Group => {
                out.push_str(&format!("{pad}    <GroupHeader>1</GroupHeader>\n"));
            }
            SaveKind::Raw(_) => unreachable!(),
        }
        if !e.hotkeys.is_empty() {
            out.push_str(&format!("{pad}    <Hotkeys>\n"));
            for (hid, h) in e.hotkeys.iter().enumerate() {
                out.push_str(&format!("{pad}      <Hotkey>\n{pad}        <Action>{}</Action>\n{pad}        <Keys>\n", esc(&h.action)));
                for k in &h.keys {
                    out.push_str(&format!("{pad}          <Key>{k}</Key>\n"));
                }
                out.push_str(&format!("{pad}        </Keys>\n"));
                if let Some(v) = &h.value {
                    out.push_str(&format!("{pad}        <Value>{}</Value>\n", esc(v)));
                }
                if let Some(v) = &h.value_b {
                    out.push_str(&format!("{pad}        <ValueB>{}</ValueB>\n", esc(v)));
                }
                out.push_str(&format!("{pad}        <ID>{hid}</ID>\n{pad}      </Hotkey>\n"));
            }
            out.push_str(&format!("{pad}    </Hotkeys>\n"));
        }
        if *i < list.len() && list[*i].depth > e.depth {
            out.push_str(&format!("{pad}    <CheatEntries>\n"));
            write_level(list, i, e.depth + 1, ind + 2, id, out);
            out.push_str(&format!("{pad}    </CheatEntries>\n"));
        }
        out.push_str(&format!("{pad}  </CheatEntry>\n"));
    }
}
