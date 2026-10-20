//! Side panel for one ticket: every field is edited in place and saved when the field
//! loses focus or a choice is made, so there is no separate Save step. Like the board,
//! it only emits `BoardAction`s.

use crate::board::{
    branch_name, confirm_delete, kind_color, kind_icon, label_chip, priority_marker, rgb, today, BoardAction,
};
use crate::git::repo_name;
use crate::theme::palette as pal;
use crate::db::{self, BoardData, ChecklistItem, LinkKind, Priority, Ticket, TicketDetail, TicketKind, PALETTE};
use chrono::{DateTime, Local, NaiveDate};
use eframe::egui::{self, CursorIcon, Id, RichText, Stroke, TextStyle};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use std::path::PathBuf;

const DATE_FORMAT: &str = "%Y-%m-%d";

pub struct Editor {
    detail: TicketDetail,
    /// Working copy of the editable fields; compared with `detail.ticket` to decide
    /// whether there is anything to save.
    draft: Ticket,
    estimate: String,
    /// `Some` while the description is being edited.
    description: Option<String>,
    new_item: String,
    new_comment: String,
    editing_comment: Option<(i64, String)>,
    new_label: String,
    /// The open "Create branch" form: index into the project's repos, and the name.
    branch: Option<(usize, String)>,
    /// The checklist item whose text is being edited, and the text so far.
    editing_item: Option<(i64, String)>,
    /// Set when a typed estimate isn't a number, so the field keeps the text and says why.
    estimate_error: bool,
    /// Set when the title was left empty and put back.
    title_error: bool,
    markdown: CommonMarkCache,
}

impl Editor {
    pub fn new(detail: TicketDetail) -> Self {
        let mut editor = Self {
            draft: detail.ticket.clone(),
            estimate: String::new(),
            detail,
            description: None,
            new_item: String::new(),
            new_comment: String::new(),
            editing_comment: None,
            new_label: String::new(),
            branch: None,
            editing_item: None,
            estimate_error: false,
            title_error: false,
            markdown: CommonMarkCache::default(),
        };
        editor.estimate = format_estimate(editor.draft.estimate);
        editor
    }

    pub fn ticket_id(&self) -> i64 {
        self.detail.ticket.id
    }

    /// Takes fresh data after a save. Text the user is still composing (description,
    /// new checklist item, comments) is kept.
    pub fn refresh(&mut self, detail: TicketDetail) {
        self.draft = detail.ticket.clone();
        self.estimate = format_estimate(self.draft.estimate);
        self.detail = detail;
    }

    /// Field edits not yet saved, such as a title still being typed when another ticket is opened.
    /// An empty title or an invalid estimate is left out, as on a normal save.
    pub fn pending_save(&self) -> Option<Ticket> {
        let mut t = self.draft.clone();
        if t.title.trim().is_empty() {
            t.title = self.detail.ticket.title.clone();
        }
        if let Some(estimate) = parse_estimate(&self.estimate) {
            t.estimate = estimate;
        }
        (!db::describe_changes(&self.detail.ticket, &t).is_empty()).then_some(t)
    }

    /// True while there is typed text that only an explicit Save or Enter would keep:
    /// the description, a comment, or a checklist item.
    pub fn unsaved_text(&self) -> bool {
        let comment_edited = self.editing_comment.as_ref().is_some_and(|(id, body)| {
            self.detail.comments.iter().any(|c| c.id == *id && c.body.trim() != body.trim())
        });
        let item_edited = self.editing_item.as_ref().is_some_and(|(id, text)| {
            self.detail.checklist.iter().any(|i| i.id == *id && i.text.trim() != text.trim())
        });
        self.description.as_ref().is_some_and(|d| d.trim() != self.draft.description.trim())
            || !self.new_comment.trim().is_empty()
            || !self.new_item.trim().is_empty()
            || comment_edited
            || item_edited
    }

    fn save(&self, acts: &mut Vec<BoardAction>) {
        if !db::describe_changes(&self.detail.ticket, &self.draft).is_empty() {
            acts.push(BoardAction::UpdateTicket(self.draft.clone()));
        }
    }
}

pub fn panel_ui(ui: &mut egui::Ui, ed: &mut Editor, data: &BoardData, repos: &[PathBuf], acts: &mut Vec<BoardAction>) {
    header(ui, ed, acts);
    ui.add_space(4.0);
    title(ui, ed, acts);
    let t = &ed.detail.ticket;
    ui.horizontal(|ui| {
        ui.weak(format!("Created {}", ago(t.created_at))).on_hover_text(full_time(t.created_at));
        ui.weak("·");
        ui.weak(format!("updated {}", ago(t.updated_at))).on_hover_text(full_time(t.updated_at));
    });
    ui.separator();

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        fields(ui, ed, data, acts);
        ui.add_space(12.0);
        description(ui, ed, acts);
        ui.add_space(12.0);
        checklist(ui, ed, acts);
        ui.add_space(12.0);
        comments(ui, ed, acts);
        ui.add_space(12.0);
        development(ui, ed, repos, acts);
        activity(ui, ed);
        ui.add_space(12.0);
    });
}

fn header(ui: &mut egui::Ui, ed: &mut Editor, acts: &mut Vec<BoardAction>) {
    let t = &ed.detail.ticket;
    ui.horizontal(|ui| {
        ui.label(RichText::new(kind_icon(t.kind)).color(kind_color(t.kind)));
        ui.label(RichText::new(&t.key).monospace().strong());
        if t.archived {
            ui.label(RichText::new("Archived").color(pal().yellow));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("🗙").on_hover_text("Close (Esc)").clicked() {
                acts.push(BoardAction::CloseTicket);
            }
            ui.menu_button("⋯", |ui| {
                let label = if t.archived { "Restore from archive" } else { "Archive" };
                if ui.button(label).clicked() {
                    acts.push(BoardAction::UpdateTicket(Ticket { archived: !t.archived, ..ed.draft.clone() }));
                    ui.close_menu();
                }
                if ui.button("Copy key").clicked() {
                    ui.ctx().copy_text(t.key.clone());
                    ui.close_menu();
                }
                ui.separator();
                if ui.button(RichText::new("Delete…").color(pal().red)).clicked() {
                    acts.push(confirm_delete(t));
                    ui.close_menu();
                }
            })
            .response
            .on_hover_text("More actions");
            if t.archived && ui.button("Restore").clicked() {
                acts.push(BoardAction::UpdateTicket(Ticket { archived: false, ..ed.draft.clone() }));
            }
        });
    });
}

/// A wrapping title box; Enter finishes editing instead of adding a line break.
fn title(ui: &mut egui::Ui, ed: &mut Editor, acts: &mut Vec<BoardAction>) {
    let resp = ui.add(
        egui::TextEdit::multiline(&mut ed.draft.title)
            .font(TextStyle::Heading)
            .desired_rows(1)
            .desired_width(f32::INFINITY)
            .hint_text("Title"),
    );
    if ed.draft.title.contains('\n') {
        ed.draft.title = ed.draft.title.replace(['\r', '\n'], "");
        resp.surrender_focus();
    }
    if resp.changed() {
        ed.title_error = false;
    }
    if resp.lost_focus() {
        if ed.draft.title.trim().is_empty() {
            ed.draft.title = ed.detail.ticket.title.clone();
            ed.title_error = true;
        } else {
            ed.save(acts);
        }
    }
    if ed.title_error || (resp.has_focus() && ed.draft.title.trim().is_empty()) {
        let text = if ed.title_error { "A title can't be empty, so the old one was kept." } else { "A title can't be empty." };
        ui.label(RichText::new(text).color(pal().red).small());
    }
}

fn fields(ui: &mut egui::Ui, ed: &mut Editor, data: &BoardData, acts: &mut Vec<BoardAction>) {
    let id = ed.ticket_id();
    egui::Grid::new(("ticket_fields", id)).num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
        ui.weak("Status");
        let current = data.columns.iter().find(|c| c.id == ed.draft.column_id).map_or("?", |c| c.name.as_str());
        egui::ComboBox::from_id_salt(("status", id)).selected_text(current).show_ui(ui, |ui| {
            for c in data.columns.iter().filter(|c| !c.archived) {
                if ui.selectable_label(c.id == ed.draft.column_id, &c.name).clicked() && c.id != ed.draft.column_id {
                    acts.push(BoardAction::MoveTicket { ticket: id, column: c.id, before: None });
                }
            }
        });
        ui.end_row();

        ui.weak("Type");
        let before = ed.draft.kind;
        egui::ComboBox::from_id_salt(("kind", id))
            .selected_text(format!("{} {}", kind_icon(ed.draft.kind), ed.draft.kind.label()))
            .show_ui(ui, |ui| {
                for &k in TicketKind::ALL {
                    ui.selectable_value(&mut ed.draft.kind, k, format!("{} {}", kind_icon(k), k.label()));
                }
            });
        if ed.draft.kind != before {
            ed.save(acts);
        }
        ui.end_row();

        ui.weak("Priority");
        let before = ed.draft.priority;
        let marker = |p: Priority| RichText::new(format!("{} {}", priority_marker(p).0, p.label())).color(priority_marker(p).1);
        egui::ComboBox::from_id_salt(("priority", id)).selected_text(marker(ed.draft.priority)).show_ui(ui, |ui| {
            for &p in Priority::ALL {
                ui.selectable_value(&mut ed.draft.priority, p, marker(p));
            }
        });
        if ed.draft.priority != before {
            ed.save(acts);
        }
        ui.end_row();

        ui.weak("Assignee");
        let resp = ui.add(egui::TextEdit::singleline(&mut ed.draft.assignee).hint_text("Unassigned").desired_width(180.0));
        if resp.lost_focus() {
            ed.save(acts);
        }
        ui.end_row();

        ui.weak("Estimate");
        ui.horizontal(|ui| {
            let resp = ui.add(egui::TextEdit::singleline(&mut ed.estimate).hint_text("–").desired_width(60.0));
            ui.weak("points");
            if resp.changed() {
                ed.estimate_error = false;
            }
            if resp.lost_focus() {
                // Escape puts the saved value back; anything else is checked and saved.
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    ed.estimate = format_estimate(ed.draft.estimate);
                    ed.estimate_error = false;
                } else {
                    match parse_estimate(&ed.estimate) {
                        Some(value) => {
                            ed.draft.estimate = value;
                            ed.save(acts);
                        }
                        None => ed.estimate_error = true,
                    }
                }
            }
            if ed.estimate_error {
                ui.label(RichText::new("Enter a number ≥ 0, or leave it empty (Esc to undo)").color(pal().red).small());
            }
        });
        ui.end_row();

        ui.weak("Due");
        ui.horizontal(|ui| {
            let parsed = ed.draft.due_date.as_deref().and_then(|d| NaiveDate::parse_from_str(d, DATE_FORMAT).ok());
            match parsed {
                Some(mut date) => {
                    if ui.add(egui_extras::DatePickerButton::new(&mut date).id_salt("ticket_due")).changed() {
                        ed.draft.due_date = Some(date.format(DATE_FORMAT).to_string());
                        ed.save(acts);
                    }
                    let overdue = ed.draft.due_date.as_deref().is_some_and(|d| d < today().as_str());
                    let done = data.columns.iter().any(|c| c.id == ed.draft.column_id && c.is_done);
                    if overdue && !done {
                        ui.label(RichText::new("overdue").color(pal().red));
                    }
                    if ui.small_button("🗙").on_hover_text("Clear the due date").clicked() {
                        ed.draft.due_date = None;
                        ed.save(acts);
                    }
                }
                None => {
                    // Opens the calendar on today; nothing is set until a day is picked.
                    let mut date = Local::now().date_naive();
                    let picker = egui_extras::DatePickerButton::new(&mut date)
                        .id_salt("ticket_due_new")
                        .format("Set due date…")
                        .show_icon(false);
                    if ui.add(picker).changed() {
                        ed.draft.due_date = Some(date.format(DATE_FORMAT).to_string());
                        ed.save(acts);
                    }
                }
            }
        });
        ui.end_row();

        ui.weak("Labels");
        labels(ui, ed, data, acts);
        ui.end_row();
    });
}

fn labels(ui: &mut egui::Ui, ed: &mut Editor, data: &BoardData, acts: &mut Vec<BoardAction>) {
    let id = ed.ticket_id();
    let current = ed.detail.ticket.label_ids.clone();
    let without = |label: i64| current.iter().copied().filter(|l| *l != label).collect::<Vec<_>>();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for label in current.iter().filter_map(|l| data.labels.iter().find(|x| x.id == *l)) {
            label_chip(ui, &label.name, rgb(label.color));
            if ui.small_button("×").on_hover_text(format!("Remove {}", label.name)).clicked() {
                acts.push(BoardAction::SetLabels { ticket: id, labels: without(label.id) });
            }
        }
        ui.menu_button("+ Label", |ui| {
            for label in &data.labels {
                let mut on = current.contains(&label.id);
                if ui.checkbox(&mut on, &label.name).changed() {
                    let labels = if on { [current.clone(), vec![label.id]].concat() } else { without(label.id) };
                    acts.push(BoardAction::SetLabels { ticket: id, labels });
                }
            }
            if !data.labels.is_empty() {
                ui.separator();
            }
            ui.horizontal(|ui| {
                let resp = ui.add(egui::TextEdit::singleline(&mut ed.new_label).hint_text("New label").desired_width(130.0));
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let name = ed.new_label.trim().to_string();
                if (ui.add_enabled(!name.is_empty(), egui::Button::new("Create")).clicked() || enter) && !name.is_empty() {
                    let color = PALETTE[data.labels.len() % PALETTE.len()];
                    acts.push(BoardAction::CreateLabel { name, color, ticket: Some(id) });
                    ed.new_label.clear();
                }
            });
        });
    });
}

fn description(ui: &mut egui::Ui, ed: &mut Editor, acts: &mut Vec<BoardAction>) {
    ui.horizontal(|ui| {
        ui.strong("Description");
        if ed.description.is_none() && ui.small_button("Edit").clicked() {
            ed.description = Some(ed.draft.description.clone());
        }
    });
    let (mut save, mut cancel) = (false, false);
    match ed.description.as_mut() {
        Some(text) => {
            let resp = ui.add(
                egui::TextEdit::multiline(text)
                    .desired_rows(8)
                    .desired_width(f32::INFINITY)
                    .hint_text("Describe the work. Markdown is supported."),
            );
            let ctrl_enter = resp.has_focus() && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                save = ui.button("Save").clicked() || ctrl_enter;
                cancel = ui.button("Cancel").clicked();
                ui.weak("Ctrl+Enter to save");
            });
        }
        None if ed.draft.description.trim().is_empty() => {
            if ui.link("Add a description…").clicked() {
                ed.description = Some(String::new());
            }
        }
        None => {
            CommonMarkViewer::new().show(ui, &mut ed.markdown, &ed.draft.description);
        }
    }
    if save {
        ed.draft.description = ed.description.take().unwrap_or_default();
        ed.save(acts);
    }
    if cancel {
        ed.description = None;
    }
}

fn checklist(ui: &mut egui::Ui, ed: &mut Editor, acts: &mut Vec<BoardAction>) {
    let items = &ed.detail.checklist;
    let done = items.iter().filter(|i| i.done).count();
    ui.horizontal(|ui| {
        ui.strong("Checklist");
        if !items.is_empty() {
            ui.weak(format!("{done}/{}", items.len()));
        }
    });
    if !items.is_empty() {
        ui.add(egui::ProgressBar::new(done as f32 / items.len() as f32).desired_height(6.0));
    }
    for item in items {
        let row = ui.horizontal(|ui| {
            let id = Id::new(("checklist_item", item.id));
            ui.dnd_drag_source(id, ChecklistDrag(item.id), |ui| ui.weak("☰"))
                .response
                .on_hover_cursor(CursorIcon::Grab)
                .on_hover_text("Drag to reorder");
            let mut checked = item.done;
            if ui.checkbox(&mut checked, "").changed() {
                acts.push(BoardAction::UpdateChecklistItem(ChecklistItem { done: checked, ..item.clone() }));
            }
            match ed.editing_item.as_mut().filter(|(id, _)| *id == item.id) {
                Some((_, text)) => {
                    let edit = ui.add(egui::TextEdit::singleline(text).desired_width(ui.available_width() - 30.0));
                    if !edit.has_focus() && !edit.lost_focus() {
                        edit.request_focus();
                    }
                    if edit.lost_focus() {
                        let cancelled = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                        let text = text.trim().to_string();
                        if !cancelled && !text.is_empty() && text != item.text {
                            acts.push(BoardAction::UpdateChecklistItem(ChecklistItem { text, ..item.clone() }));
                        }
                        ed.editing_item = None;
                    }
                }
                None => {
                    let text = if item.done { RichText::new(&item.text).strikethrough().weak() } else { RichText::new(&item.text) };
                    let label = ui.add(egui::Label::new(text).sense(egui::Sense::click()));
                    if label.on_hover_cursor(CursorIcon::Text).on_hover_text("Click to edit").clicked() {
                        ed.editing_item = Some((item.id, item.text.clone()));
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").on_hover_text("Remove item (Undo brings it back)").clicked() {
                    acts.push(BoardAction::DeleteChecklistItem(item.id));
                }
            });
        });
        checklist_drop(ui, &row.response, items, item.id, acts);
    }
    let resp = ui.add(egui::TextEdit::singleline(&mut ed.new_item).hint_text("Add an item, then Enter").desired_width(f32::INFINITY));
    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !ed.new_item.trim().is_empty() {
        acts.push(BoardAction::AddChecklistItem { ticket: ed.ticket_id(), text: ed.new_item.trim().to_string() });
        ed.new_item.clear();
        resp.request_focus();
    }
}

/// Drag payload for reordering checklist items.
struct ChecklistDrag(i64);

/// While an item is dragged over `row`, marks where it would land (above or below the
/// row, by pointer position); on release, emits the move.
fn checklist_drop(
    ui: &egui::Ui,
    row: &egui::Response,
    items: &[ChecklistItem],
    target: i64,
    acts: &mut Vec<BoardAction>,
) {
    let Some(drag) = row.dnd_hover_payload::<ChecklistDrag>() else { return };
    if drag.0 == target {
        return;
    }
    let below = ui.ctx().pointer_interact_pos().is_some_and(|p| p.y > row.rect.center().y);
    let y = if below { row.rect.bottom() } else { row.rect.top() };
    ui.painter().hline(row.rect.x_range(), y, Stroke::new(2.0_f32, ui.visuals().selection.stroke.color));
    if row.dnd_release_payload::<ChecklistDrag>().is_some() {
        // `move_checklist_item` counts positions among the other items.
        let others = items.iter().filter(|i| i.id != drag.0);
        if let Some(pos) = others.into_iter().position(|i| i.id == target) {
            acts.push(BoardAction::MoveChecklistItem { id: drag.0, index: pos + usize::from(below) });
        }
    }
}

fn comments(ui: &mut egui::Ui, ed: &mut Editor, acts: &mut Vec<BoardAction>) {
    ui.strong(format!("Comments ({})", ed.detail.comments.len()));
    for c in &ed.detail.comments {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.weak(ago(c.created_at)).on_hover_text(full_time(c.created_at));
                if c.updated_at != c.created_at {
                    ui.weak("(edited)").on_hover_text(full_time(c.updated_at));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Delete").clicked() {
                        acts.push(BoardAction::Confirm {
                            spec: crate::widgets::ConfirmSpec::danger(
                                "Delete comment",
                                "Delete this comment? This cannot be undone.",
                                "Delete comment",
                            ),
                            then: Box::new(BoardAction::DeleteComment(c.id)),
                        });
                    }
                    if ui.small_button("Edit").clicked() {
                        ed.editing_comment = Some((c.id, c.body.clone()));
                    }
                });
            });
            match ed.editing_comment.as_mut().filter(|(id, _)| *id == c.id) {
                Some((_, text)) => {
                    ui.add(egui::TextEdit::multiline(text).desired_rows(3).desired_width(f32::INFINITY));
                    let (save, cancel) = ui.horizontal(|ui| (ui.button("Save").clicked(), ui.button("Cancel").clicked())).inner;
                    if save && !text.trim().is_empty() {
                        acts.push(BoardAction::UpdateComment { id: c.id, body: text.trim().to_string() });
                    }
                    if save || cancel {
                        ed.editing_comment = None;
                    }
                }
                None => {
                    CommonMarkViewer::new().show(ui, &mut ed.markdown, &c.body);
                }
            }
        });
    }
    let resp = ui.add(
        egui::TextEdit::multiline(&mut ed.new_comment)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .hint_text("Write a comment (Markdown, Ctrl+Enter to post)"),
    );
    let ctrl_enter = resp.has_focus() && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter));
    let ready = !ed.new_comment.trim().is_empty();
    if (ui.add_enabled(ready, egui::Button::new("Comment")).clicked() || ctrl_enter) && ready {
        acts.push(BoardAction::AddComment { ticket: ed.ticket_id(), body: ed.new_comment.trim().to_string() });
        ed.new_comment.clear();
    }
}

/// Linked branches and commits (click to open in the repository view), and the
/// "Create branch" form.
fn development(ui: &mut egui::Ui, ed: &mut Editor, repos: &[PathBuf], acts: &mut Vec<BoardAction>) {
    if ed.detail.links.is_empty() && repos.is_empty() {
        return;
    }
    ui.horizontal(|ui| {
        ui.strong("Development");
        if ed.branch.is_none() && !repos.is_empty() && ui.small_button("🔀 Create branch…").clicked() {
            ed.branch = Some((0, branch_name(&ed.detail.ticket)));
        }
    });
    let (mut create, mut cancel) = (false, false);
    if let Some((repo, name)) = ed.branch.as_mut() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            if repos.len() > 1 {
                egui::ComboBox::from_id_salt("branch_repo")
                    .selected_text(repo_name(&repos[(*repo).min(repos.len() - 1)]))
                    .show_ui(ui, |ui| {
                        for (i, r) in repos.iter().enumerate() {
                            ui.selectable_value(repo, i, repo_name(r));
                        }
                    });
            } else {
                ui.weak(format!("In {}", repo_name(&repos[0])));
            }
            ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY).font(TextStyle::Monospace));
            ui.horizontal(|ui| {
                let valid = !name.trim().is_empty() && !name.contains(char::is_whitespace);
                create = ui.add_enabled(valid, egui::Button::new("Create and check out")).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
    }
    if create {
        if let Some((repo, name)) = ed.branch.take() {
            let repo = repos[repo.min(repos.len() - 1)].clone();
            acts.push(BoardAction::CreateBranch { ticket: ed.ticket_id(), repo, name: name.trim().to_string() });
        }
    }
    if cancel {
        ed.branch = None;
    }

    for link in &ed.detail.links {
        ui.horizontal(|ui| {
            let icon = match link.kind {
                LinkKind::Branch => "🔀",
                LinkKind::Commit => "●",
            };
            ui.weak(icon).on_hover_text(link.kind.label());
            let shown = match link.kind {
                LinkKind::Commit => link.target.chars().take(8).collect(),
                LinkKind::Branch => link.target.clone(),
            };
            let open = ui.link(RichText::new(shown).monospace()).on_hover_text("Open in the repository view");
            if open.clicked() {
                acts.push(BoardAction::OpenRef { repo: link.repo.clone(), kind: link.kind, target: link.target.clone() });
            }
            ui.weak(format!("in {}", repo_name(&link.repo)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let hint = "Unlink. Sync git links it again while its name or message mentions this ticket's key.";
                if ui.small_button("×").on_hover_text(hint).clicked() {
                    acts.push(BoardAction::RemoveLink(link.id));
                }
            });
        });
    }
    ui.add_space(12.0);
}

fn activity(ui: &mut egui::Ui, ed: &Editor) {
    egui::CollapsingHeader::new(RichText::new(format!("Activity ({})", ed.detail.activity.len())).strong())
        .id_salt(("activity", ed.ticket_id()))
        .show(ui, |ui| {
            if ed.detail.activity.is_empty() {
                crate::widgets::empty_hint(ui, "No changes recorded yet.");
            }
            for a in &ed.detail.activity {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&a.detail);
                    ui.weak(ago(a.at)).on_hover_text(full_time(a.at));
                });
            }
        });
}

// ---------------------------------------------------------------- helpers

fn format_estimate(estimate: Option<f64>) -> String {
    estimate.map(|e| e.to_string()).unwrap_or_default()
}

/// `Some(None)` clears the estimate, `Some(Some(x))` sets it, `None` means invalid input.
fn parse_estimate(text: &str) -> Option<Option<f64>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(None);
    }
    text.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0).map(Some)
}

pub(crate) fn ago(ts: i64) -> String {
    let secs = (chrono::Utc::now().timestamp() - ts).max(0);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3_599 => format!("{} min ago", secs / 60),
        3_600..=86_399 => format!("{} h ago", secs / 3_600),
        86_400..=604_799 => format!("{} d ago", secs / 86_400),
        _ => local(ts).map_or_else(String::new, |d| d.format("%Y-%m-%d").to_string()),
    }
}

fn full_time(ts: i64) -> String {
    local(ts).map_or_else(String::new, |d| d.format("%Y-%m-%d %H:%M").to_string())
}

fn local(ts: i64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&Local))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates() {
        assert_eq!(parse_estimate(""), Some(None));
        assert_eq!(parse_estimate(" 3.5 "), Some(Some(3.5)));
        assert_eq!(parse_estimate("-1"), None);
        assert_eq!(parse_estimate("abc"), None);
        assert_eq!(format_estimate(Some(2.0)), "2");
    }

    #[test]
    fn editor_knows_what_is_unsaved() {
        let mut db = crate::db::Db::open_in_memory().unwrap();
        let board = db.ensure_board("p", "Demo").unwrap();
        let col = db.load_board(board.id).unwrap().columns[0].id;
        let t = db.create_ticket(col, "Title").unwrap();
        let mut ed = Editor::new(db.ticket_detail(t.id).unwrap());
        assert!(ed.pending_save().is_none() && !ed.unsaved_text());

        // Typed into fields that save on focus loss: saved on switch, not asked about.
        ed.draft.title = "New title".into();
        ed.estimate = "3".into();
        let saved = ed.pending_save().unwrap();
        assert_eq!((saved.title.as_str(), saved.estimate), ("New title", Some(3.0)));
        // An empty title or a bad estimate is not saved.
        ed.draft.title = "  ".into();
        ed.estimate = "lots".into();
        assert!(ed.pending_save().is_none());

        // Text that needs an explicit save is reported.
        ed.new_comment = "half a thought".into();
        assert!(ed.unsaved_text());
        ed.new_comment.clear();
        ed.description = Some(String::new());
        assert!(!ed.unsaved_text(), "opening an empty description editor is not a change");
        ed.description = Some("details".into());
        assert!(ed.unsaved_text());
    }
}
