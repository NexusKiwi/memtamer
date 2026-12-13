// Release builds on Windows are GUI apps (no console window).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod aa;
mod agent;
mod app;
mod ct;
mod games;
mod guard;
mod hotkeys;
#[macro_use]
mod log;
mod mem;
mod mono;
mod perms;
mod platform;
mod ptrscan;
mod py;
mod py_view;
mod scan;
mod sound;
mod theme;
mod ue;
mod ue_view;
mod unity;
mod unity_view;
mod value;
#[cfg(test)]
mod tests;

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--install-desktop") {
        match perms::install_desktop_entry() {
            Ok(m) => println!("{m}"),
            Err(e) => eprintln!("failed: {e}"),
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--check-access") {
        let a = perms::check();
        println!("ptrace_scope={} cap_sys_ptrace={} -> {:?}", perms::ptrace_scope(), perms::has_ptrace_cap(), a);
        let e = perms::explain(&a);
        if !e.is_empty() {
            println!("{e}");
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--mcp") {
        // stdio MCP bridge: no memory access, no guard needed, stdout = protocol only.
        agent::run_bridge();
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--aa-check") {
        // Offline: what memtamer can do with each Auto Assembler script in a table.
        for path in &args[2..] {
            match ct::load(std::path::Path::new(path)) {
                Ok(entries) => println!("{}", aa::check::render(path, &aa::check::analyze(&entries))),
                Err(e) => eprintln!("{path}: {e}"),
            }
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--aa-asm") {
        // Offline: assemble a table's scripts against the game exe/dll on disk.
        let (Some(table), Some(module)) = (args.get(2), args.get(3)) else {
            eprintln!("usage: memtamer --aa-asm <table.CT> <game.exe|module.dll>");
            return Ok(());
        };
        match (ct::load(std::path::Path::new(table)), aa::pe::load(std::path::Path::new(module))) {
            (Ok(entries), Ok(img)) => println!("{}", aa::offline::run(&entries, img, std::path::Path::new(module))),
            (Err(e), _) => eprintln!("{table}: {e}"),
            (_, Err(e)) => eprintln!("{module}: {e}"),
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--unity") {
        // Dev: query the Unity reader of a live game.
        // usage: --unity <pid> roots | classes <q> | list <path> | search <path> <q> | find <class> | entry <path> | leaf <path>
        guard::refresh();
        let pid: i32 = args.get(2).and_then(|p| p.parse().ok()).expect("pid");
        let proc = mem::Process::open(pid).expect("open process");
        let t = std::time::Instant::now();
        let u = match unity::Unity::attach(proc) {
            Ok(u) => u,
            Err(e) => {
                eprintln!("attach: {e}");
                return Ok(());
            }
        };
        eprintln!("attached in {:?}: layout {:?}", t.elapsed(), u.layout);
        let a = |i: usize| args.get(i).cloned().unwrap_or_default();
        let out = match a(3).as_str() {
            "roots" => Ok(u.roots_text()),
            "classes" => Ok(u.classes_text(&a(4), 60)),
            "list" => u.list(&a(4), &a(5), 200),
            "search" => u.search(&a(4), &a(5), 4, 100),
            "find" => u.find_text(&a(4), &a(5), 20),
            "entry" => u.table_entry(&a(4)).map(|(t, b, o)| format!("{} {b} {}", t.label(), o.join(","))),
            "leaf" => u.leaf(&a(4)).map(|(t, addr)| format!("{} {addr:X}", t.label())),
            c => Err(format!("unknown command {c}")),
        };
        match out {
            Ok(t) => println!("{t}"),
            Err(e) => eprintln!("error: {e}"),
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--aa-run") {
        // Dev: enable named scripts of a table in a live process, then disable them.
        // usage: --aa-run <pid> <table.CT> <seconds per step> "Script A" "Script B" ...
        guard::refresh();
        let pid: i32 = args[2].parse().expect("pid");
        let entries = ct::load(std::path::Path::new(&args[3])).expect("table");
        let secs: u64 = args[4].parse().expect("seconds");
        let names = &args[5..];
        let p = mem::Process::open(pid).expect("open");
        let mut rt = aa::live::Runtime::default();
        let mut active: std::collections::HashSet<u32> = Default::default();
        let records = |active: &std::collections::HashSet<u32>| aa::live::Records {
            by_id: entries.iter().filter_map(|e| Some((e.id?, (e.desc.clone(), active.contains(&e.id?))))).collect(),
        };
        let find = |n: &str| entries.iter().find(|e| e.desc == n).expect("no such script");
        for n in names {
            let e = find(n);
            let t = std::time::Instant::now();
            match rt.enable(&p, e.id.unwrap() as u64, e.script.as_deref().unwrap_or(""), &records(&active)) {
                Ok(fx) => {
                    active.insert(e.id.unwrap());
                    println!("[{:.1?}] enabled '{n}' ({fx:?})", t.elapsed());
                }
                Err(err) => println!("enable '{n}' FAILED: {err}"),
            }
            watch(&p, &rt, secs);
        }
        for n in names.iter().rev() {
            let e = find(n);
            match rt.disable(&p, e.id.unwrap() as u64, &records(&active)) {
                Ok(_) => println!("disabled '{n}'"),
                Err(err) => println!("disable '{n}' FAILED: {err}"),
            }
            active.remove(&e.id.unwrap());
            watch(&p, &rt, secs);
        }
        std::thread::sleep(std::time::Duration::from_secs(3)); // let deferred frees run
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--aa-verify") {
        // Live stale-table check of every script (no changes to the game).
        guard::refresh();
        let pid: i32 = args[2].parse().expect("pid");
        let entries = ct::load(std::path::Path::new(&args[3])).expect("table");
        let p = mem::Process::open(pid).expect("open");
        let t = std::time::Instant::now();
        let fields = match ue::Ue::attach(p.clone()) {
            Ok(u) => {
                let ix = aa::stale::FieldIndex::from_unreal(&u);
                println!("Unreal reflection: {} properties indexed in {:.1?}", ix.len(), t.elapsed());
                Some(ix)
            }
            Err(e) => {
                println!("not an Unreal game (or not readable): {e}");
                None
            }
        };
        let reg = std::collections::HashMap::new();
        for e in entries.iter().filter(|e| matches!(e.kind, ct::Kind::Script)) {
            let f = aa::live::preflight(&p, &reg, e.script.as_deref().unwrap_or(""), fields.as_ref());
            println!("\n{} {}", if f.iter().any(|x| x.level == aa::stale::Level::Warn) { "⚠" } else { "✓" }, e.desc);
            for x in f {
                println!("    {}", x.text);
            }
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--selftest-alloc") {
        guard::refresh();
        let pid: i32 = args.get(2).and_then(|p| p.parse().ok()).expect("usage: --selftest-alloc <pid>");
        let p = mem::Process::open(pid).expect("open");
        let near = p.regions().unwrap().iter().find(|r| r.executable).map(|r| r.start);
        for round in 0..3 {
            let t = std::time::Instant::now();
            let a = match p.alloc_near(0x1000, near) {
                Ok(a) => a,
                Err(e) => return Ok(println!("alloc failed: {e}")),
            };
            let took = t.elapsed();
            let data = [0xDE, 0xAD, 0xBE, 0xEF, round as u8];
            p.write(a, &data).expect("write");
            let mut back = [0u8; 5];
            p.read(a, &mut back).expect("read");
            let mapped = p.regions().unwrap().iter().any(|r| r.start <= a && a < r.end && r.executable && r.writable);
            println!("round {round}: alloc at {a:X} ({:+} MiB from code) in {took:?}; write/read {}; rwx mapping {}", (a as i64 - near.unwrap_or(0) as i64) >> 20, back == data, mapped);
            p.free(a, 0x1000).expect("free");
            let gone = !p.regions().unwrap().iter().any(|r| r.start <= a && a < r.end);
            println!("         freed: {gone}; process alive: {}", p.alive());
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--selftest") {
        selftest(args.get(2).and_then(|p| p.parse().ok()));
        return Ok(());
    }
    let cli = args.get(1).is_some_and(|a| a.starts_with("--"));
    if !cli {
        log::init(); // CLI test modes print to stderr instead of rotating the GUI's log
    }
    guard::start();
    if args.get(1).map(String::as_str) == Some("--check-ptrs") {
        cli_check_ptrs(&args[2..]);
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--ue-ui-test") {
        let pid: i32 = args[2].parse().expect("pid");
        let proc = mem::Process::open(pid).expect("open");
        ue_view::headless_test(proc, &args[3..]);
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--ue-resolve") {
        let pid: i32 = args[2].parse().expect("pid");
        let proc = mem::Process::open(pid).expect("open");
        match ue_view::engine_for(proc) {
            Ok(e) => {
                for p in &args[3..] {
                    println!("== {p}");
                    match e.leaf_addr(p) {
                        Ok(a) => println!("   addr {a:X}"),
                        Err(err) => println!("   (not a leaf: {err})"),
                    }
                    println!("{}", e.list(p, "", 20).unwrap_or_else(|x| format!("   error: {x}")));
                    match e.table_entry(p) {
                        Ok((ty, addr, offs)) => println!("   CE path now: {addr} +{} ({})", offs.join(","), ty.label()),
                        Err(err) => println!("   table entry: {err}"),
                    }
                    // Dry plan only; nothing is written.
                    match e.plan_write(p, "1") {
                        Ok(w) => println!("   write plan: {} @ {:X}", w.desc, w.addr),
                        Err(err) => println!("   write plan: {err}"),
                    }
                }
            }
            Err(err) => println!("load failed: {err}"),
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--ue-bench") {
        // `--ue-bench <pid> <file with one path per line> [rounds]`: time resolving table paths.
        let pid: i32 = args[2].parse().expect("pid");
        let proc = mem::Process::open(pid).expect("open");
        let paths: Vec<String> = std::fs::read_to_string(&args[3]).expect("paths").lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect();
        let rounds: usize = args.get(4).and_then(|r| r.parse().ok()).unwrap_or(5);
        match ue_view::engine_for(proc) {
            Ok(e) => {
                for r in 0..rounds {
                    let t = std::time::Instant::now();
                    let ok = paths.iter().filter(|p| e.leaf_addr(p).is_ok()).count();
                    println!("round {r}: {}/{} resolved in {:.1} ms", ok, paths.len(), t.elapsed().as_secs_f64() * 1000.0);
                    if let Some(ms) = args.get(5).and_then(|m| m.parse().ok()) {
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                    }
                }
            }
            Err(err) => println!("load failed: {err}"),
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--ue-search") {
        // `--ue-search <pid> <path> <query> [depth]`: same as the ue_search MCP tool.
        let pid: i32 = args[2].parse().expect("pid");
        let proc = mem::Process::open(pid).expect("open");
        let depth = args.get(5).and_then(|d| d.parse().ok()).unwrap_or(4);
        match ue_view::engine_for(proc).and_then(|e| e.search(&args[3], &args[4], depth)) {
            Ok(t) => println!("{t}"),
            Err(err) => println!("error: {err}"),
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--ue-path") {
        let pid: i32 = args[2].parse().expect("pid");
        let proc = mem::Process::open(pid).expect("open");
        match ue_view::walk_path(proc.clone(), &args[3]) {
            Ok((addr, offs, loc, kind)) => {
                let offs_s: Vec<String> = offs.iter().map(|o| format!("{o:X}")).collect();
                let via_table = ct::resolve(&proc, &addr, &offs_s);
                let mut b = [0u8; 8];
                let _ = proc.read(loc, &mut b);
                println!("{kind} @ {loc:X}  raw={:X}", u64::from_le_bytes(b));
                println!("table entry: {addr} offsets {}", offs_s.join(","));
                println!("table resolver gives {:X?}  -> {}", via_table, if via_table.as_ref().ok() == Some(&loc) { "MATCH" } else { "MISMATCH" });
            }
            Err(e) => println!("error: {e}"),
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--notify-test") {
        // Shows one desktop notification (checks the platform's notifier).
        platform::notify("memtamer".into(), "Notifications work ✔".into());
        std::thread::sleep(std::time::Duration::from_secs(12));
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--ue") {
        cli_ue(&args[2..]);
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--py") {
        cli_py(&args[2..]);
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--refs") {
        cli_refs(&args[2..]);
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--ptrscan") {
        cli_ptrscan(&args[2..]);
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 800.0])
            .with_min_inner_size([760.0, 520.0])
            .with_app_id("memtamer")
            .with_icon(eframe::egui::IconData { rgba: include_bytes!("../assets/icon-64.rgba").to_vec(), width: 64, height: 64 })
            .with_title(if platform::is_elevated() { "memtamer (administrator)" } else { "memtamer" }),
        ..Default::default()
    };
    eframe::run_native("memtamer", options, Box::new(|cc| {
        theme::apply(&cc.egui_ctx);
        let app = app::App::new();
        cc.egui_ctx.set_zoom_factor(app.zoom());
        Ok(Box::new(app))
    }))
}

/// Developer/agent test: memtamer --ptrscan <pid> <hex addr> [levels] [max offset hex]
fn cli_ptrscan(a: &[String]) {
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;
    let pid: i32 = a[0].parse().expect("pid");
    let target = u64::from_str_radix(a[1].trim_start_matches("0x"), 16).expect("addr");
    let levels = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(5);
    let max_offset = a.get(3).and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0x2000);
    let proc = match mem::Process::open(pid) {
        Ok(p) => p,
        Err(e) => return eprintln!("{e}"),
    };
    let main = mem::main_exe_name(pid).unwrap_or_default();
    let pr = AtomicU64::new(0);
    let t = Instant::now();
    let map = ptrscan::build_map(&proc, &main, &pr).expect("map");
    println!("map: {} pointers ({} MiB) in {:.1}s", map.len(), map.len() * 16 >> 20, t.elapsed().as_secs_f32());
    let t = Instant::now();
    let opts = ptrscan::FindOpts { max_level: levels, max_offset, main_only: true, max_results: 100_000 };
    let paths = ptrscan::find_paths(&map, target, &opts, &pr);
    println!("paths: {} in {:.1}s", paths.len(), t.elapsed().as_secs_f32());
    let paths = ptrscan::rescan(&proc, &paths, None, Some(target));
    println!("still valid right now: {}", paths.len());
    let bases = ptrscan::module_bases(&proc);
    for p in paths.iter().take(15) {
        let ok = p.resolve(&proc, &bases) == Some(target);
        println!("  {}  {}", if ok { "ok " } else { "BAD" }, p.display());
    }
}

/// Developer/agent test: memtamer --check-ptrs <pid> <file of path lines> — prints each path's current 4-byte value.
fn cli_check_ptrs(a: &[String]) {
    let pid: i32 = a[0].parse().expect("pid");
    let proc = match mem::Process::open(pid) {
        Ok(p) => p,
        Err(e) => return eprintln!("{e}"),
    };
    let bases = ptrscan::module_bases(&proc);
    for l in std::fs::read_to_string(&a[1]).expect("file").lines() {
        let Some(p) = ptrscan::PtrPath::from_line(l) else { continue };
        let v = p.resolve(&proc, &bases).and_then(|addr| {
            let mut b = [0u8; 4];
            proc.read(addr, &mut b).ok()?;
            Some(format!("{addr:X} = {}", i32::from_le_bytes(b)))
        });
        if v.is_none() {
            // Show where the chain breaks.
            let mut steps = Vec::new();
            let mut addr = bases.get(&p.module.to_ascii_lowercase()).copied().unwrap_or(0).wrapping_add(p.base_off);
            for o in &p.offsets {
                match proc.read_ptr(addr) {
                    Ok(v) => {
                        steps.push(format!("[{addr:X}]={v:X}"));
                        addr = v.wrapping_add(*o);
                    }
                    Err(_) => {
                        steps.push(format!("[{addr:X}]=unreadable"));
                        break;
                    }
                }
            }
            println!("broken: {}  ({})", p.display(), steps.join(" "));
            continue;
        }
        println!("{:<28} {}", v.unwrap(), p.display());
    }
}

/// Developer/agent test: memtamer --refs <pid> <hex addr> <max off hex> [depth]
/// Prints the tree of pointers leading to an address, with a peek at the
/// memory after each pointer (to spot Unreal TArray {ptr, num, max} layouts).
fn cli_refs(a: &[String]) {
    use std::sync::atomic::AtomicU64;
    let pid: i32 = a[0].parse().expect("pid");
    let target = u64::from_str_radix(a[1].trim_start_matches("0x"), 16).expect("addr");
    let max_off = u64::from_str_radix(&a[2], 16).expect("off");
    let depth: usize = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(2);
    let proc = mem::Process::open(pid).expect("open");
    let main = mem::main_exe_name(pid).unwrap_or_default();
    let map = ptrscan::build_map(&proc, &main, &AtomicU64::new(0)).expect("map");
    fn walk(proc: &mem::Process, map: &ptrscan::PtrMap, t: u64, max_off: u64, d: usize, depth: usize) {
        let refs = map.refs(t, max_off);
        let pad = "    ".repeat(d);
        for (v, loc) in refs.iter().take(if d == 0 { 40 } else { 12 }) {
            let mut b = [0u8; 16];
            let peek = proc.read(loc + 8, &mut b).map(|_| {
                let n = i32::from_le_bytes(b[0..4].try_into().unwrap());
                let m = i32::from_le_bytes(b[4..8].try_into().unwrap());
                if n > 0 && m >= n && m < 100000 { format!("  TArray? num={n} max={m}") } else { String::new() }
            }).unwrap_or_default();
            let st = map.static_name(*loc).map(|s| format!("  STATIC {s}")).unwrap_or_default();
            println!("{pad}[{loc:X}] -> {v:X}  (+{:X}){peek}{st}", t - v);
            if d + 1 < depth && st.is_empty() {
                walk(proc, map, *loc, max_off, d + 1, depth);
            }
        }
        if refs.len() > 12 && d > 0 { println!("{pad}... {} more", refs.len() - 12); }
    }
    println!("target {target:X}");
    walk(&proc, &map, target, max_off, 0, depth);
}

/// Developer/agent explorer: memtamer --ue <pid> info|find <name>|class <name>|obj <hex>
fn cli_ue(a: &[String]) {
    let pid: i32 = a[0].parse().expect("pid");
    let proc = mem::Process::open(pid).expect("open");
    let t = std::time::Instant::now();
    let ue = match ue::Ue::attach(proc) {
        Ok(u) => u,
        Err(e) => return eprintln!("UE attach failed: {e}"),
    };
    eprintln!(
        "UE: names@{:X} objects@{:X} item={:#x} n={} ({:.1}s)",
        ue.name_blocks, ue.obj_array, ue.item_size, ue.num_objects(), t.elapsed().as_secs_f32()
    );
    let cmd = a.get(1).map(String::as_str).unwrap_or("info");
    let arg = a.get(2).cloned().unwrap_or_default();
    match cmd {
        "info" => {
            for i in 0..12 {
                if let Some(o) = ue.object(i) {
                    println!("{i:5} {o:X} {}", ue.full_name(o));
                }
            }
        }
        "find" => {
            for o in ue.find_by_name(&arg).into_iter().take(30) {
                println!("{o:X} {}", ue.full_name(o));
            }
        }
        "grep" => {
            // Classes/structs whose name contains the text (case-insensitive).
            let want = arg.to_ascii_lowercase();
            for i in 0..ue.num_objects() {
                let Some(o) = ue.object(i) else { continue };
                let k = ue.class_name(o);
                if !(k == "Class" || k == "ScriptStruct" || k.ends_with("GeneratedClass")) {
                    continue;
                }
                let n = ue.obj_name(o).unwrap_or_default();
                if n.to_ascii_lowercase().contains(&want) && !n.starts_with("Default__") {
                    println!("{o:X} {k} {n} size={:#x}", ue.struct_size(o));
                }
            }
        }
        "dtrows" => {
            // DataTable rows: RowStruct @+0x28, RowMap TMap<FName, uint8*> @+0x30
            // (sparse elements of 0x18: key FName, row ptr, hash links).
            let Some(dt) = ue.find_by_class("DataTable").into_iter().find(|&o| ue.obj_name(o).as_deref() == Some(arg.as_str())) else {
                return println!("no DataTable named {arg}");
            };
            let rs = ue.proc.read_ptr(dt + 0x28).unwrap_or(0);
            let props = ue.all_props(rs);
            println!("# {} rows of {}", arg, ue.obj_name(rs).unwrap_or_default());
            for (_, e) in ue.sparse_slots(dt + 0x30, 0x18, 100_000) {
                let key = ue.fname(e).unwrap_or_default();
                let row = ue.proc.read_ptr(e + 8).unwrap_or(0);
                let mut cols = vec![key];
                for p in &props {
                    let a = row + p.offset;
                    let v = match p.kind.as_str() {
                        "NameProperty" => ue.fname(a).unwrap_or_default(),
                        "IntProperty" => ue.proc.read_ptr(a).map(|x| (x as u32 as i32).to_string()).unwrap_or_default(),
                        "EnumProperty" | "ByteProperty" => {
                            let v = ue.proc.read_ptr(a).map(|x| x as u8 as i64).unwrap_or(0);
                            ue.prop_enum(p).and_then(|en| ue.enum_name(en, v)).unwrap_or(v.to_string())
                        }
                        "ArrayProperty" => {
                            let Some(inner) = ue.array_inner(p) else { continue };
                            let data = ue.proc.read_ptr(a).unwrap_or(0);
                            let n = ue.proc.read_ptr(a + 8).map(|x| x as u32).unwrap_or(0).min(64);
                            let en = ue.prop_enum(&inner);
                            (0..n as u64)
                                .map(|i| {
                                    let v = ue.proc.read_ptr(data + i * inner.elem_size as u64).map(|x| x as u8 as i64).unwrap_or(0);
                                    en.and_then(|en| ue.enum_name(en, v)).unwrap_or(v.to_string())
                                })
                                .collect::<Vec<_>>()
                                .join("+")
                        }
                        _ => continue,
                    };
                    cols.push(format!("{}={v}", p.name));
                }
                println!("{}", cols.join("\t"));
            }
        }
        "inst" => {
            for o in ue.find_by_class(&arg).into_iter().take(30) {
                println!("{o:X} {}", ue.full_name(o));
            }
        }
        "class" => {
            let Some(c) = ue.find_by_name(&arg).into_iter().find(|&o| {
                let k = ue.class_name(o);
                k == "Class" || k == "BlueprintGeneratedClass" || k == "ScriptStruct" || k.ends_with("GeneratedClass")
            }) else {
                return println!("class {arg} not found");
            };
            println!("{c:X} {} size={:#x} super={:?}", ue.full_name(c), ue.struct_size(c),
                ue.super_struct(c).map(|s| ue.path_name(s)));
            for p in ue.all_props(c) {
                let inner = if p.kind == "StructProperty" { ue.prop_extra(&p).and_then(|s| ue.obj_name(s)).map(|n| format!(" <{n}>")).unwrap_or_default() } else { String::new() };
                println!("  +{:<6X} {:<28} {:<20} size={} dim={}{inner} @{:X}", p.offset, p.name, p.kind, p.elem_size, p.array_dim, p.addr);
            }
        }
        "obj" => {
            let o = u64::from_str_radix(arg.trim_start_matches("0x"), 16).expect("hex");
            println!("{o:X} {}", ue.full_name(o));
            let Some(c) = ue.obj_class(o) else { return };
            for p in ue.all_props(c) {
                let mut b = [0u8; 8];
                let _ = ue.proc.read(o + p.offset, &mut b);
                let raw = u64::from_le_bytes(b);
                let shown = match p.kind.as_str() {
                    "ObjectProperty" | "WeakObjectProperty" | "ClassProperty" => {
                        if raw != 0 { format!("{raw:X} {}", ue.full_name(raw)) } else { "null".into() }
                    }
                    "IntProperty" => format!("{}", raw as u32 as i32),
                    "FloatProperty" => format!("{}", f32::from_bits(raw as u32)),
                    "BoolProperty" | "ByteProperty" => format!("{}", raw as u8),
                    "ArrayProperty" => {
                        let mut n = [0u8; 4];
                        let _ = ue.proc.read(o + p.offset + 8, &mut n);
                        format!("data={raw:X} num={}", i32::from_le_bytes(n))
                    }
                    _ => format!("{raw:X}"),
                };
                println!("  +{:<6X} {:<32} {:<18} {}", p.offset, p.name, p.kind, shown);
            }
        }
        "gworld" => match ue.find_gworld() {
            Some((addr, w)) => println!("GWorld = {addr:X} = \"{}\"+{:X} -> {w:X} {}", ue.main_module, addr - ue.main_base, ue.full_name(w)),
            None => println!("GWorld not found"),
        },
        "statics" => {
            let o = u64::from_str_radix(arg.trim_start_matches("0x"), 16).expect("hex");
            let slots = ue.static_refs(o);
            // Sample each slot 200 times over ~2 s to see which stay set.
            let mut hits = vec![0u32; slots.len()];
            for _ in 0..200 {
                for (k, s) in slots.iter().enumerate() {
                    if ue.proc.read_ptr(*s).ok() == Some(o) { hits[k] += 1; }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            for (k, s) in slots.iter().enumerate() {
                println!("\"{}\"+{:X}  set {}/200", ue.main_module, s - ue.main_base, hits[k]);
            }
        }
        "arr" => {
            // arr <obj> <array prop name> [index]
            let o = u64::from_str_radix(arg.trim_start_matches("0x"), 16).expect("hex");
            let pname = a.get(3).cloned().unwrap_or_default();
            let idx: u64 = a.get(4).and_then(|s| s.parse().ok()).unwrap_or(0);
            let Some(c) = ue.obj_class(o) else { return };
            let Some(p) = ue.all_props(c).into_iter().find(|p| p.name == pname) else { return println!("no prop") };
            println!("array prop @ {:X}", p.addr);
            let inner = [0x70u64, 0x78].iter().filter_map(|&off| ue.proc.read_ptr(p.addr + off).ok().filter(|&x| x > 0x10000)).next().expect("inner");
            let ikind = ue.proc.read_ptr(inner + ue.layout.field_class).ok().and_then(|fc| ue.fname(fc)).unwrap_or_default();
            let st = ue.proc.read_ptr(inner + ue.layout.prop_extra).unwrap_or(0);
            let ssize = ue.struct_size(st);
            let data = ue.proc.read_ptr(o + p.offset).unwrap_or(0);
            println!("{pname}: inner={ikind} struct={} size={ssize:#x} data={data:X}", ue.path_name(st));
            let elem = data + idx * ssize as u64;
            println!("element[{idx}] @ {elem:X}");
            fn dump(ue: &ue::Ue, st: u64, base: u64, rel: u64, depth: usize) {
                for f in ue.all_props(st) {
                    let mut b = [0u8; 8];
                    let _ = ue.proc.read(base + f.offset, &mut b);
                    let raw = u64::from_le_bytes(b);
                    let shown = match f.kind.as_str() {
                        "IntProperty" => format!("{}", raw as u32 as i32),
                        "FloatProperty" => format!("{}", f32::from_bits(raw as u32)),
                        "DoubleProperty" => format!("{}", f64::from_bits(raw)),
                        "BoolProperty" | "ByteProperty" => format!("{}", raw as u8),
                        "NameProperty" => ue.fname(base + f.offset).unwrap_or_default(),
                        "ObjectProperty" if raw != 0 => ue.full_name(raw),
                        _ => format!("{raw:X}"),
                    };
                    let pad = "  ".repeat(depth + 1);
                    println!("{pad}+{:<5X} {:<34} {:<16} {}", rel + f.offset, f.name, f.kind, shown);
                    if f.kind == "StructProperty" && depth < 2 {
                        if let Some(inner) = ue.prop_extra(&f) {
                            dump(ue, inner, base + f.offset, rel + f.offset, depth + 1);
                        }
                    }
                }
            }
            dump(&ue, st, elem, 0, 0);
            for f in Vec::<ue::Prop>::new() {
                let mut b = [0u8; 8];
                let _ = ue.proc.read(elem + f.offset, &mut b);
                let raw = u64::from_le_bytes(b);
                let shown = match f.kind.as_str() {
                    "IntProperty" => format!("{}", raw as u32 as i32),
                    "FloatProperty" => format!("{}", f32::from_bits(raw as u32)),
                    "DoubleProperty" => format!("{}", f64::from_bits(raw)),
                    "BoolProperty" | "ByteProperty" => format!("{}", raw as u8),
                    "NameProperty" => ue.fname(elem + f.offset).unwrap_or_default(),
                    "ObjectProperty" if raw != 0 => ue.full_name(raw),
                    _ => format!("{raw:X}"),
                };
                println!("  +{:<5X} {:<34} {:<16} {}", f.offset, f.name, f.kind, shown);
            }
        }
        "kind" => {
            // Live instances that have a property of this kind, e.g. `kind SetProperty`.
            let mut shown = 0;
            for i in 0..ue.num_objects() {
                let Some(o) = ue.object(i) else { continue };
                let Some(c) = ue.obj_class(o) else { continue };
                if ue.obj_name(o).is_some_and(|n| n.starts_with("Default__")) {
                    continue;
                }
                for p in ue.all_props(c).into_iter().filter(|p| p.kind == arg) {
                    let n = if p.kind == "ArrayProperty" { 0 } else { ue.sparse_len(o + p.offset) };
                    if n > 0 {
                        println!("{o:X} {} .{} +{:X} n={n} prop@{:X}", ue.class_name(o), p.name, p.offset, p.addr);
                        shown += 1;
                    }
                }
                if shown >= 15 {
                    break;
                }
            }
        }
        "raw" => {
            let o = u64::from_str_radix(arg.trim_start_matches("0x"), 16).expect("hex");
            let len: u64 = a.get(3).and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0x100);
            for off in (0..len).step_by(8) {
                let mut b = [0u8; 8];
                if ue.proc.read(o + off, &mut b).is_err() {
                    println!("+{off:<4X} ??");
                    continue;
                }
                let v = u64::from_le_bytes(b);
                let as_name = ue.name(v as u32).filter(|n| n.chars().all(|c| c.is_ascii_graphic())).unwrap_or_default();
                let as_obj = if v > 0x10000 && v < 0x7FFF_FFFF_FFFF {
                    ue.obj_name(v).filter(|n| n.chars().all(|c| c.is_ascii_graphic()) && !n.is_empty()).map(|n| format!("-> obj '{n}' class '{}'", ue.class_name(v))).unwrap_or_default()
                } else { String::new() };
                let as_fname = ue.proc.read_ptr(v).ok().and_then(|pp| ue.fname(pp)).filter(|n| n.ends_with("Property")).map(|n| format!("-> ptr to FFieldClass? '{n}'")).unwrap_or_default();
                println!("+{off:<4X} {v:016X}  i32=({},{})  name?='{as_name}' {as_obj} {as_fname}", v as u32 as i32, (v >> 32) as u32 as i32);
            }
        }
        _ => println!("unknown command"),
    }
}

/// `--selftest [pid]`: exercise the OS layer and time the anti-cheat guard
/// (for checking a new platform or a friend's machine).
fn selftest(pid: Option<i32>) {
    use std::time::Instant;
    let t = Instant::now();
    let procs = platform::processes();
    println!("processes: {} ({} mine) in {:?}", procs.len(), procs.iter().filter(|p| p.mine).count(), t.elapsed());
    let t = Instant::now();
    let sig = platform::system_signals();
    println!("system signals: {} in {:?}", sig.len(), t.elapsed());
    for _ in 0..3 {
        let t = Instant::now();
        let r = guard::check_system();
        println!("guard check_system: {:?} in {:?}", r, t.elapsed());
    }
    for g in games::running_games() {
        println!("game candidate: pid {} {} app_id={:?}", g.pid, g.exe, g.app_id);
    }
    println!("steam root: {}", platform::steam_root().display());
    println!("config: {}  state: {}  docs: {}", platform::config_dir().display(), platform::state_dir().display(), platform::documents_dir().display());
    let Some(pid) = pid else { return };
    println!("check_pid({pid}): {:?}", guard::check_pid(pid));
    guard::refresh();
    let p = match mem::Process::open(pid) {
        Ok(p) => p,
        Err(e) => return println!("open failed: {e}"),
    };
    println!("exe: {:?}  path: {:?}  alive: {}", mem::main_exe_name(pid), platform::exe_path(pid), p.alive());
    let regions = p.regions().unwrap_or_default();
    let rw: u64 = regions.iter().filter(|r| r.readable && r.writable).map(|r| r.end - r.start).sum();
    println!("regions: {} ({} MiB readable+writable)", regions.len(), rw >> 20);
    let mods = p.modules();
    println!("modules: {} e.g. {:?}", mods.len(), mods.iter().take(3).collect::<Vec<_>>());
    if let Some(r) = regions.iter().find(|r| r.readable && r.writable && r.path.is_empty()) {
        let mut b = [0u8; 16];
        let ok = p.read(r.start, &mut b).is_ok();
        println!("read {:#X}: {ok} {:02X?}", r.start, b);
        // Write the same bytes back: proves write access without changing anything.
        println!("write-back same bytes: {:?}", p.write(r.start, &b));
    }
    if let Some(r) = regions.iter().find(|r| r.readable && r.executable && !r.writable) {
        let mut b = [0u8; 4];
        let _ = p.read(r.start, &mut b);
        println!("write-back to read-only code page {:#X}: {:?}", r.start, p.write(r.start, &b));
    }
}

/// `--aa-run` helper: sleep `secs`, printing MEMTAMER_AA_WATCH values every 2 s.
/// Format: "name=expr:type;..." with type f32|f64|i32|u8|i64, expr using registered symbols.
fn watch(p: &mem::Process, rt: &aa::live::Runtime, secs: u64) {
    let spec = std::env::var("MEMTAMER_AA_WATCH").unwrap_or_default();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if !spec.is_empty() {
            let mut line = Vec::new();
            for w in spec.split(';').filter(|w| !w.is_empty()) {
                let (name, rest) = w.split_once('=').unwrap_or((w, w));
                let (expr, ty) = rest.rsplit_once(':').unwrap_or((rest, "i64"));
                let res = |n: &str, _l: bool| rt.registered.get(&n.to_ascii_lowercase()).copied();
                let rd = |a: u64| -> Result<u64, String> {
                    let mut b = [0u8; 8];
                    p.read(a, &mut b).map_err(|e| e.to_string())?;
                    Ok(u64::from_le_bytes(b))
                };
                let v = aa::asm::eval(expr, &res, &rd).and_then(|a| {
                    let mut b = [0u8; 8];
                    p.read(a, &mut b).map_err(|e| e.to_string())?;
                    Ok(match ty {
                        "f32" => format!("{:.1}", f32::from_le_bytes(b[..4].try_into().unwrap())),
                        "f64" => format!("{:.1}", f64::from_le_bytes(b)),
                        "i32" => format!("{}", i32::from_le_bytes(b[..4].try_into().unwrap())),
                        "u8" => format!("{}", b[0]),
                        _ => format!("{:X}", u64::from_le_bytes(b)),
                    })
                });
                line.push(format!("{name}={}", v.unwrap_or_else(|_| "-".into())));
            }
            println!("    {}", line.join("  "));
        }
        if std::time::Instant::now() >= end {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2).min(end - std::time::Instant::now()));
    }
}

/// Developer/agent test: memtamer --py <pid> roots | list <path> [filter] | search <path> <query> [depth]
/// | find <class path> [Field=Value] | pathto <hex addr> [depth] | leaf <path> | write <path> <value>
fn cli_py(a: &[String]) {
    let pid: i32 = a[0].parse().expect("pid");
    let proc = match mem::Process::open(pid) {
        Ok(p) => p,
        Err(e) => return eprintln!("{e}"),
    };
    let t = std::time::Instant::now();
    let py = match py::Py::attach(proc) {
        Ok(p) => p,
        Err(e) => return eprintln!("{e}"),
    };
    eprintln!("attached in {:.2}s: interp {:X} small0 {:X} types {:X?}", t.elapsed().as_secs_f32(), py.interp, py.small0, py.t);
    let arg = |i: usize| a.get(i).cloned().unwrap_or_default();
    let t = std::time::Instant::now();
    let out = match a.get(1).map(String::as_str).unwrap_or("roots") {
        "roots" => Ok(py.roots_text()),
        "list" => py.list(&arg(2), &arg(3), 300),
        "search" => py.search(&arg(2), &arg(3), arg(4).parse().unwrap_or(4), 200),
        "find" => py.find_instances(&arg(2), &arg(3), 40),
        "pathto" => {
            let addr = u64::from_str_radix(arg(2).trim_start_matches('@').trim_start_matches("0x"), 16).expect("hex");
            Ok(py.paths_to(addr, arg(3).parse().unwrap_or(8), 20).join("\n"))
        }
        "rawrefs" => {
            let addr = u64::from_str_radix(arg(2).trim_start_matches('@').trim_start_matches("0x"), 16).expect("hex");
            let refs = py.scan_refs(&std::collections::HashSet::from([addr]));
            Ok(refs.iter().map(|(_, at)| {
                let o = at - 0x10;
                format!("{at:X}  as +0x10 of {o:X}: {}", if py.is_live(o) { py.short(o) } else { "-".into() })
            }).collect::<Vec<_>>().join("\n"))
        }
        "leaf" => py.leaf(&arg(2)).map(|(t, a)| format!("{} @ {a:X}", t.label())),
        "write" => py.write(&arg(2), &arg(3)).map_err(|e| e.to_string()),
        other => Err(format!("unknown py command {other}")),
    };
    match out {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("error: {e}"),
    }
    eprintln!("({:.2}s)", t.elapsed().as_secs_f32());
}
