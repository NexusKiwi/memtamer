//! Self-tests: the test process scans and edits its own memory through the
//! same process_vm_* path used on games.

use crate::ct;
use crate::mem::Process;
use crate::scan::{first_scan, next_scan, Cmp, Query, Results};
use crate::value::ValueType;
use std::sync::atomic::AtomicU64;

fn me() -> Process {
    Process::open(std::process::id() as i32).unwrap()
}

fn hits(r: &Results) -> &[crate::scan::Hit] {
    match r {
        Results::Hits(h) => h,
        _ => panic!("expected hits"),
    }
}

#[test]
fn exact_then_next_scan_finds_value() {
    let p = me();
    let prog = AtomicU64::new(0);
    let mut target = Box::new(0x5EED_1234i32);
    let addr = &*target as *const i32 as u64;

    let r = first_scan(&p, &Query::new(ValueType::I32, Cmp::Exact, &format!("{}", 0x5EED_1234)).unwrap(), &prog);
    assert!(hits(&r).iter().any(|h| h.addr == addr), "first scan missed target");

    *target += 7;
    std::hint::black_box(&target);
    let r = next_scan(&p, &Query::new(ValueType::I32, Cmp::Increased, "").unwrap(), &r, &prog);
    let h = hits(&r);
    assert!(h.iter().any(|h| h.addr == addr), "next scan lost target");
    assert!(h.len() < 10, "too many survivors: {}", h.len());
}

#[test]
fn unknown_initial_value_then_decreased() {
    let p = me();
    let prog = AtomicU64::new(0);
    let mut hp = Box::new(87.25f32);
    let addr = &*hp as *const f32 as u64;

    let snap = first_scan(&p, &Query::new(ValueType::F32, Cmp::Unknown, "").unwrap(), &prog);
    assert!(matches!(snap, Results::Snapshot { .. }));
    *hp -= 10.0;
    std::hint::black_box(&hp);
    let r = next_scan(&p, &Query::new(ValueType::F32, Cmp::Decreased, "").unwrap(), &snap, &prog);
    assert!(hits(&r).iter().any(|h| h.addr == addr));
    let r = next_scan(&p, &Query::new(ValueType::F32, Cmp::Exact, "77.25").unwrap(), &r, &prog);
    assert!(hits(&r).iter().any(|h| h.addr == addr));
}

#[test]
fn float_rounding_tolerance() {
    let p = me();
    let prog = AtomicU64::new(0);
    let v = Box::new(123.456f32);
    let addr = &*v as *const f32 as u64;
    // Typing "123" should match 123.456 (within 0.5), like CE.
    let r = first_scan(&p, &Query::new(ValueType::F32, Cmp::Exact, "123").unwrap(), &prog);
    assert!(hits(&r).iter().any(|h| h.addr == addr));
    std::hint::black_box(&v);
}

#[test]
fn pointer_chain_and_write() {
    // base -> struct A { pad, *B } ; B { pad, pad, health }
    #[repr(C)]
    struct B {
        _a: u64,
        _b: u64,
        health: i32,
    }
    #[repr(C)]
    struct A {
        _pad: [u8; 0x10],
        b: *mut B,
    }
    let mut b = Box::new(B { _a: 0, _b: 0, health: 100 });
    let a = Box::new(A { _pad: [0; 0x10], b: &mut *b });
    let a_ptr: Box<*const A> = Box::new(&*a);
    let base = &*a_ptr as *const *const A as u64;

    let p = me();
    // [base] -> A, +10 -> &A.b ; [&A.b] -> B, +10 -> &B.health
    let resolved = ct::resolve(&p, &format!("{base:X}"), &["10".into(), "10".into()]).unwrap();
    assert_eq!(resolved, &b.health as *const i32 as u64);

    // Same thing via bracket expression.
    let e = ct::eval(&p, &format!("[[{base:X}]+10]+10")).unwrap();
    assert_eq!(e, resolved);

    p.write(resolved, &999i32.to_le_bytes()).unwrap();
    assert_eq!(std::hint::black_box(&b).health, 999);
}

#[test]
fn parses_ct_table() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<CheatTable CheatEngineTableVersion="45">
  <CheatEntries>
    <CheatEntry>
      <ID>1</ID>
      <Description>"Player"</Description>
      <GroupHeader>1</GroupHeader>
      <CheatEntries>
        <CheatEntry>
          <ID>2</ID>
          <Description>"Health"</Description>
          <VariableType>Float</VariableType>
          <Address>"AbioticFactor-Win64-Shipping.exe"+05A1B2C0</Address>
          <Offsets>
            <Offset>1F0</Offset>
            <Offset>30</Offset>
          </Offsets>
        </CheatEntry>
      </CheatEntries>
    </CheatEntry>
    <CheatEntry>
      <ID>3</ID>
      <Description>"Infinite stamina"</Description>
      <VariableType>Auto Assembler Script</VariableType>
      <AssemblerScript>[ENABLE]
// ...
[DISABLE]
</AssemblerScript>
    </CheatEntry>
    <CheatEntry>
      <ID>4</ID>
      <Description>"Name"</Description>
      <VariableType>String</VariableType>
      <Address>12345</Address>
    </CheatEntry>
  </CheatEntries>
</CheatTable>"#;
    let e = ct::parse(xml).unwrap();
    assert_eq!(e.len(), 4);
    assert!(matches!(e[0].kind, ct::Kind::Group));
    assert_eq!(e[1].desc, "Health");
    assert_eq!(e[1].depth, 1);
    assert!(matches!(e[1].kind, ct::Kind::Value(ValueType::F32)));
    assert_eq!(e[1].offsets, vec!["30", "1F0"]); // reversed into application order
    assert!(matches!(e[2].kind, ct::Kind::Script));
    assert!(matches!(e[3].kind, ct::Kind::Unsupported(_)));
}

#[test]
fn unquoted_hyphenated_module_tokenizes() {
    let p = me();
    let err = ct::eval(&p, "AbioticFactor-Win64-Shipping.exe+10").unwrap_err().to_string();
    assert!(err.contains("AbioticFactor-Win64-Shipping.exe"), "{err}");
    assert_eq!(ct::eval(&p, "100-10").unwrap(), 0xF0);
}

#[test]
fn guard_recognises_anticheat_names() {
    use crate::guard::check_pid;
    let _ = check_pid; // pid checks are exercised via Process::open in other tests
    for name in [
        "/games/Foo/EasyAntiCheat/EasyAntiCheat_x64.dll",
        "BEService_x64.exe",
        "start_protected_game.exe",
        "BEClient_x64.dll",
    ] {
        assert!(crate::guard::hit_for_test(name).is_some(), "{name} not flagged");
    }
    assert!(crate::guard::hit_for_test("AbioticFactor-Win64-Shipping.exe").is_none());
}

#[test]
fn ct_save_roundtrip_keeps_pointers_groups_and_scripts() {
    let src = r#"<?xml version="1.0" encoding="utf-8"?>
<CheatTable CheatEngineTableVersion="45"><CheatEntries>
<CheatEntry><ID>1</ID><Description>"Player"</Description><GroupHeader>1</GroupHeader><CheatEntries>
  <CheatEntry><ID>2</ID><Description>"Gauges &amp; stuff"</Description><VariableType>4 Bytes</VariableType>
    <Address>"AbioticFactor-Win64-Shipping.exe"+8A9B538</Address>
    <Offsets><Offset>458</Offset><Offset>B0</Offset><Offset>2D0</Offset></Offsets></CheatEntry>
  <CheatEntry><ID>3</ID><Description>"God mode"</Description><VariableType>Auto Assembler Script</VariableType>
    <AssemblerScript>[ENABLE]
alloc(newmem,$1000)
[DISABLE]
</AssemblerScript></CheatEntry>
</CheatEntries></CheatEntry>
</CheatEntries></CheatTable>"#;
    let a = ct::parse(src).unwrap();
    let save: Vec<ct::SaveEntry> = a
        .iter()
        .map(|e| ct::SaveEntry {
            desc: &e.desc,
            depth: e.depth,
            kind: match (&e.kind, &e.raw) {
                (_, Some(r)) => ct::SaveKind::Raw(r),
                (ct::Kind::Value(t), _) => ct::SaveKind::Value { ty: *t, address: &e.address, offsets: &e.offsets },
                _ => ct::SaveKind::Group,
            },
            hotkeys: e.hotkeys.clone(),
            ue_path: e.ue_path.as_deref(),
        })
        .collect();
    let xml = ct::to_xml(&save);
    let b = ct::parse(&xml).unwrap();
    assert_eq!(b.len(), 3, "{xml}");
    assert_eq!(b[1].desc, "Gauges & stuff");
    assert_eq!(b[1].offsets, vec!["2D0", "B0", "458"]);
    assert_eq!(b[1].depth, 1);
    assert!(matches!(b[2].kind, ct::Kind::Script));
    assert!(b[2].raw.as_ref().unwrap().contains("alloc(newmem,$1000)"));
}

#[test]
fn ptr_path_line_roundtrip() {
    let p = crate::ptrscan::PtrPath::from_line("\"AbioticFactor-Win64-Shipping.exe\"+8A9B538,2D0,B0,458").unwrap();
    assert_eq!(p.base_off, 0x8A9B538);
    assert_eq!(p.offsets, vec![0x2D0, 0xB0, 0x458]);
    assert_eq!(crate::ptrscan::PtrPath::from_line(&p.to_line()), Some(p));
}

#[test]
fn hotkeys_roundtrip_and_key_names() {
    use crate::hotkeys::{trigger_to_vks, vks_to_trigger};
    assert_eq!(trigger_to_vks("CTRL+SHIFT+F1"), vec![0x11, 0x10, 0x70]);
    assert_eq!(vks_to_trigger(&[0x11, 0x70]).as_deref(), Some("CTRL+F1"));
    assert_eq!(vks_to_trigger(&[0x60 + 5]).as_deref(), Some("KP_5"));
    assert_eq!(vks_to_trigger(&[0x12, 0x47]).as_deref(), Some("ALT+g"));
    let xml = r#"<?xml version="1.0"?><CheatTable><CheatEntries><CheatEntry><ID>0</ID><Description>"HP"</Description>
      <VariableType>Float</VariableType><Address>1000</Address>
      <Hotkeys><Hotkey><Action>Set Value</Action><Keys><Key>17</Key><Key>112</Key></Keys><Value>100</Value><ID>0</ID></Hotkey>
      <Hotkey><Action>Toggle Activation</Action><Keys><Key>113</Key></Keys><ID>1</ID></Hotkey></Hotkeys>
      </CheatEntry></CheatEntries></CheatTable>"#;
    let e = ct::parse(xml).unwrap();
    assert_eq!(e[0].hotkeys.len(), 2);
    assert_eq!(e[0].hotkeys[0].keys, vec![17, 112]);
    assert_eq!(e[0].hotkeys[0].value.as_deref(), Some("100"));
    let save = vec![ct::SaveEntry { desc: "HP", depth: 0, kind: ct::SaveKind::Value { ty: ValueType::F32, address: "1000", offsets: &[] }, hotkeys: e[0].hotkeys.clone(), ue_path: Some("Player character.Inv[ItemDataTable.RowName=PressureGauge].Count") }];
    let back = ct::parse(&ct::to_xml(&save)).unwrap();
    assert_eq!(back[0].hotkeys, e[0].hotkeys);
    assert_eq!(back[0].ue_path.as_deref(), Some("Player character.Inv[ItemDataTable.RowName=PressureGauge].Count"));
}

#[test]
fn sound_cues_are_valid_wavs() {
    use crate::sound::{wav, Cue};
    let dir = std::env::temp_dir().join(format!("memtamer-wavtest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, c) in [("on", Cue::On), ("off", Cue::Off), ("blip", Cue::Blip), ("error", Cue::Error)] {
        let w = wav(c);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize, w.len() - 8);
        std::fs::write(dir.join(format!("{name}.wav")), w).unwrap();
    }
    println!("WAVDIR={}", dir.display());
}

#[test]
fn ptrace_scope_decisions() {
    use crate::perms::{decide, Access};
    assert_eq!(decide(0, false, false), Access::Ok); // Fedora default
    assert_eq!(decide(1, false, false), Access::NeedsCapability { scope: 1 }); // Arch/CachyOS/Ubuntu default
    assert_eq!(decide(1, true, false), Access::Ok); // after setcap
    assert_eq!(decide(2, false, false), Access::NeedsCapability { scope: 2 });
    assert_eq!(decide(2, true, false), Access::Ok);
    assert_eq!(decide(3, true, true), Access::Disabled); // nothing helps until reboot
}

mod aa_parse {
    use crate::aa::{self, Stmt, lua};

    fn instr(m: &str, o: &str) -> Stmt {
        Stmt::Instr { mnemonic: m.into(), operands: o.into() }
    }

    #[test]
    fn stamina_script_sections_and_statements() {
        let src = "{ header\n comment }\n[ENABLE]\naobscanmodule(stamina_pointer,Game.exe,F3 0F 11 89 ?? ?? ?? ?? 48 8B D9) // unique\nalloc(newmem,$1000,stamina_pointer)\nlabel(return)\nnewmem:\n  movss xmm1,[rcx+00000924] //Max\n  jmp return\nstamina_pointer:\n  jmp newmem\n  nop 3\nreturn:\nregistersymbol(stamina_pointer)\n[DISABLE]\nstamina_pointer:\n  readmem(orig_stamina,8)\ndealloc(newmem)\n";
        let s = aa::parse(src);
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        assert!(s.has_sections);
        let e: Vec<&Stmt> = s.enable.iter().map(|l| &l.stmt).collect();
        assert_eq!(
            e[0],
            &Stmt::Directive { name: "aobscanmodule".into(), args: vec!["stamina_pointer".into(), "Game.exe".into(), "F3 0F 11 89 ?? ?? ?? ?? 48 8B D9".into()] }
        );
        assert_eq!(e[3], &Stmt::LabelDef("newmem".into()));
        assert_eq!(e[4], &instr("movss", "xmm1,[rcx+00000924]"));
        assert_eq!(e[8], &Stmt::Nop("3".into()));
        assert_eq!(s.enable[0].no, 4, "line numbers survive the block comment");
        assert_eq!(s.disable.len(), 3);
    }

    #[test]
    fn defines_before_enable_apply_to_both_sections() {
        let src = "define(address,\"Mod.AFGWeapon::FireAmmunition\"+87)\ndefine(bytes,FF 8F 40 05 00 00)\n[ENABLE]\nassert(address,bytes)\naddress:\n  jmp newmem\n[DISABLE]\naddress:\n  db bytes\n";
        let s = aa::parse(src);
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        assert!(s.enable.iter().any(|l| l.stmt == Stmt::LabelDef("\"Mod.AFGWeapon::FireAmmunition\"+87".into())));
        assert!(s.disable.iter().any(|l| l.stmt == Stmt::Data { width: 1, items: "FF 8F 40 05 00 00".split(' ').map(String::from).collect() }));
    }

    #[test]
    fn data_with_casts_is_not_a_directive() {
        assert_eq!(aa::parse_line("dq (double)999999").unwrap(), Stmt::Data { width: 8, items: vec!["(double)999999".into()] });
        assert_eq!(aa::parse_line("jmp far newmem").unwrap(), instr("jmp", "far newmem"));
        assert_eq!(aa::parse_line("lock xadd [rax],ecx").unwrap(), instr("lock xadd", "[rax],ecx"));
        assert_eq!(aa::parse_line("\"Mod.F::G\"+87:").unwrap(), Stmt::LabelDef("\"Mod.F::G\"+87".into()));
    }

    #[test]
    fn lua_blocks_from_real_tables() {
        let s = aa::parse("[ENABLE]\n{$LUA}\nwriteByte(\"infleben\",1)\n{$ASM}\n[DISABLE]\n{$lua}\nif syntaxcheck then return end\nlocal nc = getAddressList().getMemoryRecordByID(325)\nif (nc ~= nil) and nc.Active then nc.Active = false end\nif getAddressSafe(\"fly\") ~= nil then writeByte(\"fly\",2) end\n{$asm}\n");
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        let Stmt::Lua { parsed: Ok(p), .. } = &s.disable[0].stmt else { panic!("{:?}", s.disable) };
        assert_eq!(p.len(), 4);
        let u = lua::uses(p);
        assert!(u.calls.contains(&".getMemoryRecordByID".to_string()));
        assert_eq!(u.symbols, vec!["fly".to_string(), "fly".to_string()]);
        assert!(lua::parse("for i=1,10 do end").is_err());
    }

    #[test]
    fn aob_patterns() {
        assert_eq!(aa::parse_aob("4C 8B ?? 33").unwrap(), vec![Some(0x4C), Some(0x8B), None, Some(0x33)]);
        assert_eq!(aa::parse_aob("4C8B**33").unwrap(), vec![Some(0x4C), Some(0x8B), None, Some(0x33)]);
        assert!(aa::parse_aob("4C ZZ").is_err());
    }

    #[test]
    fn operand_symbols() {
        use crate::aa::check::idents;
        assert_eq!(idents("[rbp-27]"), vec!["rbp", "27"]);
        assert_eq!(idents("AbioticFactor-Win64-Shipping.exe+10"), vec!["AbioticFactor-Win64-Shipping.exe", "10"]);
        assert_eq!(idents("dword ptr [rsi+38],(float)100"), vec!["dword", "ptr", "rsi", "38", "100"]);
    }
}

mod aa_asm {
    use crate::aa::{self, asm::{self, Env}};
    use std::collections::HashMap;

    /// Game "module" at 0x140000000 with fake code; allocations above it.
    struct Mock {
        code: Vec<u8>,
        next: u64,
    }
    const BASE: u64 = 0x1_4000_0000;
    impl Env for Mock {
        fn bitness(&self) -> u32 {
            64
        }
        fn read(&self, a: u64, len: usize) -> Result<Vec<u8>, String> {
            let o = (a - BASE) as usize;
            self.code.get(o..o + len).map(|s| s.to_vec()).ok_or("oob".into())
        }
        fn symbol(&self, n: &str) -> Option<u64> {
            n.eq_ignore_ascii_case("Game.exe").then_some(BASE)
        }
        fn aob_scan_module(&self, _m: &str, pat: &[Option<u8>]) -> Result<u64, String> {
            crate::aa::pe::find(&self.code, pat, 1).first().map(|&o| BASE + o as u64).ok_or("nf".into())
        }
        fn aob_scan(&self, p: &[Option<u8>]) -> Result<u64, String> {
            self.aob_scan_module("", p)
        }
        fn aob_scan_region(&self, _: u64, _: u64, p: &[Option<u8>]) -> Result<u64, String> {
            self.aob_scan_module("", p)
        }
        fn aob_scan_function(&self, _: &str, p: &[Option<u8>]) -> Result<u64, String> {
            self.aob_scan_module("", p)
        }
        fn alloc(&mut self, size: u64, _near: Option<u64>) -> Result<u64, String> {
            let a = self.next;
            self.next += (size + 0xFFF) & !0xFFF;
            Ok(a)
        }
    }

    fn one(src: &str) -> Vec<u8> {
        let mut env = Mock { code: vec![0; 64], next: BASE + 0x10_0000 };
        let s = aa::parse(&format!("[ENABLE]\nalloc(m,100)\nm:\n{src}\n[DISABLE]\n"));
        let out = asm::assemble(&s.enable, &mut env, &HashMap::new()).unwrap_or_else(|e| panic!("{src}: {e}"));
        out.writes[0].1.clone()
    }

    #[test]
    fn encodings_from_real_tables() {
        assert_eq!(one("movss xmm1,[rcx+00000924]"), [0xF3, 0x0F, 0x10, 0x89, 0x24, 0x09, 0, 0]);
        assert_eq!(one("mov dword ptr [rsi+38],000003E7"), [0xC7, 0x46, 0x38, 0xE7, 0x03, 0, 0]);
        assert_eq!(one("cmp dword ptr [rsi+3C],00"), [0x83, 0x7E, 0x3C, 0x00]);
        assert_eq!(one("imul esi,esi,38"), [0x6B, 0xF6, 0x38]);
        assert_eq!(one("mov [rsp+000000D8],r12"), [0x4C, 0x89, 0xA4, 0x24, 0xD8, 0, 0, 0]);
        assert_eq!(one("movq xmm2,r11"), [0x66, 0x49, 0x0F, 0x6E, 0xD3]);
        assert_eq!(one("add eax,-03"), [0x83, 0xC0, 0xFD]);
        assert_eq!(one("pushfq"), [0x9C]);
        assert_eq!(one("call qword ptr [rax+000007C8]"), [0xFF, 0x90, 0xC8, 0x07, 0, 0]);
        assert_eq!(one("mov r11,00000000495BBA00"), [0x49, 0xC7, 0xC3, 0x00, 0xBA, 0x5B, 0x49]);
        assert_eq!(one("dd (float)1"), 1.0f32.to_bits().to_le_bytes());
        assert_eq!(one("dq (double)999999"), 999999f64.to_bits().to_le_bytes());
        assert_eq!(one("db 'AB' 00"), [0x41, 0x42, 0x00]);
    }

    #[test]
    fn injection_layout_labels_and_rip_relative() {
        // Original game code: movss [rcx+8F0],xmm1 (8 bytes) found by AOB.
        let mut code = vec![0xCC; 64];
        code[16..24].copy_from_slice(&[0xF3, 0x0F, 0x11, 0x89, 0xF0, 0x08, 0, 0]);
        let mut env = Mock { code, next: BASE + 0x10_0000 };
        let src = "[ENABLE]\naobscanmodule(inj,Game.exe,F3 0F 11 89 F0 08 00 00)\nalloc(newmem,$1000,inj)\nlabel(return)\nlabel(flag)\nnewmem:\n  cmp byte ptr [flag],01\n  jz return\n  jmp far return\nflag:\n  db 01\ninj:\n  jmp newmem\n  nop 3\nreturn:\nregistersymbol(flag)\n[DISABLE]\n";
        let s = aa::parse(src);
        let out = asm::assemble(&s.enable, &mut env, &HashMap::new()).unwrap();
        let newmem = BASE + 0x10_0000;
        let ret = BASE + 16 + 8;
        let (a0, cave, _) = &out.writes[0];
        assert_eq!(*a0, newmem);
        // cmp byte ptr [rip+X],1: X points at `flag`
        assert_eq!(&cave[..2], &[0x80, 0x3D]);
        let flag = out.symbols["flag"];
        let rel = i32::from_le_bytes(cave[2..6].try_into().unwrap()) as i64;
        assert_eq!((newmem + 7) as i64 + rel, flag as i64);
        // jz return: forward reference → rel32
        assert_eq!(&cave[7..9], &[0x0F, 0x84]);
        let rel = i32::from_le_bytes(cave[9..13].try_into().unwrap()) as i64;
        assert_eq!((newmem + 13) as i64 + rel, ret as i64);
        // jmp far: FF 25 00000000 + absolute target
        assert_eq!(&cave[13..19], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(u64::from_le_bytes(cave[19..27].try_into().unwrap()), ret);
        assert_eq!(cave[27], 0x01);
        // Patch: jmp rel32 to newmem + 3 nops = exactly the 8 original bytes.
        let (a1, patch, _) = &out.writes[1];
        assert_eq!(*a1, BASE + 16);
        assert_eq!(patch.len(), 8);
        assert_eq!(patch[0], 0xE9);
        assert_eq!(&patch[5..], &[0x90, 0x90, 0x90]);
        assert_eq!(out.register, vec![("flag".to_string(), flag)]);
    }

    #[test]
    fn assert_rejects_changed_code() {
        let mut env = Mock { code: vec![0x90; 64], next: BASE + 0x10_0000 };
        let s = aa::parse("[ENABLE]\nassert(Game.exe+10,FF 8F)\n[DISABLE]\n");
        let e = asm::assemble(&s.enable, &mut env, &HashMap::new()).unwrap_err();
        assert!(e.contains("assert failed"), "{e}");
    }

    #[test]
    fn expressions() {
        let res = |n: &str, _l: bool| (n == "AbioticFactor-Win64-Shipping.exe").then_some(0x1_4000_0000);
        let rd = |_a: u64| -> Result<u64, String> { Ok(0) };
        assert_eq!(asm::eval("AbioticFactor-Win64-Shipping.exe+10", &res, &rd).unwrap(), 0x1_4000_0010);
        assert_eq!(asm::eval("$1000", &res, &rd).unwrap(), 0x1000);
        assert_eq!(asm::eval("#100", &res, &rd).unwrap(), 100);
        assert_eq!(asm::eval("10-2*3", &res, &rd).unwrap(), 0x10 - 6);
    }
}

mod aa_symbols {
    use crate::aa::symbols::{split_module, undecorate};

    #[test]
    fn msvc_undecorate() {
        assert_eq!(undecorate("?FireAmmunition@AFGWeapon@@QEAAXXZ").as_deref(), Some("AFGWeapon::FireAmmunition"));
        assert_eq!(undecorate("?GetViewPoint@ULocalPlayer@@UEBAXAEAUFMinimalViewInfo@@@Z").as_deref(), Some("ULocalPlayer::GetViewPoint"));
        assert_eq!(undecorate("?GWorld@@3PEAVUWorld@@EA").as_deref(), Some("GWorld"));
        assert_eq!(undecorate("memcpy").as_deref(), Some("memcpy"));
        assert_eq!(undecorate("??0FString@@QEAA@XZ"), None); // constructor
        assert_eq!(undecorate("?Get@?$TArray@H@@QEAAXXZ"), None); // template scope
    }

    #[test]
    fn module_prefix() {
        let stems = ["FactoryGameSteam-FactoryGame-Win64-Shipping"];
        assert_eq!(
            split_module("FactoryGameSteam-FactoryGame-Win64-Shipping.AFGWeapon::FireAmmunition", &stems),
            Some((0, "AFGWeapon::FireAmmunition".to_string()))
        );
        assert_eq!(split_module("factorygamesteam-factorygame-win64-shipping.dll.Foo", &stems), Some((0, "Foo".to_string())));
        assert_eq!(split_module("Other.Foo", &stems), None);
    }
}

mod aa_lua_exec {
    use crate::aa::lua::{self, Host};
    use std::collections::HashMap;

    #[derive(Default)]
    struct H {
        syms: HashMap<String, u64>,
        mem: HashMap<u64, u8>,
        active: HashMap<u32, bool>,
        toggles: Vec<(u32, bool)>,
    }
    impl Host for H {
        fn address(&mut self, s: &str) -> Option<u64> {
            self.syms.get(s).copied()
        }
        fn read(&mut self, a: u64, n: usize) -> Result<Vec<u8>, String> {
            Ok((0..n as u64).map(|i| *self.mem.get(&(a + i)).unwrap_or(&0)).collect())
        }
        fn write(&mut self, a: u64, b: &[u8]) -> Result<(), String> {
            for (i, x) in b.iter().enumerate() {
                self.mem.insert(a + i as u64, *x);
            }
            Ok(())
        }
        fn record_exists(&self, id: u32) -> bool {
            self.active.contains_key(&id)
        }
        fn record_by_description(&self, _: &str) -> Option<u32> {
            None
        }
        fn record_active(&self, id: u32) -> bool {
            self.active.get(&id).copied().unwrap_or(false)
        }
        fn set_record_active(&mut self, id: u32, on: bool) {
            self.toggles.push((id, on));
        }
        fn print(&mut self, _: &str) {}
    }

    fn run(src: &str, h: &mut H) -> Result<(), String> {
        lua::exec(&lua::parse(src)?, h)
    }

    #[test]
    fn abiotic_patterns() {
        let mut h = H::default();
        // Fly Mode enable without "Activate This": refuses.
        let fly_on = r#"if syntaxcheck then return end if getAddressSafe("fly") == nil then error("") end writeByte("fly",1)"#;
        assert!(run(fly_on, &mut h).is_err());
        h.syms.insert("fly".into(), 0x1000);
        run(fly_on, &mut h).unwrap();
        assert_eq!(h.mem[&0x1000], 1);
        // Fly Mode disable: switches No Clip (325) off if active, writes 2.
        h.active.insert(325, true);
        let fly_off = r#"if syntaxcheck then return end local nc = getAddressList().getMemoryRecordByID(325) if (nc ~= nil) and nc.Active then nc.Active = false end if getAddressSafe("fly") ~= nil then writeByte("fly",2) end"#;
        run(fly_off, &mut h).unwrap();
        assert_eq!(h.toggles, vec![(325, false)]);
        assert_eq!(h.mem[&0x1000], 2);
        // No Clip enable needs Fly Mode (327) active.
        let nc_on = r#"if syntaxcheck then return end local fm = getAddressList().getMemoryRecordByID(327) if (fm == nil) or (not fm.Active) then error("") end"#;
        assert!(run(nc_on, &mut h).is_err());
        h.active.insert(327, true);
        run(nc_on, &mut h).unwrap();
        // Typed writes/reads.
        h.syms.insert("f".into(), 0x2000);
        run(r#"writeFloat("f", 1.5) writeInteger(0x3000, readInteger("f") + 0)"#, &mut h).unwrap();
        assert_eq!(h.read(0x2000, 4).unwrap(), 1.5f32.to_le_bytes());
    }
}

mod aa_stale {
    use crate::aa::stale::*;

    const SCRIPT: &str = "{ Game   : AbioticFactor-Win64-Shipping.exe\n  Version: 1.4.0.28206\n  Date   : 2025-05-17\n  Author : Vater\n}\n[ENABLE]\nnewmem:\n  movsd xmm1,[r14+A90]  // max Hunger\n  movsd [r14+A88],xmm1  // current Hunger\n  mov r13,[r14+00000A00]  // CharacterInventory\n  mov rsi,[r13+000000B0]  // CurrentInventory.AllocatorInstance\n  movss xmm1,[rcx+00000924] //MaxStamina\n[DISABLE]\n{\n// ---------- INJECTING HERE ----------\nAbioticFactor-Win64-Shipping.UFoo::Bar+1B: F3 0F 11 89 20 09 00 00     - movss [rcx+00000920],xmm1\n// ---------- DONE INJECTING  ----------\n}\n";

    fn af_index() -> FieldIndex {
        // Offsets from the installed build (read via the Unreal reader on 2026-11-15).
        let mut ix = FieldIndex::default();
        for (n, o) in [("CurrentHunger", 0xA58), ("MaxHunger", 0xA60), ("CurrentFatigue", 0xA88), ("MaxFatigue", 0xA90), ("CharacterInventory", 0x9D0), ("CurrentStamina", 0x8F0), ("MaxStamina", 0x8F4)] {
            ix.insert("Abiotic_PlayerCharacter_C", n, o, 8);
        }
        ix.insert("Abiotic_InventoryComponent_C", "CurrentInventory", 0xB0, 16);
        ix
    }

    #[test]
    fn header_and_dates() {
        let h = header(SCRIPT);
        assert_eq!(h.version.as_deref(), Some("1.4.0.28206"));
        assert_eq!(h.date.as_deref(), Some("2025-05-17"));
        assert_eq!(fmt_days(parse_date("2025-05-17").unwrap()), "2025-05-17");
        assert_eq!(parse_date("17.05.2025"), parse_date("2025-05-17"));
        let updated = parse_date("2026-11-09");
        assert_eq!(check_dates(&h, updated, false).unwrap().level, Level::Warn);
        assert_eq!(check_dates(&h, updated, true).unwrap().level, Level::Info);
        assert!(check_dates(&h, parse_date("2025-05-17"), false).is_none());
    }

    #[test]
    fn field_names_catch_the_abiotic_incident() {
        let notes = field_notes(SCRIPT);
        assert_eq!(notes.len(), 5);
        let f = check_fields(&notes, &af_index());
        let text: Vec<&str> = f.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(f.len(), 4, "{text:#?}"); // CurrentInventory at +B0 is right
        assert!(text[0].contains("MaxHunger is at +A60"), "{}", text[0]);
        assert!(text[1].contains("CurrentHunger is at +A58"));
        assert!(text[2].contains("CharacterInventory is at +9D0"));
        assert!(text[3].contains("MaxStamina is at +8F4"));
        // A member inside a field (TArray count at +8) is fine; outside it isn't.
        let num = field_notes("  mov r8d,[r13+000000B8]  // CurrentInventory.ArrayNum\n  mov r8d,[r13+000000D0]  // CurrentInventory.ArrayNum\n");
        let f = check_fields(&num, &af_index());
        assert_eq!(f.len(), 1);
        assert!(f[0].text.contains("+D0"));
    }

    #[test]
    fn original_code_offset_drift() {
        let notes = inject_notes(SCRIPT);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].bytes, [0xF3, 0x0F, 0x11, 0x89, 0x20, 0x09, 0, 0]);
        // Installed game: movss [rcx+8F0],xmm1 — same instruction, new offset.
        let ours = vec![(0x1_4000_0000u64, vec![0xF3, 0x0F, 0x11, 0x89, 0xF0, 0x08, 0, 0, 0x90])];
        let f = check_code(&notes, &ours, 64);
        assert_eq!(f.len(), 1);
        assert!(f[0].text.contains("movss [rcx+8F0],xmm1"), "{}", f[0].text);
        // Unrelated instruction sharing a REX prefix: no finding.
        let other = vec![(0x1_4000_0000u64, vec![0x48, 0x8B, 0xD9, 0x83, 0xC0, 0xFD])];
        assert!(check_code(&notes, &other, 64).is_empty());
        // Identical bytes: no finding.
        let same = vec![(0x1_4000_0000u64, notes[0].bytes.clone())];
        assert!(check_code(&notes, &same, 64).is_empty());
    }
}
