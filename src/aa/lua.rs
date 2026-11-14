//! The small slice of Lua that cheat tables embed in `{$lua}` blocks.
//!
//! Real tables mostly do `writeByte("flag",1)` to flip a switch another
//! script reads, sometimes guarded by `if syntaxcheck then return end` or a
//! check that another table entry is active. That needs locals, if/elseif,
//! calls, method calls, field access/assignment and the usual operators, not
//! a full Lua. Anything outside the subset (loops, functions, tables…) is a
//! parse error, which the table report shows as "not supported".

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Nil,
    Bool(bool),
    Num(f64),
    Str(String),
    Name(String),
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    /// `obj:method(args)`
    Method(Box<Expr>, String, Vec<Expr>),
    Bin(&'static str, Box<Expr>, Box<Expr>),
    Un(&'static str, Box<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stmt {
    Local(Vec<String>, Vec<Expr>),
    Assign(Vec<Expr>, Vec<Expr>),
    Call(Expr),
    If(Vec<(Expr, Vec<Stmt>)>, Option<Vec<Stmt>>),
    Return(Vec<Expr>),
    Do(Vec<Stmt>),
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Name(String),
    Num(f64),
    Str(String),
    Op(&'static str),
    Eof,
}

const OPS: &[&str] = &["==", "~=", "<=", ">=", "..", "<", ">", "=", "(", ")", "{", "}", "[", "]", ",", ";", ".", ":", "+", "-", "*", "/", "%", "^", "#"];

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let c: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '-' && c.get(i + 1) == Some(&'-') {
            // Comment: --[[ block ]] or to end of line.
            if c.get(i + 2) == Some(&'[') && c.get(i + 3) == Some(&'[') {
                let s: String = c[i..].iter().collect();
                i += s.find("]]").map(|e| s[..e + 2].chars().count()).unwrap_or(s.chars().count());
            } else {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
        } else if ch.is_ascii_alphabetic() || ch == '_' {
            let s = i;
            while i < c.len() && (c[i].is_ascii_alphanumeric() || c[i] == '_') {
                i += 1;
            }
            out.push(Tok::Name(c[s..i].iter().collect()));
        } else if ch.is_ascii_digit() || (ch == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let s = i;
            if ch == '0' && matches!(c.get(i + 1), Some('x') | Some('X')) {
                i += 2;
                while i < c.len() && c[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let h: String = c[s + 2..i].iter().collect();
                out.push(Tok::Num(u64::from_str_radix(&h, 16).map_err(|e| e.to_string())? as f64));
            } else {
                while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.' || c[i] == 'e' || c[i] == 'E') {
                    i += 1;
                }
                let n: String = c[s..i].iter().collect();
                out.push(Tok::Num(n.parse().map_err(|_| format!("bad number {n}"))?));
            }
        } else if ch == '"' || ch == '\'' {
            let mut s = String::new();
            i += 1;
            while i < c.len() && c[i] != ch {
                if c[i] == '\\' && i + 1 < c.len() {
                    i += 1;
                    s.push(match c[i] {
                        'n' => '\n',
                        't' => '\t',
                        o => o,
                    });
                } else {
                    s.push(c[i]);
                }
                i += 1;
            }
            if i >= c.len() {
                return Err("unterminated string".into());
            }
            i += 1;
            out.push(Tok::Str(s));
        } else if ch == '[' && c.get(i + 1) == Some(&'[') {
            let s: String = c[i + 2..].iter().collect();
            let e = s.find("]]").ok_or("unterminated [[string]]")?;
            out.push(Tok::Str(s[..e].to_string()));
            i += 2 + s[..e].chars().count() + 2;
        } else {
            let rest: String = c[i..(i + 2).min(c.len())].iter().collect();
            let op = OPS.iter().find(|o| rest.starts_with(**o)).ok_or_else(|| format!("unexpected '{ch}'"))?;
            out.push(Tok::Op(op));
            i += op.len();
        }
    }
    out.push(Tok::Eof);
    Ok(out)
}

struct P {
    t: Vec<Tok>,
    i: usize,
}

impl P {
    fn peek(&self) -> &Tok {
        &self.t[self.i]
    }
    fn next(&mut self) -> Tok {
        let t = self.t[self.i].clone();
        if self.i + 1 < self.t.len() {
            self.i += 1;
        }
        t
    }
    fn is_kw(&self, k: &str) -> bool {
        matches!(self.peek(), Tok::Name(n) if n == k)
    }
    fn is_op(&self, o: &str) -> bool {
        matches!(self.peek(), Tok::Op(x) if *x == o)
    }
    fn eat_op(&mut self, o: &str) -> bool {
        if self.is_op(o) {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect_op(&mut self, o: &str) -> Result<(), String> {
        if self.eat_op(o) { Ok(()) } else { Err(format!("expected '{o}', found {:?}", self.peek())) }
    }
    fn expect_kw(&mut self, k: &str) -> Result<(), String> {
        if self.is_kw(k) {
            self.next();
            Ok(())
        } else {
            Err(format!("expected '{k}', found {:?}", self.peek()))
        }
    }
    fn name(&mut self) -> Result<String, String> {
        match self.next() {
            Tok::Name(n) if !KEYWORDS.contains(&n.as_str()) => Ok(n),
            t => Err(format!("expected a name, found {t:?}")),
        }
    }

    fn block_end(&self) -> bool {
        matches!(self.peek(), Tok::Eof) || self.is_kw("end") || self.is_kw("else") || self.is_kw("elseif")
    }

    fn block(&mut self) -> Result<Vec<Stmt>, String> {
        let mut out = Vec::new();
        while !self.block_end() {
            if self.eat_op(";") {
                continue;
            }
            if self.is_kw("return") {
                self.next();
                let mut vals = Vec::new();
                if !self.block_end() && !self.is_op(";") {
                    vals = self.exprlist()?;
                }
                self.eat_op(";");
                out.push(Stmt::Return(vals));
                if !self.block_end() {
                    return Err("'return' must be the last statement in a block".into());
                }
                break;
            }
            out.push(self.stmt()?);
        }
        Ok(out)
    }

    fn stmt(&mut self) -> Result<Stmt, String> {
        if let Tok::Name(n) = self.peek().clone() {
            match n.as_str() {
                "local" => {
                    self.next();
                    if self.is_kw("function") {
                        return Err("Lua functions aren't supported".into());
                    }
                    let mut names = vec![self.name()?];
                    while self.eat_op(",") {
                        names.push(self.name()?);
                    }
                    let vals = if self.eat_op("=") { self.exprlist()? } else { vec![] };
                    return Ok(Stmt::Local(names, vals));
                }
                "if" => {
                    self.next();
                    let mut arms = Vec::new();
                    let cond = self.expr()?;
                    self.expect_kw("then")?;
                    arms.push((cond, self.block()?));
                    let mut els = None;
                    loop {
                        if self.is_kw("elseif") {
                            self.next();
                            let c = self.expr()?;
                            self.expect_kw("then")?;
                            arms.push((c, self.block()?));
                        } else if self.is_kw("else") {
                            self.next();
                            els = Some(self.block()?);
                        } else {
                            self.expect_kw("end")?;
                            break;
                        }
                    }
                    return Ok(Stmt::If(arms, els));
                }
                "do" => {
                    self.next();
                    let b = self.block()?;
                    self.expect_kw("end")?;
                    return Ok(Stmt::Do(b));
                }
                "while" | "for" | "repeat" | "function" | "goto" => {
                    return Err(format!("Lua '{n}' isn't supported"));
                }
                _ => {}
            }
        }
        let first = self.suffixed()?;
        if self.is_op("=") || self.is_op(",") {
            let mut targets = vec![first];
            while self.eat_op(",") {
                targets.push(self.suffixed()?);
            }
            self.expect_op("=")?;
            for t in &targets {
                if !matches!(t, Expr::Name(_) | Expr::Field(..) | Expr::Index(..)) {
                    return Err("can't assign to that".into());
                }
            }
            return Ok(Stmt::Assign(targets, self.exprlist()?));
        }
        match first {
            Expr::Call(..) | Expr::Method(..) => Ok(Stmt::Call(first)),
            _ => Err(format!("expected a statement near {:?}", self.peek())),
        }
    }

    fn exprlist(&mut self) -> Result<Vec<Expr>, String> {
        let mut v = vec![self.expr()?];
        while self.eat_op(",") {
            v.push(self.expr()?);
        }
        Ok(v)
    }

    fn args(&mut self) -> Result<Vec<Expr>, String> {
        match self.peek().clone() {
            Tok::Str(s) => {
                self.next();
                Ok(vec![Expr::Str(s)])
            }
            _ => {
                self.expect_op("(")?;
                if self.eat_op(")") {
                    return Ok(vec![]);
                }
                let v = self.exprlist()?;
                self.expect_op(")")?;
                Ok(v)
            }
        }
    }

    fn primary(&mut self) -> Result<Expr, String> {
        if self.eat_op("(") {
            let e = self.expr()?;
            self.expect_op(")")?;
            return Ok(e);
        }
        Ok(Expr::Name(self.name()?))
    }

    fn suffixed(&mut self) -> Result<Expr, String> {
        let mut e = self.primary()?;
        loop {
            if self.eat_op(".") {
                e = Expr::Field(Box::new(e), self.name()?);
            } else if self.eat_op("[") {
                let k = self.expr()?;
                self.expect_op("]")?;
                e = Expr::Index(Box::new(e), Box::new(k));
            } else if self.eat_op(":") {
                let m = self.name()?;
                e = Expr::Method(Box::new(e), m, self.args()?);
            } else if self.is_op("(") || matches!(self.peek(), Tok::Str(_)) {
                e = Expr::Call(Box::new(e), self.args()?);
            } else {
                return Ok(e);
            }
        }
    }

    fn simple(&mut self) -> Result<Expr, String> {
        match self.peek().clone() {
            Tok::Num(n) => {
                self.next();
                Ok(Expr::Num(n))
            }
            Tok::Str(s) => {
                self.next();
                Ok(Expr::Str(s))
            }
            Tok::Name(n) if n == "nil" => {
                self.next();
                Ok(Expr::Nil)
            }
            Tok::Name(n) if n == "true" || n == "false" => {
                self.next();
                Ok(Expr::Bool(n == "true"))
            }
            Tok::Name(n) if n == "function" => Err("Lua functions aren't supported".into()),
            Tok::Op("{") => Err("Lua tables aren't supported".into()),
            _ => self.suffixed(),
        }
    }

    // Precedence climbing, Lua 5.3 levels.
    fn expr(&mut self) -> Result<Expr, String> {
        self.binary(0)
    }

    fn binary(&mut self, min: u8) -> Result<Expr, String> {
        let mut lhs = if self.is_kw("not") || self.is_op("-") || self.is_op("#") {
            let op: &'static str = match self.next() {
                Tok::Name(_) => "not",
                Tok::Op(o) => o,
                _ => unreachable!(),
            };
            Expr::Un(op, Box::new(self.binary(12)?))
        } else {
            self.simple()?
        };
        loop {
            let op: &'static str = match self.peek() {
                Tok::Name(n) if n == "or" => "or",
                Tok::Name(n) if n == "and" => "and",
                Tok::Op(o) if ["==", "~=", "<", ">", "<=", ">=", "..", "+", "-", "*", "/", "%", "^"].contains(o) => o,
                _ => break,
            };
            let (prec, right_assoc) = match op {
                "or" => (1, false),
                "and" => (2, false),
                "==" | "~=" | "<" | ">" | "<=" | ">=" => (3, false),
                ".." => (9, true),
                "+" | "-" => (10, false),
                "*" | "/" | "%" => (11, false),
                "^" => (14, true),
                _ => unreachable!(),
            };
            if prec < min {
                break;
            }
            self.next();
            let rhs = self.binary(if right_assoc { prec } else { prec + 1 })?;
            lhs = Expr::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }
}

const KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local", "nil", "not", "or", "repeat",
    "return", "then", "true", "until", "while",
];

pub fn parse(src: &str) -> Result<Vec<Stmt>, String> {
    let mut p = P { t: lex(src)?, i: 0 };
    let b = p.block()?;
    if !matches!(p.peek(), Tok::Eof) {
        return Err(format!("unexpected {:?}", p.peek()));
    }
    Ok(b)
}

/// Every global function name called (`writeByte`, `getAddressList`, …),
/// method names (`:getMemoryRecordByID` as `.getMemoryRecordByID`), and
/// string literals passed to the memory functions (symbol names).
#[derive(Default, Debug)]
pub struct Uses {
    pub calls: Vec<String>,
    pub symbols: Vec<String>,
}

pub fn uses(stmts: &[Stmt]) -> Uses {
    let mut u = Uses::default();
    fn expr(e: &Expr, u: &mut Uses) {
        match e {
            Expr::Call(f, args) => {
                let name = match &**f {
                    Expr::Name(n) => n.clone(),
                    Expr::Field(_, m) => format!(".{m}"),
                    _ => String::new(),
                };
                if (name.starts_with("write") || name.starts_with("read") || name.starts_with("getAddress")) && !name.starts_with('.') {
                    if let Some(Expr::Str(s)) = args.first() {
                        u.symbols.push(s.clone());
                    }
                }
                if !name.is_empty() {
                    u.calls.push(name);
                }
                expr(f, u);
                args.iter().for_each(|a| expr(a, u));
            }
            Expr::Method(o, m, args) => {
                u.calls.push(format!(".{m}"));
                expr(o, u);
                args.iter().for_each(|a| expr(a, u));
            }
            Expr::Field(o, _) => expr(o, u),
            Expr::Index(o, k) => {
                expr(o, u);
                expr(k, u);
            }
            Expr::Bin(_, a, b) => {
                expr(a, u);
                expr(b, u);
            }
            Expr::Un(_, a) => expr(a, u),
            _ => {}
        }
    }
    fn block(b: &[Stmt], u: &mut Uses) {
        for s in b {
            match s {
                Stmt::Local(_, v) | Stmt::Return(v) => v.iter().for_each(|e| expr(e, u)),
                Stmt::Assign(t, v) => t.iter().chain(v).for_each(|e| expr(e, u)),
                Stmt::Call(e) => expr(e, u),
                Stmt::If(arms, els) => {
                    for (c, b2) in arms {
                        expr(c, u);
                        block(b2, u);
                    }
                    if let Some(b2) = els {
                        block(b2, u);
                    }
                }
                Stmt::Do(b2) => block(b2, u),
            }
        }
    }
    block(stmts, &mut u);
    u
}

// ------------------------------------------------------------------ interpreter

/// Lua values the subset needs. Records are table entries by CE ID.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Nil,
    Bool(bool),
    Num(f64),
    Str(String),
    AddressList,
    Record(u32),
}

impl Val {
    fn truthy(&self) -> bool {
        !matches!(self, Val::Nil | Val::Bool(false))
    }
}

/// Numeric memory types for read*/write* functions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumKind {
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl NumKind {
    pub fn size(self) -> usize {
        match self {
            NumKind::I8 => 1,
            NumKind::I16 => 2,
            NumKind::I32 | NumKind::F32 => 4,
            NumKind::I64 | NumKind::F64 => 8,
        }
    }
    pub fn encode(self, v: f64) -> Vec<u8> {
        match self {
            NumKind::F32 => (v as f32).to_le_bytes().to_vec(),
            NumKind::F64 => v.to_le_bytes().to_vec(),
            k => (v as i64).to_le_bytes()[..k.size()].to_vec(),
        }
    }
    pub fn decode(self, b: &[u8]) -> f64 {
        match self {
            NumKind::I8 => b[0] as f64,
            NumKind::I16 => u16::from_le_bytes(b[..2].try_into().unwrap()) as f64,
            NumKind::I32 => i32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
            NumKind::I64 => i64::from_le_bytes(b[..8].try_into().unwrap()) as f64,
            NumKind::F32 => f32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
            NumKind::F64 => f64::from_le_bytes(b[..8].try_into().unwrap()),
        }
    }
}

/// What the script can touch: memory by symbol/address, and table entries.
pub trait Host {
    /// Resolve a symbol name or address expression.
    fn address(&mut self, s: &str) -> Option<u64>;
    fn read(&mut self, addr: u64, len: usize) -> Result<Vec<u8>, String>;
    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), String>;
    fn record_exists(&self, id: u32) -> bool;
    fn record_by_description(&self, d: &str) -> Option<u32>;
    fn record_active(&self, id: u32) -> bool;
    /// Ask for another entry to be (de)activated after this script finishes.
    fn set_record_active(&mut self, id: u32, on: bool);
    fn print(&mut self, msg: &str);
}

enum Flow {
    Normal,
    Return,
}

struct Interp<'h> {
    host: &'h mut dyn Host,
    vars: std::collections::HashMap<String, Val>,
}

fn kind_of(name: &str) -> Option<(bool, NumKind)> {
    let (write, rest) = if let Some(r) = name.strip_prefix("write") { (true, r) } else { (false, name.strip_prefix("read")?) };
    let k = match rest {
        "Byte" => NumKind::I8,
        "SmallInteger" => NumKind::I16,
        "Integer" => NumKind::I32,
        "Qword" | "Pointer" => NumKind::I64,
        "Float" => NumKind::F32,
        "Double" => NumKind::F64,
        _ => return None,
    };
    Some((write, k))
}

impl Interp<'_> {
    fn addr(&mut self, v: &Val) -> Result<u64, String> {
        match v {
            Val::Num(n) => Ok(*n as u64),
            Val::Str(s) => self.host.address(s).ok_or_else(|| format!("unknown symbol '{s}'")),
            _ => Err(format!("expected an address, got {v:?}")),
        }
    }

    fn call(&mut self, name: &str, args: Vec<Val>) -> Result<Val, String> {
        if let Some((write, k)) = kind_of(name) {
            let a = self.addr(args.first().unwrap_or(&Val::Nil))?;
            if write {
                let Some(Val::Num(v)) = args.get(1) else { return Err(format!("{name}: missing value")) };
                self.host.write(a, &k.encode(*v))?;
                return Ok(Val::Bool(true));
            }
            let b = self.host.read(a, k.size())?;
            return Ok(Val::Num(k.decode(&b)));
        }
        match name {
            "writeBytes" => {
                let a = self.addr(args.first().unwrap_or(&Val::Nil))?;
                let bytes: Vec<u8> = args[1..].iter().map(|v| if let Val::Num(n) = v { Ok(*n as u8) } else { Err("writeBytes: bytes must be numbers".to_string()) }).collect::<Result<_, _>>()?;
                self.host.write(a, &bytes)?;
                Ok(Val::Bool(true))
            }
            "getAddress" | "getAddressSafe" => {
                let r = match args.first() {
                    Some(Val::Str(s)) => self.host.address(s),
                    Some(Val::Num(n)) => Some(*n as u64),
                    _ => None,
                };
                match r {
                    Some(a) => Ok(Val::Num(a as f64)),
                    None if name == "getAddressSafe" => Ok(Val::Nil),
                    None => Err(format!("getAddress: unknown symbol {:?}", args.first())),
                }
            }
            "error" => Err(match args.first() {
                Some(Val::Str(s)) if !s.is_empty() => s.clone(),
                _ => "the script refused to run (a required entry isn't active?)".into(),
            }),
            "print" | "showMessage" => {
                let msg = args.iter().map(|a| match a { Val::Str(s) => s.clone(), v => format!("{v:?}") }).collect::<Vec<_>>().join(" ");
                self.host.print(&msg);
                Ok(Val::Nil)
            }
            "getAddressList" => Ok(Val::AddressList),
            _ => Err(format!("Lua function {name} isn't supported")),
        }
    }

    fn method(&mut self, obj: Val, m: &str, args: Vec<Val>) -> Result<Val, String> {
        match (obj, m) {
            (Val::AddressList, "getMemoryRecordByID") => match args.first() {
                Some(Val::Num(n)) if self.host.record_exists(*n as u32) => Ok(Val::Record(*n as u32)),
                _ => Ok(Val::Nil),
            },
            (Val::AddressList, "getMemoryRecordByDescription") => match args.first() {
                Some(Val::Str(d)) => Ok(self.host.record_by_description(d).map(Val::Record).unwrap_or(Val::Nil)),
                _ => Ok(Val::Nil),
            },
            (o, m) => Err(format!("can't call {m} on {o:?}")),
        }
    }

    fn expr(&mut self, e: &Expr) -> Result<Val, String> {
        Ok(match e {
            Expr::Nil => Val::Nil,
            Expr::Bool(b) => Val::Bool(*b),
            Expr::Num(n) => Val::Num(*n),
            Expr::Str(s) => Val::Str(s.clone()),
            Expr::Name(n) => match n.as_str() {
                "syntaxcheck" => Val::Bool(false),
                _ => self.vars.get(n).cloned().unwrap_or(Val::Nil),
            },
            Expr::Field(o, f) => match (self.expr(o)?, f.as_str()) {
                (Val::Record(id), "Active") => Val::Bool(self.host.record_active(id)),
                (Val::Record(id), "ID") => Val::Num(id as f64),
                (v, f) => return Err(format!("can't read field {f} of {v:?}")),
            },
            Expr::Index(..) => return Err("Lua indexing isn't supported".into()),
            Expr::Call(f, args) => {
                let args = args.iter().map(|a| self.expr(a)).collect::<Result<Vec<_>, _>>()?;
                match &**f {
                    Expr::Name(n) => self.call(n, args)?,
                    // obj.method(args) — CE tables use '.' and ':' interchangeably here
                    Expr::Field(o, m) => {
                        let o = self.expr(o)?;
                        self.method(o, m, args)?
                    }
                    _ => return Err("unsupported call".into()),
                }
            }
            Expr::Method(o, m, args) => {
                let o = self.expr(o)?;
                let args = args.iter().map(|a| self.expr(a)).collect::<Result<Vec<_>, _>>()?;
                self.method(o, m, args)?
            }
            Expr::Un(op, a) => {
                let v = self.expr(a)?;
                match (*op, v) {
                    ("not", v) => Val::Bool(!v.truthy()),
                    ("-", Val::Num(n)) => Val::Num(-n),
                    ("#", Val::Str(s)) => Val::Num(s.len() as f64),
                    (op, v) => return Err(format!("can't apply {op} to {v:?}")),
                }
            }
            Expr::Bin(op, a, b) => {
                if *op == "and" {
                    let l = self.expr(a)?;
                    return if l.truthy() { self.expr(b) } else { Ok(l) };
                }
                if *op == "or" {
                    let l = self.expr(a)?;
                    return if l.truthy() { Ok(l) } else { self.expr(b) };
                }
                let (l, r) = (self.expr(a)?, self.expr(b)?);
                match (*op, &l, &r) {
                    ("==", ..) => Val::Bool(l == r),
                    ("~=", ..) => Val::Bool(l != r),
                    ("..", ..) => {
                        let s = |v: &Val| match v { Val::Str(s) => s.clone(), Val::Num(n) => format!("{n}"), v => format!("{v:?}") };
                        Val::Str(s(&l) + &s(&r))
                    }
                    (op, Val::Num(x), Val::Num(y)) => match op {
                        "<" => Val::Bool(x < y),
                        ">" => Val::Bool(x > y),
                        "<=" => Val::Bool(x <= y),
                        ">=" => Val::Bool(x >= y),
                        "+" => Val::Num(x + y),
                        "-" => Val::Num(x - y),
                        "*" => Val::Num(x * y),
                        "/" => Val::Num(x / y),
                        "%" => Val::Num(x.rem_euclid(*y)),
                        "^" => Val::Num(x.powf(*y)),
                        _ => return Err(format!("unsupported operator {op}")),
                    },
                    (op, l, r) => return Err(format!("can't apply {op} to {l:?} and {r:?}")),
                }
            }
        })
    }

    fn block(&mut self, b: &[Stmt]) -> Result<Flow, String> {
        for s in b {
            match s {
                Stmt::Local(names, vals) => {
                    let vs = vals.iter().map(|v| self.expr(v)).collect::<Result<Vec<_>, _>>()?;
                    for (i, n) in names.iter().enumerate() {
                        self.vars.insert(n.clone(), vs.get(i).cloned().unwrap_or(Val::Nil));
                    }
                }
                Stmt::Assign(targets, vals) => {
                    let vs = vals.iter().map(|v| self.expr(v)).collect::<Result<Vec<_>, _>>()?;
                    for (i, t) in targets.iter().enumerate() {
                        let v = vs.get(i).cloned().unwrap_or(Val::Nil);
                        match t {
                            Expr::Name(n) => {
                                self.vars.insert(n.clone(), v);
                            }
                            Expr::Field(o, f) if f == "Active" => {
                                let Val::Record(id) = self.expr(o)? else { return Err("Active on a non-entry".into()) };
                                self.host.set_record_active(id, v.truthy());
                            }
                            _ => return Err("unsupported assignment".into()),
                        }
                    }
                }
                Stmt::Call(e) => {
                    self.expr(e)?;
                }
                Stmt::If(arms, els) => {
                    let mut taken = false;
                    for (c, body) in arms {
                        if self.expr(c)?.truthy() {
                            taken = true;
                            if let Flow::Return = self.block(body)? {
                                return Ok(Flow::Return);
                            }
                            break;
                        }
                    }
                    if !taken {
                        if let Some(body) = els {
                            if let Flow::Return = self.block(body)? {
                                return Ok(Flow::Return);
                            }
                        }
                    }
                }
                Stmt::Return(_) => return Ok(Flow::Return),
                Stmt::Do(body) => {
                    if let Flow::Return = self.block(body)? {
                        return Ok(Flow::Return);
                    }
                }
            }
        }
        Ok(Flow::Normal)
    }
}

/// Run a parsed Lua block. `error(...)` comes back as Err (the script refuses).
pub fn exec(stmts: &[Stmt], host: &mut dyn Host) -> Result<(), String> {
    let mut it = Interp { host, vars: Default::default() };
    it.block(stmts).map(|_| ())
}
