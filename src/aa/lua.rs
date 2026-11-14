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
