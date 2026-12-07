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
    /// Set when the entry should follow an item by name.
    pub ue_path: Option<String>,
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

fn is_container(kind: &str) -> bool {
    matches!(kind, "MapProperty" | "SetProperty")
}

/// Short type name for headers: struct name, "Int", "Object", ...
fn type_name(ue: &Ue, p: &Prop) -> String {
    if p.kind == "StructProperty" {
        ue.prop_extra(p).and_then(|s| ue.obj_name(s)).unwrap_or_default()
    } else {
        p.kind.trim_end_matches("Property").to_string()
    }
}

/// One-line text for a map key / set element at `loc`, used as its label
/// and for `[Key]` lookups: the naming field of a struct, an object's name,
/// or the plain value.
pub fn key_text(ue: &Ue, p: &Prop, loc: u64) -> String {
    let k = p.kind.as_str();
    if is_object(k) {
        return match ue.proc.read_ptr(loc).unwrap_or(0) {
            0 => "null".into(),
            ptr => ue.obj_name(ptr).unwrap_or_default(),
        };
    }
    match k {
        "StructProperty" => ue.prop_extra(p).and_then(|st| name_key_of(ue, loc, st)).map(|(_, v)| v).unwrap_or_else(|| format!("@{loc:X}")),
        "NameProperty" => ue.fname(loc).unwrap_or_default(),
        "StrProperty" => ue.fstring(loc).unwrap_or_default(),
        "BoolProperty" => {
            let (bo, mask) = ue.bool_info(p);
            let mut b = [0u8; 1];
            let _ = ue.proc.read(loc + bo, &mut b);
            format!("{}", b[0] & mask != 0)
        }
        _ => match value_type(p) {
            Some(ty) => {
                let mut b = [0u8; 8];
                let Ok(()) = ue.proc.read(loc, &mut b[..ty.size()]) else { return "??".into() };
                let raw = ty.format(&b);
                match ue.prop_enum(p).and_then(|e| ue.enum_name(e, raw.parse().ok()?)) {
                    Some(n) => n,
                    None => raw,
                }
            }
            None => format!("({})", k.trim_end_matches("Property")),
        },
    }
}

/// Selector key that names a map key / set element: "Key.RowName" style for
/// structs (prefix + naming field), the prefix alone for plain values.
fn key_selector(ue: &Ue, p: &Prop, loc: u64, prefix: &str) -> Option<String> {
    let join = |a: &str, b: &str| if a.is_empty() { b.to_string() } else if b.is_empty() { a.to_string() } else { format!("{a}.{b}") };
    match p.kind.as_str() {
        "StructProperty" => ue.prop_extra(p).and_then(|st| name_key_of(ue, loc, st)).map(|(k, v)| format!("{}={v}", join(prefix, &k))),
        "NameProperty" | "StrProperty" | "IntProperty" | "Int64Property" | "ByteProperty" | "EnumProperty" | "UInt32Property" => {
            Some(format!("{}={}", join(prefix, ""), key_text(ue, p, loc)))
        }
        _ => None,
    }
}

pub struct UeView {
    pid: i32,
    loading: Option<JoinHandle<LoadResult>>,
    loaded: Option<Loaded>,
    error: Option<String>,
    props: HashMap<u64, Arc<Vec<Prop>>>,
    filter: String,
    edit: Option<(u64, String)>,
    /// >0 while drawing map keys / set elements: shown read-only, because
    /// changing them without rehashing breaks the game's lookups.
    frozen: u32,
    /// >0 while drawing set elements: the element is the hash key, but plain
    /// counters inside it (see `payload_field`) stay editable.
    set_frozen: u32,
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
            frozen: 0,
            set_frozen: 0,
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

    /// Start loading for this process if needed and collect a finished load.
    /// Called by the tab and by agent tools.
    pub fn poll(&mut self, proc: &Process) {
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
    }

    /// Shared handle to the loaded Unreal data, or why it isn't available.
    pub fn engine(&mut self, proc: &Process) -> Result<UeCtx, String> {
        self.poll(proc);
        if let Some(l) = &self.loaded {
            return Ok(UeCtx { ue: l.ue.clone(), gworld: l.gworld, roots: l.roots.clone() });
        }
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        Err("Unreal data is still loading — try again in a couple of seconds.".into())
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, proc: Option<&Process>) {
        let Some(proc) = proc else {
            ui.label("Attach to an Unreal Engine game first.");
            return;
        };
        self.poll(proc);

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
                                self.node(ui, &ctx, b, c, &r.offs, false, r.label, None, 0);
                            }
                        }
                    });
            }
        });
    }

    /// Show the properties of the object/struct at `base` with type `st`.
    #[allow(clippy::too_many_arguments)]
    fn node(&mut self, ui: &mut egui::Ui, ctx: &Ctx, base: u64, st: u64, offs: &[u64], inline: bool, path: &str, sel: Option<&str>, depth: usize) {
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
            let csel = sel.map(|s| format!("{s}.{}", p.name));
            self.prop_row(ui, ctx, base + p.offset, p, &co, &format!("{path}.{}", p.name), csel.as_deref(), &p.name, depth);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prop_row(&mut self, ui: &mut egui::Ui, ctx: &Ctx, loc: u64, p: &Prop, offs: &[u64], path: &str, sel: Option<&str>, label: &str, depth: usize) {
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
                    self.node(ui, ctx, ptr, c, offs, false, path, sel, depth + 1);
                }
            });
        } else if kind == "StructProperty" {
            let Some(inner) = ue.prop_extra(p) else { return };
            let sname = ue.obj_name(inner).unwrap_or_default();
            egui::CollapsingHeader::new(format!("{label}  ({sname})")).id_salt(path).show(ui, |ui| {
                self.node(ui, ctx, loc, inner, offs, true, path, sel, depth + 1);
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
                        // Selector path: follow this element by its name (e.g. RowName), not its slot.
                        let esel = match name_key_of(&ue, eloc, st) {
                            Some((k, v)) => Some(format!("{}[{k}={v}]", sel.unwrap_or(path))),
                            None => sel.map(|s| format!("{s}[{i}]")),
                        };
                        egui::CollapsingHeader::new(format!("[{i}] {summary}")).id_salt(&epath).show(ui, |ui| {
                            self.node(ui, ctx, eloc, st, &eo, true, &epath, esel.as_deref(), depth + 1);
                        });
                    } else {
                        // Objects and primitives: treat the element slot like a field.
                        let mut el = inner.clone();
                        el.offset = 0;
                        let mut eo2 = offs.to_vec();
                        eo2.push(i * es);
                        let esel = sel.map(|s| format!("{s}[{i}]"));
                        self.prop_row(ui, ctx, eloc, &el, &eo2, &epath, esel.as_deref(), &format!("[{i}]"), depth + 1);
                    }
                }
                if num > shown {
                    ui.weak(format!("… {} more not shown", num - shown));
                }
            });
        } else if is_container(kind) {
            self.container_rows(ui, ctx, loc, p, offs, path, sel, label, depth);
        } else if kind == "BoolProperty" {
            let (boff, mask) = ue.bool_info(p);
            let mut b = [0u8; 1];
            let ok = ue.proc.read(loc + boff, &mut b).is_ok();
            let mut v = b[0] & mask != 0;
            ui.horizontal(|ui| {
                if ui.add_enabled(ok && self.frozen == 0 && self.set_frozen == 0, egui::Checkbox::new(&mut v, label)).changed() {
                    let nb = if v { b[0] | mask } else { b[0] & !mask };
                    let r = ue.proc.write(loc + boff, &[nb]);
                    crate::log!("UE toggle {path} -> {v} : {}", if r.is_ok() { "OK" } else { "FAILED" });
                }
                // Whole-byte bools can be table entries (Byte, 0/1); packed bitfields can't.
                if mask == 0xFF && boff == 0 && self.frozen == 0 && self.set_frozen == 0 && ui.small_button("＋").on_hover_text("Add to cheat table (as a 0/1 byte)").clicked() {
                    let segs: Vec<&str> = path.split('.').collect();
                    self.adds.push(AddRequest {
                        desc: segs[segs.len().saturating_sub(3)..].join("."),
                        ty: ValueType::Byte,
                        address: ctx.addr_expr(),
                        offsets: offs.iter().map(|o| format!("{o:X}")).collect(),
                        ue_path: None,
                    });
                }
            });
        } else if let Some(ty) = value_type(p) {
            let locked = self.frozen > 0 || (self.set_frozen > 0 && !payload_field(p));
            self.value_row(ui, ctx, loc, ty, offs, path, sel, label, kind, locked);
        } else {
            let shown = match kind {
                "NameProperty" => ue.fname(loc).unwrap_or_default(),
                "StrProperty" => format!("\"{}\"", ue.fstring(loc).unwrap_or_default()),
                "TextProperty" => "(text)".into(),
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

    /// Rows of a TMap / TSet. Map entries with a simple key and value show as
    /// "key  value" rows; anything nested gets a header per entry.
    #[allow(clippy::too_many_arguments)]
    fn container_rows(&mut self, ui: &mut egui::Ui, ctx: &Ctx, loc: u64, p: &Prop, offs: &[u64], path: &str, sel: Option<&str>, label: &str, depth: usize) {
        let ue = ctx.ue.clone();
        let n = ue.sparse_len(loc);
        let Some(info) = ue.container_info(p) else {
            ui.horizontal(|ui| {
                ui.label(label);
                ui.weak(format!("{{{n}}} (layout unreadable)"));
            });
            return;
        };
        let title = match &info.value {
            Some(v) => format!("{label}  {{{n}}}  ({} → {})", type_name(&ue, &info.key), type_name(&ue, v)),
            None => format!("{label}  {{{n}}}  (set of {})", type_name(&ue, &info.key)),
        };
        egui::CollapsingHeader::new(title).id_salt(path).show(ui, |ui| {
            let slots = ue.sparse_slots(loc, info.stride, 500);
            let shown = slots.len() as u64;
            for (i, eloc) in slots {
                // Elements live at [container data] + slot*stride, like arrays.
                let mut eo = offs.to_vec();
                eo.push(i * info.stride);
                let epath = format!("{path}[{i}]");
                let ktext = key_text(&ue, &info.key, eloc);
                let mut kp = info.key.clone();
                kp.offset = 0;
                let Some(v) = &info.value else {
                    // Set element: read-only (it *is* the hash key).
                    let esel = sel.map(|s| match key_selector(&ue, &info.key, eloc, "") {
                        Some(k) if !k.starts_with('=') => format!("{s}[{k}]"),
                        _ => format!("{s}[{i}]"),
                    });
                    // Struct elements: counters inside stay editable. Plain
                    // elements (Set<int>, Set<FName>) are the key itself.
                    let struct_elem = info.key.kind == "StructProperty";
                    if struct_elem { self.set_frozen += 1 } else { self.frozen += 1 }
                    let lab = if matches!(info.key.kind.as_str(), "StructProperty") || is_object(&info.key.kind) { format!("[{i}] {ktext}") } else { format!("[{i}]") };
                    self.prop_row(ui, ctx, eloc, &kp, &eo, &epath, esel.as_deref(), &lab, depth + 1);
                    if struct_elem { self.set_frozen -= 1 } else { self.frozen -= 1 }
                    continue;
                };
                let mut vp = v.clone();
                vp.offset = info.value_offset;
                let vo = child_offs(&eo, true, info.value_offset);
                let vloc = eloc + info.value_offset;
                // Follow the entry by its key, e.g. Map[Key.RowName=Sprinting].Value
                let esel = key_selector(&ue, &info.key, eloc, "Key").map(|k| format!("{}[{k}]", sel.unwrap_or(path)));
                let vsel = esel.as_ref().map(|s| format!("{s}.Value"));
                let simple_key = !(info.key.kind == "StructProperty" && key_selector(&ue, &info.key, eloc, "").is_none());
                let nested = matches!(v.kind.as_str(), "StructProperty" | "ArrayProperty" | "MapProperty" | "SetProperty") || is_object(&v.kind);
                if simple_key && !nested {
                    self.prop_row(ui, ctx, vloc, &vp, &vo, &format!("{epath}.Value"), vsel.as_deref(), &ktext, depth + 1);
                } else {
                    let vtext = match v.kind.as_str() {
                        "StructProperty" => ue.prop_extra(v).map(|st| self.summary(&ue, vloc, st)).unwrap_or_default(),
                        _ if is_object(&v.kind) => key_text(&ue, v, vloc),
                        _ => String::new(),
                    };
                    let head = if vtext.is_empty() { format!("[{i}] {ktext}") } else { format!("[{i}] {ktext}  →  {vtext}") };
                    egui::CollapsingHeader::new(head).id_salt(&epath).show(ui, |ui| {
                        self.frozen += 1;
                        let ksel = esel.as_ref().map(|s| format!("{s}.Key"));
                        self.prop_row(ui, ctx, eloc, &kp, &child_offs(&eo, true, 0), &format!("{epath}.Key"), ksel.as_deref(), "Key", depth + 2);
                        self.frozen -= 1;
                        self.prop_row(ui, ctx, vloc, &vp, &vo, &format!("{epath}.Value"), vsel.as_deref(), "Value", depth + 2);
                    });
                }
            }
            if n > shown {
                ui.weak(format!("… {} more not shown", n - shown));
            }
        });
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
    fn value_row(&mut self, ui: &mut egui::Ui, ctx: &Ctx, loc: u64, ty: ValueType, offs: &[u64], path: &str, sel: Option<&str>, label: &str, kind: &str, locked: bool) {
        let ue = &ctx.ue;
        let mut b = [0u8; 8];
        let cur = ue.proc.read(loc, &mut b[..ty.size()]).map(|_| ty.format(&b)).unwrap_or_else(|_| "??".into());
        ui.horizontal(|ui| {
            ui.label(label);
            ui.weak(kind.trim_end_matches("Property"));
            let editing = matches!(&self.edit, Some((a, _)) if *a == loc);
            if locked {
                ui.label(RichText::new(&cur).monospace()).on_hover_text("Map keys and the identifying fields of set entries are read-only");
                return;
            }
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
                // Short, readable description: last three path segments, or
                // "Key MapName" for a map value row (labelled by its key).
                let segs: Vec<&str> = path.split('.').collect();
                let desc = match segs.as_slice() {
                    [.., map, "Value"] if label != "Value" => format!("{label} {}", map.split('[').next().unwrap_or(map)),
                    _ => segs[segs.len().saturating_sub(3)..].join("."),
                };
                self.adds.push(AddRequest {
                    desc,
                    ty,
                    address: ctx.addr_expr(),
                    offsets: offs.iter().map(|o| format!("{o:X}")).collect(),
                    ue_path: None,
                });
            }
            if let Some(sel) = sel {
                if ui.small_button("🔗").on_hover_text(format!("Add to table, following the item by name:\n{sel}")).clicked() {
                    // Name the entry after the item it follows, e.g. "PressureGauge CurrentStack".
                    let item = sel.rsplit_once('=').map(|(_, r)| r.split(']').next().unwrap_or("")).unwrap_or("");
                    // Map value rows are labelled by their key: name them after the map instead.
                    let what = if label == item { sel.rsplit_once('[').map(|(l, _)| l.rsplit('.').next().unwrap_or(l)).unwrap_or(label) } else { label };
                    self.adds.push(AddRequest {
                        desc: format!("{item} {what}"),
                        ty,
                        address: ctx.addr_expr(),
                        offsets: offs.iter().map(|o| format!("{o:X}")).collect(),
                        ue_path: Some(sel.to_string()),
                    });
                }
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
    let frame = |events: Vec<Event>, view: &mut UeView| {
        let input = RawInput { screen_rect: Some(screen), events, ..Default::default() };
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| view.ui(ui, Some(&proc)));
        })
    };
    // Wait for loading.
    for _ in 0..100 {
        frame(vec![], &mut view);
        if view.loaded.is_some() || view.error.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let mut out = frame(vec![], &mut view);
    for c in clicks {
        if let Some(f) = c.strip_prefix("filter=") {
            view.filter = f.to_string();
            for _ in 0..3 {
                out = frame(vec![], &mut view);
            }
            continue;
        }
        let t = texts(&out);
        // "BUTTON@Row": click the button text on the same line as a row label.
        let target = if let Some((btn, row)) = c.split_once('@') {
            let ry = t.iter().find(|(s, _)| s == row).map(|(_, r)| r.center().y);
            ry.and_then(|y| t.iter().find(|(s, r)| s == btn && (r.center().y - y).abs() < 6.0)).cloned()
        } else {
            t.iter().find(|(s, _)| s.starts_with(c.as_str())).cloned()
        };
        let Some((txt, r)) = target.as_ref().map(|(a, b)| (a, b)) else {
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
        frame(std::mem::take(&mut events), &mut view);
        frame(vec![Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: true, modifiers: Default::default() }], &mut view);
        frame(vec![Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }], &mut view);
        for _ in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(30));
            out = frame(vec![], &mut view);
        }
    }
    for r in &view.adds {
        println!("ADD REQUEST: desc='{}' ty={} addr={} offs={:?} ue_path={:?}", r.desc, r.ty.label(), r.address, r.offsets, r.ue_path);
    }
    // Let open/close animations finish before the final snapshot.
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(30));
        out = frame(vec![], &mut view);
    }
    let t = texts(&out);
    if std::env::var_os("MEMTAMER_UI_DUMP").is_some() {
        for (s, r) in &t {
            println!("  y={:6.0} x={:4.0}  {s}", r.min.y, r.min.x);
        }
        return;
    }
    println!("--- {} text items visible; those near the last click:", t.len());
    let last = clicks.last().cloned().unwrap_or_default();
    if let Some(i) = t.iter().position(|(s, _)| s.starts_with(last.as_str())) {
        for (s, r) in t.iter().skip(i).take(25) {
            println!("  y={:6.0} x={:4.0}  {s}", r.min.y, r.min.x);
        }
    }
}

// ------------------------------------------------------------------ path engine
// Text interface over the object tree, used by agent tools and the CLI.
// Paths look like "Player character.CharacterInventory.CurrentInventory[7].ChangeableData.CurrentStack".

#[derive(Clone)]
pub struct UeCtx {
    ue: Arc<Ue>,
    gworld: u64,
    roots: Vec<Root>,
}

impl UeCtx {
    /// The raw reflection reader (for the stale-table field check).
    pub fn reader(&self) -> &Ue {
        &self.ue
    }
}

pub enum UNode {
    Obj { base: u64, st: u64, offs: Vec<u64> },
    Struct { base: u64, st: u64, offs: Vec<u64> },
    Array { loc: u64, inner: Prop, offs: Vec<u64> },
    /// A TMap or TSet (info.value is None for sets).
    Map { loc: u64, info: crate::ue::Container, offs: Vec<u64> },
    /// One TMap entry; its fields are "Key" and "Value".
    Pair { base: u64, info: crate::ue::Container, offs: Vec<u64> },
    Leaf { loc: u64, prop: Prop, offs: Vec<u64> },
}

impl UNode {
    fn clone_node(&self) -> UNode {
        match self {
            UNode::Obj { base, st, offs } => UNode::Obj { base: *base, st: *st, offs: offs.clone() },
            UNode::Struct { base, st, offs } => UNode::Struct { base: *base, st: *st, offs: offs.clone() },
            UNode::Array { loc, inner, offs } => UNode::Array { loc: *loc, inner: inner.clone(), offs: offs.clone() },
            UNode::Map { loc, info, offs } => UNode::Map { loc: *loc, info: info.clone(), offs: offs.clone() },
            UNode::Pair { base, info, offs } => UNode::Pair { base: *base, info: info.clone(), offs: offs.clone() },
            UNode::Leaf { loc, prop, offs } => UNode::Leaf { loc: *loc, prop: prop.clone(), offs: offs.clone() },
        }
    }
}

/// What a write should do: plain bytes, or set/clear bits of a bool bitfield.
pub struct WritePlan {
    pub addr: u64,
    pub bytes: Vec<u8>,
    pub mask: Option<u8>,
    pub desc: String,
}

impl UeCtx {
    fn c(&self) -> Ctx {
        Ctx { ue: self.ue.clone(), gworld: self.gworld }
    }

    pub fn roots_text(&self) -> String {
        let c = self.c();
        let mut out = format!("GWorld: {}\n", c.addr_expr());
        for r in &self.roots {
            let cls = c
                .loc(&r.offs)
                .and_then(|a| self.ue.proc.read_ptr(a).ok())
                .filter(|&p| p != 0)
                .map(|b| self.ue.class_name(b))
                .unwrap_or_else(|| "(none)".into());
            out.push_str(&format!("- {}  ({cls})\n", r.label));
        }
        out.push_str("- <ClassName>, <ClassName>[n], <ClassName|field.path[=Value]>  (live objects by class, e.g. placed storage)\n");
        out
    }

    fn make_node(&self, p: &Prop, loc: u64, offs: Vec<u64>) -> Result<UNode, String> {
        let ue = &self.ue;
        if is_object(&p.kind) {
            let ptr = ue.proc.read_ptr(loc).map_err(|e| e.to_string())?;
            if ptr == 0 {
                return Err(format!("{} is null", p.name));
            }
            let st = ue.obj_class(ptr).ok_or("object has no class")?;
            Ok(UNode::Obj { base: ptr, st, offs })
        } else if p.kind == "StructProperty" {
            let st = ue.prop_extra(p).ok_or("struct type unreadable")?;
            Ok(UNode::Struct { base: loc, st, offs })
        } else if p.kind == "ArrayProperty" {
            let inner = ue.array_inner(p).ok_or("array element type unreadable")?;
            Ok(UNode::Array { loc, inner, offs })
        } else if is_container(&p.kind) {
            let info = ue.container_info(p).ok_or("map/set layout unreadable")?;
            Ok(UNode::Map { loc, info, offs })
        } else {
            Ok(UNode::Leaf { loc, prop: p.clone(), offs })
        }
    }

    fn array_len(&self, loc: u64) -> u64 {
        let mut nb = [0u8; 4];
        let _ = self.ue.proc.read(loc + 8, &mut nb);
        i32::from_le_bytes(nb).clamp(0, 100_000) as u64
    }

    fn element(&self, loc: u64, inner: &Prop, offs: &[u64], i: u64) -> Result<UNode, String> {
        let num = self.array_len(loc);
        if i >= num {
            return Err(format!("index {i} out of range (array has {num})"));
        }
        let data = self.ue.proc.read_ptr(loc).map_err(|e| e.to_string())?;
        let es = inner.elem_size as u64;
        let mut eo = offs.to_vec();
        eo.push(i * es);
        let mut el = inner.clone();
        el.offset = 0;
        self.make_node(&el, data + i * es, eo)
    }

    /// Entry in sparse slot `i` of a map/set: a Pair for maps, the element itself for sets.
    fn slot(&self, loc: u64, info: &crate::ue::Container, offs: &[u64], i: u64) -> Result<UNode, String> {
        let eloc = self
            .ue
            .sparse_slots(loc, info.stride, usize::MAX)
            .into_iter()
            .find(|&(s, _)| s == i)
            .map(|(_, a)| a)
            .ok_or_else(|| format!("slot {i} is empty (entry removed?)"))?;
        let mut eo = offs.to_vec();
        eo.push(i * info.stride);
        if info.value.is_some() {
            return Ok(UNode::Pair { base: eloc, info: info.clone(), offs: eo });
        }
        let mut el = info.key.clone();
        el.offset = 0;
        self.make_node(&el, eloc, eo)
    }

    /// Text that names a map/set entry (its key) for `[Key]` lookups and listings.
    fn entry_key_text(&self, info: &crate::ue::Container, eloc: u64) -> String {
        key_text(&self.ue, &info.key, eloc)
    }

    /// Split a path into segments, keeping dots inside [...] (selector keys
    /// like [ItemDataTable.RowName=X] contain dots).
    fn segments(path: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut depth = 0;
        for c in path.chars() {
            match c {
                '[' | '<' => {
                    depth += 1;
                    cur.push(c);
                }
                ']' | '>' => {
                    depth -= 1;
                    cur.push(c);
                }
                '.' if depth == 0 => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            }
        }
        out.push(cur);
        out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    }

    /// Look up a named field on an object/struct node.
    fn step_field(&self, node: &UNode, name: &str) -> Result<UNode, String> {
        if let UNode::Pair { base, info, offs } = node {
            let (p, off) = if name.eq_ignore_ascii_case("key") {
                (info.key.clone(), 0)
            } else if name.eq_ignore_ascii_case("value") {
                (info.value.clone().ok_or("set entries have no Value")?, info.value_offset)
            } else {
                return Err(format!("map entries have only Key and Value, not '{name}'"));
            };
            let mut p = p;
            p.offset = off;
            return self.make_node(&p, base + off, child_offs(offs, true, off));
        }
        let (base, st, offs, inline) = match node {
            UNode::Obj { base, st, offs } => (*base, *st, offs.clone(), false),
            UNode::Struct { base, st, offs } => (*base, *st, offs.clone(), true),
            _ => return Err(format!("can't look up '{name}' inside a value/array")),
        };
        let p = self
            .ue
            .struct_prop(st, name)
            .ok_or_else(|| format!("no field '{name}' on {}", self.ue.obj_name(st).unwrap_or_default()))?;
        let co = child_offs(&offs, inline, p.offset);
        self.make_node(&p, base + p.offset, co)
    }

    /// Apply "[7]" or a selector "[Key.Path=Value]" to an array node. A selector
    /// picks the first element whose sub-field reads as Value, so entries follow
    /// an item when it moves to another slot.
    fn apply_index(&self, node: &UNode, idx: &str) -> Result<UNode, String> {
        if let UNode::Map { loc, info, offs } = node {
            return self.map_index(*loc, info, offs, idx);
        }
        let UNode::Array { loc, inner, offs } = node else {
            return Err("index used on something that isn't an array".into());
        };
        if let Ok(i) = idx.trim().parse::<u64>() {
            return self.element(*loc, inner, offs, i);
        }
        let (key, want) = idx.split_once('=').ok_or_else(|| format!("bad index '[{idx}]'"))?;
        let (key, want) = (key.trim(), want.trim().trim_matches('"'));
        for i in 0..self.array_len(*loc) {
            let Ok(el) = self.element(*loc, inner, offs, i) else { continue };
            let mut n = Ok(match &el {
                UNode::Obj { base, st, offs } => UNode::Obj { base: *base, st: *st, offs: offs.clone() },
                UNode::Struct { base, st, offs } => UNode::Struct { base: *base, st: *st, offs: offs.clone() },
                _ => continue,
            });
            for k in key.split('.') {
                n = n.and_then(|x| self.step_field(&x, k));
            }
            if let Ok(UNode::Leaf { loc, prop, .. }) = n {
                if self.describe(&prop, loc).trim_matches('"') == want {
                    return Ok(el);
                }
            }
        }
        Err(format!("no element with {key}={want} (item used up or moved out?)"))
    }

    /// "[3]" = slot 3; "[Key.RowName=X]" / "[Field=X]" = first entry whose
    /// sub-field reads X; a bare "[X]" = the entry whose key reads X.
    fn map_index(&self, loc: u64, info: &crate::ue::Container, offs: &[u64], idx: &str) -> Result<UNode, String> {
        let idx = idx.trim();
        if let Ok(i) = idx.parse::<u64>() {
            return self.slot(loc, info, offs, i);
        }
        let slots = self.ue.sparse_slots(loc, info.stride, 100_000);
        let Some((key, want)) = idx.split_once('=') else {
            let want = idx.trim_matches('"');
            for (i, eloc) in &slots {
                if self.entry_key_text(info, *eloc) == want {
                    return self.slot(loc, info, offs, *i);
                }
            }
            return Err(format!("no entry with key {want}"));
        };
        let (key, want) = (key.trim(), want.trim().trim_matches('"'));
        for (i, _) in slots {
            let Ok(el) = self.slot(loc, info, offs, i) else { continue };
            let leaf = if key.is_empty() {
                Ok(el.clone_node())
            } else {
                key.split('.').try_fold(el.clone_node(), |n, k| self.step_field(&n, k))
            };
            if let Ok(UNode::Leaf { loc, prop, .. }) = leaf {
                if self.describe(&prop, loc).trim_matches('"') == want || key_text(&self.ue, &prop, loc) == want {
                    return Ok(el);
                }
            }
        }
        Err(format!("no entry with {key}={want} (removed?)"))
    }

    pub fn resolve(&self, path: &str) -> Result<UNode, String> {
        self.resolve_ex(path).map(|(n, _)| n)
    }

    /// Like resolve, also reporting whether the path goes through a map key
    /// or set entry (those must not be written: the hash would go stale).
    fn resolve_ex(&self, path: &str) -> Result<(UNode, bool), String> {
        // "A || B": the first alternative that resolves (e.g. an item in the
        // player's inventory, else in whichever container holds it now).
        if path.contains("||") {
            let mut errs = Vec::new();
            for alt in path.split("||") {
                match self.resolve_one(alt.trim()) {
                    Ok(r) => return Ok(r),
                    Err(e) => errs.push(e),
                }
            }
            return Err(if errs.iter().all(|e| e.starts_with("no live") || e.starts_with("no entry")) {
                "not found anywhere right now".into()
            } else {
                errs.join("; ")
            });
        }
        self.resolve_one(path)
    }

    fn resolve_one(&self, path: &str) -> Result<(UNode, bool), String> {
        let mut frozen = false;
        let mut in_set = false;
        let mut set_field = false; // a field step happened inside a set element
        let segs = Self::segments(path);
        let mut parts = segs.iter().map(String::as_str);
        let root_name = parts.next().ok_or("empty path")?;
        let mut node = if root_name.starts_with('<') {
            self.class_root(root_name)?.1
        } else {
        let root = self
            .roots
            .iter()
            .find(|r| r.label.eq_ignore_ascii_case(root_name))
            .ok_or_else(|| format!("unknown root '{root_name}'. Roots: {}", self.roots.iter().map(|r| r.label).collect::<Vec<_>>().join(", ")))?;
        let base = self.c().loc(&root.offs).and_then(|a| self.ue.proc.read_ptr(a).ok()).filter(|&p| p != 0).ok_or("root object is null")?;
        let st = self.ue.obj_class(base).ok_or("root has no class")?;
        UNode::Obj { base, st, offs: root.offs.clone() }
        };
        for part in parts {
            // "Name", "Name[i]", "Name[Key=Value]", or a bare "[i]" on an array node.
            let (name, idx) = match part.find('[') {
                Some(p) => (part[..p].trim(), Some(part[p + 1..].trim_end_matches(']'))),
                None => (part, None),
            };
            if !name.is_empty() {
                frozen |= matches!(node, UNode::Pair { .. }) && name.eq_ignore_ascii_case("key");
                set_field |= in_set;
                node = self.step_field(&node, name)?;
            }
            match idx {
                Some(i) => {
                    in_set |= matches!(&node, UNode::Map { info, .. } if info.value.is_none());
                    node = self.apply_index(&node, i)?
                }
                None if name.is_empty() => return Err("empty path segment".into()),
                None => {}
            }
        }
        // Inside a set element only plain counters may change: identifying
        // fields (names, ids, enums, objects) feed the element's hash.
        if in_set && !(set_field && matches!(&node, UNode::Leaf { prop, .. } if payload_field(prop))) {
            frozen = true;
        }
        Ok((node, frozen))
    }

    /// Address of the single value at `path` (used to resolve table entries).
    /// A root naming live objects by class instead of a fixed pointer path:
    ///   `<Class>`        first instance
    ///   `<Class>[n]`     n-th instance (order is by address: not stable across restarts)
    ///   `<Class|sub.path>`       first instance where `sub.path` resolves (e.g. a set entry exists)
    ///   `<Class|sub.path=Value>` first instance where that value reads as Value
    /// Returns the object and its node (offsets relative to the object).
    fn class_root(&self, seg: &str) -> Result<(u64, UNode), String> {
        // Reuse the last pick while it still qualifies (re-checked at most
        // 4x a second), so table entries don't search every frame.
        let cached = self.ue.root_cache.lock().unwrap().get(seg).copied();
        // obj 0 = "nothing matched": don't search again for 2 s.
        if let Some((0, t)) = cached {
            if t.elapsed() < std::time::Duration::from_secs(2) {
                return Err("no live object matches (yet)".into());
            }
        }
        let cached = cached.filter(|c| c.0 != 0);
        if let Some((obj, t)) = cached {
            if t.elapsed() < std::time::Duration::from_millis(250) {
                let st = self.ue.obj_class(obj).ok_or("object has no class")?;
                return Ok((obj, UNode::Obj { base: obj, st, offs: vec![] }));
            }
        }
        let r = self.class_root_pick(seg, cached.map(|c| c.0));
        let mut rc = self.ue.root_cache.lock().unwrap();
        match &r {
            Ok((obj, _)) => {
                rc.insert(seg.to_string(), (*obj, std::time::Instant::now()));
            }
            Err(_) => {
                rc.insert(seg.to_string(), (0, std::time::Instant::now()));
            }
        }
        r
    }

    fn class_root_pick(&self, seg: &str, prev: Option<u64>) -> Result<(u64, UNode), String> {
        let close = seg.rfind('>').ok_or("class root needs a closing '>'")?;
        let inner = &seg[1..close];
        let idx = seg[close + 1..].trim().strip_prefix('[').and_then(|r| r.strip_suffix(']'));
        let (class, cond) = match inner.split_once('|') {
            Some((c, k)) => (c.trim(), Some(k.trim())),
            None => (inner.trim(), None),
        };
        // Keep the previous object if it still qualifies (stable choice).
        if let (Some(o), None) = (prev, idx) {
            if self.ue.is_instance(o, class) && cond.is_none_or(|c| self.instance_matches(o, c)) {
                let st = self.ue.obj_class(o).ok_or("object has no class")?;
                return Ok((o, UNode::Obj { base: o, st, offs: vec![] }));
            }
        }
        let pick = |list: &[u64]| -> Option<u64> {
            let live: Vec<u64> = list.iter().copied().filter(|&o| self.ue.is_instance(o, class)).collect();
            match (idx, cond) {
                (Some(i), _) => live.get(i.parse::<usize>().ok()?).copied(),
                (None, None) => live.first().copied(),
                (None, Some(c)) => live.into_iter().find(|&o| self.instance_matches(o, c)),
            }
        };
        let obj = pick(&self.ue.instances(class, false))
            .or_else(|| pick(&self.ue.instances(class, true)))
            .ok_or_else(|| match cond {
                Some(c) => format!("no live {class} where {c}"),
                None => format!("no live {class} (wrong class name, or none in the world right now)"),
            })?;
        let st = self.ue.obj_class(obj).ok_or("object has no class")?;
        Ok((obj, UNode::Obj { base: obj, st, offs: vec![] }))
    }

    /// Does `cond` ("sub.path" or "sub.path=Value") hold on object `o`?
    fn instance_matches(&self, o: u64, cond: &str) -> bool {
        let (sub, want) = match cond.rfind('=') {
            // '=' inside a [selector] belongs to the path, not the test.
            Some(i) if cond[i..].find(']').is_none() => (&cond[..i], Some(cond[i + 1..].trim())),
            _ => (cond, None),
        };
        let Some(st) = self.ue.obj_class(o) else { return false };
        let mut node = UNode::Obj { base: o, st, offs: vec![] };
        for part in Self::segments(sub) {
            let (name, idx) = match part.find('[') {
                Some(p) => (part[..p].trim(), Some(part[p + 1..].trim_end_matches(']'))),
                None => (part.as_str(), None),
            };
            if !name.is_empty() {
                match self.step_field(&node, name) {
                    Ok(n) => node = n,
                    Err(_) => return false,
                }
            }
            if let Some(i) = idx {
                match self.apply_index(&node, i) {
                    Ok(n) => node = n,
                    Err(_) => return false,
                }
            }
        }
        match (want, &node) {
            (None, _) => true,
            (Some(w), UNode::Leaf { loc, prop, .. }) => self.describe(prop, *loc).trim_matches('"').eq_ignore_ascii_case(w),
            (Some(_), _) => false,
        }
    }

    /// Text listing of the live instances of a class, for picking a selector.
    pub fn instances_text(&self, class: &str) -> String {
        let list = self.ue.instances(class, true);
        if list.is_empty() {
            // Not an exact class with live objects: suggest class names.
            let want = class.to_ascii_lowercase();
            let mut names: Vec<String> = (0..self.ue.num_objects())
                .filter_map(|i| self.ue.object(i))
                .filter(|&o| {
                    let k = self.ue.class_name(o);
                    k == "Class" || k.ends_with("GeneratedClass")
                })
                .filter_map(|o| self.ue.obj_name(o))
                .filter(|n| n.to_ascii_lowercase().contains(&want) && !n.starts_with("Default__") && !n.starts_with("SKEL_"))
                .collect();
            names.sort();
            names.dedup();
            if names.is_empty() {
                return format!("No live {class}, and no class names contain '{class}'.");
            }
            let mut out = format!("No live {class}. Classes containing '{class}' (with live counts):");
            for n in names.iter().take(40) {
                out.push_str(&format!("\n  {n} ({})", self.ue.instances(n, false).len()));
            }
            return out;
        }
        let mut out = format!("{} live {class} (use <{class}>[n] or <{class}|field.path> as a root):", list.len());
        for (i, o) in list.iter().enumerate().take(200) {
            out.push_str(&format!("\n  [{i}] {}", self.ue.obj_name(*o).unwrap_or_default()));
        }
        out
    }

    pub fn leaf_addr(&self, path: &str) -> Result<u64, String> {
        match self.resolve(path)? {
            UNode::Leaf { loc, prop, .. } if prop.kind == "BoolProperty" => Ok(loc + self.ue.bool_info(&prop).0),
            UNode::Leaf { loc, .. } => Ok(loc),
            _ => Err(format!("{path} is not a single value")),
        }
    }

}

/// For a struct array element: the sub-field that names it (e.g.
/// "ItemDataTable.RowName") and its current value, for building selectors.
pub fn name_key_of(ue: &Ue, base: u64, st: u64) -> Option<(String, String)> {
    {
        for p in ue.all_props(st) {
            if p.kind == "NameProperty" {
                if let Some(n) = ue.fname(base + p.offset).filter(|n| n != "None") {
                    return Some((p.name.clone(), n));
                }
            }
        }
        for p in ue.all_props(st) {
            if p.kind == "StructProperty" {
                if let Some(inner) = ue.prop_extra(&p) {
                    for q in ue.all_props(inner) {
                        if q.kind == "NameProperty" {
                            if let Some(n) = ue.fname(base + p.offset + q.offset).filter(|n| n != "None") {
                                return Some((format!("{}.{}", p.name, q.name), n));
                            }
                        }
                    }
                }
            }
        }
        None
    }

}

impl UeCtx {
    /// Human-readable value of a property stored at `loc`.
    pub fn describe(&self, p: &Prop, loc: u64) -> String {
        let ue = &self.ue;
        let k = p.kind.as_str();
        if is_object(k) {
            return match ue.proc.read_ptr(loc).unwrap_or(0) {
                0 => "null".into(),
                ptr => format!("→ {} '{}'", ue.class_name(ptr), ue.obj_name(ptr).unwrap_or_default()),
            };
        }
        match k {
            "StructProperty" => format!("{{{}}}", ue.prop_extra(p).and_then(|s| ue.obj_name(s)).unwrap_or_default()),
            "ArrayProperty" => {
                let inner = ue.array_inner(p).map(|i| {
                    if i.kind == "StructProperty" {
                        ue.prop_extra(&i).and_then(|s| ue.obj_name(s)).unwrap_or_default()
                    } else {
                        i.kind.trim_end_matches("Property").to_string()
                    }
                });
                format!("[{}] of {}", self.array_len(loc), inner.unwrap_or_default())
            }
            "MapProperty" | "SetProperty" => {
                let n = ue.sparse_len(loc);
                match ue.container_info(p) {
                    Some(c) => match &c.value {
                        Some(v) => format!("{{{n}}} map {} → {}", type_name(ue, &c.key), type_name(ue, v)),
                        None => format!("{{{n}}} set of {}", type_name(ue, &c.key)),
                    },
                    None => format!("{{{n}}} (layout unreadable)"),
                }
            }
            "BoolProperty" => {
                let (bo, mask) = ue.bool_info(p);
                let mut b = [0u8; 1];
                let _ = ue.proc.read(loc + bo, &mut b);
                format!("{}", b[0] & mask != 0)
            }
            "NameProperty" => ue.fname(loc).unwrap_or_default(),
            "StrProperty" => format!("\"{}\"", ue.fstring(loc).unwrap_or_default()),
            _ => match value_type(p) {
                Some(ty) => {
                    let mut b = [0u8; 8];
                    ue.proc.read(loc, &mut b[..ty.size()]).map(|_| ty.format(&b)).unwrap_or_else(|_| "??".into())
                }
                None => format!("({})", k.trim_end_matches("Property")),
            },
        }
    }

    fn summary(&self, base: u64, st: u64) -> String {
        let ue = &self.ue;
        let (mut name, mut count) = (None, None);
        for p in ue.all_props(st) {
            if name.is_none() && p.kind == "NameProperty" {
                name = ue.fname(base + p.offset).filter(|n| n != "None");
            }
            if p.kind == "StructProperty" {
                if let Some(inner) = ue.prop_extra(&p) {
                    for q in ue.all_props(inner) {
                        let a = base + p.offset + q.offset;
                        if name.is_none() && q.kind == "NameProperty" {
                            name = ue.fname(a).filter(|n| n != "None");
                        }
                        let ql = q.name.to_lowercase();
                        if count.is_none() && q.kind == "IntProperty" && ["stack", "count", "amount", "quantity"].iter().any(|w| ql.contains(w)) {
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
            _ => String::new(),
        }
    }

    pub fn list(&self, path: &str, filter: &str, limit: usize) -> Result<String, String> {
        let f = filter.to_lowercase();
        let mut out = Vec::new();
        let mut total = 0;
        match self.resolve(path)? {
            UNode::Obj { base, st, .. } | UNode::Struct { base, st, .. } => {
                out.push(format!("{path}: {}", self.ue.obj_name(st).unwrap_or_default()));
                for p in self.ue.all_props(st) {
                    if !f.is_empty() && !p.name.to_lowercase().contains(&f) {
                        continue;
                    }
                    total += 1;
                    if out.len() <= limit {
                        out.push(format!("  {}: {} = {}", p.name, p.kind.trim_end_matches("Property"), self.describe(&p, base + p.offset)));
                    }
                }
            }
            UNode::Array { loc, inner, offs } => {
                let n = self.array_len(loc);
                out.push(format!("{path}: array of {n}"));
                for i in 0..n {
                    total += 1;
                    if out.len() > limit {
                        continue;
                    }
                    let line = match self.element(loc, &inner, &offs, i) {
                        Ok(UNode::Struct { base, st, .. }) => self.summary(base, st),
                        Ok(UNode::Obj { base, .. }) => format!("{} '{}'", self.ue.class_name(base), self.ue.obj_name(base).unwrap_or_default()),
                        Ok(UNode::Leaf { loc, prop, .. }) => self.describe(&prop, loc),
                        Ok(UNode::Array { .. } | UNode::Map { .. } | UNode::Pair { .. }) => "(nested container)".into(),
                        Err(e) => e,
                    };
                    out.push(format!("  [{i}] {line}"));
                }
            }
            UNode::Map { loc, info, offs } => {
                let slots = self.ue.sparse_slots(loc, info.stride, 100_000);
                out.push(match &info.value {
                    Some(v) => format!("{path}: map of {} ({} → {}); entries as [slot] key = value", slots.len(), type_name(&self.ue, &info.key), type_name(&self.ue, v)),
                    None => format!("{path}: set of {} ({})", slots.len(), type_name(&self.ue, &info.key)),
                });
                for (i, eloc) in slots {
                    let k = self.entry_key_text(&info, eloc);
                    if !f.is_empty() && !k.to_lowercase().contains(&f) {
                        continue;
                    }
                    total += 1;
                    if out.len() > limit {
                        continue;
                    }
                    let line = match &info.value {
                        None => k,
                        Some(_) => match self.step_field(&UNode::Pair { base: eloc, info: info.clone(), offs: offs.clone() }, "Value") {
                            Ok(UNode::Leaf { loc, prop, .. }) => format!("{k} = {}", self.describe(&prop, loc)),
                            Ok(UNode::Struct { base, st, .. }) => format!("{k} = {{{}}} {}", self.ue.obj_name(st).unwrap_or_default(), self.summary(base, st)),
                            Ok(UNode::Obj { base, .. }) => format!("{k} = {} '{}'", self.ue.class_name(base), self.ue.obj_name(base).unwrap_or_default()),
                            Ok(_) => format!("{k} = (nested container)"),
                            Err(e) => format!("{k} = {e}"),
                        },
                    };
                    out.push(format!("  [{i}] {line}"));
                }
                if info.value.is_some() {
                    out.push("  (address a value as Path[KeyText].Value, e.g. by the key shown; keys themselves are read-only)".into());
                }
            }
            UNode::Pair { base, info, offs } => {
                out.push(format!("{path}: map entry"));
                let n = UNode::Pair { base, info: info.clone(), offs };
                for f in ["Key", "Value"] {
                    total += 1;
                    let line = match self.step_field(&n, f) {
                        Ok(UNode::Leaf { loc, prop, .. }) => self.describe(&prop, loc),
                        Ok(UNode::Struct { st, .. }) => format!("{{{}}}", self.ue.obj_name(st).unwrap_or_default()),
                        Ok(UNode::Obj { base, .. }) => format!("{} '{}'", self.ue.class_name(base), self.ue.obj_name(base).unwrap_or_default()),
                        Ok(_) => "(container)".into(),
                        Err(e) => e,
                    };
                    out.push(format!("  {f}: {line}"));
                }
            }
            UNode::Leaf { loc, prop, .. } => {
                return Ok(format!("{path}: {} = {}", prop.kind.trim_end_matches("Property"), self.describe(&prop, loc)));
            }
        }
        if total + 1 > out.len() {
            out.push(format!("  … {} more (use a filter)", total + 1 - out.len()));
        }
        Ok(out.join("\n"))
    }

    /// Breadth-first search below `path` for fields whose name contains `query`.
    pub fn search(&self, path: &str, query: &str, max_depth: usize) -> Result<String, String> {
        use std::collections::{HashSet, VecDeque};
        let q = query.to_lowercase();
        let mut results = Vec::new();
        let mut seen: HashSet<u64> = HashSet::new();
        let mut queue: VecDeque<(UNode, String, usize)> = VecDeque::new();
        queue.push_back((self.resolve(path)?, path.to_string(), 0));
        let mut visited = 0;
        while let Some((node, npath, depth)) = queue.pop_front() {
            visited += 1;
            if visited > 4000 || results.len() >= 80 {
                break;
            }
            let (base, st, offs, inline) = match node {
                UNode::Obj { base, st, offs } => (base, st, offs, false),
                UNode::Struct { base, st, offs } => (base, st, offs, true),
                UNode::Array { loc, inner, offs } => {
                    if inner.kind == "StructProperty" || is_object(&inner.kind) {
                        for i in 0..self.array_len(loc).min(32) {
                            if let Ok(n) = self.element(loc, &inner, &offs, i) {
                                queue.push_back((n, format!("{npath}[{i}]"), depth + 1));
                            }
                        }
                    }
                    continue;
                }
                UNode::Map { loc, info, offs } => {
                    for (i, eloc) in self.ue.sparse_slots(loc, info.stride, 32) {
                        let k = self.entry_key_text(&info, eloc);
                        if let Ok(n) = self.slot(loc, &info, &offs, i) {
                            let p = if info.value.is_some() { format!("{npath}[{k}]") } else { format!("{npath}[{i}]") };
                            queue.push_back((n, p, depth + 1));
                        }
                    }
                    continue;
                }
                UNode::Pair { .. } => {
                    if let Ok(v) = self.step_field(&node, "Value") {
                        if !matches!(v, UNode::Leaf { .. }) {
                            queue.push_back((v, format!("{npath}.Value"), depth + 1));
                        }
                    }
                    continue;
                }
                UNode::Leaf { .. } => continue,
            };
            if !seen.insert(base ^ st) {
                continue;
            }
            for p in self.ue.all_props(st) {
                let child = format!("{npath}.{}", p.name);
                if p.name.to_lowercase().contains(&q) {
                    results.push(format!("{child}: {} = {}", p.kind.trim_end_matches("Property"), self.describe(&p, base + p.offset)));
                }
                let expandable = matches!(p.kind.as_str(), "StructProperty" | "ArrayProperty" | "MapProperty" | "SetProperty")
                    || (is_object(&p.kind) && !p.kind.starts_with("Class"));
                if depth + 1 < max_depth && expandable {
                    let co = child_offs(&offs, inline, p.offset);
                    if let Ok(n) = self.make_node(&p, base + p.offset, co) {
                        queue.push_back((n, child, depth + 1));
                    }
                }
            }
        }
        if results.is_empty() {
            return Ok(format!("No fields matching '{query}' within {max_depth} levels of {path}."));
        }
        Ok(results.join("\n"))
    }

    pub fn plan_write(&self, path: &str, value: &str) -> Result<WritePlan, String> {
        let (node, frozen) = self.resolve_ex(path)?;
        if frozen {
            return Err("map keys and the identifying fields of set entries (names, ids, enums) can't be written (the game's hash lookup would break); write a map entry's Value or a set entry's counter instead".into());
        }
        let UNode::Leaf { loc, prop, .. } = node else {
            return Err(format!("{path} is not a single value"));
        };
        if prop.kind == "BoolProperty" {
            let (bo, mask) = self.ue.bool_info(&prop);
            let on = matches!(value.trim().to_lowercase().as_str(), "true" | "1" | "on" | "yes");
            return Ok(WritePlan { addr: loc + bo, bytes: vec![if on { 0xFF } else { 0 }], mask: Some(mask), desc: format!("{path} = {on}") });
        }
        let ty = value_type(&prop).ok_or_else(|| format!("{} fields can't be written yet", prop.kind))?;
        let bytes = ty.encode(value).ok_or_else(|| format!("'{value}' is not a valid {}", ty.label()))?;
        Ok(WritePlan { addr: loc, bytes, mask: None, desc: format!("{path} = {value} (was {})", self.describe(&prop, loc)) })
    }

    pub fn table_entry(&self, path: &str) -> Result<(ValueType, String, Vec<String>), String> {
        let (node, frozen) = self.resolve_ex(path)?;
        if frozen {
            return Err("map keys and the identifying fields of set entries can't be table entries; use a map entry's Value or a set entry's counter".into());
        }
        let UNode::Leaf { prop, offs, .. } = node else {
            return Err(format!("{path} is not a single value"));
        };
        let ty = if prop.kind == "BoolProperty" {
            match self.ue.bool_info(&prop) {
                (0, 0xFF) => ValueType::Byte, // whole-byte bool: 0/1
                _ => return Err("this bool is a packed bit-flag; it can be written with ue_write but not added as a table entry".into()),
            }
        } else {
            value_type(&prop).ok_or_else(|| format!("{} can't be a table entry yet", prop.kind))?
        };
        // Class roots have no static path: CE gets the object's slot in the
        // object array (valid this session); memtamer follows the path itself.
        let live = path.split("||").map(str::trim).find(|p| self.resolve_one(p).is_ok()).unwrap_or(path);
        let addr = if live.starts_with('<') {
            let (obj, _) = self.class_root(Self::segments(live).first().map(String::as_str).unwrap_or(""))?;
            format!("{:X}", self.ue.object_slot(obj).ok_or("object slot not found")?)
        } else {
            self.c().addr_expr()
        };
        Ok((ty, addr, offs.iter().map(|o| format!("{o:X}")).collect()))
    }

}

/// Apply a WritePlan (handles bool bitfields).
pub fn apply_write(proc: &Process, w: &WritePlan) -> anyhow::Result<()> {
    match w.mask {
        None => proc.write(w.addr, &w.bytes),
        Some(mask) => {
            let mut b = [0u8; 1];
            proc.read(w.addr, &mut b)?;
            let nb = if w.bytes[0] != 0 { b[0] | mask } else { b[0] & !mask };
            proc.write(w.addr, &[nb])
        }
    }
}

/// CLI/agent helper: load the Unreal data for a process outside the GUI.
pub fn engine_for(proc: Process) -> Result<UeCtx, String> {
    let l = load(proc)?;
    Ok(UeCtx { ue: l.ue, gworld: l.gworld, roots: l.roots })
}

/// A field of a set element that is safe to change in place: a plain number
/// that is not an identifier. Set hashes are built from identity (item name,
/// quality, id), never from counts like stack size or durability.
fn payload_field(p: &Prop) -> bool {
    let numeric = matches!(
        p.kind.as_str(),
        "IntProperty" | "UInt32Property" | "Int64Property" | "UInt64Property" | "Int16Property" | "UInt16Property" | "FloatProperty" | "DoubleProperty"
    );
    let n = p.name.to_lowercase();
    let ident = n == "id" || n.ends_with("id") || ["key", "guid", "hash", "index", "type", "name", "handle", "seed"].iter().any(|w| n.contains(w));
    numeric && !ident
}
