use crate::ct::{self, Kind};
use crate::games::{self, GameProc, SteamGame};
use crate::mem::Process;
use crate::ptrscan::{self, FindOpts, PtrPath};
use std::path::PathBuf;
use crate::scan::{self, Cmp, Query, Results};
use crate::value::ValueType;
use eframe::egui::{self, Color32, RichText};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- freezing

#[derive(Clone)]
struct FreezeTarget {
    address: String,
    offsets: Vec<String>,
    bytes: Vec<u8>,
    /// Name-based path (Unreal, Python with a "py:" prefix, Unity with "unity:"), resolved fresh each tick.
    ue: Option<(NameCtx, String)>,
}

/// Readers that name-based entries resolve through.
#[derive(Clone, Default)]
pub struct NameCtx {
    pub ue: Option<crate::ue_view::UeCtx>,
    pub py: Option<crate::py::PyCtx>,
    pub unity: Option<crate::unity::UnityCtx>,
}

fn py_path(p: &str) -> Option<&str> {
    p.strip_prefix("py:")
}

fn unity_path(p: &str) -> Option<&str> {
    p.strip_prefix("unity:")
}

/// Unreal paths are the name paths without a reader prefix.
fn is_ue_path(p: &str) -> bool {
    py_path(p).is_none() && unity_path(p).is_none()
}

/// Resolve an entry: name-based path if it has one, else CE address+offsets.
fn resolve_any(proc: &Process, ctx: Option<&NameCtx>, ue_path: Option<&String>, address: &str, offsets: &[String]) -> Result<u64, String> {
    match ue_path {
        Some(path) if unity_path(path).is_some() => {
            let u = ctx.and_then(|c| c.unity.as_ref()).ok_or("Unity data not loaded yet")?;
            crate::unity::without_scan(|| u.0.leaf(unity_path(path).unwrap())).map(|(_, a)| a)
        }
        Some(path) => match py_path(path) {
            Some(pp) => {
                let py = ctx.and_then(|c| c.py.as_ref()).ok_or("Python data not loaded yet")?;
                crate::py::without_scan(|| py.0.leaf(pp)).map(|(_, a)| a)
            }
            None => ctx.and_then(|c| c.ue.as_ref()).ok_or("Unreal data not loaded yet")?.leaf_addr(path),
        },
        None => ct::resolve(proc, address, offsets).map_err(|e| e.to_string()),
    }
}

/// Write an entry's value. Python values are never changed in place (small
/// numbers are shared by the whole game): the attribute is pointed at an
/// object holding the new value instead.
fn write_any(proc: &Process, ctx: Option<&NameCtx>, ue_path: Option<&String>, addr: u64, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(pp) = ue_path.and_then(|p| py_path(p)) {
        let py = ctx.and_then(|c| c.py.as_ref()).ok_or_else(|| anyhow::anyhow!("Python data not loaded yet"))?;
        let text = match bytes.len() {
            4 => i32::from_le_bytes(bytes.try_into().unwrap()).to_string(),
            8 => f64::from_le_bytes(bytes.try_into().unwrap()).to_string(),
            n => anyhow::bail!("Python entries are 4 Bytes (int) or Double (float), not {n} bytes"),
        };
        return crate::py::without_scan(|| py.0.write(pp, &text)).map(|_| ());
    }
    proc.write(addr, bytes)
}

#[derive(Default)]
struct FreezeState {
    proc: Option<Process>,
    targets: HashMap<u64, FreezeTarget>,
}

/// Rewrites frozen values every 50 ms on its own thread, so freezing keeps
/// working while the window is minimised. Pointer chains are re-resolved
/// each tick so frozen values follow the player across respawns/level loads.
/// Name-path table entries are resolved here, off the UI thread, so a big
/// table never stalls drawing: the UI shows the latest result per entry.
#[derive(Default)]
struct ResolveState {
    proc: Option<Process>,
    ctx: Option<NameCtx>,
    /// (entry id, path) to keep resolved; replaced by the UI each frame.
    jobs: Vec<(u64, String)>,
    results: HashMap<u64, Result<u64, String>>,
}

fn spawn_resolver(state: Arc<Mutex<ResolveState>>) {
    std::thread::Builder::new()
        .name("table-resolver".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let (proc, ctx, jobs) = {
                let s = state.lock().unwrap();
                match (&s.proc, &s.ctx) {
                    (Some(p), Some(c)) if !s.jobs.is_empty() => (p.clone(), c.clone(), s.jobs.clone()),
                    _ => continue,
                }
            };
            let mut out = HashMap::new();
            for (id, path) in jobs {
                out.insert(id, resolve_any(&proc, Some(&ctx), Some(&path), "", &[]));
            }
            state.lock().unwrap().results = out;
        })
        .expect("resolver thread");
}

fn spawn_freezer(state: Arc<Mutex<FreezeState>>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(50));
        let (proc, targets) = {
            let s = state.lock().unwrap();
            match &s.proc {
                Some(p) if !s.targets.is_empty() => (p.clone(), s.targets.values().cloned().collect::<Vec<_>>()),
                _ => continue,
            }
        };
        for t in targets {
            let ue = t.ue.as_ref().map(|(c, p)| (c, p));
            if let Ok(a) = resolve_any(&proc, ue.map(|u| u.0), ue.map(|u| u.1), &t.address, &t.offsets) {
                let _ = write_any(&proc, ue.map(|u| u.0), ue.map(|u| u.1), a, &t.bytes);
            }
        }
    });
}

/// Read a value back after writing it, to show in the log whether the write
/// landed and whether (and how fast) the game overwrote it.
fn verify_write(proc: Process, addr: u64, ty: ValueType, desc: String) {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut last_ms = 0;
        for ms in [0u64, 16, 50, 100, 250, 500, 1000, 2000] {
            std::thread::sleep(Duration::from_millis(ms - last_ms));
            last_ms = ms;
            let mut b = [0u8; 8];
            let v = proc.read(addr, &mut b[..ty.size()]).map(|_| ty.format(&b)).unwrap_or_else(|_| "??".into());
            out.push(format!("{ms}ms={v}"));
        }
        crate::log!("  read-back '{desc}' @ {addr:X}: {}", out.join(", "));
    });
}

// ---------------------------------------------------------------- address list

enum EntryKind {
    Value { ty: ValueType, address: String, offsets: Vec<String> },
    Group,
    Note(String),
    /// Auto Assembler script; `Entry::frozen` is its active checkbox.
    Script { src: String },
}

struct Entry {
    id: u64,
    desc: String,
    depth: usize,
    kind: EntryKind,
    frozen: bool,
    edit: Option<String>,
    renaming: Option<String>,
    /// Verbatim XML for table entries we can't run, kept for saving.
    raw: Option<String>,
    hotkeys: Vec<Hotkey>,
    /// Name-based Unreal path (with selectors like [ItemDataTable.RowName=X]).
    ue_path: Option<String>,
    /// Cheat Engine's entry ID (scripts refer to entries by it).
    ct_id: Option<u32>,
}

#[derive(Clone, PartialEq, Debug)]
enum HkAction {
    ToggleFreeze,
    Set(String),
    Toggle(String, String),
    Add(String),
}

#[derive(Clone, Debug)]
struct Hotkey {
    action: HkAction,
    /// XDG trigger we asked for, e.g. "CTRL+F1".
    trigger: String,
    /// What the desktop actually assigned (shown to the user).
    assigned: String,
}

impl Hotkey {
    fn label(&self) -> String {
        match &self.action {
            HkAction::ToggleFreeze => "toggle freeze".into(),
            HkAction::Set(v) => format!("set {v}"),
            HkAction::Toggle(a, b) => format!("toggle {a}/{b}"),
            HkAction::Add(v) if v.starts_with('-') => format!("decrease by {}", &v[1..]),
            HkAction::Add(v) => format!("increase by {v}"),
        }
    }

    fn keys(&self) -> String {
        if self.assigned.is_empty() { format!("{} (not confirmed)", self.trigger) } else { self.assigned.clone() }
    }

    fn to_ct(&self) -> ct::CtHotkey {
        let keys = crate::hotkeys::trigger_to_vks(&self.trigger);
        match &self.action {
            HkAction::ToggleFreeze => ct::CtHotkey { action: "Toggle Activation".into(), keys, ..Default::default() },
            HkAction::Set(v) => ct::CtHotkey { action: "Set Value".into(), keys, value: Some(v.clone()), ..Default::default() },
            HkAction::Add(v) if v.starts_with('-') => {
                ct::CtHotkey { action: "Decrease Value".into(), keys, value: Some(v[1..].to_string()), ..Default::default() }
            }
            HkAction::Add(v) => ct::CtHotkey { action: "Increase Value".into(), keys, value: Some(v.clone()), ..Default::default() },
            HkAction::Toggle(a, b) => {
                ct::CtHotkey { action: "memtamer Toggle Value".into(), keys, value: Some(a.clone()), value_b: Some(b.clone()) }
            }
        }
    }

    fn from_ct(h: &ct::CtHotkey) -> Option<Self> {
        let trigger = crate::hotkeys::vks_to_trigger(&h.keys)?;
        let v = || h.value.clone().unwrap_or_default();
        let action = match h.action.as_str() {
            "Toggle Activation" | "Activate" | "Toggle Activation (freeze)" => HkAction::ToggleFreeze,
            "Set Value" => HkAction::Set(v()),
            "Increase Value" => HkAction::Add(v()),
            "Decrease Value" => HkAction::Add(format!("-{}", v())),
            "memtamer Toggle Value" => HkAction::Toggle(v(), h.value_b.clone().unwrap_or_default()),
            _ => return None,
        };
        Some(Hotkey { action, trigger, assigned: String::new() })
    }
}

struct HkEditor {
    entry_id: u64,
    action: usize,
    v1: String,
    v2: String,
    ctrl: bool,
    shift: bool,
    alt: bool,
    key: usize,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Scanner,
    Table,
    Pointers,
    Unreal,
    Python,
    Unity,
}

type PtrJobResult = Result<(Vec<PtrPath>, usize, usize), String>;

struct PtrJob {
    handle: JoinHandle<PtrJobResult>,
    progress: Arc<AtomicU64>,
    stage: Arc<AtomicU64>,
    started: Instant,
}

struct ScanJob {
    handle: JoinHandle<Results>,
    progress: Arc<AtomicU64>,
}

pub struct App {
    /// Windows: attaching was refused because the game runs as administrator.
    need_admin: Option<i32>,
    /// `--attach <pid>` (after restarting as administrator): attach once it shows up.
    pending_attach: Option<i32>,
    // processes
    running: Vec<GameProc>,
    installed: Vec<SteamGame>,
    last_refresh: Instant,
    launch_pick: Option<u32>,
    waiting_for: Option<(u32, Instant)>,
    proc: Option<Process>,
    proc_label: String,
    last_ac_check: Instant,
    status: String,
    logged_status: String,
    was_locked: bool,

    tab: Tab,

    // scanner
    scan_ty: ValueType,
    scan_cmp: Cmp,
    scan_text: String,
    results: Option<Results>,
    scan_job: Option<ScanJob>,
    scan_started: Instant,

    // address list
    entries: Vec<Entry>,
    /// Name-path entries: last resolved address per entry id. Re-resolved a
    /// few times a second instead of every frame (paths can be expensive).
    resolver: Arc<Mutex<ResolveState>>,
    next_id: u64,
    manual_addr: String,
    manual_ty: ValueType,
    freeze: Arc<Mutex<FreezeState>>,
    /// Auto Assembler scripts running in the attached game.
    scripts: crate::aa::live::Runtime,
    /// Script waiting for "enable anyway" after the stale-table check warned.
    script_confirm: Option<(u64, String, Vec<crate::aa::stale::Finding>)>,
    /// Scripts the user chose to enable despite warnings (this attach).
    script_ok: std::collections::HashSet<u64>,
    /// The game's Unreal property index for the field-name check (built once per attach).
    field_index: Option<Arc<crate::aa::stale::FieldIndex>>,
    table_path: Option<PathBuf>,
    game_title: String,

    // pointer scanner (kept across detach so paths can be rescanned after a game restart)
    ptr_target: String,
    ptr_ty: ValueType,
    ptr_desc: String,
    ptr_levels: usize,
    ptr_maxoff: String,
    ptr_main_only: bool,
    ptr_paths: Vec<PtrPath>,
    ptr_job: Option<PtrJob>,
    ptr_value: String,
    ptr_undo: Option<Vec<PtrPath>>,
    ue_view: crate::ue_view::UeView,
    py_state: crate::py::PyState,
    py_view: crate::py_view::PyView,
    unity_state: crate::unity::UnityState,
    unity_view: crate::unity_view::UnityView,

    // AI agent access (MCP)
    agent_rx: Option<std::sync::mpsc::Receiver<crate::agent::Request>>,
    agent_wake: Arc<Mutex<Option<egui::Context>>>,
    agent_enabled: bool,
    agent_auto_write: bool,
    pending: Vec<PendingWrite>,
    agent_scan: Option<(ValueType, Results)>,

    // global hotkeys
    hk: Option<crate::hotkeys::Hotkeys>,
    hk_dirty_since: Option<Instant>,
    hk_editor: Option<HkEditor>,
    hk_sound: bool,
    hk_notify: bool,
    /// Table: hide value entries that don't currently point at anything.
    hide_unresolved: bool,
    /// Table: only show entries whose description contains this.
    list_filter: String,
    /// UI zoom (View menu / Ctrl +/−), saved between runs.
    zoom: f32,
    /// One-line explanation under the tabs.
    show_tips: bool,
    /// Top bar group widths from the last frame, to wrap whole groups onto new rows.
    bar_widths: [f32; 4],
    /// Tab icon textures (assets/tabs), loaded on the first frame.
    tab_icons: Vec<egui::TextureHandle>,
    access: crate::perms::Access,
}

fn settings_path() -> PathBuf {
    crate::platform::config_dir().join("settings")
}

fn load_setting_f32(key: &str, default: f32) -> f32 {
    std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix(&format!("{key}=")).and_then(|v| v.trim().parse().ok())))
        .unwrap_or(default)
}

fn load_setting(key: &str, default: bool) -> bool {
    std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix(&format!("{key}=")).map(|v| v.trim() == "true")))
        .unwrap_or(default)
}

enum WriteTarget {
    Ue(crate::ue_view::WritePlan),
    Py { path: String, value: String },
    Raw { addr: u64, bytes: Vec<u8> },
}

struct PendingWrite {
    desc: String,
    target: WriteTarget,
    reply: std::sync::mpsc::Sender<Result<String, String>>,
}

impl App {
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    pub fn new() -> Self {
        let freeze = Arc::new(Mutex::new(FreezeState::default()));
        spawn_freezer(freeze.clone());
        let mut app = App {
            running: games::running_games(),
            need_admin: None,
            pending_attach: std::env::args().skip_while(|a| a != "--attach").nth(1).and_then(|p| p.parse().ok()),
            installed: games::installed_games(),
            last_refresh: Instant::now(),
            launch_pick: None,
            waiting_for: None,
            proc: None,
            scripts: Default::default(),
            script_confirm: None,
            script_ok: Default::default(),
            field_index: None,
            proc_label: String::new(),
            last_ac_check: Instant::now(),
            status: format!("Pick a running game or launch one. Log: {}", crate::log::path().display()),
            logged_status: String::new(),
            was_locked: false,
            tab: Tab::Scanner,
            scan_ty: ValueType::I32,
            scan_cmp: Cmp::Exact,
            scan_text: String::new(),
            results: None,
            scan_job: None,
            scan_started: Instant::now(),
            entries: Vec::new(),
            resolver: {
                let r = Arc::new(Mutex::new(ResolveState::default()));
                spawn_resolver(r.clone());
                r
            },
            next_id: 1,
            manual_addr: String::new(),
            manual_ty: ValueType::I32,
            freeze,
            table_path: None,
            game_title: "table".into(),
            ptr_target: String::new(),
            ptr_ty: ValueType::I32,
            ptr_desc: "No description".into(),
            ptr_levels: 5,
            ptr_maxoff: "2000".into(),
            ptr_main_only: true,
            ptr_paths: Vec::new(),
            ptr_job: None,
            ptr_value: String::new(),
            ptr_undo: None,
            ue_view: Default::default(),
            py_state: Default::default(),
            py_view: Default::default(),
            unity_state: Default::default(),
            unity_view: Default::default(),
            agent_rx: None,
            agent_wake: Arc::new(Mutex::new(None)),
            agent_enabled: false,
            agent_auto_write: false,
            pending: Vec::new(),
            agent_scan: None,
            hk: None,
            hk_dirty_since: None,
            hk_editor: None,
            hk_sound: load_setting("hotkey_sound", true),
            hk_notify: load_setting("hotkey_notify", false),
            hide_unresolved: load_setting("hide_unresolved", false),
            list_filter: String::new(),
            zoom: load_setting_f32("ui_zoom", 1.0).clamp(crate::theme::ZOOM_MIN, crate::theme::ZOOM_MAX),
            show_tips: load_setting("show_tips", true),
            bar_widths: [0.0; 4],
            tab_icons: Vec::new(),
            access: crate::perms::check(),
        };
        crate::log!("memory access: ptrace_scope={} cap={} -> {:?}", crate::perms::ptrace_scope(), crate::perms::has_ptrace_cap(), app.access);
        app.hk = Some(crate::hotkeys::start(app.agent_wake.clone()));
        app.agent_rx = crate::agent::start_server(app.agent_wake.clone());
        if autosave_path().exists() {
            app.load_ptr_file(&autosave_path());
            if !app.ptr_paths.is_empty() {
                app.status = format!(
                    "Restored {} pointer paths for '{}' from last session (🧭 Pointers tab).",
                    app.ptr_paths.len(),
                    app.ptr_desc
                );
            }
        }
        app
    }

    fn game_name(&self, app_id: Option<u32>) -> Option<&str> {
        let id = app_id?;
        self.installed.iter().find(|g| g.app_id == id).map(|g| g.name.as_str())
    }

    fn attach(&mut self, g: &GameProc) {
        self.detach();
        match Process::open(g.pid) {
            Ok(p) => {
                let name = self.game_name(g.app_id).map(|n| format!("{n} — ")).unwrap_or_default();
                self.proc_label = format!("{name}{} (pid {}, {:?})", g.exe, g.pid, p.ptr);
                self.game_title = self
                    .game_name(g.app_id)
                    .map(str::to_string)
                    .unwrap_or_else(|| g.exe.trim_end_matches(".exe").to_string());
                self.status = format!("Attached to {}.", g.exe);
                crate::log!("attach pid={} exe={} app_id={:?} ptr={:?} modules={}", g.pid, g.exe, g.app_id, p.ptr, p.modules().len());
                self.freeze.lock().unwrap().proc = Some(p.clone());
                self.proc = Some(p);
                self.need_admin = None;
                self.last_ac_check = Instant::now();
            }
            Err(e) => {
                let denied = cfg!(windows) && e.to_string().contains("access denied") && !crate::platform::is_elevated();
                self.need_admin = denied.then_some(g.pid);
                let hint = if denied || self.access != crate::perms::Access::Ok { " — see the notice at the top." } else { "" };
                self.status = format!("Attach failed: {e}{hint}");
            }
        }
    }

    fn detach(&mut self) {
        // Take enabled scripts out of a still-running game before letting go.
        if let Some(p) = self.proc.clone() {
            if p.alive() && !self.scripts.active_ids().is_empty() {
                let rec = self.records();
                self.scripts.disable_all(&p, &rec);
            }
        }
        self.scripts = Default::default();
        self.script_confirm = None;
        self.script_ok.clear();
        self.field_index = None;
        self.proc = None;
        self.proc_label.clear();
        self.results = None;
        let mut f = self.freeze.lock().unwrap();
        f.proc = None;
        f.targets.clear();
        for e in &mut self.entries {
            e.frozen = false;
        }
    }

    /// Table entries by CE ID, as script Lua sees them.
    fn records(&self) -> crate::aa::live::Records {
        crate::aa::live::Records { by_id: self.entries.iter().filter_map(|e| Some((e.ct_id?, (e.desc.clone(), e.frozen)))).collect() }
    }

    /// Enable/disable scripts; follows requests from script Lua to toggle
    /// other entries (e.g. "No Clip" switching itself off with Fly Mode).
    fn toggle_scripts(&mut self, mut queue: Vec<(u64, bool)>) {
        let Some(proc) = self.proc.clone() else {
            self.status = "Attach to the game first.".into();
            return;
        };
        let mut steps = 0;
        while !queue.is_empty() && steps < 32 {
            steps += 1;
            let (id, on) = queue.remove(0);
            let Some(i) = self.entries.iter().position(|e| e.id == id) else { continue };
            let EntryKind::Script { src } = &self.entries[i].kind else {
                // A value entry: Lua toggled its freeze checkbox; treat as freeze off/on is out of scope.
                continue;
            };
            if self.entries[i].frozen == on {
                continue;
            }
            let src = src.clone();
            let desc = self.entries[i].desc.clone();
            // Stale-table guard: check before the first enable of each script.
            if on && !self.script_ok.contains(&id) {
                let fields = self.game_fields(&proc);
                let findings = crate::aa::live::preflight(&proc, &self.scripts.registered, &src, fields.as_deref());
                for f in &findings {
                    crate::log!("stale check '{desc}': {:?}: {}", f.level, f.text);
                }
                if findings.iter().any(|f| f.level == crate::aa::stale::Level::Warn) {
                    self.script_confirm = Some((id, desc.clone(), findings));
                    self.status = format!("'{desc}' may not match your game version — see the warning.");
                    return;
                }
                self.script_ok.insert(id);
            }
            let rec = self.records();
            let t = Instant::now();
            let r = if on { self.scripts.enable(&proc, id, &src, &rec) } else { self.scripts.disable(&proc, id, &rec) };
            match r {
                Ok(fx) => {
                    self.entries[i].frozen = on;
                    crate::log!("script '{desc}' {} in {:.1?}", if on { "ON" } else { "OFF" }, t.elapsed());
                    self.status = format!("'{desc}' {}.", if on { "enabled" } else { "disabled" });
                    for m in fx.messages {
                        crate::log!("script '{desc}' says: {m}");
                    }
                    for (ct, on2) in fx.set_active {
                        if let Some(e) = self.entries.iter().find(|e| e.ct_id == Some(ct)) {
                            queue.push((e.id, on2));
                        }
                    }
                }
                Err(err) => {
                    crate::log!("script '{desc}' {} FAILED: {err}", if on { "enable" } else { "disable" });
                    self.status = format!("'{desc}' couldn't be {}: {err}", if on { "enabled" } else { "disabled" });
                    // A failed disable still removed the script's patches where possible.
                    if !on {
                        self.entries[i].frozen = false;
                    }
                }
            }
        }
    }

    /// The game's Unreal property index (None for non-Unreal games or while loading).
    fn game_fields(&mut self, proc: &Process) -> Option<Arc<crate::aa::stale::FieldIndex>> {
        if self.field_index.is_none() {
            let ctx = self.ue_view.engine(proc).ok()?;
            let t = Instant::now();
            let ix = crate::aa::stale::FieldIndex::from_unreal(ctx.reader());
            crate::log!("stale check: indexed {} Unreal properties in {:.1?}", ix.len(), t.elapsed());
            self.field_index = Some(Arc::new(ix));
        }
        self.field_index.clone()
    }

    fn script_confirm_window(&mut self, ctx: &egui::Context) {
        let Some((id, desc, findings)) = &self.script_confirm else { return };
        let (id, desc) = (*id, desc.clone());
        let mut choice: Option<bool> = None;
        egui::Window::new("⚠ This script may not match your game version")
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .anchor(egui::Align2::CENTER_TOP, [0.0, 80.0])
            .show(ctx, |ui| {
                ui.label(RichText::new(&desc).strong());
                ui.add_space(4.0);
                for f in findings {
                    let (icon, color) = match f.level {
                        crate::aa::stale::Level::Warn => ("⚠", Color32::from_rgb(230, 170, 60)),
                        crate::aa::stale::Level::Info => ("ℹ", Color32::GRAY),
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(color, icon);
                        ui.label(&f.text);
                    });
                }
                ui.add_space(6.0);
                ui.label("A script written for another version can change the wrong values or crash the game later — even if it seems to work. Only continue if you know this table was updated for your game.");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        choice = Some(false);
                    }
                    if ui.button(RichText::new("Enable anyway").color(Color32::from_rgb(230, 120, 60))).clicked() {
                        choice = Some(true);
                    }
                });
            });
        match choice {
            Some(true) => {
                crate::log!("stale check: user chose to enable '{desc}' anyway");
                self.script_confirm = None;
                self.script_ok.insert(id);
                self.toggle_scripts(vec![(id, true)]);
            }
            Some(false) => {
                self.script_confirm = None;
                self.status = format!("'{desc}' not enabled.");
            }
            None => {}
        }
    }

    fn add_entry(&mut self, desc: String, depth: usize, kind: EntryKind) {
        self.entries.push(Entry { id: self.next_id, desc, depth, kind, frozen: false, edit: None, renaming: None, raw: None, hotkeys: Vec::new(), ue_path: None, ct_id: None });
        self.next_id += 1;
    }

    fn load_table(&mut self, path: &std::path::Path) {
        match ct::load(path) {
            Ok(list) => {
                let (mut ok, mut skipped) = (0, 0);
                for e in list {
                    let raw = e.raw.clone();
                    let hks: Vec<Hotkey> = e.hotkeys.iter().filter_map(Hotkey::from_ct).collect();
                    let ue_path = e.ue_path.clone();
                    let kind = match e.kind {
                        Kind::Value(ty) => {
                            ok += 1;
                            EntryKind::Value { ty, address: e.address, offsets: e.offsets }
                        }
                        Kind::Group => EntryKind::Group,
                        Kind::Script => {
                            ok += 1;
                            EntryKind::Script { src: e.script.clone().unwrap_or_default() }
                        }
                        Kind::Unsupported(t) => {
                            skipped += 1;
                            EntryKind::Note(format!("type '{t}' not supported yet"))
                        }
                    };
                    self.add_entry(e.desc, e.depth, kind);
                    let last = self.entries.last_mut().unwrap();
                    last.raw = raw;
                    last.ue_path = ue_path;
                    last.ct_id = e.id;
                    if !hks.is_empty() && matches!(last.kind, EntryKind::Value { .. }) {
                        last.hotkeys = hks;
                        self.hk_dirty_since = Some(Instant::now());
                    }
                }
                self.table_path = Some(path.to_path_buf());
                self.status = format!(
                    "Loaded {}: {ok} usable entries, {skipped} unsupported (scripts/other types).",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                self.tab = Tab::Table;
            }
            Err(e) => self.status = format!("Could not load table: {e}"),
        }
    }

    fn tick(&mut self, ctx: &egui::Context) {
        if let Some(pid) = self.pending_attach.take() {
            match self.running.iter().find(|g| g.pid == pid).cloned() {
                Some(g) => self.attach(&g),
                None => self.status = format!("The game (pid {pid}) is no longer running."),
            }
        }
        if self.last_refresh.elapsed() > Duration::from_secs(2) {
            self.running = games::running_games();
            self.last_refresh = Instant::now();

            if let Some(p) = &self.proc {
                if !p.alive() {
                    self.detach();
                    self.status = "Game exited.".into();
                }
            }
            if let Some((id, since)) = self.waiting_for {
                if let Some(g) = self.running.iter().find(|g| g.app_id == Some(id)).cloned() {
                    // Give the game a moment to load its main module before attaching.
                    if since.elapsed() > Duration::from_secs(3) {
                        self.waiting_for = None;
                        self.attach(&g);
                    }
                } else if since.elapsed() > Duration::from_secs(180) {
                    self.waiting_for = None;
                    self.status = "Gave up waiting for the game to start.".into();
                }
            }
        }
        // The guard watchdog blocks all memory access the instant anti-cheat
        // appears; here we also drop the attachment and every freeze.
        if crate::guard::locked() && self.proc.is_some() {
            self.detach();
            self.status = format!("Detached: {}", crate::guard::reason());
        }
        if self.last_ac_check.elapsed() > Duration::from_secs(2) {
            self.last_ac_check = Instant::now();
            if let Some(p) = &self.proc {
                if let Err(r) = crate::guard::check_pid(p.pid) {
                    self.detach();
                    self.status = format!("Detached: {r}");
                }
            }
        }
        if let Some(job) = &self.scan_job {
            if job.handle.is_finished() {
                let job = self.scan_job.take().unwrap();
                let r = job.handle.join().unwrap_or(Results::Hits(Vec::new()));
                self.status = format!(
                    "Scan done in {:.1}s: {}.",
                    self.scan_started.elapsed().as_secs_f32(),
                    r.count_label(self.scan_ty)
                );
                if let Results::Hits(h) = &r {
                    if h.len() <= 20 {
                        let list: Vec<String> =
                            h.iter().map(|h| format!("{:X}={}", h.addr, self.scan_ty.format(&h.prev))).collect();
                        crate::log!("  hits: {}", list.join(", "));
                    }
                }
                self.results = Some(r);
                if self.scan_cmp == Cmp::Unknown {
                    self.scan_cmp = Cmp::Changed;
                }
            }
        }
        if let Some(job) = &self.ptr_job {
            if job.handle.is_finished() {
                let job = self.ptr_job.take().unwrap();
                let secs = job.started.elapsed().as_secs_f32();
                match job.handle.join() {
                    Ok(Ok((paths, map_len, found))) => {
                        self.status = format!(
                            "Pointer scan done in {secs:.1}s: {} valid paths ({found} found, {map_len} pointers mapped).",
                            paths.len()
                        );
                        crate::log!("ptrscan target={} -> {} valid / {found} found; top: {}", self.ptr_target, paths.len(),
                            paths.iter().take(5).map(|p| p.to_line()).collect::<Vec<_>>().join(" | "));
                        self.ptr_paths = paths;
                        self.autosave_ptrs();
                    }
                    Ok(Err(e)) => self.status = format!("Pointer scan failed: {e}"),
                    Err(_) => self.status = "Pointer scan crashed.".into(),
                }
            }
        }
        {
            let mut w = self.agent_wake.lock().unwrap();
            if w.is_none() {
                *w = Some(ctx.clone());
            }
        }
        let reqs: Vec<crate::agent::Request> = match &self.agent_rx {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        };
        for r in reqs {
            crate::log!("agent call {} {}", r.tool, r.args);
            if !self.agent_enabled {
                let _ = r.reply.send(Err("Agent access is turned off in memtamer. Ask the user to tick '🤖 Agent access' at the top of the memtamer window.".into()));
                continue;
            }
            if let Some(res) = self.handle_agent(&r.tool, &r.args, &r.reply) {
                crate::log!("agent result {}: {}", r.tool, match &res { Ok(t) => t.lines().next().unwrap_or("").to_string(), Err(e) => format!("ERROR {e}") });
                let _ = r.reply.send(res);
            }
        }
        self.hotkey_tick();
        // Dropped .CT files.
        let dropped: Vec<_> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect::<Vec<_>>());
        for p in dropped {
            self.load_table(&p);
        }
        if self.status != self.logged_status {
            crate::log!("status: {}", self.status);
            self.logged_status = self.status.clone();
        }
        let locked = crate::guard::locked();
        if locked != self.was_locked {
            crate::log!("guard: {}", if locked { format!("LOCKDOWN — {}", crate::guard::reason()) } else { "clear".into() });
            self.was_locked = locked;
        }
        ctx.request_repaint_after(Duration::from_millis(150));
    }

    // ------------------------------------------------------------ UI pieces

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        // Groups (game, agent, launch, view) wrap as wholes, so a label never ends
        // up on a different row from its control. Widths come from the last frame.
        let w = ui.available_width();
        let gap = ui.spacing().item_spacing.x * 2.0 + 2.0;
        let mut rows: Vec<Vec<usize>> = vec![vec![]];
        let mut x = 0.0;
        for (i, &gw) in self.bar_widths.iter().enumerate() {
            if x > 0.0 && x + gap + gw > w {
                rows.push(vec![]);
                x = 0.0;
            }
            x += if x > 0.0 { gap + gw } else { gw };
            rows.last_mut().unwrap().push(i);
        }
        let mut measured = self.bar_widths;
        for row in rows {
            ui.horizontal(|ui| {
                for (k, &i) in row.iter().enumerate() {
                    if k > 0 {
                        ui.separator();
                    }
                    let r = ui.horizontal(|ui| match i {
                        0 => self.game_picker(ui, w),
                        1 => self.agent_toggle(ui),
                        2 => self.launcher(ui, w),
                        _ => self.view_menu(ui),
                    });
                    measured[i] = r.response.rect.width();
                }
            });
        }
        if measured.iter().zip(&self.bar_widths).any(|(a, b)| (a - b).abs() > 0.5) {
            self.bar_widths = measured;
            ui.ctx().request_repaint();
        }
    }

    fn game_picker(&mut self, ui: &mut egui::Ui, w: f32) {
        ui.label("Game:");
        let label = if self.proc_label.is_empty() { "— not attached —".to_string() } else { self.proc_label.clone() };
        let mut pick: Option<GameProc> = None;
        egui::ComboBox::new("proc", "").selected_text(label).width((w * 0.32).clamp(220.0, 440.0)).show_ui(ui, |ui| {
            if self.running.is_empty() {
                ui.weak("No Proton games running");
            }
            for g in &self.running {
                let name = self.game_name(g.app_id).map(|n| format!("{n} — ")).unwrap_or_default();
                if ui.selectable_label(false, format!("{name}{} (pid {})", g.exe, g.pid)).clicked() {
                    pick = Some(g.clone());
                }
            }
        });
        if let Some(g) = pick {
            self.attach(&g);
        }
        if self.proc.is_some() {
            ui.colored_label(crate::theme::GOOD, RichText::new("● Attached").strong());
        } else {
            ui.colored_label(Color32::GRAY, "○ Not attached")
                .on_hover_text("Start your game, then pick it in the Game list (or use Launch).");
        }
        if self.proc.is_some() && ui.button("Detach").clicked() {
            self.detach();
            self.status = "Detached.".into();
        }
    }

    fn agent_toggle(&mut self, ui: &mut egui::Ui) {
        let was = self.agent_enabled;
        ui.checkbox(&mut self.agent_enabled, "🤖 Agent access").on_hover_text(
            "Let an AI agent (via `memtamer --mcp`) use memtamer. Writes still need your approval unless allowed below.",
        );
        if was != self.agent_enabled {
            crate::log!("agent access {}", if self.agent_enabled { "ENABLED" } else { "disabled" });
        }
        if self.agent_enabled {
            ui.checkbox(&mut self.agent_auto_write, "writes without asking");
        }
    }

    fn launcher(&mut self, ui: &mut egui::Ui, w: f32) {
        ui.label("Launch:");
        let sel = self
            .launch_pick
            .and_then(|id| self.installed.iter().find(|g| g.app_id == id))
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "choose a Steam game…".into());
        egui::ComboBox::new("launch", "").selected_text(sel).width((w * 0.2).clamp(180.0, 280.0)).show_ui(ui, |ui| {
            for g in &self.installed {
                ui.selectable_value(&mut self.launch_pick, Some(g.app_id), &g.name);
            }
        });
        if let Some(id) = self.launch_pick {
            if ui.button("▶ Launch & attach").clicked() {
                if let Some(g) = self.running.iter().find(|g| g.app_id == Some(id)).cloned() {
                    self.attach(&g);
                } else if let Err(e) = games::launch(id) {
                    self.status = format!("Could not run steam: {e}");
                } else {
                    self.waiting_for = Some((id, Instant::now()));
                    self.status = "Launching… will attach when the game starts.".into();
                }
            }
        }
    }

    fn view_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("⚙ View", |ui| {
            ui.label("Text and button size");
            ui.horizontal(|ui| {
                let mut z = self.zoom;
                if ui.button("A−").on_hover_text("Smaller (Ctrl −)").clicked() {
                    z -= 0.1;
                }
                ui.label(format!("{:.0}%", self.zoom * 100.0));
                if ui.button("A+").on_hover_text("Bigger (Ctrl +)").clicked() {
                    z += 0.1;
                }
                if ui.button("Reset").on_hover_text("Ctrl 0").clicked() {
                    z = 1.0;
                }
                let z = ((z * 10.0).round() / 10.0).clamp(crate::theme::ZOOM_MIN, crate::theme::ZOOM_MAX);
                if z != self.zoom {
                    ui.ctx().set_zoom_factor(z); // picked up and saved next frame
                }
            });
            ui.separator();
            if ui.checkbox(&mut self.show_tips, "Show tips under the tabs").changed() {
                self.save_settings();
            }
        });
    }

    /// Shown on the Scanner tab while nothing is attached and the list is empty.
    fn welcome(&mut self, ui: &mut egui::Ui) {
        crate::theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.heading("Getting started");
            ui.add_space(4.0);
            let step = |ui: &mut egui::Ui, n: &str, text: &str| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(n).strong().color(crate::theme::TEAL));
                    ui.label(text);
                });
            };
            step(ui, "1", "Start your game, or pick it under Launch above and press ▶ Launch & attach.");
            step(ui, "2", "Choose it in the Game list. (memtamer won't attach to games that use anti-cheat.)");
            step(ui, "3", "Then either open a cheat table someone made, or find a value yourself with the scanner on this tab.");
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui.add(crate::theme::primary("📂 Open a cheat table…")).clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("Cheat Engine table", &["CT", "ct"]).pick_file() {
                        self.load_table(&p);
                    }
                }
                ui.weak("Tables (.CT files) come from sites like FearLess Revolution. You can also drag one onto the window.");
            });
            if self.running.is_empty() {
                ui.add_space(4.0);
                ui.weak("No running games found yet. The Game list updates by itself once one starts.");
            }
        });
    }

    fn scanner(&mut self, ui: &mut egui::Ui) {
        let Some(proc) = self.proc.clone() else {
            return;
        };
        let scanning = self.scan_job.is_some();
        let first = self.results.is_none();

        ui.horizontal(|ui| {
            ui.label("Type:");
            ui.add_enabled_ui(first && !scanning, |ui| {
                egui::ComboBox::new("ty", "").selected_text(self.scan_ty.label()).show_ui(ui, |ui| {
                    for t in ValueType::ALL {
                        ui.selectable_value(&mut self.scan_ty, t, t.label());
                    }
                });
            });
            ui.label("Scan:");
            let opts: &[Cmp] = if first { &Cmp::FIRST } else { &Cmp::NEXT };
            if !opts.contains(&self.scan_cmp) {
                self.scan_cmp = Cmp::Exact;
            }
            egui::ComboBox::new("cmp", "").selected_text(self.scan_cmp.label()).show_ui(ui, |ui| {
                for &c in opts {
                    ui.selectable_value(&mut self.scan_cmp, c, c.label());
                }
            });
            // Enter only scans when it was pressed in the scan value box.
            let mut enter = false;
            if self.scan_cmp.needs_value() {
                let r = ui.add(egui::TextEdit::singleline(&mut self.scan_text).desired_width(120.0).hint_text("value"));
                enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if enter {
                    r.request_focus(); // keep typing the next value straight away
                }
            }

            let label = if first { "First scan" } else { "Next scan" };
            if ui.add_enabled(!scanning, egui::Button::new(label)).clicked() || (enter && !scanning) {
                match Query::new(self.scan_ty, self.scan_cmp, &self.scan_text) {
                    None => self.status = "Enter a number to scan for.".into(),
                    Some(q) => {
                        let progress = Arc::new(AtomicU64::new(0));
                        let pr = progress.clone();
                        let prev = self.results.take();
                        crate::log!(
                            "{} scan: type={} cmp={} value='{}'",
                            if prev.is_none() { "First" } else { "Next" },
                            self.scan_ty.label(), self.scan_cmp.label(), self.scan_text
                        );
                        let p = proc.clone();
                        let handle = std::thread::spawn(move || match prev {
                            None => scan::first_scan(&p, &q, &pr),
                            Some(prev) => scan::next_scan(&p, &q, &prev, &pr),
                        });
                        self.scan_started = Instant::now();
                        self.scan_job = Some(ScanJob { handle, progress });
                    }
                }
            }
            if ui.add_enabled(!first && !scanning, egui::Button::new("New scan")).clicked() {
                self.results = None;
                self.scan_cmp = Cmp::Exact;
            }
        });

        if let Some(job) = &self.scan_job {
            let f = job.progress.load(Ordering::Relaxed) as f32 / 1000.0;
            ui.add(egui::ProgressBar::new(f).show_percentage());
            return;
        }

        let Some(Results::Hits(hits)) = &self.results else {
            if let Some(r) = &self.results {
                ui.label(r.count_label(self.scan_ty));
                ui.weak("Now change the value in-game, then pick Increased/Decreased/Changed and Next scan.");
            } else {
                ui.weak("Tip: unknown value (e.g. a health bar)? Use 'Unknown initial value', then narrow down with Increased/Decreased.");
            }
            return;
        };
        ui.label(format!("{} results{}", hits.len(), if hits.len() > 2000 { " — narrow it down to add them" } else { "" }));
        let ty = self.scan_ty;
        let mut add: Vec<u64> = Vec::new();
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        egui::ScrollArea::vertical().id_salt("hits").max_height(ui.available_height() * 0.5).show_rows(
            ui,
            row_h,
            hits.len(),
            |ui, range| {
                egui::Grid::new("hitgrid").striped(true).num_columns(4).show(ui, |ui| {
                    for h in &hits[range] {
                        let mut b = [0u8; 8];
                        let cur = proc
                            .read(h.addr, &mut b[..ty.size()])
                            .map(|_| ty.format(&b))
                            .unwrap_or_else(|_| "??".into());
                        ui.monospace(format!("{:012X}", h.addr));
                        ui.label(&cur);
                        ui.weak(format!("prev {}", ty.format(&h.prev)));
                        if ui.small_button("+ add").clicked() {
                            add.push(h.addr);
                        }
                        ui.end_row();
                    }
                });
            },
        );
        let n = hits.len();
        if n <= 2000 && n > 1 && ui.button(format!("Add all {n} to list")).clicked() {
            add.extend(hits.iter().map(|h| h.addr));
        }
        for a in add {
            self.add_entry(
                "No description".into(),
                0,
                EntryKind::Value { ty, address: format!("{a:X}"), offsets: vec![] },
            );
        }
    }

    fn table_tools(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.add(crate::theme::primary("📂 Open cheat table (.CT)…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("Cheat Engine table", &["CT", "ct"]).pick_file() {
                    self.load_table(&p);
                }
            }
            ui.weak("or drag one onto the window");
            ui.separator();
            if ui.button("💾 Save").on_hover_text("Save the address list as a Cheat Engine table").clicked() {
                self.save_table(false);
            }
            if ui.button("Save as…").clicked() {
                self.save_table(true);
            }
            ui.separator();
            if ui.button("Clear list").clicked() {
                self.entries.clear();
                self.freeze.lock().unwrap().targets.clear();
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Add address:").on_hover_text("For addresses copied from Cheat Engine or a guide. Most people never need this.");
            ui.add(
                egui::TextEdit::singleline(&mut self.manual_addr)
                    .desired_width(260.0)
                    .hint_text("\"Game.exe\"+1A2B or [[Game.exe+10]+8]+20"),
            );
            egui::ComboBox::new("mty", "").selected_text(self.manual_ty.label()).show_ui(ui, |ui| {
                for t in ValueType::ALL {
                    ui.selectable_value(&mut self.manual_ty, t, t.label());
                }
            });
            if ui.button("Add").clicked() && !self.manual_addr.trim().is_empty() {
                let a = self.manual_addr.trim().to_string();
                self.add_entry(a.clone(), 0, EntryKind::Value { ty: self.manual_ty, address: a, offsets: vec![] });
                self.manual_addr.clear();
            }
        });
    }

    fn save_table(&mut self, ask: bool) {
        let path = match (&self.table_path, ask) {
            (Some(p), false) => p.clone(),
            _ => {
                let dir = crate::platform::documents_dir();
                let Some(p) = rfd::FileDialog::new()
                    .add_filter("Cheat Engine table", &["CT"])
                    .set_directory(dir)
                    .set_file_name(format!("{}.CT", self.game_title))
                    .save_file()
                else {
                    return;
                };
                p
            }
        };
        // Name-based entries also store their current concrete slot path, so
        // Cheat Engine (which ignores memtamerUePath) still gets a working entry.
        if let Some(ctx) = self.ue_ctx_if_needed() {
            for e in &mut self.entries {
                if let (Some(p), EntryKind::Value { address, offsets, .. }, Some(ue)) = (&e.ue_path, &mut e.kind, &ctx.ue) {
                    if !is_ue_path(p) {
                        continue;
                    }
                    if let Ok((_, a, o)) = ue.table_entry(p) {
                        *address = a;
                        *offsets = o;
                    }
                }
            }
        }
        if let Some(u) = self.ue_ctx_if_needed().and_then(|c| c.unity) {
            for e in &mut self.entries {
                if let (Some(p), EntryKind::Value { address, offsets, .. }) = (e.ue_path.as_deref().and_then(unity_path), &mut e.kind) {
                    if let Ok((_, a, o)) = u.0.table_entry(p) {
                        *address = a;
                        *offsets = o;
                    }
                }
            }
        }
        let list: Vec<ct::SaveEntry> = self
            .entries
            .iter()
            .filter_map(|e| {
                let kind = match (&e.kind, &e.raw) {
                    (_, Some(r)) => ct::SaveKind::Raw(r),
                    (EntryKind::Value { ty, address, offsets }, _) => ct::SaveKind::Value { ty: *ty, address, offsets },
                    (EntryKind::Group, _) => ct::SaveKind::Group,
                    (EntryKind::Note(_), None) | (EntryKind::Script { .. }, None) => return None,
                };
                Some(ct::SaveEntry {
                    desc: &e.desc,
                    depth: e.depth,
                    kind,
                    hotkeys: e.hotkeys.iter().map(Hotkey::to_ct).collect(),
                    ue_path: e.ue_path.as_deref(),
                })
            })
            .collect();
        let n = list.len();
        match std::fs::write(&path, ct::to_xml(&list)) {
            Ok(()) => {
                self.status = format!("Saved {n} entries to {}", path.display());
                self.table_path = Some(path);
            }
            Err(e) => self.status = format!("Save failed: {e}"),
        }
    }

    fn start_ptr_scan(&mut self) {
        let Some(proc) = self.proc.clone() else { return };
        let Ok(target) = u64::from_str_radix(self.ptr_target.trim().trim_start_matches("0x"), 16) else {
            self.status = "Target must be a hex address.".into();
            return;
        };
        let Ok(max_offset) = u64::from_str_radix(self.ptr_maxoff.trim().trim_start_matches("0x"), 16) else {
            self.status = "Max offset must be hex.".into();
            return;
        };
        let opts = FindOpts { max_level: self.ptr_levels, max_offset, main_only: self.ptr_main_only, max_results: 200_000 };
        crate::log!(
            "ptrscan start target={target:X} levels={} maxoff={max_offset:X} main_only={}",
            opts.max_level,
            opts.main_only
        );
        let progress = Arc::new(AtomicU64::new(0));
        let stage = Arc::new(AtomicU64::new(0));
        let (pr, st) = (progress.clone(), stage.clone());
        let handle = std::thread::spawn(move || -> PtrJobResult {
            let main = crate::mem::main_exe_name(proc.pid).unwrap_or_default();
            let map = ptrscan::build_map(&proc, &main, &pr).map_err(|e| e.to_string())?;
            st.store(1, Ordering::Relaxed);
            let found = ptrscan::find_paths(&map, target, &opts, &pr);
            let map_len = map.len();
            drop(map);
            st.store(2, Ordering::Relaxed);
            // The game keeps running during the scan; drop chains that already broke.
            let valid = ptrscan::rescan(&proc, &found, None, Some(target));
            Ok((valid, map_len, found.len()))
        });
        self.ptr_job = Some(PtrJob { handle, progress, stage, started: Instant::now() });
    }

    fn save_ptr_list(&mut self) {
        let dir = crate::platform::documents_dir();
        let Some(path) = rfd::FileDialog::new()
            .add_filter("memtamer pointer list", &["ptrs"])
            .set_directory(dir)
            .set_file_name(format!("{} - {}.ptrs", self.game_title, self.ptr_desc))
            .save_file()
        else {
            return;
        };
        let out = ptr_list_text(self.ptr_ty, &self.ptr_desc, &self.ptr_paths);
        self.status = match std::fs::write(&path, out) {
            Ok(()) => format!("Saved {} paths to {}", self.ptr_paths.len(), path.display()),
            Err(e) => format!("Save failed: {e}"),
        };
    }

    fn load_ptr_list(&mut self) {
        let Some(path) = rfd::FileDialog::new().add_filter("memtamer pointer list", &["ptrs"]).pick_file() else {
            return;
        };
        self.load_ptr_file(&path);
    }

    fn autosave_ptrs(&self) {
        let _ = std::fs::write(autosave_path(), ptr_list_text(self.ptr_ty, &self.ptr_desc, &self.ptr_paths));
    }

    fn load_ptr_file(&mut self, path: &std::path::Path) {
        match std::fs::read_to_string(path) {
            Ok(t) => {
                let mut paths = Vec::new();
                for l in t.lines() {
                    if let Some(v) = l.strip_prefix("# type=") {
                        if let Some(ty) = ValueType::from_ce(v) {
                            self.ptr_ty = ty;
                        }
                    } else if let Some(v) = l.strip_prefix("# desc=") {
                        self.ptr_desc = v.to_string();
                    } else if let Some(p) = PtrPath::from_line(l) {
                        paths.push(p);
                    }
                }
                self.status = format!("Loaded {} pointer paths.", paths.len());
                self.ptr_paths = paths;
            }
            Err(e) => self.status = format!("Load failed: {e}"),
        }
    }

    fn rescan_ptrs(&mut self, bytes: Option<Vec<u8>>, addr: Option<u64>) {
        let Some(proc) = &self.proc else { return };
        let before = self.ptr_paths.len();
        let kept = ptrscan::rescan(proc, &self.ptr_paths, bytes.as_deref(), addr);
        crate::log!(
            "ptr rescan value={:?} addr={:?}: {} -> {}",
            bytes,
            addr.map(|a| format!("{a:X}")),
            before,
            kept.len()
        );
        if kept.is_empty() {
            // Never throw a list away on a rescan that matched nothing: it is
            // usually a wrong value, a not-yet-loaded save, or paths that
            // genuinely broke — the user should decide.
            self.status = format!("No paths matched — kept all {before}. Check the value and that your save is loaded.");
            return;
        }
        self.ptr_undo = Some(std::mem::replace(&mut self.ptr_paths, kept));
        self.status = format!("Rescan: kept {} of {before} paths.", self.ptr_paths.len());
        self.autosave_ptrs();
    }

    fn pointers(&mut self, ui: &mut egui::Ui) {
        ui.label("Finds chains from the game's exe to a value, so it can be found again after the game restarts.");
        ui.weak("Tip: click 🧭 next to an entry in the address list to fill this in.");
        ui.add_space(4.0);
        let busy = self.ptr_job.is_some();
        egui::Grid::new("ptropts").num_columns(2).show(ui, |ui| {
            ui.label("Name:");
            ui.add(egui::TextEdit::singleline(&mut self.ptr_desc).desired_width(220.0));
            ui.end_row();
            ui.label("Target address:");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.ptr_target).desired_width(160.0).hint_text("hex, e.g. 2EAB5DA8"),
                );
                egui::ComboBox::new("pty", "").selected_text(self.ptr_ty.label()).show_ui(ui, |ui| {
                    for t in ValueType::ALL {
                        ui.selectable_value(&mut self.ptr_ty, t, t.label());
                    }
                });
            });
            ui.end_row();
            ui.label("Max levels:");
            ui.add(egui::Slider::new(&mut self.ptr_levels, 1..=7));
            ui.end_row();
            ui.label("Max offset (hex):");
            ui.add(egui::TextEdit::singleline(&mut self.ptr_maxoff).desired_width(80.0));
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut self.ptr_main_only, "Only start from the game's own exe (recommended)");
            ui.end_row();
        });
        ui.horizontal(|ui| {
            if ui.add_enabled(self.proc.is_some() && !busy, egui::Button::new("🧭 Find pointer paths")).clicked() {
                self.start_ptr_scan();
            }
            if ui.add_enabled(!busy, egui::Button::new("📂 Load list…")).clicked() {
                self.load_ptr_list();
            }
            if ui.add_enabled(!busy && !self.ptr_paths.is_empty(), egui::Button::new("💾 Save list…")).clicked() {
                self.save_ptr_list();
            }
            if ui.add_enabled(!busy && self.ptr_undo.is_some(), egui::Button::new("↶ Undo rescan")).clicked() {
                if let Some(prev) = self.ptr_undo.take() {
                    self.ptr_paths = prev;
                    self.autosave_ptrs();
                    self.status = format!("Restored {} paths.", self.ptr_paths.len());
                }
            }
            if ui.add_enabled(!busy && !self.ptr_paths.is_empty(), egui::Button::new("Clear")).clicked() {
                self.ptr_paths.clear();
                let _ = std::fs::remove_file(autosave_path());
            }
        });

        if let Some(job) = &self.ptr_job {
            let stage = match job.stage.load(Ordering::Relaxed) {
                0 => "Mapping pointers…",
                1 => "Searching for paths…",
                _ => "Verifying…",
            };
            ui.label(format!("{stage} ({:.0}s)", job.started.elapsed().as_secs_f32()));
            ui.add(egui::ProgressBar::new(job.progress.load(Ordering::Relaxed) as f32 / 1000.0).show_percentage());
            return;
        }
        if self.ptr_paths.is_empty() {
            return;
        }

        ui.separator();
        ui.label(format!("{} pointer paths", self.ptr_paths.len()));
        let can = self.proc.is_some();
        ui.horizontal(|ui| {
            ui.label("After restarting the game, find the value again, then keep paths where value =");
            ui.add(egui::TextEdit::singleline(&mut self.ptr_value).desired_width(80.0));
            if ui.add_enabled(can, egui::Button::new("Keep matching")).clicked() {
                match self.ptr_ty.encode(&self.ptr_value) {
                    Some(bytes) => self.rescan_ptrs(Some(bytes), None),
                    None => self.status = "Enter the value to match.".into(),
                }
            }
            if ui
                .add_enabled(can, egui::Button::new("Keep → target address"))
                .on_hover_text("Keep paths that lead to the address in the Target box")
                .clicked()
            {
                match u64::from_str_radix(self.ptr_target.trim().trim_start_matches("0x"), 16) {
                    Ok(t) => self.rescan_ptrs(None, Some(t)),
                    Err(_) => self.status = "Target must be a hex address.".into(),
                }
            }
        });

        let proc = self.proc.clone();
        let bases = proc.as_ref().map(ptrscan::module_bases).unwrap_or_default();
        let ty = self.ptr_ty;
        let mut add: Option<PtrPath> = None;
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        egui::ScrollArea::vertical().id_salt("ptrs").auto_shrink([false, false]).show_rows(
            ui,
            row_h,
            self.ptr_paths.len(),
            |ui, range| {
                egui::Grid::new("ptrgrid").striped(true).num_columns(3).show(ui, |ui| {
                    for p in &self.ptr_paths[range] {
                        let v = proc
                            .as_ref()
                            .and_then(|pr| {
                                let a = p.resolve(pr, &bases)?;
                                let mut b = [0u8; 8];
                                pr.read(a, &mut b[..ty.size()]).ok()?;
                                Some(ty.format(&b))
                            })
                            .unwrap_or_else(|| "??".into());
                        ui.monospace(p.display());
                        ui.label(v);
                        if ui.small_button("+ add").clicked() {
                            add = Some(p.clone());
                        }
                        ui.end_row();
                    }
                });
            },
        );
        if let Some(p) = add {
            let desc = self.ptr_desc.clone();
            self.add_entry(desc, 0, EntryKind::Value { ty, address: p.address_expr(), offsets: p.offsets_hex() });
            self.status = format!("Added {} to the address list.", p.display());
        }
    }

    /// Unreal context, but only loaded when some entry actually needs it.
    fn ue_ctx_if_needed(&mut self) -> Option<NameCtx> {
        let need_py = self.entries.iter().any(|e| e.ue_path.as_deref().is_some_and(|p| py_path(p).is_some()));
        let need_ue = self.entries.iter().any(|e| e.ue_path.as_deref().is_some_and(is_ue_path));
        let need_unity = self.entries.iter().any(|e| e.ue_path.as_deref().is_some_and(|p| unity_path(p).is_some()));
        if !need_py && !need_ue && !need_unity {
            return None;
        }
        let p = self.proc.clone()?;
        Some(NameCtx {
            ue: if need_ue { self.ue_view.engine(&p).ok() } else { None },
            py: if need_py { self.py_state.engine(&p).ok() } else { None },
            unity: if need_unity { self.unity_state.engine(&p).ok() } else { None },
        })
    }

    fn unity_engine(&mut self) -> Result<crate::unity::UnityCtx, String> {
        let proc = self.proc.clone().ok_or("Not attached to a game. Use list_games + attach first.")?;
        self.unity_state.engine(&proc)
    }

    fn py_engine(&mut self) -> Result<crate::py::PyCtx, String> {
        let proc = self.proc.clone().ok_or("Not attached to a game. Use list_games + attach first.")?;
        self.py_state.engine(&proc)
    }

    fn address_list(&mut self, ui: &mut egui::Ui) {
        let uectx = self.ue_ctx_if_needed();
        let proc = self.proc.clone();
        let resolved_now = {
            let mut r = self.resolver.lock().unwrap();
            r.proc = proc.clone();
            r.ctx = uectx.clone();
            r.jobs = self.entries.iter().filter_map(|e| e.ue_path.clone().map(|p| (e.id, p))).collect();
            r.results.clone()
        };
        let mut remove = None;
        let mut ptr_req: Option<(u64, ValueType, String)> = None;
        let mut hk_open: Option<u64> = None;
        let mut freeze_changes: Vec<(u64, Option<FreezeTarget>)> = Vec::new();
        let mut status = None;
        let mut script_toggles: Vec<(u64, bool)> = Vec::new();

        // Resolve every value entry up front, so rows can be hidden before drawing.
        let rows: Vec<Row> = self
            .entries
            .iter()
            .map(|e| {
                let EntryKind::Value { ty, address, offsets } = &e.kind else { return (None, None) };
                let resolved = proc.as_ref().map(|p| match &e.ue_path {
                    None => resolve_any(p, uectx.as_ref(), None, address, offsets),
                    Some(_) => resolved_now.get(&e.id).cloned().unwrap_or_else(|| Err("looking it up…".into())),
                });
                let bytes = match &resolved {
                    Some(Ok(a)) => {
                        let mut b = [0u8; 8];
                        proc.as_ref().unwrap().read(*a, &mut b[..ty.size()]).is_ok().then_some(b)
                    }
                    _ => None,
                };
                (resolved, bytes)
            })
            .collect();

        let mut hide_changed = false;
        ui.horizontal(|ui| {
            hide_changed = ui
                .checkbox(&mut self.hide_unresolved, "Hide empty entries")
                .on_hover_text(
                    "Hide values that don't point at anything right now, like items you aren't carrying. \
                     They appear by themselves as soon as they exist in the game.",
                )
                .changed();
            ui.add_space(12.0);
            ui.label("🔍");
            ui.add(egui::TextEdit::singleline(&mut self.list_filter).desired_width(200.0).hint_text("search descriptions"));
            if !self.list_filter.is_empty() && ui.small_button("✖").on_hover_text("Clear search").clicked() {
                self.list_filter.clear();
            }
        });
        if hide_changed {
            self.save_settings();
        }
        let hide = self.hide_unresolved && proc.is_some();
        let visible = visible_rows(&self.entries, &rows, hide, &self.list_filter);
        let hidden = self
            .entries
            .iter()
            .zip(&visible)
            .filter(|(e, v)| !**v && matches!(e.kind, EntryKind::Value { .. }))
            .count();
        if hidden > 0 {
            ui.weak(format!("{hidden} entries hidden"));
        }

        if self.entries.is_empty() {
            crate::theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("The list is empty").strong());
                ui.weak(
                    "Open a cheat table, or add values from the Scanner, Unreal or Python tabs. \
                     Everything you add shows up here, and you can save it as a table to use next time.",
                );
            });
            return;
        }

        egui::ScrollArea::vertical().id_salt("list").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("entries").striped(true).num_columns(6).min_col_width(20.0).show(ui, |ui| {
                ui.strong("Freeze");
                ui.strong("Description");
                ui.strong("Address");
                ui.strong("Type");
                ui.strong("Value");
                ui.label("");
                ui.end_row();

                for (i, e) in self.entries.iter_mut().enumerate() {
                    if !visible[i] {
                        continue;
                    }
                    let indent = "    ".repeat(e.depth);
                    match &e.kind {
                        EntryKind::Group => {
                            ui.label("");
                            rename_cell(ui, &mut e.desc, &mut e.renaming, &format!("{indent}▸ "), true);
                            ui.end_row();
                            continue;
                        }
                        EntryKind::Note(n) => {
                            ui.label("");
                            ui.label(RichText::new(format!("{indent}{}", e.desc)).color(Color32::GRAY));
                            ui.weak(n);
                            ui.end_row();
                            continue;
                        }
                        EntryKind::Script { .. } => {
                            let mut on = e.frozen;
                            if ui.add_enabled(proc.is_some(), egui::Checkbox::without_text(&mut on)).on_disabled_hover_text("Attach to the game first").changed() {
                                script_toggles.push((e.id, on));
                            }
                            rename_cell(ui, &mut e.desc, &mut e.renaming, &indent, false);
                            ui.monospace("<script>");
                            ui.label("Auto Assembler");
                            ui.label(if e.frozen { RichText::new("active").color(crate::theme::GOOD) } else { RichText::new("off").weak() });
                            ui.label("");
                            ui.end_row();
                            continue;
                        }
                        EntryKind::Value { .. } => {}
                    }
                    let EntryKind::Value { ty, address, offsets } = &e.kind else { unreachable!() };
                    let ty = *ty;
                    let up = e.ue_path.clone();
                    let (resolved, val_bytes) = rows[i].clone();
                    let addr_txt = match &resolved {
                        None => "—".to_string(),
                        Some(Ok(a)) => format!("{a:X}"),
                        Some(Err(err)) => format!("⚠ {err}"),
                    };

                    let was = e.frozen;
                    ui.add_enabled(val_bytes.is_some() || e.frozen, egui::Checkbox::without_text(&mut e.frozen));
                    if e.frozen != was {
                        let t = val_bytes.map(|b| FreezeTarget {
                            address: address.clone(),
                            offsets: offsets.clone(),
                            bytes: b[..ty.size()].to_vec(),
                            ue: up.clone().and_then(|p| uectx.clone().map(|c| (c, p))),
                        });
                        crate::log!(
                            "Freeze {} '{}' @ {addr_txt} value={}",
                            if e.frozen { "ON" } else { "OFF" },
                            e.desc,
                            val_bytes.map(|b| ty.format(&b)).unwrap_or_else(|| "??".into())
                        );
                        freeze_changes.push((e.id, if e.frozen { t } else { None }));
                    }
                    rename_cell(ui, &mut e.desc, &mut e.renaming, &indent, false);
                    let shown = if up.is_some() {
                        format!("🔗→{addr_txt}")
                    } else if offsets.is_empty() {
                        addr_txt.clone()
                    } else {
                        format!("P→{addr_txt}")
                    };
                    let hover = match &up {
                        Some(p) => format!("Follows by name:\n{p}"),
                        None => format!("{address}  offsets: {offsets:?}"),
                    };
                    ui.monospace(shown).on_hover_text(hover);
                    ui.label(ty.label());

                    // Value: click to edit, Enter to write.
                    let cur = val_bytes.map(|b| ty.format(&b)).unwrap_or_else(|| "??".into());
                    if let Some(buf) = &mut e.edit {
                        let r = ui.add(egui::TextEdit::singleline(buf).desired_width(VALUE_W).min_size(egui::vec2(VALUE_W, VALUE_H)));
                        // Commit when the box loses focus (Enter or clicking away); Escape cancels.
                        let cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                        let commit = r.lost_focus() && !cancel && buf.trim() != cur;
                        if commit {
                            if let (Some(bytes), Some(Ok(a))) = (ty.encode(buf), &resolved) {
                                let p = proc.as_ref().unwrap();
                                let res = write_any(p, uectx.as_ref(), up.as_ref(), *a, &bytes);
                                crate::log!(
                                    "Edit '{}' @ {a:X} ({}) {} -> '{}' : {}",
                                    e.desc, ty.label(), cur, buf,
                                    match &res { Ok(()) => "write OK".to_string(), Err(err) => format!("WRITE FAILED: {err}") }
                                );
                                if res.is_ok() && up.as_deref().and_then(py_path).is_none() && up.as_deref().and_then(unity_path).is_none() {
                                    verify_write(p.clone(), *a, ty, e.desc.clone());
                                    status = Some(format!("Wrote {buf} to {a:X} — see log for read-back"));
                                }
                                match res {
                                    Ok(()) => {
                                        if e.frozen {
                                            freeze_changes.push((
                                                e.id,
                                                Some(FreezeTarget {
                                                    address: address.clone(),
                                                    offsets: offsets.clone(),
                                                    bytes,
                                                    ue: up.clone().and_then(|p| uectx.clone().map(|c| (c, p))),
                                                }),
                                            ));
                                        }
                                    }
                                    Err(err) => status = Some(format!("Write failed: {err}")),
                                }
                            } else {
                                crate::log!("Edit '{}': invalid value '{}' or unresolved address ({addr_txt})", e.desc, buf);
                                status = Some("Invalid value or address.".into());
                            }
                            e.edit = None;
                        } else if r.lost_focus() {
                            e.edit = None;
                        } else {
                            r.request_focus();
                        }
                    } else {
                        let col = if e.frozen { crate::theme::FROZEN } else { ui.visuals().text_color() };
                        let cell = egui::Button::new(RichText::new(&cur).color(col).monospace())
                            .min_size(egui::vec2(VALUE_W, VALUE_H))
                            .fill(ui.visuals().extreme_bg_color);
                        if ui.add(cell).on_hover_text("Click to edit · Enter to write · Esc to cancel").clicked()
                        {
                            e.edit = Some(cur.clone());
                        }
                    }
                    ui.horizontal(|ui| {
                        if let Some(Ok(a)) = &resolved {
                            if ui.button("🧭").on_hover_text("Find pointer paths to this value").clicked() {
                                ptr_req = Some((*a, ty, e.desc.clone()));
                            }
                        }
                        let hk_label = if e.hotkeys.is_empty() {
                            "⌨".to_string()
                        } else {
                            format!("⌨ {}", e.hotkeys.iter().map(|h| h.keys().to_string()).collect::<Vec<_>>().join(", "))
                        };
                        let tip = if e.hotkeys.is_empty() {
                            "Add a global hotkey".to_string()
                        } else {
                            e.hotkeys.iter().map(|h| format!("{} → {}", h.keys(), h.label())).collect::<Vec<_>>().join("\n")
                        };
                        if ui.button(hk_label).on_hover_text(tip).clicked() {
                            hk_open = Some(e.id);
                        }
                        if ui.button("✖").on_hover_text("Remove").clicked() {
                            remove = Some(e.id);
                        }
                    });
                    ui.end_row();
                }
            });
        });

        if !script_toggles.is_empty() {
            self.toggle_scripts(script_toggles);
        }
        let mut f = self.freeze.lock().unwrap();
        for (id, t) in freeze_changes {
            match t {
                Some(t) => {
                    f.targets.insert(id, t);
                }
                None => {
                    f.targets.remove(&id);
                }
            }
        }
        if let Some(id) = remove {
            f.targets.remove(&id);
            self.entries.retain(|e| e.id != id);
        }
        drop(f);
        if let Some(s) = status {
            self.status = s;
        }
        if let Some(id) = hk_open {
            self.hk_editor = Some(HkEditor { entry_id: id, action: 0, v1: String::new(), v2: String::new(), ctrl: false, shift: false, alt: false, key: 0 });
        }
        if let Some(id) = remove {
            let _ = id;
            self.hk_dirty_since = Some(Instant::now());
        }
        if let Some((a, ty, desc)) = ptr_req {
            self.ptr_target = format!("{a:X}");
            self.ptr_ty = ty;
            self.ptr_desc = desc;
            self.tab = Tab::Pointers;
        }
    }
}

/// Tabs: id, label, icon (64x64 white RGBA from assets/make_tab_icons.py).
const TABS: [(Tab, &str, &[u8]); 6] = [
    (Tab::Scanner, "Scanner", include_bytes!("../assets/tabs/scanner.rgba")),
    (Tab::Table, "Cheat table", include_bytes!("../assets/tabs/table.rgba")),
    (Tab::Pointers, "Pointers", include_bytes!("../assets/tabs/pointers.rgba")),
    (Tab::Unreal, "Unreal", include_bytes!("../assets/tabs/unreal.rgba")),
    (Tab::Python, "Python", include_bytes!("../assets/tabs/python.rgba")),
    (Tab::Unity, "Unity", include_bytes!("../assets/tabs/unity.rgba")),
];

fn tab_tip(t: Tab) -> &'static str {
    match t {
        Tab::Scanner => "Find a value by searching for it: scan for the number you see in-game, change it in the game, then scan again until only a few results are left.",
        Tab::Table => "Your saved values and scripts. Click a value to change it, tick Freeze to keep it fixed. Open a .CT cheat table or save your own.",
        Tab::Pointers => "Values move around every time the game starts. A pointer scan finds a path to a value that still works after a restart.",
        Tab::Unreal => "For Unreal Engine games: browse the game's own objects by name (player, inventory, stats) instead of scanning for numbers.",
        Tab::Python => "For games with built-in Python: browse the game's Python objects by name and add the values you want to the table.",
        Tab::Unity => "For Unity games (IL2CPP builds): browse the game's classes and objects by name, so values keep working when the game recreates them.",
    }
}

/// Size of the click-to-edit value cell (and its edit box).
const VALUE_W: f32 = 140.0;
const VALUE_H: f32 = 26.0;

/// Per entry: resolved address (None when detached) and the value's bytes if readable.
type Row = (Option<Result<u64, String>>, Option<[u8; 8]>);

/// Which address-list rows to draw. `hide` drops value entries that don't point at
/// anything readable (frozen or in-edit entries stay); `filter` keeps entries whose
/// description, or an enclosing group's, contains it. Groups show while anything
/// under them does; notes follow their group.
fn visible_rows(entries: &[Entry], rows: &[Row], hide: bool, filter: &str) -> Vec<bool> {
    let f = filter.trim().to_lowercase();
    if !hide && f.is_empty() {
        return vec![true; entries.len()];
    }
    let n = entries.len();
    // does the entry or an enclosing group match the search?
    let mut matched = vec![f.is_empty(); n];
    let mut stack: Vec<(usize, bool)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        while stack.last().is_some_and(|&(d, _)| d >= e.depth) {
            stack.pop();
        }
        let m = f.is_empty() || stack.iter().any(|&(_, m)| m) || e.desc.to_lowercase().contains(&f);
        matched[i] = m;
        if matches!(e.kind, EntryKind::Group) {
            stack.push((e.depth, m));
        }
    }
    let mut vis: Vec<bool> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| match e.kind {
            EntryKind::Value { .. } => {
                matched[i] && (!hide || rows[i].1.is_some() || e.frozen || e.edit.is_some() || e.renaming.is_some())
            }
            EntryKind::Script { .. } => matched[i],
            EntryKind::Group | EntryKind::Note(_) => false,
        })
        .collect();
    // groups, innermost first: visible if anything under them is (or, when empty, if it matches)
    for i in (0..n).rev() {
        if !matches!(entries[i].kind, EntryKind::Group) {
            continue;
        }
        let d = entries[i].depth;
        let kids = (i + 1..n).take_while(|&j| entries[j].depth > d);
        let mut any_kid = false;
        let mut shown = false;
        for j in kids {
            any_kid = true;
            shown |= vis[j];
        }
        vis[i] = shown || (!any_kid && !hide && matched[i]);
    }
    // notes follow their nearest enclosing group (top-level notes follow the search only)
    let mut stack: Vec<(usize, bool)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        while stack.last().is_some_and(|&(d, _)| d >= e.depth) {
            stack.pop();
        }
        match e.kind {
            EntryKind::Group => stack.push((e.depth, vis[i])),
            EntryKind::Note(_) => vis[i] = stack.last().map_or(!hide && matched[i], |&(_, v)| v),
            _ => {}
        }
    }
    vis
}

fn autosave_path() -> PathBuf {
    crate::log::path().with_file_name("last.ptrs")
}

fn ptr_list_text(ty: ValueType, desc: &str, paths: &[PtrPath]) -> String {
    let mut out = format!("# memtamer pointer list\n# type={}\n# desc={}\n", ty.label(), desc);
    for p in paths {
        out.push_str(&p.to_line());
        out.push('\n');
    }
    out
}

/// Description cell: double-click to rename, Enter/click away to keep, Escape to cancel.
fn rename_cell(ui: &mut egui::Ui, desc: &mut String, renaming: &mut Option<String>, prefix: &str, strong: bool) {
    if let Some(buf) = renaming {
        let r = ui.add(egui::TextEdit::singleline(buf).desired_width(200.0));
        if r.lost_focus() {
            if !ui.input(|i| i.key_pressed(egui::Key::Escape)) && !buf.trim().is_empty() {
                *desc = buf.trim().to_string();
            }
            *renaming = None;
        } else {
            r.request_focus();
        }
    } else {
        let text = format!("{prefix}{desc}");
        let rt = if strong { RichText::new(text).strong() } else { RichText::new(text) };
        if ui.add(egui::Label::new(rt).sense(egui::Sense::click())).on_hover_text("Double-click to rename").double_clicked() {
            *renaming = Some(desc.clone());
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.tick(&ctx);
        let z = ctx.zoom_factor();
        if (z - self.zoom).abs() > 0.001 {
            self.zoom = z.clamp(crate::theme::ZOOM_MIN, crate::theme::ZOOM_MAX);
            if self.zoom != z {
                ctx.set_zoom_factor(self.zoom);
            }
            self.save_settings();
        }

        self.approval_window(&ctx);
        self.hotkey_window(&ctx);
        self.script_confirm_window(&ctx);
        let locked = crate::guard::locked();
        egui::Panel::top("top").show(ui, |ui| {
            if locked {
                egui::Frame::new().fill(Color32::from_rgb(120, 20, 20)).inner_margin(6.0).show(ui, |ui| {
                    ui.colored_label(
                        Color32::WHITE,
                        format!("⛔ Anti-cheat lockdown — memory access disabled. {}", crate::guard::reason()),
                    );
                });
            }
            if let Some(pid) = self.need_admin {
                let mut restart = false;
                egui::Frame::new().fill(Color32::from_rgb(110, 80, 10)).inner_margin(6.0).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(Color32::WHITE, "🛡 This game runs as administrator, so memtamer needs to as well.");
                        restart = ui.button("Restart memtamer as administrator").clicked();
                        if ui.small_button("✖").clicked() {
                            self.need_admin = None;
                        }
                    });
                });
                if restart {
                    match crate::platform::relaunch_elevated(&format!("--attach {pid}")) {
                        Ok(()) => {
                            crate::log!("relaunching elevated to attach pid {pid}");
                            self.detach();
                            std::process::exit(0);
                        }
                        Err(e) => self.status = e.to_string(),
                    }
                }
            }
            if self.access != crate::perms::Access::Ok {
                let mut grant = false;
                egui::Frame::new().fill(Color32::from_rgb(110, 80, 10)).inner_margin(6.0).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(Color32::WHITE, format!("🔒 {}", crate::perms::explain(&self.access)));
                        if matches!(self.access, crate::perms::Access::NeedsCapability { .. }) && ui.button("Grant permission").clicked() {
                            grant = true;
                        }
                    });
                });
                if grant {
                    self.status = match crate::perms::grant() {
                        Ok(m) | Err(m) => m,
                    };
                    crate::log!("grant ptrace capability: {}", self.status);
                }
            }
            ui.add_space(4.0);
            ui.add_enabled_ui(!locked, |ui| self.top_bar(ui));
            ui.add_space(4.0);
            if self.tab_icons.is_empty() {
                self.tab_icons = TABS
                    .iter()
                    .map(|(_, name, rgba)| {
                        let img = egui::ColorImage::from_rgba_unmultiplied([64, 64], rgba);
                        ui.ctx().load_texture(format!("tab-{name}"), img, egui::TextureOptions::LINEAR)
                    })
                    .collect();
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (i, (t, label, _)) in TABS.into_iter().enumerate() {
                    let on = self.tab == t;
                    let text = if on { RichText::new(label).strong().color(Color32::WHITE) } else { RichText::new(label) };
                    let icon = egui::Image::from_texture(egui::load::SizedTexture::from_handle(&self.tab_icons[i]))
                        .fit_to_exact_size(egui::vec2(18.0, 18.0))
                        .tint(if on { Color32::WHITE } else { crate::theme::TEAL_LIGHT });
                    let b = egui::Button::image_and_text(icon, text).selected(on).frame_when_inactive(on).min_size(egui::vec2(0.0, 34.0));
                    if ui.add(b).on_hover_text(tab_tip(t)).clicked() {
                        self.tab = t;
                    }
                }
            });
            if self.show_tips {
                ui.add_space(4.0);
                crate::theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(crate::theme::TEAL, "ℹ");
                        ui.label(tab_tip(self.tab));
                    });
                });
            }
            ui.add_space(6.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(&self.status);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let n = self.freeze.lock().unwrap().targets.len();
                    if n > 0 {
                        ui.colored_label(crate::theme::FROZEN, format!("❄ {n} frozen"));
                    }
                });
            });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Scanner if self.proc.is_none() => {
                if self.entries.is_empty() {
                    self.welcome(ui);
                } else {
                    crate::theme::card().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label("Not attached. Pick your game in the Game list above to scan or change values.");
                    });
                }
                ui.add_space(8.0);
                ui.heading("Address list");
                self.address_list(ui);
            }
            Tab::Scanner => {
                self.scanner(ui);
                ui.separator();
                ui.heading("Address list");
                self.address_list(ui);
            }
            Tab::Table => {
                self.table_tools(ui);
                ui.separator();
                self.address_list(ui);
            }
            Tab::Pointers => self.pointers(ui),
            Tab::Unreal => {
                let proc = self.proc.clone();
                self.ue_view.ui(ui, proc.as_ref());
                for r in std::mem::take(&mut self.ue_view.adds) {
                    self.status = format!("Added '{}' to the address list.", r.desc);
                    crate::log!("UE add '{}' {} {:?}", r.desc, r.address, r.offsets);
                    self.add_entry(r.desc, 0, EntryKind::Value { ty: r.ty, address: r.address, offsets: r.offsets });
                    self.entries.last_mut().unwrap().ue_path = r.ue_path;
                }
                if let Some(s) = self.ue_view.status.take() {
                    self.status = s;
                }
            }
            Tab::Python => {
                let proc = self.proc.clone();
                self.py_view.ui(ui, proc.as_ref(), &mut self.py_state);
                for r in std::mem::take(&mut self.py_view.adds) {
                    self.status = format!("Added '{}' to the address list (follows {}).", r.desc, r.path);
                    crate::log!("Python add '{}' {}", r.desc, r.path);
                    self.add_entry(r.desc, 0, EntryKind::Value { ty: r.ty, address: format!("{:X}", r.addr), offsets: vec![] });
                    self.entries.last_mut().unwrap().ue_path = Some(format!("py:{}", r.path));
                }
            }
            Tab::Unity => {
                let proc = self.proc.clone();
                self.unity_view.ui(ui, proc.as_ref(), &mut self.unity_state);
                for r in std::mem::take(&mut self.unity_view.adds) {
                    self.status = format!("Added '{}' to the address list (follows {}).", r.desc, r.path);
                    crate::log!("Unity add '{}' {}", r.desc, r.path);
                    self.add_entry(r.desc, 0, EntryKind::Value { ty: r.ty, address: format!("{:X}", r.addr), offsets: vec![] });
                    self.entries.last_mut().unwrap().ue_path = Some(format!("unity:{}", r.path));
                }
            }
        });
    }
}

// ---------------------------------------------------------------- agent tools

fn parse_type(s: &str) -> Option<ValueType> {
    let l = s.trim().to_lowercase();
    ValueType::from_ce(s).or(match l.as_str() {
        "byte" | "u8" | "int8" | "1" => Some(ValueType::Byte),
        "int16" | "i16" | "short" | "2" => Some(ValueType::I16),
        "int" | "int32" | "i32" | "4 byte" | "4bytes" | "4" => Some(ValueType::I32),
        "int64" | "i64" | "long" | "8" => Some(ValueType::I64),
        "float" | "f32" => Some(ValueType::F32),
        "double" | "f64" => Some(ValueType::F64),
        _ => None,
    })
}

fn parse_cmp(s: &str) -> Option<Cmp> {
    Some(match s.trim().to_lowercase().as_str() {
        "exact" | "equal" | "=" => Cmp::Exact,
        "bigger" | ">" => Cmp::Bigger,
        "smaller" | "<" => Cmp::Smaller,
        "unknown" => Cmp::Unknown,
        "increased" => Cmp::Increased,
        "decreased" => Cmp::Decreased,
        "changed" => Cmp::Changed,
        "unchanged" => Cmp::Unchanged,
        _ => return None,
    })
}

impl App {
    fn approval_window(&mut self, ctx: &egui::Context) {
        if self.pending.is_empty() {
            return;
        }
        let mut decided: Vec<(usize, bool)> = Vec::new();
        egui::Window::new("🤖 Agent wants to write")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_TOP, [0.0, 80.0])
            .show(ctx, |ui| {
                for (i, p) in self.pending.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(&p.desc);
                        if ui.button("✔ Approve").clicked() {
                            decided.push((i, true));
                        }
                        if ui.button("✖ Deny").clicked() {
                            decided.push((i, false));
                        }
                    });
                }
            });
        for (i, ok) in decided.into_iter().rev() {
            let p = self.pending.remove(i);
            let res = if ok { self.do_write(&p.target, &p.desc) } else { Err(format!("The user denied: {}", p.desc)) };
            crate::log!("agent write {} -> {:?}", p.desc, res);
            let _ = p.reply.send(res);
        }
    }

    fn do_write(&mut self, t: &WriteTarget, desc: &str) -> Result<String, String> {
        let proc = self.proc.as_ref().ok_or("not attached")?;
        let r = match t {
            WriteTarget::Ue(w) => crate::ue_view::apply_write(proc, w),
            WriteTarget::Py { path, value } => match self.py_state.engine(proc) {
                Ok(py) => py.0.write(path, value).map(|_| ()),
                Err(e) => Err(anyhow::anyhow!(e)),
            },
            WriteTarget::Raw { addr, bytes } => proc.write(*addr, bytes),
        };
        match r {
            Ok(()) => {
                self.status = format!("Agent wrote: {desc}");
                Ok(format!("Written: {desc}"))
            }
            Err(e) => Err(format!("Write failed: {e}")),
        }
    }

    fn request_write(&mut self, target: WriteTarget, desc: String, reply: &std::sync::mpsc::Sender<Result<String, String>>) -> Option<Result<String, String>> {
        if self.agent_auto_write {
            return Some(self.do_write(&target, &desc));
        }
        self.status = "🤖 The agent is asking to write a value — approve or deny it.".into();
        self.pending.push(PendingWrite { desc, target, reply: reply.clone() });
        None // replied when the user decides
    }

    fn engine(&mut self) -> Result<crate::ue_view::UeCtx, String> {
        let proc = self.proc.clone().ok_or("Not attached to a game. Use list_games + attach first.")?;
        self.ue_view.engine(&proc)
    }

    /// Run one agent tool. None = reply later (waiting for approval).
    fn handle_agent(&mut self, tool: &str, a: &serde_json::Value, reply: &std::sync::mpsc::Sender<Result<String, String>>) -> Option<Result<String, String>> {
        let s = |k: &str| a[k].as_str().map(str::to_string).or_else(|| a[k].as_i64().map(|v| v.to_string())).or_else(|| a[k].as_f64().map(|v| v.to_string())).unwrap_or_default();
        let n = |k: &str, d: u64| a[k].as_u64().or_else(|| a[k].as_str().and_then(|v| v.parse().ok())).unwrap_or(d);
        if crate::guard::locked() && !matches!(tool, "status" | "list_games") {
            return Some(Err(format!("Anti-cheat lockdown: {}. memtamer will not touch memory.", crate::guard::reason())));
        }
        Some(match tool {
            "status" => {
                let ue = match self.proc.clone() {
                    None => "n/a".to_string(),
                    Some(p) => match self.ue_view.engine(&p) {
                        Ok(_) => "loaded (use ue_roots)".into(),
                        Err(e) => e,
                    },
                };
                let py = match self.proc.clone() {
                    None => "n/a".to_string(),
                    Some(p) => match self.py_state.engine(&p) {
                        Ok(c) => format!("found in {} (use py_roots)", c.0.dll),
                        Err(_) => "none".into(),
                    },
                };
                let unity = match self.proc.clone() {
                    None => "n/a".to_string(),
                    Some(p) => match self.unity_state.engine(&p) {
                        Ok(u) => format!("IL2CPP, {} classes (use unity_roots)", u.0.classes().len()),
                        Err(_) => "none".into(),
                    },
                };
                Ok(format!(
                    "Attached: {}\nAnti-cheat guard: {}\nAgent writes: {}\nUnreal reader: {ue}\nPython reader: {py}\nUnity reader: {unity}\nAgent scan: {}\nTable entries: {}",
                    if self.proc_label.is_empty() { "no".into() } else { self.proc_label.clone() },
                    if crate::guard::locked() { format!("LOCKDOWN ({})", crate::guard::reason()) } else { "clear".into() },
                    if self.agent_auto_write { "allowed without asking" } else { "each write needs the user's approval" },
                    self.agent_scan.as_ref().map(|(t, r)| format!("{} ({})", r.count_label(*t), t.label())).unwrap_or_else(|| "none".into()),
                    self.entries.len()
                ))
            }
            "list_games" => {
                self.running = games::running_games();
                if self.running.is_empty() {
                    Ok("No Proton/Wine games running.".into())
                } else {
                    Ok(self
                        .running
                        .iter()
                        .map(|g| format!("pid {}  {}  {}", g.pid, g.exe, self.game_name(g.app_id).unwrap_or("")))
                        .collect::<Vec<_>>()
                        .join("\n"))
                }
            }
            "attach" => {
                let pid = n("pid", 0) as i32;
                match self.running.iter().find(|g| g.pid == pid).cloned() {
                    Some(g) => {
                        self.attach(&g);
                        if self.proc.is_some() { Ok(self.status.clone()) } else { Err(self.status.clone()) }
                    }
                    None => Err(format!("pid {pid} is not in list_games")),
                }
            }
            "ue_roots" => self.engine().map(|e| e.roots_text()),
            "ue_instances" => self.engine().map(|e| e.instances_text(&s("class"))),
            "ue_list" => self.engine().and_then(|e| e.list(&s("path"), &s("filter"), n("limit", 150) as usize)),
            "ue_read" => self.engine().and_then(|e| e.list(&s("path"), "", 150)),
            "ue_search" => self.engine().and_then(|e| e.search(&s("path"), &s("query"), n("depth", 4).clamp(1, 6) as usize)),
            "ue_write" => match self.engine().and_then(|e| e.plan_write(&s("path"), &s("value"))) {
                Ok(plan) => {
                    let desc = plan.desc.clone();
                    return self.request_write(WriteTarget::Ue(plan), desc, reply);
                }
                Err(e) => Err(e),
            },
            "ue_add_to_table" => match self.engine().and_then(|e| e.table_entry(&s("path"))) {
                Ok((ty, address, offsets)) => {
                    let desc = s("description");
                    self.add_entry(desc.clone(), 0, EntryKind::Value { ty, address: address.clone(), offsets: offsets.clone() });
                    let path = s("path");
                    if path.contains('=') {
                        self.entries.last_mut().unwrap().ue_path = Some(path);
                    }
                    self.status = format!("Agent added '{desc}' to the table.");
                    Ok(format!("Added '{desc}' ({}) = {address} offsets {}", ty.label(), offsets.join(",")))
                }
                Err(e) => Err(e),
            },
            "unity_roots" => self.unity_engine().map(|u| u.0.roots_text()),
            "unity_classes" => self.unity_engine().map(|u| u.0.classes_text(&s("query"), n("limit", 60) as usize)),
            "unity_list" => self.unity_engine().and_then(|u| u.0.list(&s("path"), &s("filter"), n("limit", 150) as usize)),
            "unity_read" => self.unity_engine().and_then(|u| u.0.resolve(&s("path")).map(|r| format!("{} = {}", r.path, u.0.short(r.node)))),
            "unity_search" => self.unity_engine().and_then(|u| u.0.search(&s("path"), &s("query"), n("depth", 4).clamp(1, 6) as usize, 200)),
            "unity_find" => self.unity_engine().and_then(|u| u.0.find_text(&s("class"), &s("where"), n("limit", 30) as usize)),
            "unity_write" => match self.unity_engine().and_then(|u| u.0.leaf(&s("path")).map(|l| (u, l))) {
                Ok((u, (ty, addr))) => match ty.encode(&s("value")) {
                    Some(bytes) => {
                        let cur = u.0.resolve(&s("path")).map(|r| u.0.short(r.node)).unwrap_or_default();
                        let desc = format!("{} : {cur} → {} ({})", s("path").trim(), s("value"), ty.label());
                        return self.request_write(WriteTarget::Raw { addr, bytes }, desc, reply);
                    }
                    None => Err(format!("'{}' is not a valid {}", s("value"), ty.label())),
                },
                Err(e) => Err(e),
            },
            "unity_add_to_table" => match self.unity_engine().and_then(|u| u.0.leaf(&s("path")).map(|l| (u, l))) {
                Ok((u, (ty, addr))) => {
                    let desc = s("description");
                    let path = s("path").trim().to_string();
                    let (address, offsets) = u.0.table_entry(&path).map(|(_, a, o)| (a, o)).unwrap_or((format!("{addr:X}"), vec![]));
                    self.add_entry(desc.clone(), 0, EntryKind::Value { ty, address: address.clone(), offsets: offsets.clone() });
                    self.entries.last_mut().unwrap().ue_path = Some(format!("unity:{path}"));
                    self.status = format!("Agent added '{desc}' to the table.");
                    Ok(format!("Added '{desc}' ({}) following {path} (Cheat Engine fallback: {address} {})", ty.label(), offsets.join(",")))
                }
                Err(e) => Err(e),
            },
            "py_roots" => self.py_engine().map(|p| p.0.roots_text()),
            "py_list" => self.py_engine().and_then(|p| p.0.list(&s("path"), &s("filter"), n("limit", 150) as usize)),
            "py_search" => self.py_engine().and_then(|p| p.0.search(&s("path"), &s("query"), n("depth", 4).clamp(1, 6) as usize, 200)),
            "py_find" => self.py_engine().and_then(|p| p.0.find_instances(&s("class"), &s("where"), n("limit", 30) as usize)),
            "py_paths_to" => self.py_engine().and_then(|p| {
                let a = u64::from_str_radix(s("address").trim().trim_start_matches('@').trim_start_matches("0x"), 16).map_err(|_| "address must be hex".to_string())?;
                let v = p.0.paths_to(a, n("depth", 6).clamp(1, 10) as usize, 20);
                Ok(if v.is_empty() { "No module path found (object is probably owned by native code). Use a '<ClassName>' root instead.".into() } else { v.join("\n") })
            }),
            "py_write" => match self.py_engine().and_then(|p| p.0.resolve(&s("path")).map(|r| (p, r))) {
                Ok((p, r)) => {
                    let desc = format!("{} : {} → {}", r.path, p.0.short(r.obj), s("value"));
                    return self.request_write(WriteTarget::Py { path: s("path"), value: s("value") }, desc, reply);
                }
                Err(e) => Err(e),
            },
            "py_add_to_table" => match self.py_engine().and_then(|p| p.0.leaf(&s("path")).map(|l| (p, l))) {
                Ok((_, (ty, addr))) => {
                    let desc = s("description");
                    self.add_entry(desc.clone(), 0, EntryKind::Value { ty, address: format!("{addr:X}"), offsets: vec![] });
                    self.entries.last_mut().unwrap().ue_path = Some(format!("py:{}", s("path").trim()));
                    self.status = format!("Agent added '{desc}' to the table.");
                    Ok(format!("Added '{desc}' ({}) following {}", ty.label(), s("path").trim()))
                }
                Err(e) => Err(e),
            },
            "scan_first" | "scan_next" => {
                let Some(proc) = self.proc.clone() else { return Some(Err("Not attached.".into())) };
                let ty = if tool == "scan_first" {
                    match parse_type(&s("type")) {
                        Some(t) => t,
                        None => return Some(Err("type must be Byte|2 Bytes|4 Bytes|8 Bytes|Float|Double".into())),
                    }
                } else {
                    match &self.agent_scan {
                        Some((t, _)) => *t,
                        None => return Some(Err("No scan yet — use scan_first.".into())),
                    }
                };
                let Some(cmp) = parse_cmp(&s("compare")) else { return Some(Err("unknown compare".into())) };
                let Some(q) = Query::new(ty, cmp, &s("value")) else { return Some(Err("this comparison needs a numeric value".into())) };
                let progress = AtomicU64::new(0);
                let t0 = Instant::now();
                let r = if tool == "scan_first" {
                    scan::first_scan(&proc, &q, &progress)
                } else {
                    let (_, prev) = self.agent_scan.take().unwrap();
                    scan::next_scan(&proc, &q, &prev, &progress)
                };
                let msg = format!("{} in {:.1}s", r.count_label(ty), t0.elapsed().as_secs_f32());
                self.agent_scan = Some((ty, r));
                Ok(msg)
            }
            "scan_results" => match (&self.agent_scan, &self.proc) {
                (Some((ty, Results::Hits(h))), Some(p)) => {
                    let lim = n("limit", 30) as usize;
                    let mut out: Vec<String> = h
                        .iter()
                        .take(lim)
                        .map(|h| {
                            let mut b = [0u8; 8];
                            let v = p.read(h.addr, &mut b[..ty.size()]).map(|_| ty.format(&b)).unwrap_or_else(|_| "??".into());
                            format!("{:X} = {v}", h.addr)
                        })
                        .collect();
                    if h.len() > lim {
                        out.push(format!("… {} more", h.len() - lim));
                    }
                    Ok(if out.is_empty() { "0 results".into() } else { out.join("\n") })
                }
                (Some((_, Results::Snapshot { .. })), _) => Ok("Snapshot taken (unknown value). Run scan_next with changed/increased/decreased first.".into()),
                _ => Err("No scan yet.".into()),
            },
            "read_value" => {
                let Some(p) = self.proc.clone() else { return Some(Err("Not attached.".into())) };
                let Some(ty) = parse_type(&s("type")) else { return Some(Err("bad type".into())) };
                match ct::resolve(&p, &s("address"), &[]) {
                    Ok(addr) => {
                        let mut b = [0u8; 8];
                        p.read(addr, &mut b[..ty.size()]).map(|_| format!("{addr:X} = {}", ty.format(&b))).map_err(|e| e.to_string())
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            "write_value" => {
                let Some(p) = self.proc.clone() else { return Some(Err("Not attached.".into())) };
                let Some(ty) = parse_type(&s("type")) else { return Some(Err("bad type".into())) };
                let Some(bytes) = ty.encode(&s("value")) else { return Some(Err("bad value".into())) };
                match ct::resolve(&p, &s("address"), &[]) {
                    Ok(addr) => {
                        let desc = format!("{addr:X} ({}) = {}", ty.label(), s("value"));
                        return self.request_write(WriteTarget::Raw { addr, bytes }, desc, reply);
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            "table_list" => {
                let uectx = self.ue_ctx_if_needed();
                let proc = self.proc.clone();
                let lines: Vec<String> = self
                    .entries
                    .iter()
                    .map(|e| match &e.kind {
                        EntryKind::Value { ty, address, offsets } => {
                            let v = proc
                                .as_ref()
                                .and_then(|p| {
                                    let a = resolve_any(p, uectx.as_ref(), e.ue_path.as_ref(), address, offsets).ok()?;
                                    let mut b = [0u8; 8];
                                    p.read(a, &mut b[..ty.size()]).ok()?;
                                    Some(ty.format(&b))
                                })
                                .unwrap_or_else(|| "??".into());
                            format!("{}{} = {v}  ({}{}{})", "  ".repeat(e.depth), e.desc, ty.label(), if e.frozen { ", frozen" } else { "" }, if offsets.is_empty() { String::new() } else { format!(", {address} +{}", offsets.join(",")) })
                        }
                        EntryKind::Group => format!("{}[{}]", "  ".repeat(e.depth), e.desc),
                        EntryKind::Note(n) => format!("{}{} — {n}", "  ".repeat(e.depth), e.desc),
                        EntryKind::Script { .. } => format!("{}{} — script, {}", "  ".repeat(e.depth), e.desc, if e.frozen { "active" } else { "off" }),
                    })
                    .collect();
                Ok(if lines.is_empty() { "Table is empty.".into() } else { lines.join("\n") })
            }
            "table_remove" => {
                let want = s("description");
                let all = want.trim() == "*";
                let ids: Vec<u64> = self
                    .entries
                    .iter()
                    .filter(|e| all || e.desc.to_lowercase().contains(&want.to_lowercase()))
                    .map(|e| e.id)
                    .collect();
                if want.trim().is_empty() || ids.is_empty() {
                    return Some(Ok(format!("No entries match '{want}'.")));
                }
                {
                    let mut f = self.freeze.lock().unwrap();
                    for id in &ids {
                        f.targets.remove(id);
                    }
                }
                self.entries.retain(|e| !ids.contains(&e.id));
                self.hk_dirty_since = Some(Instant::now());
                self.status = format!("Agent removed {} table entries.", ids.len());
                Ok(format!("Removed {} entries.", ids.len()))
            }
            "table_add" => {
                let Some(ty) = parse_type(&s("type")) else { return Some(Err("bad type".into())) };
                let offsets: Vec<String> = a["offsets"].as_array().map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                let desc = s("description");
                self.add_entry(desc.clone(), 0, EntryKind::Value { ty, address: s("address"), offsets });
                self.status = format!("Agent added '{desc}' to the table.");
                Ok(format!("Added '{desc}'."))
            }
            other => Err(format!("unknown tool '{other}'")),
        })
    }
}

// ---------------------------------------------------------------- hotkeys

fn hk_id(e: &Entry, i: usize, h: &Hotkey) -> String {
    use std::hash::{Hash, Hasher};
    let mut st = std::collections::hash_map::DefaultHasher::new();
    e.desc.hash(&mut st);
    if let EntryKind::Value { address, offsets, .. } = &e.kind {
        address.hash(&mut st);
        offsets.hash(&mut st);
    }
    i.hash(&mut st);
    h.label().hash(&mut st);
    // The key is part of the identity: KDE remembers shortcuts by id and won't
    // re-ask (or apply a new preferred key) for an id it already knows.
    h.trigger.hash(&mut st);
    format!("mt{:016x}", st.finish())
}

impl App {
    fn shortcut_list(&self) -> Vec<crate::hotkeys::Shortcut> {
        let mut out = Vec::new();
        for e in &self.entries {
            for (i, h) in e.hotkeys.iter().enumerate() {
                out.push(crate::hotkeys::Shortcut {
                    id: hk_id(e, i, h),
                    description: format!("{} — {}", e.desc, h.label()),
                    trigger: h.trigger.clone(),
                });
            }
        }
        out
    }

    fn hotkey_tick(&mut self) {
        // Register changes with the desktop shortly after the last edit.
        if self.hk_dirty_since.is_some_and(|t| t.elapsed() > Duration::from_millis(800)) {
            self.hk_dirty_since = None;
            let list = self.shortcut_list();
            if let Some(hk) = &self.hk {
                crate::log!("hotkeys: binding {} shortcut(s): {}", list.len(), list.iter().map(|s| format!("{}={}", s.trigger, s.description)).collect::<Vec<_>>().join("; "));
                let _ = hk.cmd.send(crate::hotkeys::Cmd::Bind(list));
                self.status = "Registering hotkeys with the desktop — confirm in the dialog if one appears.".into();
            }
        }
        let events: Vec<crate::hotkeys::Event> = match &self.hk {
            Some(hk) => hk.events.try_iter().collect(),
            None => vec![],
        };
        for ev in events {
            match ev {
                crate::hotkeys::Event::Activated(id) => {
                    let hit = self.entries.iter().enumerate().find_map(|(ei, e)| {
                        e.hotkeys.iter().enumerate().find(|(i, h)| hk_id(e, *i, h) == id).map(|(hi, _)| (ei, hi))
                    });
                    match hit {
                        Some((ei, hi)) => self.run_hotkey(ei, hi),
                        None => crate::log!("hotkey {id} pressed but no entry has it"),
                    }
                }
                crate::hotkeys::Event::Bound(list) => {
                    for e in &mut self.entries {
                        let ids: Vec<String> = e.hotkeys.iter().enumerate().map(|(i, h)| hk_id(e, i, h)).collect();
                        for (h, id) in e.hotkeys.iter_mut().zip(ids) {
                            if let Some((_, t)) = list.iter().find(|(bid, _)| *bid == id) {
                                h.assigned = t.clone();
                            }
                        }
                    }
                    if !list.is_empty() {
                        crate::log!("hotkeys bound: {list:?}");
                        let unassigned = list.iter().filter(|(_, t)| t.is_empty()).count();
                        self.status = if unassigned > 0 {
                            format!(
                                "{unassigned} hotkey(s) were registered but the desktop gave them no key — open a hotkey (⌨) and click 'Open desktop shortcut settings' to set it."
                            )
                        } else {
                            format!("{} hotkey(s) active.", list.len())
                        };
                    }
                }
                crate::hotkeys::Event::Error(e) => {
                    crate::log!("hotkeys error: {e}");
                    self.status = format!("Hotkeys: {e}");
                }
            }
        }
    }

    fn save_settings(&self) {
        let p = settings_path();
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(&p, format!(
                "hotkey_sound={}\nhotkey_notify={}\nhide_unresolved={}\nui_zoom={:.2}\nshow_tips={}\n",
                self.hk_sound, self.hk_notify, self.hide_unresolved, self.zoom, self.show_tips
            ));
    }

    fn feedback(&self, cue: crate::sound::Cue, title: &str, body: String) {
        if self.hk_sound {
            crate::sound::play(cue);
        }
        if self.hk_notify {
            crate::sound::notify(title.to_string(), body);
        }
    }

    fn run_hotkey(&mut self, ei: usize, hi: usize) {
        use crate::sound::Cue;
        let Some(proc) = self.proc.clone() else {
            self.status = "Hotkey pressed, but memtamer isn't attached to a game.".into();
            self.feedback(Cue::Error, "memtamer", "Not attached to a game".into());
            return;
        };
        let e = &self.entries[ei];
        let EntryKind::Value { ty, address, offsets } = &e.kind else { return };
        let (ty, address, offsets) = (*ty, address.clone(), offsets.clone());
        let up = e.ue_path.clone();
        let h = e.hotkeys[hi].clone();
        let desc = e.desc.clone();
        let id = e.id;
        let uectx = if up.is_some() { self.ue_ctx_if_needed() } else { None };
        let addr = match resolve_any(&proc, uectx.as_ref(), up.as_ref(), &address, &offsets) {
            Ok(a) => a,
            Err(err) => {
                self.status = format!("Hotkey '{desc}': {err}");
                self.feedback(Cue::Error, &desc, err.to_string());
                return;
            }
        };
        let mut cur = [0u8; 8];
        let cur_ok = proc.read(addr, &mut cur[..ty.size()]).is_ok();
        let new_bytes: Option<Vec<u8>> = match &h.action {
            HkAction::ToggleFreeze => {
                let frozen = !self.entries[ei].frozen;
                self.entries[ei].frozen = frozen;
                let mut f = self.freeze.lock().unwrap();
                if frozen && cur_ok {
                    let ue = up.clone().and_then(|p| uectx.clone().map(|c| (c, p)));
                    f.targets.insert(id, FreezeTarget { address, offsets, bytes: cur[..ty.size()].to_vec(), ue });
                } else {
                    f.targets.remove(&id);
                }
                drop(f);
                self.status = format!("⌨ {desc}: {}", if frozen { "frozen" } else { "unfrozen" });
                crate::log!("hotkey {} -> {desc} freeze={frozen}", h.keys());
                self.feedback(if frozen { Cue::On } else { Cue::Off }, &desc, if frozen { "Frozen".into() } else { "Unfrozen".into() });
                None
            }
            HkAction::Set(v) => ty.encode(v),
            HkAction::Toggle(a, b) => {
                let (ea, eb) = (ty.encode(a), ty.encode(b));
                match (ea, eb) {
                    (Some(ea), Some(eb)) => Some(if cur_ok && cur[..ty.size()] == ea[..] { eb } else { ea }),
                    _ => None,
                }
            }
            HkAction::Add(v) => {
                let d: f64 = v.parse().unwrap_or(0.0);
                let now = ty.decode(&cur);
                let next = now + d;
                ty.encode(&if ty.is_float() { format!("{next}") } else { format!("{}", next.round() as i64) })
            }
        };
        if let Some(bytes) = new_bytes {
            match write_any(&proc, uectx.as_ref(), up.as_ref(), addr, &bytes) {
                Ok(()) => {
                    // Keep a frozen value frozen at the new value.
                    if let Some(t) = self.freeze.lock().unwrap().targets.get_mut(&id) {
                        t.bytes = bytes.clone();
                    }
                    self.status = format!("⌨ {desc}: {} → {}", h.label(), ty.format(&bytes));
                    crate::log!("hotkey {} -> {desc}: {} ({})", h.keys(), h.label(), ty.format(&bytes));
                    // Toggles: the first value is "on" (rising chirp), the second "off".
                    let cue = match &h.action {
                        HkAction::Toggle(a, _) if ty.encode(a).as_deref() == Some(&bytes[..]) => Cue::On,
                        HkAction::Toggle(..) => Cue::Off,
                        _ => Cue::Blip,
                    };
                    let state = match cue {
                        Cue::On => "ON".to_string(),
                        Cue::Off => "OFF".to_string(),
                        _ => ty.format(&bytes),
                    };
                    self.feedback(cue, &desc, state);
                }
                Err(err) => {
                    self.status = format!("Hotkey write failed: {err}");
                    self.feedback(Cue::Error, &desc, format!("Write failed: {err}"));
                }
            }
        }
    }

    fn hotkey_window(&mut self, ctx: &egui::Context) {
        let Some(ed) = &mut self.hk_editor else { return };
        let Some(ei) = self.entries.iter().position(|e| e.id == ed.entry_id) else {
            self.hk_editor = None;
            return;
        };
        let mut open = true;
        let mut remove_hk: Option<usize> = None;
        let mut add: Option<Hotkey> = None;
        let mut configure = false;
        let mut settings_changed = false;
        let title = format!("⌨ Hotkeys — {}", self.entries[ei].desc);
        egui::Window::new(title).open(&mut open).resizable(false).collapsible(false).show(ctx, |ui| {
            let e = &self.entries[ei];
            if e.hotkeys.is_empty() {
                ui.weak("No hotkeys yet.");
            }
            for (i, h) in e.hotkeys.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.monospace(h.keys());
                    ui.label(format!("→ {}", h.label()));
                    if ui.small_button("🗑").clicked() {
                        remove_hk = Some(i);
                    }
                });
            }
            ui.separator();
            ui.label("New hotkey:");
            const ACTIONS: [&str; 5] = ["Toggle freeze", "Set value", "Toggle between two values", "Increase by", "Decrease by"];
            egui::ComboBox::new("hk_action", "Action").selected_text(ACTIONS[ed.action]).show_ui(ui, |ui| {
                for (i, a) in ACTIONS.iter().enumerate() {
                    ui.selectable_value(&mut ed.action, i, *a);
                }
            });
            match ed.action {
                1 | 3 | 4 => {
                    ui.horizontal(|ui| {
                        ui.label("Value:");
                        ui.add(egui::TextEdit::singleline(&mut ed.v1).desired_width(80.0));
                    });
                }
                2 => {
                    ui.horizontal(|ui| {
                        ui.label("Values:");
                        ui.add(egui::TextEdit::singleline(&mut ed.v1).desired_width(60.0).hint_text("on"));
                        ui.label("/");
                        ui.add(egui::TextEdit::singleline(&mut ed.v2).desired_width(60.0).hint_text("off"));
                    });
                }
                _ => {}
            }
            ui.horizontal(|ui| {
                ui.checkbox(&mut ed.ctrl, "Ctrl");
                ui.checkbox(&mut ed.shift, "Shift");
                ui.checkbox(&mut ed.alt, "Alt");
                egui::ComboBox::new("hk_key", "").selected_text(crate::hotkeys::KEYS[ed.key]).height(300.0).show_ui(ui, |ui| {
                    for (i, k) in crate::hotkeys::KEYS.iter().enumerate() {
                        ui.selectable_value(&mut ed.key, i, *k);
                    }
                });
            });
            if ui.button("➕ Add hotkey").clicked() {
                let mut parts = Vec::new();
                if ed.ctrl {
                    parts.push("CTRL".to_string());
                }
                if ed.shift {
                    parts.push("SHIFT".to_string());
                }
                if ed.alt {
                    parts.push("ALT".to_string());
                }
                parts.push(crate::hotkeys::KEYS[ed.key].to_string());
                let action = match ed.action {
                    0 => Some(HkAction::ToggleFreeze),
                    1 if !ed.v1.trim().is_empty() => Some(HkAction::Set(ed.v1.trim().into())),
                    2 if !ed.v1.trim().is_empty() && !ed.v2.trim().is_empty() => Some(HkAction::Toggle(ed.v1.trim().into(), ed.v2.trim().into())),
                    3 if !ed.v1.trim().is_empty() => Some(HkAction::Add(ed.v1.trim().into())),
                    4 if !ed.v1.trim().is_empty() => Some(HkAction::Add(format!("-{}", ed.v1.trim().trim_start_matches('-')))),
                    _ => None,
                };
                if let Some(action) = action {
                    add = Some(Hotkey { action, trigger: parts.join("+"), assigned: String::new() });
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.checkbox(&mut self.hk_sound, "🔊 Sound when a hotkey fires").changed() {
                    settings_changed = true;
                    if self.hk_sound {
                        crate::sound::play(crate::sound::Cue::On);
                    }
                }
                if ui.checkbox(&mut self.hk_notify, "Desktop notification").changed() {
                    settings_changed = true;
                }
            });
            ui.weak("KDE asks you to confirm new shortcuts once. Keys can be changed later in System Settings → Shortcuts.");
            if ui.button("Open desktop shortcut settings…").clicked() {
                configure = true;
            }
        });
        if let Some(i) = remove_hk {
            self.entries[ei].hotkeys.remove(i);
            self.hk_dirty_since = Some(Instant::now());
        }
        if let Some(h) = add {
            crate::log!("hotkey added to '{}': {} -> {}", self.entries[ei].desc, h.trigger, h.label());
            self.entries[ei].hotkeys.push(h);
            self.hk_dirty_since = Some(Instant::now());
        }
        if settings_changed {
            self.save_settings();
        }
        if configure {
            if let Some(hk) = &self.hk {
                let _ = hk.cmd.send(crate::hotkeys::Cmd::Configure);
            }
        }
        if !open {
            self.hk_editor = None;
        }
    }
}

#[cfg(test)]
mod list_filter_tests {
    use super::*;

    fn entry(desc: &str, depth: usize, kind: EntryKind) -> Entry {
        Entry {
            id: 0, desc: desc.into(), depth, kind, frozen: false, edit: None, renaming: None,
            raw: None, hotkeys: vec![], ue_path: None, ct_id: None,
        }
    }
    fn val(desc: &str, depth: usize) -> Entry {
        entry(desc, depth, EntryKind::Value { ty: ValueType::I32, address: "0".into(), offsets: vec![] })
    }
    const HIT: Row = (Some(Ok(0x1000)), Some([0; 8]));
    const MISS: Row = (None, None);

    fn table() -> (Vec<Entry>, Vec<Row>) {
        let e = vec![
            entry("Items", 0, EntryKind::Group),     // 0
            entry("Ores", 1, EntryKind::Group),      // 1
            val("Nickel ore", 2),                    // 2 carried
            val("Copper ore", 2),                    // 3 not carried
            entry("Wood", 1, EntryKind::Group),      // 4
            entry("tip", 2, EntryKind::Note("n".into())), // 5
            val("Log", 2),                           // 6 not carried
            val("Money", 0),                         // 7
        ];
        let r = vec![MISS, MISS, HIT, MISS, MISS, MISS, MISS, HIT];
        (e, r)
    }

    #[test]
    fn nothing_hidden_by_default() {
        let (e, r) = table();
        assert!(visible_rows(&e, &r, false, "").iter().all(|&v| v));
    }

    #[test]
    fn hide_empty_drops_unresolved_and_empty_groups() {
        let (e, r) = table();
        assert_eq!(visible_rows(&e, &r, true, ""), [true, true, true, false, false, false, false, true]);
    }

    #[test]
    fn frozen_entries_stay() {
        let (mut e, r) = table();
        e[6].frozen = true;
        assert_eq!(visible_rows(&e, &r, true, ""), [true, true, true, false, true, true, true, true]);
    }

    #[test]
    fn search_matches_entries_and_group_contents() {
        let (e, r) = table();
        assert_eq!(visible_rows(&e, &r, false, "copper"), [true, true, false, true, false, false, false, false]);
        assert_eq!(visible_rows(&e, &r, false, "WOOD"), [true, false, false, false, true, true, true, false]);
        assert_eq!(visible_rows(&e, &r, true, "ore"), [true, true, true, false, false, false, false, false]);
    }
}
