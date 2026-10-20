//! Customising a board's columns (its workflow states): add, rename, recolour, reorder,
//! set WIP limits and the done flag, archive, and delete with a choice of where the
//! tickets go. Also the board's ticket-key prefix and its labels. Emits `BoardAction`s only.

use crate::board::{rgb, BoardAction};
use crate::db::{BoardData, Column, Label, PALETTE};
use eframe::egui::{self, Id, RichText, TextEdit};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct ColumnsUi {
    settings: Option<Settings>,
    /// Column being deleted and where its tickets should go.
    deleting: Option<(i64, Option<i64>)>,
    /// Column whose name is being edited in its header.
    renaming: Option<(i64, String)>,
    focus_rename: bool,
    /// Text of the "Add column" box at the end of the board, while open.
    adding: Option<String>,
}

#[derive(Default)]
struct Settings {
    prefix: String,
    names: HashMap<i64, String>,
    new_column: String,
    label_names: HashMap<i64, String>,
    new_label: String,
}

impl ColumnsUi {
    pub fn open_settings(&mut self) {
        self.settings = Some(Settings::default());
    }

    pub fn is_renaming(&self, column: i64) -> bool {
        self.renaming.as_ref().is_some_and(|(id, _)| *id == column)
    }
}

// ---------------------------------------------------------------- board header

/// The column's name in its header; double-click to rename in place.
pub(crate) fn header_name(ui: &mut egui::Ui, state: &mut ColumnsUi, column: &Column, acts: &mut Vec<BoardAction>) {
    if let Some((_, text)) = state.renaming.as_mut().filter(|(id, _)| *id == column.id) {
        let resp = ui.add(TextEdit::singleline(text).desired_width(140.0));
        if std::mem::take(&mut state.focus_rename) {
            resp.request_focus();
        }
        if resp.lost_focus() {
            let name = text.trim();
            if !ui.input(|i| i.key_pressed(egui::Key::Escape)) && !name.is_empty() && name != column.name {
                acts.push(BoardAction::UpdateColumn(Column { name: name.to_string(), ..column.clone() }));
            }
            state.renaming = None;
        }
        return;
    }
    let resp = ui.add(egui::Label::new(RichText::new(&column.name).strong()).sense(egui::Sense::click()));
    if resp.double_clicked() {
        start_rename(state, column);
    }
    resp.on_hover_text("Double-click to rename, drag to reorder");
}

fn start_rename(state: &mut ColumnsUi, column: &Column) {
    state.renaming = Some((column.id, column.name.clone()));
    state.focus_rename = true;
}

/// Contents of a column header's "⋯" menu.
pub(crate) fn column_menu(
    ui: &mut egui::Ui,
    state: &mut ColumnsUi,
    data: &BoardData,
    column: &Column,
    acts: &mut Vec<BoardAction>,
) {
    let visible: Vec<&Column> = data.columns.iter().filter(|c| !c.archived).collect();
    let pos = visible.iter().position(|c| c.id == column.id).unwrap_or(0);
    let update = |f: &dyn Fn(&mut Column)| {
        let mut c = column.clone();
        f(&mut c);
        BoardAction::UpdateColumn(c)
    };

    if ui.button("Rename").clicked() {
        start_rename(state, column);
        ui.close_menu();
    }
    ui.horizontal(|ui| {
        ui.label("Colour");
        if let Some(color) = swatches(ui, column.color) {
            acts.push(update(&|c| c.color = color));
        }
    });
    ui.horizontal(|ui| {
        ui.label("WIP limit");
        if let Some(limit) = wip_limit(ui, column.wip_limit) {
            acts.push(update(&|c| c.wip_limit = limit));
        }
    });
    let mut done = column.is_done;
    if ui.checkbox(&mut done, "Tickets here are done").changed() {
        acts.push(update(&|c| c.is_done = done));
    }
    ui.separator();
    ui.horizontal(|ui| {
        if ui.add_enabled(pos > 0, egui::Button::new("⏴ Move left")).clicked() {
            acts.push(BoardAction::MoveColumn { column: column.id, before: Some(visible[pos - 1].id) });
            ui.close_menu();
        }
        if ui.add_enabled(pos + 1 < visible.len(), egui::Button::new("Move right ⏵")).clicked() {
            let before = visible.get(pos + 2).map(|c| c.id);
            acts.push(BoardAction::MoveColumn { column: column.id, before });
            ui.close_menu();
        }
    });
    ui.separator();
    let last = visible.len() <= 1;
    let archive = ui.add_enabled(!last, egui::Button::new("Archive column"));
    if archive.on_hover_text("Hide the column and its tickets; restore it from Board settings").clicked() {
        acts.push(update(&|c| c.archived = true));
        ui.close_menu();
    }
    if ui.add_enabled(data.columns.len() > 1, egui::Button::new(RichText::new("Delete column…").color(crate::theme::palette().red))).clicked() {
        state.deleting = Some((column.id, None));
        ui.close_menu();
    }
    ui.separator();
    if ui.button("Board settings…").clicked() {
        state.open_settings();
        ui.close_menu();
    }
}

/// The slot after the last column: a button that turns into a name box.
pub(crate) fn add_column(ui: &mut egui::Ui, state: &mut ColumnsUi, data: &BoardData, width: f32, acts: &mut Vec<BoardAction>) {
    ui.vertical(|ui| {
        ui.set_width(width);
        match state.adding.as_mut() {
            Some(text) => {
                let resp = ui.add(TextEdit::singleline(text).hint_text("Column name, then Enter").desired_width(width));
                let (enter, escape) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
                if resp.lost_focus() && enter && !text.trim().is_empty() {
                    acts.push(new_column(data, text.trim()));
                    state.adding = None;
                } else if escape || resp.lost_focus() {
                    state.adding = None;
                } else if !resp.has_focus() {
                    resp.request_focus();
                }
            }
            None => {
                if ui.button("+ Add column").clicked() {
                    state.adding = Some(String::new());
                }
            }
        }
    });
}

fn new_column(data: &BoardData, name: &str) -> BoardAction {
    BoardAction::CreateColumn { name: name.to_string(), color: PALETTE[data.columns.len() % PALETTE.len()] }
}

// ---------------------------------------------------------------- windows

/// The Board settings window and the delete-column dialog, when open.
pub(crate) fn windows(ctx: &egui::Context, state: &mut ColumnsUi, data: &BoardData, acts: &mut Vec<BoardAction>) {
    settings_window(ctx, state, data, acts);
    delete_dialog(ctx, state, data, acts);
}

fn settings_window(ctx: &egui::Context, state: &mut ColumnsUi, data: &BoardData, acts: &mut Vec<BoardAction>) {
    let Some(settings) = state.settings.as_mut() else { return };
    let mut open = true;
    let mut delete = None;
    egui::Window::new("Board settings")
        .id(Id::new("board_settings"))
        .open(&mut open)
        .collapsible(false)
        .default_width(600.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.strong("Ticket keys");
            ui.horizontal(|ui| {
                ui.label("Prefix");
                let id = Id::new("board_key_prefix");
                if !ui.memory(|m| m.has_focus(id)) {
                    settings.prefix = data.board.key_prefix.clone();
                }
                let resp = ui.add(TextEdit::singleline(&mut settings.prefix).id(id).desired_width(80.0));
                let prefix = settings.prefix.trim().to_uppercase();
                let valid = !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_alphanumeric());
                if resp.lost_focus() && valid && prefix != data.board.key_prefix {
                    acts.push(BoardAction::SetKeyPrefix(prefix.clone()));
                }
                let example = if valid { format!("{prefix}-12") } else { "letters and digits only".into() };
                ui.weak(example);
            });
            ui.weak("Changing the prefix renames every ticket key on this board.");
            ui.add_space(10.0);

            ui.strong("Columns");
            ui.weak("Each column is a workflow state. Tickets in \"done\" columns count as finished.");
            ui.add_space(4.0);
            let visible = data.columns.iter().filter(|c| !c.archived).count();
            egui::Grid::new("board_columns_grid").num_columns(8).spacing([10.0, 6.0]).striped(true).show(ui, |ui| {
                for h in ["", "Colour", "Name", "WIP limit", "Done", "Archived", "Tickets", ""] {
                    ui.strong(h);
                }
                ui.end_row();
                let n = data.columns.len();
                for (i, column) in data.columns.iter().enumerate() {
                    let update = |f: &dyn Fn(&mut Column)| {
                        let mut c = column.clone();
                        f(&mut c);
                        BoardAction::UpdateColumn(c)
                    };
                    ui.horizontal(|ui| {
                        if ui.add_enabled(i > 0, egui::Button::new("⏶").small()).on_hover_text("Move left on the board").clicked() {
                            acts.push(BoardAction::MoveColumn { column: column.id, before: Some(data.columns[i - 1].id) });
                        }
                        if ui.add_enabled(i + 1 < n, egui::Button::new("⏷").small()).on_hover_text("Move right on the board").clicked() {
                            acts.push(BoardAction::MoveColumn { column: column.id, before: data.columns.get(i + 2).map(|c| c.id) });
                        }
                    });
                    ui.menu_button(RichText::new("■").size(18.0).color(rgb(column.color)), |ui| {
                        if let Some(color) = swatches(ui, column.color) {
                            acts.push(update(&|c| c.color = color));
                            ui.close_menu();
                        }
                    })
                    .response
                    .on_hover_text("Change colour");

                    let id = Id::new(("column_name", column.id));
                    let name = settings.names.entry(column.id).or_default();
                    if !ui.memory(|m| m.has_focus(id)) {
                        *name = column.name.clone();
                    }
                    let resp = ui.add(TextEdit::singleline(name).id(id).desired_width(160.0));
                    if resp.lost_focus() && !name.trim().is_empty() && name.trim() != column.name {
                        acts.push(update(&|c| c.name = name.trim().to_string()));
                    }

                    if let Some(limit) = wip_limit(ui, column.wip_limit) {
                        acts.push(update(&|c| c.wip_limit = limit));
                    }
                    let mut done = column.is_done;
                    if ui.checkbox(&mut done, "").changed() {
                        acts.push(update(&|c| c.is_done = done));
                    }
                    let mut archived = column.archived;
                    let can_toggle = archived || visible > 1;
                    let resp = ui.add_enabled(can_toggle, egui::Checkbox::without_text(&mut archived));
                    if resp.on_disabled_hover_text("A board needs at least one visible column").changed() {
                        acts.push(update(&|c| c.archived = archived));
                    }
                    ui.label(data.tickets.iter().filter(|t| t.column_id == column.id).count().to_string());
                    if ui.add_enabled(n > 1, egui::Button::new("🗑").small()).on_hover_text("Delete column").clicked() {
                        delete = Some(column.id);
                    }
                    ui.end_row();
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let resp = ui.add(TextEdit::singleline(&mut settings.new_column).hint_text("New column").desired_width(160.0));
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let name = settings.new_column.trim().to_string();
                if (ui.add_enabled(!name.is_empty(), egui::Button::new("Add column")).clicked() || enter) && !name.is_empty() {
                    acts.push(new_column(data, &name));
                    settings.new_column.clear();
                }
            });
            ui.add_space(10.0);
            labels_section(ui, settings, data, acts);
        });
    if let Some(id) = delete {
        state.deleting = Some((id, None));
    }
    if !open {
        state.settings = None;
    }
}

fn labels_section(ui: &mut egui::Ui, settings: &mut Settings, data: &BoardData, acts: &mut Vec<BoardAction>) {
    ui.strong("Labels");
    if data.labels.is_empty() {
        ui.weak("No labels yet. Add one here or from a ticket.");
    }
    egui::Grid::new("board_labels_grid").num_columns(4).spacing([10.0, 6.0]).show(ui, |ui| {
        for label in &data.labels {
            ui.menu_button(RichText::new("■").size(18.0).color(rgb(label.color)), |ui| {
                if let Some(color) = swatches(ui, label.color) {
                    acts.push(BoardAction::UpdateLabel(Label { color, ..label.clone() }));
                    ui.close_menu();
                }
            })
            .response
            .on_hover_text("Change colour");
            let id = Id::new(("label_name", label.id));
            let name = settings.label_names.entry(label.id).or_default();
            if !ui.memory(|m| m.has_focus(id)) {
                *name = label.name.clone();
            }
            let resp = ui.add(TextEdit::singleline(name).id(id).desired_width(160.0));
            if resp.lost_focus() && !name.trim().is_empty() && name.trim() != label.name {
                acts.push(BoardAction::UpdateLabel(Label { name: name.trim().to_string(), ..label.clone() }));
            }
            let used = data.tickets.iter().filter(|t| t.label_ids.contains(&label.id)).count();
            ui.weak(format!("{used} ticket(s)"));
            if ui.small_button("🗑").on_hover_text("Delete label").clicked() {
                acts.push(BoardAction::Confirm {
                    spec: crate::widgets::ConfirmSpec::danger(
                        "Delete label",
                        format!("Delete the label \"{}\"? It is removed from {used} ticket(s).", label.name),
                        "Delete label",
                    ),
                    then: Box::new(BoardAction::DeleteLabel(label.id)),
                });
            }
            ui.end_row();
        }
    });
    ui.horizontal(|ui| {
        let resp = ui.add(TextEdit::singleline(&mut settings.new_label).hint_text("New label").desired_width(160.0));
        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let name = settings.new_label.trim().to_string();
        if (ui.add_enabled(!name.is_empty(), egui::Button::new("Add label")).clicked() || enter) && !name.is_empty() {
            let color = PALETTE[data.labels.len() % PALETTE.len()];
            acts.push(BoardAction::CreateLabel { name, color, ticket: None });
            settings.new_label.clear();
        }
    });
}

fn delete_dialog(ctx: &egui::Context, state: &mut ColumnsUi, data: &BoardData, acts: &mut Vec<BoardAction>) {
    let Some((id, target)) = state.deleting.as_mut() else { return };
    let Some(column) = data.columns.iter().find(|c| c.id == *id) else {
        state.deleting = None;
        return;
    };
    let others: Vec<&Column> = data.columns.iter().filter(|c| c.id != column.id).collect();
    let count = data.tickets.iter().filter(|t| t.column_id == column.id).count();
    if target.is_none() {
        // Default to the nearest visible column.
        *target = others.iter().find(|c| !c.archived).or(others.first()).map(|c| c.id);
    }
    let (mut confirm, mut cancel) = (false, false);
    let resp = egui::Modal::new(Id::new("delete_column")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.heading("Delete column");
            ui.add_space(6.0);
            if count == 0 {
                ui.label(format!("Delete the empty column \"{}\"?", column.name));
            } else {
                ui.label(format!("\"{}\" has {count} ticket(s). Move them to:", column.name));
                let selected = others.iter().find(|c| Some(c.id) == *target).map_or("", |c| c.name.as_str());
                egui::ComboBox::from_id_salt("delete_column_target").selected_text(selected).show_ui(ui, |ui| {
                    for c in &others {
                        ui.selectable_value(target, Some(c.id), &c.name);
                    }
                });
            }
            ui.weak("Deleting a column cannot be undone.");
            ui.add_space(12.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                confirm = ui.add(crate::widgets::primary_button("Delete column", true)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
    cancel |= resp.should_close();
    // Enter confirms unless the target list is open.
    confirm |= !cancel && !ctx.memory(|m| m.any_popup_open()) && ctx.input(|i| i.key_pressed(egui::Key::Enter));
    if confirm {
        acts.push(BoardAction::DeleteColumn { column: column.id, move_to: if count > 0 { *target } else { None } });
    }
    if confirm || cancel {
        state.deleting = None;
    }
}

// ---------------------------------------------------------------- widgets

/// A row of palette swatches; returns the colour clicked.
fn swatches(ui: &mut egui::Ui, current: u32) -> Option<u32> {
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for color in PALETTE {
            let mark = if color == current { "▣" } else { "■" };
            let button = egui::Button::new(RichText::new(mark).size(18.0).color(rgb(color))).frame(false);
            let hint = if color == current { format!("#{color:06X} (current)") } else { format!("#{color:06X}") };
            if ui.add(button).on_hover_text(hint).clicked() && color != current {
                picked = Some(color);
            }
        }
    });
    picked
}

/// A drag-or-type number where 0 means no limit; returns the new limit when it changes.
fn wip_limit(ui: &mut egui::Ui, current: Option<u32>) -> Option<Option<u32>> {
    let mut value = current.unwrap_or(0);
    let resp = ui.add(
        egui::DragValue::new(&mut value)
            .range(0..=999)
            .speed(0.1)
            .custom_formatter(|v, _| if v == 0.0 { "none".into() } else { format!("{v}") }),
    );
    let new = (value > 0).then_some(value);
    (resp.changed() && new != current).then_some(new)
}
