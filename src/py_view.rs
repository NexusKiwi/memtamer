//! 🐍 Python tab: browse an embedded Python interpreter's objects by name.

use crate::mem::Process;
use crate::py::{without_scan, PyCtx, PyState};
use crate::value::ValueType;
use eframe::egui::{self, Color32, RichText};

pub struct PyAdd {
    pub desc: String,
    pub ty: ValueType,
    pub addr: u64,
    pub path: String,
}

#[derive(Default)]
pub struct PyView {
    path: String,
    back: Vec<String>,
    filter: String,
    query: String,
    results: Vec<String>,
    class: String,
    class_where: String,
    error: Option<String>,
    pub adds: Vec<PyAdd>,
}

impl PyView {
    fn go(&mut self, p: String) {
        if p != self.path {
            self.back.push(std::mem::replace(&mut self.path, p));
        }
        self.filter.clear();
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, proc: Option<&Process>, state: &mut PyState) {
        let Some(proc) = proc else {
            ui.label("Attach to a game first.");
            return;
        };
        let py: PyCtx = match state.engine(proc) {
            Ok(p) => p,
            Err(e) => {
                ui.label(RichText::new(e).color(Color32::LIGHT_RED));
                ui.label("This tab is for games whose logic runs on an embedded Python (e.g. Gunfire Reborn).");
                if ui.button("⟳ Retry").clicked() {
                    state.reset();
                }
                return;
            }
        };
        ui.label(
            RichText::new(format!(
                "Embedded Python in {}. Start from a module name, <ClassName> (the live object of that class, e.g. <CCtrlHero>), or @address. \
                 Click a name to open it; ➕ adds a number to the table (it follows the path by name).",
                py.0.dll
            ))
            .weak(),
        );
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.back.is_empty(), egui::Button::new("⬅")).on_hover_text("Back").clicked() {
                self.path = self.back.pop().unwrap_or_default();
            }
            ui.label("Path:");
            ui.add(egui::TextEdit::singleline(&mut self.path).desired_width(ui.available_width() - 90.0).hint_text("e.g. <CCtrlHero>.m_WieldCon"));
            if ui.button("⟳").on_hover_text("Reload the interpreter info (after a game restart)").clicked() {
                state.reset();
            }
        });
        ui.horizontal(|ui| {
            ui.label("Find object of class:");
            ui.add(egui::TextEdit::singleline(&mut self.class).desired_width(160.0).hint_text("CCtrlHero"));
            ui.label("where");
            ui.add(egui::TextEdit::singleline(&mut self.class_where).desired_width(160.0).hint_text("optional Field=Value"));
            if ui.button("🔍 Find").on_hover_text("Scans memory (a second or two)").clicked() && !self.class.trim().is_empty() {
                let root = if self.class_where.trim().is_empty() {
                    format!("<{}>", self.class.trim())
                } else {
                    format!("<{}|{}>", self.class.trim(), self.class_where.trim())
                };
                match py.0.resolve(&root) {
                    Ok(_) => self.go(root),
                    Err(e) => self.error = Some(e),
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Search names below this path:");
            ui.add(egui::TextEdit::singleline(&mut self.query).desired_width(160.0).hint_text("hp, bullet, cash…"));
            if ui.button("Search").clicked() && !self.query.trim().is_empty() {
                self.results = match without_scan(|| py.0.search(&self.path, self.query.trim(), 4, 200)) {
                    Ok(t) => t.lines().map(str::to_string).collect(),
                    Err(e) => vec![e],
                };
            }
            ui.separator();
            ui.label("Filter:");
            ui.add(egui::TextEdit::singleline(&mut self.filter).desired_width(120.0));
        });
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).color(Color32::LIGHT_RED));
        }
        ui.separator();

        if self.path.trim().is_empty() {
            self.modules_list(ui, &py);
            return;
        }
        let r = match without_scan(|| py.0.resolve(&self.path)) {
            Ok(r) => r,
            Err(e) => {
                ui.label(RichText::new(e).color(Color32::YELLOW));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
                return;
            }
        };
        self.error = None;
        ui.monospace(format!("{} = {}   @{:X}", r.path, py.0.short(r.obj), r.obj));
        let mut nav = None;
        egui::ScrollArea::vertical().id_salt("py_results").max_height(120.0).show(ui, |ui| {
            for line in &self.results {
                let p = line.split(" = ").next().unwrap_or("").to_string();
                if ui.link(RichText::new(line).monospace()).clicked() {
                    nav = Some(p);
                }
            }
        });
        let f = self.filter.to_lowercase();
        let kids = py.0.children(r.obj, 1 << 14);
        egui::ScrollArea::vertical().id_salt("py_kids").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("py_grid").striped(true).num_columns(3).show(ui, |ui| {
                for c in kids {
                    if !f.is_empty() && !c.seg.to_lowercase().contains(&f) {
                        continue;
                    }
                    if f.is_empty() && !py.0.is_data(c.obj) {
                        continue;
                    }
                    let child_path = format!("{}{}", r.path, c.seg);
                    let leaf = py.0.leaf_of(c.obj);
                    let has_kids = leaf.is_none() && !py.0.children(c.obj, 1).is_empty();
                    if has_kids {
                        if ui.link(RichText::new(&c.seg).monospace()).clicked() {
                            nav = Some(child_path.clone());
                        }
                    } else {
                        ui.monospace(&c.seg);
                    }
                    ui.monospace(py.0.short(c.obj));
                    if let Some((ty, addr)) = leaf {
                        if ui.small_button("➕").on_hover_text("Add to the table (follows this path by name)").clicked() {
                            let desc = c.seg.trim_start_matches('.').to_string();
                            self.adds.push(PyAdd { desc, ty, addr, path: child_path });
                        }
                    } else {
                        ui.label("");
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(p) = nav {
            self.go(p);
        }
        // Values change while playing.
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
    }

    fn modules_list(&mut self, ui: &mut egui::Ui, py: &PyCtx) {
        let mut mods = py.0.modules();
        mods.sort();
        let f = self.filter.to_lowercase();
        ui.label(format!("{} modules — click one to open it (use Filter to narrow).", mods.len()));
        let mut nav = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (n, _) in mods.iter().filter(|(n, _)| f.is_empty() || n.to_lowercase().contains(&f)).take(500) {
                if ui.link(RichText::new(n).monospace()).clicked() {
                    nav = Some(n.clone());
                }
            }
        });
        if let Some(p) = nav {
            self.go(p);
        }
    }
}
