//! Auto Assembler → machine code.
//!
//! - `eval`: CE address/number expressions (hex by default, `$hex`, `#dec`,
//!   symbols incl. dashed module names and "quoted::names", `[deref]`).
//! - operands: registers, `size ptr [base+index*scale+disp]` (absolute
//!   addresses become RIP-relative in 64-bit), immediates with `(float)` etc.
//! - instructions: any mnemonic iced-x86 knows; the encoding is found by
//!   matching operand shapes against iced's opcode table and taking the
//!   shortest that fits. `jmp far X` is CE's 14-byte absolute jump.
//! - layout: directives first (aobscan*, alloc, assert), then passes that
//!   place labels until nothing moves; instruction sizes never shrink between
//!   passes, so it converges.
//!
//! Everything touching the game goes through `Env`, so the same code runs
//! against a live process or a game exe loaded from disk (`pe.rs`).

use super::{Line, Stmt, parse_aob};
use iced_x86::{Code, EncodingKind, Encoder, Instruction, MemorySize, OpCodeOperandKind as K, OpKind, Register};
use std::collections::HashMap;

/// What the assembler needs from the outside world.
pub trait Env {
    fn bitness(&self) -> u32;
    fn read(&self, addr: u64, len: usize) -> Result<Vec<u8>, String>;
    /// Registered symbols, module names, `Module.Symbol` debug names.
    fn symbol(&self, name: &str) -> Option<u64>;
    fn aob_scan_module(&self, module: &str, pat: &[Option<u8>]) -> Result<u64, String>;
    fn aob_scan(&self, pat: &[Option<u8>]) -> Result<u64, String>;
    fn aob_scan_region(&self, start: u64, end: u64, pat: &[Option<u8>]) -> Result<u64, String>;
    fn aob_scan_function(&self, func: &str, pat: &[Option<u8>]) -> Result<u64, String>;
    /// Allocate `size` bytes of read/write/execute memory, within ±2 GB of `near` if given.
    fn alloc(&mut self, size: u64, near: Option<u64>) -> Result<u64, String>;
}

/// Result of assembling one script section.
#[derive(Debug, Default)]
pub struct Output {
    /// (address, bytes, script line) in emit order, contiguous runs merged.
    pub writes: Vec<(u64, Vec<u8>, usize)>,
    pub allocs: Vec<(String, u64, u64)>,
    pub register: Vec<(String, u64)>,
    pub unregister: Vec<String>,
    pub dealloc: Vec<String>,
    /// Every name this section defined (labels, allocs, aobscans), lowercased.
    pub symbols: HashMap<String, u64>,
}

// ------------------------------------------------------------------ expressions

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Name(String),
    Quoted(String),
    Op(char),
}

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '@' | '$' | '#' | '?')
}

/// Tokenize; a dashed run like `Abiotic-Win64-Shipping.exe` stays one name
/// only if it contains a '.', so `rbp-D8` still splits.
fn tokenize(s: &str) -> Result<Vec<Tok>, String> {
    let c: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '"' || ch == '\'' {
            let start = i + 1;
            i += 1;
            while i < c.len() && c[i] != ch {
                i += 1;
            }
            out.push(Tok::Quoted(c[start..i.min(c.len())].iter().collect()));
            i += 1;
        } else if word_char(ch) {
            let start = i;
            let mut j = i;
            let mut first_dash = None;
            while j < c.len() && (word_char(c[j]) || (c[j] == '-' && j > start && c.get(j + 1).is_some_and(|n| n.is_ascii_alphabetic()))) {
                if c[j] == '-' && first_dash.is_none() {
                    first_dash = Some(j);
                }
                j += 1;
            }
            let run: String = c[start..j].iter().collect();
            let end = match first_dash {
                Some(d) if !run.contains('.') && !run.contains("::") => d,
                _ => j,
            };
            out.push(Tok::Name(c[start..end].iter().collect()));
            i = end;
        } else if "+-*()[]".contains(ch) {
            out.push(Tok::Op(ch));
            i += 1;
        } else {
            return Err(format!("unexpected '{ch}' in '{s}'"));
        }
    }
    Ok(out)
}

/// Parse a CE number: hex by default, `$hex`, `0xhex`, `#decimal`.
pub fn parse_num(s: &str) -> Option<u64> {
    if let Some(d) = s.strip_prefix('#') {
        return d.parse::<i64>().ok().map(|v| v as u64);
    }
    let h = s.strip_prefix('$').or_else(|| s.strip_prefix("0x")).or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if h.is_empty() || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(h, 16).ok()
}

/// Resolves names during evaluation. `local_only` is set for tokens that are
/// also valid hex numbers: only script-local names may shadow them.
pub type Resolver<'a> = dyn Fn(&str, bool) -> Option<u64> + 'a;

struct Ev<'a> {
    t: &'a [Tok],
    i: usize,
    res: &'a Resolver<'a>,
    read: &'a dyn Fn(u64) -> Result<u64, String>,
}

impl Ev<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }
    fn sum(&mut self) -> Result<u64, String> {
        let mut v = self.prod()?;
        while let Some(Tok::Op(o @ ('+' | '-'))) = self.peek().cloned() {
            self.i += 1;
            let r = self.prod()?;
            v = if o == '+' { v.wrapping_add(r) } else { v.wrapping_sub(r) };
        }
        Ok(v)
    }
    fn prod(&mut self) -> Result<u64, String> {
        let mut v = self.unary()?;
        while let Some(Tok::Op('*')) = self.peek() {
            self.i += 1;
            v = v.wrapping_mul(self.unary()?);
        }
        Ok(v)
    }
    fn unary(&mut self) -> Result<u64, String> {
        match self.peek().cloned() {
            Some(Tok::Op('-')) => {
                self.i += 1;
                Ok(self.unary()?.wrapping_neg())
            }
            Some(Tok::Op('+')) => {
                self.i += 1;
                self.unary()
            }
            Some(Tok::Op('(')) => {
                self.i += 1;
                let v = self.sum()?;
                self.expect(')')?;
                Ok(v)
            }
            Some(Tok::Op('[')) => {
                self.i += 1;
                let a = self.sum()?;
                self.expect(']')?;
                (self.read)(a)
            }
            Some(Tok::Quoted(q)) => {
                self.i += 1;
                (self.res)(&q, false).ok_or_else(|| format!("unknown symbol '{q}'"))
            }
            Some(Tok::Name(n)) => {
                self.i += 1;
                match parse_num(&n) {
                    Some(v) => Ok((self.res)(&n, true).unwrap_or(v)),
                    None => (self.res)(&n, false).ok_or_else(|| format!("unknown symbol '{n}'")),
                }
            }
            t => Err(format!("expected a value, found {t:?}")),
        }
    }
    fn expect(&mut self, c: char) -> Result<(), String> {
        if self.peek() == Some(&Tok::Op(c)) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("expected '{c}'"))
        }
    }
}

pub fn eval(expr: &str, res: &Resolver, read: &dyn Fn(u64) -> Result<u64, String>) -> Result<u64, String> {
    let t = tokenize(expr)?;
    if t.is_empty() {
        return Err("empty expression".into());
    }
    let mut e = Ev { t: &t, i: 0, res, read };
    let v = e.sum()?;
    if e.i != t.len() {
        return Err(format!("unexpected {:?} in '{expr}'", t[e.i]));
    }
    Ok(v)
}

/// Value with an optional CE cast: `(float)100`, `(double)1.5`, `(int)100`.
fn eval_value(s: &str, res: &Resolver, read: &dyn Fn(u64) -> Result<u64, String>) -> Result<u64, String> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    for (cast, kind) in [("(float)", 0), ("(double)", 1), ("(int)", 2)] {
        if let Some(rest) = lower.strip_prefix(cast) {
            let rest = rest.trim();
            return match kind {
                0 => rest.parse::<f32>().map(|f| f.to_bits() as u64).map_err(|_| format!("bad float '{rest}'")),
                1 => rest.parse::<f64>().map(|f| f.to_bits()).map_err(|_| format!("bad double '{rest}'")),
                _ => rest.parse::<i64>().map(|v| v as u64).map_err(|_| format!("bad int '{rest}'")),
            };
        }
    }
    eval(t, res, read)
}

// ------------------------------------------------------------------ operands

fn registers() -> &'static HashMap<String, Register> {
    static R: std::sync::OnceLock<HashMap<String, Register>> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        let mut m: HashMap<String, Register> = Register::values().filter(|r| *r != Register::None).map(|r| (format!("{r:?}").to_ascii_lowercase(), r)).collect();
        for n in 8..16 {
            if let Some(r) = m.get(&format!("r{n}l")).copied() {
                m.insert(format!("r{n}b"), r);
            }
        }
        m
    })
}

pub fn register(s: &str) -> Option<Register> {
    registers().get(&s.trim().to_ascii_lowercase()).copied()
}

#[derive(Clone, Debug)]
struct Mem {
    size: Option<usize>,
    seg: Register,
    base: Register,
    index: Register,
    scale: u32,
    disp: u64,
}

#[derive(Clone, Debug)]
enum Opnd {
    Reg(Register),
    Mem(Mem),
    Imm(u64),
}

fn size_prefix(s: &str) -> (Option<usize>, &str) {
    let l = s.to_ascii_lowercase();
    for (kw, n) in [("byte", 1), ("word", 2), ("dword", 4), ("qword", 8), ("tword", 10), ("tbyte", 10), ("xmmword", 16), ("ymmword", 32), ("zmmword", 64), ("fword", 6)] {
        if let Some(rest) = l.strip_prefix(kw) {
            if rest.starts_with([' ', '[', '\t']) {
                let rest_t = rest.trim_start();
                let rest_t = rest_t.strip_prefix("ptr").unwrap_or(rest_t);
                let cut = s.len() - rest_t.len();
                return (Some(n), s[cut..].trim());
            }
        }
    }
    (None, s)
}

fn parse_mem(inner: &str, size: Option<usize>, seg: Register, res: &Resolver, read: &dyn Fn(u64) -> Result<u64, String>) -> Result<Mem, String> {
    // Split into signed terms at top-level + / - (same dash rule as names).
    let toks = tokenize(inner)?;
    let mut terms: Vec<(bool, Vec<Tok>)> = vec![(false, vec![])];
    let mut depth = 0;
    for t in toks {
        match &t {
            Tok::Op('[') | Tok::Op('(') => depth += 1,
            Tok::Op(']') | Tok::Op(')') => depth -= 1,
            Tok::Op(o @ ('+' | '-')) if depth == 0 => {
                if !terms.last().unwrap().1.is_empty() {
                    terms.push((*o == '-', vec![]));
                } else if *o == '-' {
                    terms.last_mut().unwrap().0 ^= true;
                }
                continue;
            }
            _ => {}
        }
        terms.last_mut().unwrap().1.push(t);
    }
    let mut m = Mem { size, seg, base: Register::None, index: Register::None, scale: 1, disp: 0 };
    for (neg, t) in terms {
        if t.is_empty() {
            continue;
        }
        // register, register*scale, scale*register
        let reg_of = |t: &Tok| if let Tok::Name(n) = t { register(n) } else { None };
        if t.len() == 1 {
            if let Some(r) = reg_of(&t[0]) {
                if neg {
                    return Err("can't subtract a register".into());
                }
                if m.base == Register::None {
                    m.base = r;
                } else if m.index == Register::None {
                    m.index = r;
                } else {
                    return Err(format!("too many registers in [{inner}]"));
                }
                continue;
            }
        }
        if t.len() == 3 && t[1] == Tok::Op('*') {
            let (r, s) = match (reg_of(&t[0]), reg_of(&t[2])) {
                (Some(r), None) => (r, &t[2]),
                (None, Some(r)) => (r, &t[0]),
                _ => (Register::None, &t[0]),
            };
            if r != Register::None {
                let Tok::Name(sn) = s else { return Err("bad scale".into()) };
                let scale = parse_num(sn).ok_or("bad scale")? as u32;
                if !matches!(scale, 1 | 2 | 4 | 8) || m.index != Register::None || neg {
                    return Err(format!("bad index in [{inner}]"));
                }
                m.index = r;
                m.scale = scale;
                continue;
            }
        }
        let text: String = t
            .iter()
            .map(|x| match x {
                Tok::Name(n) => n.clone(),
                Tok::Quoted(q) => format!("\"{q}\""),
                Tok::Op(c) => c.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" ");
        let v = eval(&text, res, read)?;
        m.disp = if neg { m.disp.wrapping_sub(v) } else { m.disp.wrapping_add(v) };
    }
    Ok(m)
}

fn parse_operand(s: &str, res: &Resolver, read: &dyn Fn(u64) -> Result<u64, String>) -> Result<Opnd, String> {
    let (size, rest) = size_prefix(s.trim());
    let mut seg = Register::None;
    let mut body = rest;
    if let Some(k) = rest.find(":[") {
        if let Some(r) = register(&rest[..k]).filter(|r| r.is_segment_register()) {
            seg = r;
            body = &rest[k + 1..];
        }
    }
    if body.starts_with('[') && body.ends_with(']') {
        return parse_mem(&body[1..body.len() - 1], size, seg, res, read).map(Opnd::Mem);
    }
    if let Some(r) = register(body) {
        return Ok(Opnd::Reg(r));
    }
    eval_value(body, res, read).map(Opnd::Imm)
}

// ------------------------------------------------------------------ encoding

/// CE accepts these aliases; iced names them differently.
fn canonical(m: &str) -> &str {
    match m {
        "jz" => "je",
        "jnz" => "jne",
        "jc" | "jnae" => "jb",
        "jnc" | "jnb" => "jae",
        "jna" => "jbe",
        "jnbe" => "ja",
        "jpe" => "jp",
        "jpo" => "jnp",
        "jnge" => "jl",
        "jnl" => "jge",
        "jng" => "jle",
        "jnle" => "jg",
        "cmovz" => "cmove",
        "cmovnz" => "cmovne",
        "setz" => "sete",
        "setnz" => "setne",
        "retn" => "ret",
        "sal" => "shl",
        m => m,
    }
}

fn codes_for(m: &str) -> &'static [Code] {
    static T: std::sync::OnceLock<HashMap<String, Vec<Code>>> = std::sync::OnceLock::new();
    let t = T.get_or_init(|| {
        let mut t: HashMap<String, Vec<Code>> = HashMap::new();
        for c in Code::values() {
            let oc = c.op_code();
            if !oc.is_instruction() || !matches!(oc.encoding(), EncodingKind::Legacy | EncodingKind::VEX) {
                continue;
            }
            t.entry(format!("{:?}", c.mnemonic()).to_ascii_lowercase()).or_default().push(c);
        }
        t
    });
    t.get(m).map(Vec::as_slice).unwrap_or(&[])
}

fn fits_bits(v: u64, w: u32) -> bool {
    w >= 64 || v <= (1u64 << w) - 1 || (v as i64) >= -(1i64 << (w - 1))
}

fn sext(v: u64, w: u32) -> i64 {
    let s = 64 - w;
    ((v << s) as i64) >> s
}

/// Can operand `op` go where the opcode wants `kind`? Returns the OpKind to set
/// for immediates/branches (None = register/memory, handled by the caller).
fn matches_kind(kind: K, op: &Opnd, mem_size: usize, bits: u32) -> Option<Option<OpKind>> {
    match op {
        Opnd::Reg(r) => {
            let r = *r;
            let ok = match kind {
                K::r8_reg | K::r8_opcode | K::r8_or_mem => r.is_gpr8(),
                K::r16_reg | K::r16_opcode | K::r16_or_mem | K::r16_rm | K::r16_reg_mem => r.is_gpr16(),
                K::r32_reg | K::r32_opcode | K::r32_or_mem | K::r32_rm | K::r32_reg_mem | K::r32_vvvv => r.is_gpr32(),
                K::r64_reg | K::r64_opcode | K::r64_or_mem | K::r64_rm | K::r64_reg_mem | K::r64_vvvv => r.is_gpr64(),
                K::xmm_reg | K::xmm_rm | K::xmm_or_mem | K::xmm_vvvv | K::xmm_is4 => r.is_xmm(),
                K::ymm_reg | K::ymm_rm | K::ymm_or_mem | K::ymm_vvvv | K::ymm_is4 => r.is_ymm(),
                K::mm_reg | K::mm_rm | K::mm_or_mem => r.is_mm(),
                K::seg_reg => r.is_segment_register(),
                K::sti_opcode => r.is_st(),
                K::st0 => r == Register::ST0,
                K::al => r == Register::AL,
                K::cl => r == Register::CL,
                K::ax => r == Register::AX,
                K::dx => r == Register::DX,
                K::eax => r == Register::EAX,
                K::rax => r == Register::RAX,
                _ => false,
            };
            ok.then_some(None)
        }
        Opnd::Mem(m) => {
            let is_mem = matches!(
                kind,
                K::mem | K::r8_or_mem | K::r16_or_mem | K::r32_or_mem | K::r64_or_mem | K::xmm_or_mem | K::ymm_or_mem | K::mm_or_mem
            );
            if !is_mem {
                return None;
            }
            match m.size {
                Some(s) if mem_size != 0 && s != mem_size => None,
                _ => Some(None),
            }
        }
        Opnd::Imm(v) => {
            let v = *v;
            let k = match kind {
                K::imm8 if fits_bits(v, 8) => OpKind::Immediate8,
                K::imm8_const_1 if v == 1 => OpKind::Immediate8,
                K::imm8sex16 if fits_bits(v, 16) && (-128..=127).contains(&sext(v, 16)) => OpKind::Immediate8to16,
                K::imm8sex32 if fits_bits(v, 32) && (-128..=127).contains(&sext(v, 32)) => OpKind::Immediate8to32,
                K::imm8sex64 if (-128..=127).contains(&(v as i64)) => OpKind::Immediate8to64,
                K::imm16 if fits_bits(v, 16) => OpKind::Immediate16,
                K::imm32 if fits_bits(v, 32) => OpKind::Immediate32,
                K::imm32sex64 if (i32::MIN as i64..=i32::MAX as i64).contains(&(v as i64)) => OpKind::Immediate32to64,
                K::imm64 => OpKind::Immediate64,
                K::br64_1 | K::br64_4 if bits == 64 => OpKind::NearBranch64,
                K::br32_1 | K::br32_4 if bits == 32 => OpKind::NearBranch32,
                _ => return None,
            };
            Some(Some(k))
        }
    }
}

fn build(code: Code, ops: &[Opnd], kinds: &[Option<OpKind>], ip: u64, bits: u32, rip_rel: bool) -> Result<Instruction, String> {
    let mut ins = Instruction::default();
    ins.set_code(code);
    for (i, (op, k)) in ops.iter().zip(kinds).enumerate() {
        let i = i as u32;
        match op {
            Opnd::Reg(r) => {
                ins.set_op_kind(i, OpKind::Register);
                ins.set_op_register(i, *r);
            }
            Opnd::Mem(m) => {
                ins.set_op_kind(i, OpKind::Memory);
                ins.set_segment_prefix(m.seg);
                if m.base == Register::None && m.index == Register::None && bits == 64 && rip_rel {
                    ins.set_memory_base(Register::RIP);
                    ins.set_memory_displacement64(m.disp);
                    ins.set_memory_displ_size(8);
                } else {
                    ins.set_memory_base(m.base);
                    ins.set_memory_index(m.index);
                    ins.set_memory_index_scale(m.scale);
                    ins.set_memory_displacement64(m.disp);
                    let need = m.disp != 0 || m.base == Register::None;
                    ins.set_memory_displ_size(if !need { 0 } else if m.base == Register::None { 4 } else { 1 });
                }
            }
            Opnd::Imm(v) => {
                let k = k.ok_or("internal: immediate without kind")?;
                ins.set_op_kind(i, k);
                match k {
                    OpKind::NearBranch64 => ins.set_near_branch64(*v),
                    OpKind::NearBranch32 => ins.set_near_branch32(*v as u32),
                    _ => ins.try_set_immediate_u64(i, *v).map_err(|e| e.to_string())?,
                }
            }
        }
    }
    let _ = ip;
    Ok(ins)
}

fn encode_ins(ins: &Instruction, ip: u64, bits: u32) -> Result<Vec<u8>, String> {
    let mut e = Encoder::new(bits);
    e.encode(ins, ip).map_err(|e| e.to_string())?;
    Ok(e.take_buffer())
}

/// Assemble one instruction at `ip`. `min_len` forces at least that size
/// (earlier passes chose a longer form; never shrink).
fn assemble_instr(mnemonic: &str, operands: &str, ip: u64, bits: u32, min_len: usize, res: &Resolver, read: &dyn Fn(u64) -> Result<u64, String>) -> Result<Vec<u8>, String> {
    let mut parts: Vec<&str> = mnemonic.split(' ').collect();
    let m_raw = parts.pop().unwrap_or("");
    let prefixes = parts;
    let m = canonical(m_raw);
    let mut opstr = operands.trim().to_string();
    let lower = opstr.to_ascii_lowercase();
    let mut far = false;
    for kw in ["far ", "short ", "near "] {
        if lower.starts_with(kw) {
            far = kw == "far ";
            opstr = opstr[kw.len()..].trim().to_string();
            break;
        }
    }
    let args = if opstr.is_empty() { vec![] } else { super::split_args(&opstr) };
    let ops: Vec<Opnd> = args.iter().map(|a| parse_operand(a, res, read)).collect::<Result<_, _>>()?;

    // CE's absolute far jump: jmp [rip+0]; dq target.
    if far && m == "jmp" && bits == 64 {
        let Some(Opnd::Imm(t)) = ops.first() else { return Err("jmp far needs an address".into()) };
        let mut b = vec![0xFF, 0x25, 0, 0, 0, 0];
        b.extend_from_slice(&t.to_le_bytes());
        return Ok(b);
    }

    let mut best: Option<Vec<u8>> = None;
    let mut no_size_mem = ops.iter().any(|o| matches!(o, Opnd::Mem(m) if m.size.is_none())) && !ops.iter().any(|o| matches!(o, Opnd::Reg(_)));
    for attempt in 0..2 {
        for &code in codes_for(m) {
            let oc = code.op_code();
            if !(if bits == 64 { oc.mode64() } else { oc.mode32() }) || oc.op_count() as usize != ops.len() {
                continue;
            }
            if oc.encoding() == EncodingKind::VEX && !m.starts_with('v') {
                continue;
            }
            let ms = oc.memory_size();
            let mem_size = if ms == MemorySize::Unknown { 0 } else { ms.size() };
            // Memory with no size and no register to imply one: CE defaults to dword.
            if no_size_mem && attempt == 0 && mem_size != 0 && mem_size != 4 {
                continue;
            }
            let mut kinds = Vec::new();
            let mut ok = true;
            for (i, op) in ops.iter().enumerate() {
                match matches_kind(oc.op_kind(i as u32), op, mem_size, bits) {
                    Some(k) => kinds.push(k),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            for rip in [true, false] {
                let Ok(mut ins) = build(code, &ops, &kinds, ip, bits, rip) else { continue };
                match prefixes.first().copied() {
                    Some("lock") => ins.set_has_lock_prefix(true),
                    Some("rep" | "repe" | "repz") => ins.set_has_repe_prefix(true),
                    Some("repne" | "repnz") => ins.set_has_repne_prefix(true),
                    _ => {}
                }
                if let Ok(b) = encode_ins(&ins, ip, bits) {
                    if b.len() >= min_len && best.as_ref().is_none_or(|x| b.len() < x.len()) {
                        best = Some(b);
                    }
                    break; // RIP-relative worked; absolute is never shorter
                }
            }
        }
        if best.is_some() || !no_size_mem {
            break;
        }
        no_size_mem = false; // second attempt: any memory size
    }
    if let Some(b) = best {
        return Ok(b);
    }
    // Out of rel32 range: CE silently uses the far form for jmp.
    if m == "jmp" && bits == 64 {
        if let Some(Opnd::Imm(t)) = ops.first() {
            let mut b = vec![0xFF, 0x25, 0, 0, 0, 0];
            b.extend_from_slice(&t.to_le_bytes());
            return Ok(b);
        }
    }
    if codes_for(m).is_empty() {
        return Err(format!("unknown instruction '{m_raw}'"));
    }
    Err(format!("can't encode '{mnemonic} {operands}'"))
}

// ------------------------------------------------------------------ data

fn data_bytes(width: u8, items: &[String], res: &Resolver, read: &dyn Fn(u64) -> Result<u64, String>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for it in items {
        if (it.starts_with('\'') || it.starts_with('"')) && it.len() >= 2 {
            let s = &it[1..it.len() - 1];
            for ch in s.bytes() {
                out.push(ch);
                for _ in 1..width {
                    out.push(0);
                }
            }
            continue;
        }
        let v = eval_value(it, res, read)?;
        if width < 8 && !fits_bits(v, width as u32 * 8) {
            return Err(format!("'{it}' doesn't fit in {width} byte(s)"));
        }
        out.extend_from_slice(&v.to_le_bytes()[..width as usize]);
    }
    Ok(out)
}

// ------------------------------------------------------------------ assembler

fn arg(args: &[String], i: usize, what: &str) -> Result<String, String> {
    args.get(i).cloned().ok_or_else(|| format!("{what}: missing argument {}", i + 1))
}

/// Assemble one section (enable or disable) of a parsed script. `prior`
/// holds this script's allocations from an earlier section (for dealloc and
/// references from [DISABLE]).
pub fn assemble(lines: &[Line], env: &mut dyn Env, prior: &HashMap<String, u64>) -> Result<Output, String> {
    let bits = env.bitness();
    let ptr = if bits == 64 { 8 } else { 4 };
    let mut out = Output::default();
    let mut locals: HashMap<String, u64> = prior.clone();
    let mut labels: Vec<String> = Vec::new();

    // Pass 0: directives that define addresses, in order.
    for l in lines {
        let Stmt::Directive { name, args } = &l.stmt else { continue };
        let at = |e: String| format!("line {}: {e}", l.no);
        let reader = |a: u64| -> Result<u64, String> {
            let b = env.read(a, ptr)?;
            Ok(if ptr == 8 { u64::from_le_bytes(b.try_into().unwrap()) } else { u32::from_le_bytes(b.try_into().unwrap()) as u64 })
        };
        let res = |n: &str, local_only: bool| -> Option<u64> {
            let k = n.to_ascii_lowercase();
            locals.get(&k).copied().or_else(|| if local_only { None } else { env.symbol(n) })
        };
        match name.as_str() {
            "aobscanmodule" | "aobscan" | "aobscanregion" | "aobscanfunction" => {
                let sym = arg(args, 0, name).map_err(at)?;
                let pat_i = match name.as_str() {
                    "aobscan" => 1,
                    "aobscanregion" => 3,
                    _ => 2,
                };
                let pat = parse_aob(&arg(args, pat_i, name).map_err(at)?).map_err(at)?;
                let a = match name.as_str() {
                    "aobscanmodule" => env.aob_scan_module(args[1].trim_matches('"'), &pat),
                    "aobscan" => env.aob_scan(&pat),
                    "aobscanfunction" => env.aob_scan_function(args[1].trim_matches('"'), &pat),
                    _ => {
                        let s = eval(&args[1], &res, &reader).map_err(at)?;
                        let e = eval(&args[2], &res, &reader).map_err(at)?;
                        env.aob_scan_region(s, e, &pat)
                    }
                }
                .map_err(|e| at(format!("{name}({sym}): {e}")))?;
                locals.insert(sym.to_ascii_lowercase(), a);
            }
            "assert" => {
                let a = eval(&arg(args, 0, "assert").map_err(at)?, &res, &reader).map_err(at)?;
                let pat = parse_aob(&arg(args, 1, "assert").map_err(at)?).map_err(at)?;
                let have = env.read(a, pat.len()).map_err(at)?;
                if !pat.iter().zip(&have).all(|(p, h)| p.is_none_or(|b| b == *h)) {
                    return Err(at(format!("assert failed at {a:X}: the game code differs (wrong game version, or the script is already enabled)")));
                }
            }
            "label" => labels.extend(args.iter().map(|a| a.to_ascii_lowercase())),
            "registersymbol" => out.register.extend(args.iter().map(|a| (a.to_ascii_lowercase(), 0))),
            "unregistersymbol" => out.unregister.extend(args.iter().map(|a| a.to_ascii_lowercase())),
            "dealloc" => out.dealloc.extend(args.iter().map(|a| a.to_ascii_lowercase())),
            _ => {}
        }
    }
    // Allocations after all scans (their `near` usually names a scan result).
    for l in lines {
        let Stmt::Directive { name, args } = &l.stmt else { continue };
        if name != "alloc" && name != "globalalloc" {
            continue;
        }
        let at = |e: String| format!("line {}: {e}", l.no);
        let sym = arg(args, 0, name).map_err(at)?.to_ascii_lowercase();
        if locals.contains_key(&sym) && !prior.contains_key(&sym) {
            continue;
        }
        let reader = |a: u64| -> Result<u64, String> { Err(format!("can't dereference {a:X} in alloc")) };
        let res = |n: &str, local_only: bool| -> Option<u64> {
            locals.get(&n.to_ascii_lowercase()).copied().or_else(|| if local_only { None } else { env.symbol(n) })
        };
        let size = eval(&arg(args, 1, name).map_err(at)?, &res, &reader).map_err(at)?;
        let near = match args.get(2) {
            Some(n) => Some(eval(n, &res, &reader).map_err(at)?),
            None => None,
        };
        let a = env.alloc(size.max(1), near).map_err(|e| at(format!("alloc({sym}): {e}")))?;
        locals.insert(sym.clone(), a);
        out.allocs.push((sym, a, size));
    }

    // Layout passes.
    let mut label_addr: HashMap<String, u64> = HashMap::new();
    let mut min_len: HashMap<usize, usize> = HashMap::new(); // line index -> pinned size
    let mut emitted: Vec<(u64, Vec<u8>, usize)> = Vec::new();
    for pass in 0..10 {
        let final_try = pass >= 1;
        let mut cur: Option<u64> = None;
        let mut new_labels: HashMap<String, u64> = HashMap::new();
        let mut changed = false;
        emitted.clear();
        for (idx, l) in lines.iter().enumerate() {
            let at = |e: String| format!("line {}: {e}", l.no);
            // Unknown labels: early passes guess "a bit ahead" (forces long branches).
            let guess = cur.unwrap_or(0).wrapping_add(0x1000);
            let reader = |a: u64| -> Result<u64, String> {
                let b = env.read(a, ptr)?;
                Ok(if ptr == 8 { u64::from_le_bytes(b.try_into().unwrap()) } else { u32::from_le_bytes(b.try_into().unwrap()) as u64 })
            };
            let res = |n: &str, local_only: bool| -> Option<u64> {
                let k = n.to_ascii_lowercase();
                if let Some(v) = locals.get(&k) {
                    return Some(*v);
                }
                if labels.contains(&k) {
                    return new_labels.get(&k).or_else(|| label_addr.get(&k)).copied().or(Some(guess));
                }
                if local_only { None } else { env.symbol(n) }
            };
            match &l.stmt {
                Stmt::LabelDef(x) => {
                    let k = x.to_ascii_lowercase();
                    if labels.contains(&k) {
                        let a = cur.ok_or_else(|| at(format!("label '{x}' has no address (put it after an alloc'd or scanned address)")))?;
                        if new_labels.insert(k.clone(), a).is_some() {
                            return Err(at(format!("label '{x}' defined twice")));
                        }
                    } else {
                        cur = Some(eval(x, &res, &reader).map_err(at)?);
                    }
                }
                Stmt::Instr { mnemonic, operands } => {
                    let ip = cur.ok_or_else(|| at("code before any address".into()))?;
                    let want = min_len.get(&idx).copied().unwrap_or(0);
                    let b = assemble_instr(mnemonic, operands, ip, bits, want, &res, &reader).map_err(at)?;
                    if b.len() != want {
                        changed = true;
                        min_len.insert(idx, b.len());
                    }
                    cur = Some(ip + b.len() as u64);
                    emitted.push((ip, b, l.no));
                }
                Stmt::Data { width, items } => {
                    let ip = cur.ok_or_else(|| at("data before any address".into()))?;
                    let b = data_bytes(*width, items, &res, &reader).map_err(at)?;
                    cur = Some(ip + b.len() as u64);
                    emitted.push((ip, b, l.no));
                }
                Stmt::Nop(n) => {
                    let ip = cur.ok_or_else(|| at("nop before any address".into()))?;
                    let count = if n.trim().is_empty() { 1 } else { eval(n, &res, &reader).map_err(at)? };
                    if count > 0x1000 {
                        return Err(at(format!("nop {n}: too many")));
                    }
                    cur = Some(ip + count);
                    emitted.push((ip, vec![0x90; count as usize], l.no));
                }
                Stmt::Directive { name, args } if name == "readmem" => {
                    let ip = cur.ok_or_else(|| at("readmem before any address".into()))?;
                    let src = eval(&arg(args, 0, "readmem").map_err(at)?, &res, &reader).map_err(at)?;
                    let len = eval(&arg(args, 1, "readmem").map_err(at)?, &res, &reader).map_err(at)? as usize;
                    // Early passes may point at a guessed label; size is what matters then.
                    let b = match env.read(src, len) {
                        Ok(b) => b,
                        Err(e) if !final_try => {
                            let _ = e;
                            vec![0; len]
                        }
                        Err(e) => return Err(at(format!("readmem: {e}"))),
                    };
                    cur = Some(ip + len as u64);
                    emitted.push((ip, b, l.no));
                }
                _ => {}
            }
        }
        if new_labels != label_addr {
            changed = true;
        }
        label_addr = new_labels;
        if !changed && pass > 0 {
            break;
        }
        if pass == 9 {
            return Err("layout didn't settle after 10 passes".into());
        }
    }
    for l in &labels {
        if !label_addr.contains_key(l) && !locals.contains_key(l) {
            // Declared but never placed: fine unless something used it (eval would have failed).
        }
    }
    // Merge contiguous writes.
    for (a, b, no) in emitted {
        match out.writes.last_mut() {
            Some((pa, pb, _)) if *pa + pb.len() as u64 == a => pb.extend_from_slice(&b),
            _ => out.writes.push((a, b, no)),
        }
    }
    out.symbols = locals;
    out.symbols.extend(label_addr);
    for (name, addr) in &mut out.register {
        *addr = out.symbols.get(name.as_str()).copied().ok_or_else(|| format!("registersymbol({name}): not defined in this script"))?;
    }
    Ok(out)
}
