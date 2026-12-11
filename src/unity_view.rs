//! Unity tab: browse an IL2CPP game's classes and objects by name.

use crate::mem::Process;
use crate::unity::{without_scan, Node, UnityCtx, UnityState};
use crate::value::ValueType;
use eframe::egui::{self, Color32, RichText};

pub struct UnityAdd {
    pub desc: String,
    pub ty: ValueType,
    pub addr: u64,
    pub path: String,
}

#[derive(Default)]
pub struct UnityView {
    path: String,
    back: Vec<String>,
    filter: String,
    query: String,
    results: Vec<String>,
    class_query: String,
    error: Option<String>,
    pub adds: Vec<UnityAdd>,
}

impl UnityView {
    fn go(&mut self, p: String) {
        if p != self.path {
            self.back.push(std::mem::replace(&mut self.path, p));
        }
        self.filter.clear();
        self.error = None;
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, proc: Option<&Process>, state: &mut UnityState) {
        let Some(proc) = proc else {
            ui.label("Attach to a game first.");
            return;
        };
        let u: UnityCtx = match state.engine(proc) {
            Ok(u) => u,
            Err(e) => {
                ui.label(RichText::new(e).color(Color32::LIGHT_RED));
                ui.label("This tab is for Unity games built with IL2CPP (they ship a GameAssembly.dll).");
                if ui.button("⟳ Retry").clicked() {
                    state.reset();
                }
                return;
            }
        };
        ui.label(
            RichText::new(
                "Start from a class name (its static fields, e.g. GameRoot.Instance), <ClassName> (a live object of that class) or @address. \
                 Click a name to open it; ➕ adds a number to the table (it follows the path by name, so it keeps working when the game recreates objects).",
            )
            .weak(),
        );
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.back.is_empty(), egui::Button::new("⬅")).on_hover_text("Back").clicked() {
                self.path = self.back.pop().unwrap_or_default();
            }
            ui.label("Path:");
            ui.add(egui::TextEdit::singleline(&mut self.path).desired_width(ui.available_width() - 90.0).hint_text("e.g. GameRoot.Instance._data"));
            if ui.button("⟳").on_hover_text("Reload the class list (after a game restart or update)").clicked() {
                state.reset();
            }
        });
        ui.horizontal(|ui| {
            ui.label("Class:");
            ui.add(egui::TextEdit::singleline(&mut self.class_query).desired_width(160.0).hint_text("part of a class name"));
            ui.label(RichText::new("(lists matching classes below)").weak());
            ui.separator();
            ui.label("Search names below this path:");
            ui.add(egui::TextEdit::singleline(&mut self.query).desired_width(140.0).hint_text("money, health, ammo…"));
            if ui.button("Search").clicked() && !self.query.trim().is_empty() {
                self.results = match without_scan(|| u.0.search(&self.path, self.query.trim(), 4, 200)) {
                    Ok(t) => t.lines().map(str::to_string).collect(),
                    Err(e) => vec![e],
                };
            }
        });
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).color(Color32::LIGHT_RED));
        }
        ui.separator();

        if !self.class_query.trim().is_empty() || self.path.trim().is_empty() {
            self.class_list(ui, &u);
            return;
        }
        let r = match without_scan(|| u.0.resolve(&self.path)) {
            Ok(r) => r,
            Err(e) if e.contains("rescanning") || self.path.trim_start().starts_with('<') => {
                // `<Class>` roots scan the heap: do it once here, not every frame.
                match u.0.resolve(&self.path) {
                    Ok(r) => r,
                    Err(e) => {
                        ui.label(RichText::new(e).color(Color32::YELLOW));
                        return;
                    }
                }
            }
            Err(e) => {
                ui.label(RichText::new(e).color(Color32::YELLOW));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
                return;
            }
        };
        ui.monospace(format!("{} = {}", r.path, u.0.short(r.node)));
        let mut nav = None;
        if !self.results.is_empty() {
            egui::ScrollArea::vertical().id_salt("unity_results").max_height(120.0).show(ui, |ui| {
                for line in &self.results {
                    let p = line.split(" = ").next().unwrap_or("").to_string();
                    if ui.link(RichText::new(line).monospace()).clicked() {
                        nav = Some(p);
                    }
                }
            });
            ui.separator();
        }
        ui.horizontal(|ui| {
            ui.label("Filter:");
            ui.add(egui::TextEdit::singleline(&mut self.filter).desired_width(160.0));
        });
        let f = self.filter.to_lowercase();
        let kids = u.0.children(r.node, 2000);
        egui::ScrollArea::vertical().id_salt("unity_kids").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("unity_grid").striped(true).num_columns(4).show(ui, |ui| {
                for c in kids {
                    if !f.is_empty() && !c.seg.to_lowercase().contains(&f) {
                        continue;
                    }
                    let child_path = format!("{}{}", r.path, c.seg);
                    let opens = matches!(c.node, Node::Obj(_) | Node::Struct(..) | Node::Statics(_)) && !u.0.children(c.node, 1).is_empty();
                    if opens {
                        if ui.link(RichText::new(&c.seg).monospace()).clicked() {
                            nav = Some(child_path.clone());
                        }
                    } else {
                        ui.monospace(&c.seg);
                    }
                    ui.label(RichText::new(&c.type_name).weak());
                    ui.monospace(u.0.short(c.node));
                    if let Node::Leaf(..) = c.node {
                        if let Ok((ty, addr)) = without_scan(|| u.0.leaf(&child_path)) {
                            if ui.small_button("➕").on_hover_text("Add to the table (follows this path by name)").clicked() {
                                let desc = c.seg.trim_start_matches('.').to_string();
                                self.adds.push(UnityAdd { desc, ty, addr, path: child_path });
                            }
                        } else {
                            ui.label("");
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

    fn class_list(&mut self, ui: &mut egui::Ui, u: &UnityCtx) {
        let q = self.class_query.trim().to_string();
        let list: Vec<_> = if q.is_empty() {
            let mut v = u.0.game_classes();
            v.sort_by_key(|c| c.name.to_lowercase());
            v
        } else {
            u.0.search_classes(&q, 500)
        };
        ui.label(if q.is_empty() {
            format!("{} game classes — click one to open its static fields, or ◎ for a live object of it.", list.len())
        } else {
            format!("{} classes matching '{q}'.", list.len())
        });
        let mut nav = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("unity_classes").striped(true).num_columns(3).show(ui, |ui| {
                for c in list.iter().take(1000) {
                    let statics = u.0.static_fields(c.addr).len();
                    if ui.link(RichText::new(c.full()).monospace()).on_hover_text("Open the static fields").clicked() {
                        nav = Some(c.full());
                    }
                    if ui.small_button("◎").on_hover_text("Find a live object of this class (scans memory)").clicked() {
                        nav = Some(format!("<{}>", c.full()));
                    }
                    ui.label(RichText::new(if statics > 0 { format!("{statics} static") } else { String::new() }).weak());
                    ui.end_row();
                }
            });
        });
        if let Some(p) = nav {
            self.class_query.clear();
            self.go(p);
        }
    }
}
