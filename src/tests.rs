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
