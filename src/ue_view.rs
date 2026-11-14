//! 🧩 Unreal tab: a live object browser built on the reflection reader.
//!
//! Every node remembers how it was reached from GWorld as a list of offsets,
//! so any value can be added to the table as a normal, restart-proof CE
//! pointer entry ("Game.exe"+GWorld, o1, o2, ...).

use crate::mem::Process;
use crate::ue::{Prop, Ue};
use crate::value::ValueType;
use eframe::egui::{self, Color32, RichText};
use std::collections::HashMap;
use std::sync::Arc;
use std::thread::JoinHandle;

pub struct AddRequest {
    pub desc: String,
    pub ty: ValueType,
    pub address: String,
    pub offsets: Vec<String>,
}

#[derive(Clone)]
struct Root {
    label: &'static str,
    /// Offsets from the GWorld slot to the field holding this object's pointer.
    offs: Vec<u64>,
}

struct Loaded {
    ue: Arc<Ue>,
    gworld: u64,
    roots: Vec<Root>,
}

type LoadResult = Result<Loaded, String>;

/// Per-frame context cloned out of `Loaded` so the tree can borrow `self` mutably.
#[derive(Clone)]
struct Ctx {
    ue: Arc<Ue>,
    gworld: u64,
}

impl Ctx {
    fn addr_expr(&self) -> String {
        format!("\"{}\"+{:X}", self.ue.main_module, self.gworld - self.ue.main_base)
    }

    /// Address of the field reached by `offs` (CE semantics: a = [a] + o).
    fn loc(&self, offs: &[u64]) -> Option<u64> {
        let mut a = self.gworld;
        for o in offs {
            a = self.ue.proc.read_ptr(a).ok()?.wrapping_add(*o);
        }
        Some(a)
    }
}

/// Offsets to a field at `off` inside a node. Object nodes add a dereference
/// step; inline structs just shift the last offset.
fn child_offs(offs: &[u64], inline: bool, off: u64) -> Vec<u64> {
    let mut v = offs.to_vec();
    if inline {
        if let Some(last) = v.last_mut() {
            *last += off;
        }
    } else {
        v.push(off);
    }
    v
}

fn value_type(p: &Prop) -> Option<ValueType> {
    Some(match p.kind.as_str() {
        "IntProperty" | "UInt32Property" => ValueType::I32,
        "Int64Property" | "UInt64Property" => ValueType::I64,
        "FloatProperty" => ValueType::F32,
        "DoubleProperty" => ValueType::F64,
        "Int16Property" | "UInt16Property" => ValueType::I16,
        "ByteProperty" | "Int8Property" => ValueType::Byte,
        "EnumProperty" => match p.elem_size {
            1 => ValueType::Byte,
            2 => ValueType::I16,
            4 => ValueType::I32,
            8 => ValueType::I64,
            _ => return None,
        },
        _ => return None,
    })
}

fn is_object(kind: &str) -> bool {
    matches!(kind, "ObjectProperty" | "ObjectPtrProperty" | "ClassProperty" | "ClassPtrProperty")
}

pub struct UeView {
    pid: i32,
    loading: Option<JoinHandle<LoadResult>>,
    loaded: Option<Loaded>,
    error: Option<String>,
    props: HashMap<u64, Arc<Vec<Prop>>>,
    filter: String,
    edit: Option<(u64, String)>,
    pub adds: Vec<AddRequest>,
    pub status: Option<String>,
}

impl Default for UeView {
    fn default() -> Self {
        UeView {
            pid: 0,
            loading: None,
            loaded: None,
            error: None,
            props: HashMap::new(),
            filter: String::new(),
            edit: None,
            adds: Vec::new(),
            status: None,
        }
    }
}

fn load(proc: Process) -> LoadResult {
    let ue = Ue::attach(proc).map_err(|e| format!("Not an Unreal Engine 4.23+/5 game, or unsupported build: {e}"))?;
    let (slot, world) = ue.find_gworld().ok_or("GWorld not found — load into a save/level, then Reload.")?;
    let rd = |a: u64| ue.proc.read_ptr(a).ok().filter(|&p| p != 0);
    let mut roots = Vec::new();
    // World -> OwningGameInstance -> LocalPlayers[0] -> PlayerController -> Pawn
    if let Some(gi) = ue.find_prop(world, "OwningGameInstance") {
        if let Some(gio) = rd(world + gi.offset) {
            if let Some(lp) = ue.find_prop(gio, "LocalPlayers") {
                if let Some(lp0) = rd(gio + lp.offset).and_then(rd) {
                    if let Some(pc) = ue.find_prop(lp0, "PlayerController") {
                        let pc_offs = vec![gi.offset, lp.offset, 0, pc.offset];
                        if let Some(pco) = rd(lp0 + pc.offset) {
                            for name in ["AcknowledgedPawn", "Pawn", "Character"] {
                                if let Some(pw) = ue.find_prop(pco, name) {
                                    if rd(pco + pw.offset).is_some() {
                                        let mut o = pc_offs.clone();
                                        o.push(pw.offset);
                                        roots.push(Root { label: "Player character", offs: o });
                                        break;
                                    }
                                }
                            }
                        }
                        roots.push(Root { label: "Player controller", offs: pc_offs });
                    }
                }
            }
            roots.push(Root { label: "Game instance", offs: vec![gi.offset] });
        }
    }
    if let Some(gs) = ue.find_prop(world, "GameState") {
        roots.push(Root { label: "Game state", offs: vec![gs.offset] });
    }
    roots.push(Root { label: "World", offs: vec![] });
    crate::log!(
        "UE loaded: GWorld={}+{:X} world={world:X} objects={} roots={}",
        ue.main_module,
        slot - ue.main_base,
        ue.num_objects(),
        roots.len()
    );
    Ok(Loaded { ue: Arc::new(ue), gworld: slot, roots })
}

impl UeView {
    fn reset(&mut self, pid: i32) {
        *self = UeView { pid, ..Default::default() };
    }

    fn props(&mut self, ue: &Ue, st: u64) -> Arc<Vec<Prop>> {
        self.props.entry(st).or_insert_with(|| Arc::new(ue.all_props(st))).clone()
    }

    fn matches(&self, name: &str) -> bool {
        self.filter.is_empty() || name.to_lowercase().contains(&self.filter.to_lowercase())
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, proc: Option<&Process>) {
        let Some(proc) = proc else {
            ui.label("Attach to an Unreal Engine game first.");
            return;
        };
        if proc.pid != self.pid {
            self.reset(proc.pid);
        }
        if let Some(h) = &self.loading {
            if h.is_finished() {
                match self.loading.take().unwrap().join() {
                    Ok(Ok(l)) => self.loaded = Some(l),
                    Ok(Err(e)) => self.error = Some(e),
                    Err(_) => self.error = Some("Unreal reader crashed".into()),
                }
            }
        }
        if self.loaded.is_none() && self.loading.is_none() && self.error.is_none() {
            let p = proc.clone();
            self.loading = Some(std::thread::spawn(move || load(p)));
        }

        ui.horizontal(|ui| {
            ui.label("Filter:");
            ui.add(egui::TextEdit::singleline(&mut self.filter).desired_width(200.0).hint_text("e.g. inventory, health, stack"));
            if ui.button("✖").on_hover_text("Clear filter").clicked() {
                self.filter.clear();
            }
            ui.separator();
            if ui.button("⟳ Reload").on_hover_text("Re-read objects (after loading a different save or map)").clicked() {
                self.reset(proc.pid);
            }
            if let Some(l) = &self.loaded {
                ui.weak(format!(
                    "GWorld {}  ·  {} objects",
                    Ctx { ue: l.ue.clone(), gworld: l.gworld }.addr_expr(),
                    l.ue.num_objects()
                ));
            }
        });
        ui.weak("Filter narrows each section's top-level fields; everything inside an opened branch is shown · click a value to edit · ＋ adds it to your table");
        ui.separator();

        if self.loading.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading Unreal objects…");
            });
            return;
        }
        if let Some(e) = &self.error {
            ui.colored_label(Color32::from_rgb(230, 120, 80), e);
            return;
        }
        let Some(l) = &self.loaded else { return };
        let ctx = Ctx { ue: l.ue.clone(), gworld: l.gworld };
        let roots = l.roots.clone();

        egui::ScrollArea::vertical().id_salt("ue").auto_shrink([false, false]).show(ui, |ui| {
            for (i, r) in roots.iter().enumerate() {
                let base = ctx.loc(&r.offs).and_then(|a| ctx.ue.proc.read_ptr(a).ok()).filter(|&p| p != 0);
                let label = match base {
                    Some(b) => format!("{}  —  {}", r.label, ctx.ue.class_name(b)),
                    None => format!("{}  —  (none)", r.label),
                };
                let open_default = i == 0;
                egui::CollapsingHeader::new(RichText::new(label).strong())
                    .id_salt(("root", i))
                    .default_open(open_default)
                    .show(ui, |ui| {
                        if let Some(b) = base {
                            if let Some(c) = ctx.ue.obj_class(b) {
                                self.node(ui, &ctx, b, c, &r.offs, false, r.label, 0);
                            }
                        }
                    });
            }
        });
    }

    /// Show the properties of the object/struct at `base` with type `st`.
    #[allow(clippy::too_many_arguments)]
    fn node(&mut self, ui: &mut egui::Ui, ctx: &Ctx, base: u64, st: u64, offs: &[u64], inline: bool, path: &str, depth: usize) {
        if depth > 24 {
            ui.weak("(too deep)");
            return;
        }
        let props = self.props(&ctx.ue, st);
        if props.is_empty() {
            ui.weak("(no reflected properties)");
        }
        for p in props.iter() {
            let co = child_offs(offs, inline, p.offset);
            self.prop_row(ui, ctx, base + p.offset, p, &co, &format!("{path}.{}", p.name), &p.name, depth);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prop_row(&mut self, ui: &mut egui::Ui, ctx: &Ctx, loc: u64, p: &Prop, offs: &[u64], path: &str, label: &str, depth: usize) {
        let ue = ctx.ue.clone();
        let id = ui.make_persistent_id(path);
        let is_open = egui::collapsing_header::CollapsingState::load(ui.ctx(), id).is_some_and(|s| s.is_open());
        // The filter only narrows the top-level fields of each section; once
        // you open a branch, everything inside it is shown.
        if depth == 0 && !is_open && !self.matches(label) {
            return;
        }
        let kind = p.kind.as_str();

        if is_object(kind) {
            let ptr = ue.proc.read_ptr(loc).unwrap_or(0);
            if ptr == 0 {
                ui.horizontal(|ui| {
                    ui.label(label);
                    ui.weak("null");
                });
                return;
            }
            let title = format!("{label}  →  {} '{}'", ue.class_name(ptr), ue.obj_name(ptr).unwrap_or_default());
            egui::CollapsingHeader::new(title).id_salt(path).show(ui, |ui| {
                if let Some(c) = ue.obj_class(ptr) {
                    self.node(ui, ctx, ptr, c, offs, false, path, depth + 1);
                }
            });
        } else if kind == "StructProperty" {
            let Some(inner) = ue.prop_extra(p) else { return };
            let sname = ue.obj_name(inner).unwrap_or_default();
            egui::CollapsingHeader::new(format!("{label}  ({sname})")).id_salt(path).show(ui, |ui| {
                self.node(ui, ctx, loc, inner, offs, true, path, depth + 1);
            });
        } else if kind == "ArrayProperty" {
            let data = ue.proc.read_ptr(loc).unwrap_or(0);
            let mut nb = [0u8; 4];
            let _ = ue.proc.read(loc + 8, &mut nb);
            let num = i32::from_le_bytes(nb).clamp(0, 100_000) as u64;
            let Some(inner) = ue.array_inner(p) else {
                ui.horizontal(|ui| {
                    ui.label(label);
                    ui.weak(format!("array [{num}]"));
                });
                return;
            };
            let iname = if inner.kind == "StructProperty" {
                ue.prop_extra(&inner).and_then(|s| ue.obj_name(s)).unwrap_or_default()
            } else {
                inner.kind.trim_end_matches("Property").to_string()
            };
            egui::CollapsingHeader::new(format!("{label}  [{num}]  ({iname})")).id_salt(path).show(ui, |ui| {
                if data == 0 {
                    return;
                }
                let shown = num.min(500);
                for i in 0..shown {
                    let es = inner.elem_size as u64;
                    let eloc = data + i * es;
                    // Elements live at [array data] + i*size.
                    let mut eo = offs.to_vec();
                    eo.push(i * es);
                    let epath = format!("{path}[{i}]");
                    if inner.kind == "StructProperty" {
                        let Some(st) = ue.prop_extra(&inner) else { break };
                        let summary = self.summary(&ue, eloc, st);
                        egui::CollapsingHeader::new(format!("[{i}] {summary}")).id_salt(&epath).show(ui, |ui| {
                            self.node(ui, ctx, eloc, st, &eo, true, &epath, depth + 1);
                        });
                    } else {
                        // Objects and primitives: treat the element slot like a field.
                        let mut el = inner.clone();
                        el.offset = 0;
                        let mut eo2 = offs.to_vec();
                        eo2.push(i * es);
                        self.prop_row(ui, ctx, eloc, &el, &eo2, &epath, &format!("[{i}]"), depth + 1);
                    }
                }
                if num > shown {
                    ui.weak(format!("… {} more not shown", num - shown));
                }
            });
        } else if kind == "BoolProperty" {
            let (boff, mask) = ue.bool_info(p);
            let mut b = [0u8; 1];
            let ok = ue.proc.read(loc + boff, &mut b).is_ok();
            let mut v = b[0] & mask != 0;
            ui.horizontal(|ui| {
                if ui.add_enabled(ok, egui::Checkbox::new(&mut v, label)).changed() {
                    let nb = if v { b[0] | mask } else { b[0] & !mask };
                    let r = ue.proc.write(loc + boff, &[nb]);
                    crate::log!("UE toggle {path} -> {v} : {}", if r.is_ok() { "OK" } else { "FAILED" });
                }
            });
        } else if let Some(ty) = value_type(p) {
            self.value_row(ui, ctx, loc, ty, offs, path, label, kind);
        } else {
            let shown = match kind {
                "NameProperty" => ue.fname(loc).unwrap_or_default(),
                "StrProperty" => format!("\"{}\"", ue.fstring(loc).unwrap_or_default()),
                "TextProperty" => "(text)".into(),
                "MapProperty" | "SetProperty" => "(map/set — not browsable yet)".into(),
                "WeakObjectProperty" | "SoftObjectProperty" | "LazyObjectProperty" => "(weak/soft reference)".into(),
                k if k.contains("Delegate") => "(event)".into(),
                k => format!("({})", k.trim_end_matches("Property")),
            };
            ui.horizontal(|ui| {
                ui.label(label);
                ui.weak(shown);
            });
        }
    }

    /// A one-line description of a struct element: the first non-empty FName
    /// inside it (item row names etc.) plus the first "stack/count/amount" int.
    fn summary(&mut self, ue: &Ue, base: u64, st: u64) -> String {
        let mut name = None;
        let mut count = None;
        let props = self.props(ue, st);
        for p in props.iter() {
            if name.is_none() && p.kind == "NameProperty" {
                name = ue.fname(base + p.offset).filter(|n| n != "None");
            }
            if p.kind == "StructProperty" {
                if let Some(inner) = ue.prop_extra(p) {
                    let sub = self.props(ue, inner);
                    for q in sub.iter() {
                        let a = base + p.offset + q.offset;
                        if name.is_none() && q.kind == "NameProperty" {
                            name = ue.fname(a).filter(|n| n != "None");
                        }
                        let ql = q.name.to_lowercase();
                        if count.is_none() && q.kind == "IntProperty" && (ql.contains("stack") || ql.contains("count") || ql.contains("amount") || ql.contains("quantity")) {
                            let mut b = [0u8; 4];
                            if ue.proc.read(a, &mut b).is_ok() {
                                count = Some(i32::from_le_bytes(b));
                            }
                        }
                    }
                }
            }
        }
        match (name, count) {
            (Some(n), Some(c)) => format!("{n} ×{c}"),
            (Some(n), None) => n,
            (None, Some(c)) => format!("×{c}"),
            (None, None) => String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn value_row(&mut self, ui: &mut egui::Ui, ctx: &Ctx, loc: u64, ty: ValueType, offs: &[u64], path: &str, label: &str, kind: &str) {
        let ue = &ctx.ue;
        let mut b = [0u8; 8];
        let cur = ue.proc.read(loc, &mut b[..ty.size()]).map(|_| ty.format(&b)).unwrap_or_else(|_| "??".into());
        ui.horizontal(|ui| {
            ui.label(label);
            ui.weak(kind.trim_end_matches("Property"));
            let editing = matches!(&self.edit, Some((a, _)) if *a == loc);
            if editing {
                let (_, buf) = self.edit.as_mut().unwrap();
                let r = ui.add(egui::TextEdit::singleline(buf).desired_width(100.0));
                if r.lost_focus() {
                    let cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    let text = buf.clone();
                    self.edit = None;
                    if !cancel && text.trim() != cur {
                        match ty.encode(&text) {
                            Some(bytes) => {
                                let res = ue.proc.write(loc, &bytes);
                                crate::log!("UE edit {path} @ {loc:X} {cur} -> {text}: {}", if res.is_ok() { "OK" } else { "FAILED" });
                                self.status = Some(match res {
                                    Ok(()) => format!("Wrote {text} to {label}"),
                                    Err(e) => format!("Write failed: {e}"),
                                });
                            }
                            None => self.status = Some("Invalid value.".into()),
                        }
                    }
                } else {
                    r.request_focus();
                }
            } else if ui
                .add(egui::Label::new(RichText::new(&cur).monospace().color(Color32::from_rgb(140, 200, 255))).sense(egui::Sense::click()))
                .on_hover_text("Click to edit")
                .clicked()
            {
                self.edit = Some((loc, cur.clone()));
            }
            if ui.small_button("＋").on_hover_text("Add to cheat table").clicked() {
                // Short, readable description: last three path segments.
                let segs: Vec<&str> = path.split('.').collect();
                let desc = segs[segs.len().saturating_sub(3)..].join(".");
                self.adds.push(AddRequest {
                    desc,
                    ty,
                    address: ctx.addr_expr(),
                    offsets: offs.iter().map(|o| format!("{o:X}")).collect(),
                });
            }
        });
    }
}

/// CLI/agent helper: walk "Root.Field.Array[3].Field" using the same rules as
/// the browser and return (CE address expr, offsets, live field address).
pub fn walk_path(proc: Process, path: &str) -> Result<(String, Vec<u64>, u64, String), String> {
    let l = load(proc)?;
    let ctx = Ctx { ue: l.ue.clone(), gworld: l.gworld };
    let ue = &ctx.ue;
    let mut parts = path.split('.');
    let root_name = parts.next().unwrap_or("");
    let root = l.roots.iter().find(|r| r.label.eq_ignore_ascii_case(root_name)).ok_or("no such root")?;
    let mut offs = root.offs.clone();
    let mut base = ctx.loc(&offs).and_then(|a| ue.proc.read_ptr(a).ok()).ok_or("root null")?;
    let mut st = ue.obj_class(base).ok_or("no class")?;
    let mut inline = false;
    let mut kind = String::from("Object");
    for part in parts {
        let (name, idx) = match part.split_once('[') {
            Some((n, rest)) => (n, Some(rest.trim_end_matches(']').parse::<u64>().map_err(|_| "bad index")?)),
            None => (part, None),
        };
        let p = ue.all_props(st).into_iter().find(|p| p.name == name).ok_or(format!("no field {name}"))?;
        let co = child_offs(&offs, inline, p.offset);
        let loc = base + p.offset;
        kind = p.kind.clone();
        if let Some(i) = idx {
            let inner = ue.array_inner(&p).ok_or("not an array")?;
            let data = ue.proc.read_ptr(loc).map_err(|e| e.to_string())?;
            let es = inner.elem_size as u64;
            offs = co;
            offs.push(i * es);
            if inner.kind == "StructProperty" {
                base = data + i * es;
                st = ue.prop_extra(&inner).ok_or("no struct")?;
                inline = true;
            } else {
                base = ue.proc.read_ptr(data + i * es).map_err(|e| e.to_string())?;
                st = ue.obj_class(base).ok_or("null element")?;
                inline = false;
            }
            kind = inner.kind.clone();
        } else if is_object(&p.kind) {
            offs = co;
            base = ue.proc.read_ptr(loc).map_err(|e| e.to_string())?;
            st = ue.obj_class(base).ok_or(format!("{name} is null"))?;
            inline = false;
        } else if p.kind == "StructProperty" {
            offs = co;
            base = loc;
            st = ue.prop_extra(&p).ok_or("no struct")?;
            inline = true;
        } else {
            return Ok((ctx.addr_expr(), co, loc, kind));
        }
    }
    Ok((ctx.addr_expr(), offs, base, kind))
}

/// Headless UI test: renders the Unreal tab off-screen, clicks rows whose
/// text starts with each of `clicks` in turn, and prints the visible rows.
pub fn headless_test(proc: Process, clicks: &[String]) {
    use egui::{Event, PointerButton, Pos2, RawInput, Rect, Vec2};
    let ctx = egui::Context::default();
    let mut view = UeView::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 60000.0));
    let mut events: Vec<Event> = Vec::new();
    let texts = |out: &egui::FullOutput| -> Vec<(String, Rect)> {
        out.shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                egui::Shape::Text(t) => Some((t.galley.text().to_string(), t.visual_bounding_rect())),
                _ => None,
            })
            .collect()
    };
    let mut frame = |events: Vec<Event>, view: &mut UeView| {
        let input = RawInput { screen_rect: Some(screen), events, ..Default::default() };
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| view.ui(ui, Some(&proc)));
        })
    };
    // Wait for loading.
    let mut out = frame(vec![], &mut view);
    for _ in 0..100 {
        if view.loaded.is_some() || view.error.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        out = frame(vec![], &mut view);
    }
    out = frame(vec![], &mut view);
    for c in clicks {
        if let Some(f) = c.strip_prefix("filter=") {
            view.filter = f.to_string();
            for _ in 0..3 {
                out = frame(vec![], &mut view);
            }
            continue;
        }
        let t = texts(&out);
        let Some((txt, r)) = t.iter().find(|(s, _)| s.starts_with(c.as_str())) else {
            println!("!! no row starting with '{c}'. Visible rows:");
            for (s, r) in t.iter().take(400) {
                if s.contains("Inventory") || r.min.y < 300.0 { println!("  y={:6.0} x={:4.0}  {s}", r.min.y, r.min.x); }
            }
            break;
        };
        println!(">> clicking '{txt}' at {:?}", r.center());
        let p = r.center();
        events.clear();
        events.push(Event::PointerMoved(p));
        out = frame(std::mem::take(&mut events), &mut view);
        out = frame(vec![Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: true, modifiers: Default::default() }], &mut view);
        out = frame(vec![Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }], &mut view);
        for _ in 0..3 {
            out = frame(vec![], &mut view);
        }
    }
    let t = texts(&out);
    println!("--- {} text items visible; those near the last click:", t.len());
    let last = clicks.last().cloned().unwrap_or_default();
    if let Some(i) = t.iter().position(|(s, _)| s.starts_with(last.as_str())) {
        for (s, r) in t.iter().skip(i).take(25) {
            println!("  y={:6.0} x={:4.0}  {s}", r.min.y, r.min.x);
        }
    }
}
