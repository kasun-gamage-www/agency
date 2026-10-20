//! The list view of a board: a sortable, groupable table of tickets with inline
//! editing and bulk actions on a multi-row selection. Shares `BoardView` (and so the
//! side panel, quick-add and undo) with the kanban view.

use crate::board::{
    kind_color, kind_icon, label_chip, priority_marker, quick_add, rgb, today, BoardAction, BoardView,
};
use crate::theme::palette as pal;
use crate::db::{BoardData, Priority, Ticket, TicketKind};
use crate::filter::Filter;
use crate::ticket_panel::ago;
use eframe::egui::{self, Color32, RichText, Sense};
use egui_extras::{Column as Col, TableBuilder};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};

const ROW_HEIGHT: f32 = 26.0;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) enum SortBy {
    /// Column order, then position within the column, as on the board.
    Board,
    Key,
    Title,
    Status,
    Priority,
    Assignee,
    Estimate,
    Due,
    Updated,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) enum GroupBy {
    None,
    Status,
    Priority,
    Type,
    Assignee,
}

impl GroupBy {
    const ALL: [GroupBy; 5] = [GroupBy::None, GroupBy::Status, GroupBy::Priority, GroupBy::Type, GroupBy::Assignee];

    fn label(self) -> &'static str {
        match self {
            GroupBy::None => "No grouping",
            GroupBy::Status => "Status",
            GroupBy::Priority => "Priority",
            GroupBy::Type => "Type",
            GroupBy::Assignee => "Assignee",
        }
    }
}

pub(crate) struct ListState {
    sort: SortBy,
    descending: bool,
    group: GroupBy,
    show_archived: bool,
    selected: BTreeSet<i64>,
    collapsed_groups: HashSet<String>,
    editing_title: Option<(i64, String)>,
    focus_title: bool,
}

impl Default for ListState {
    fn default() -> Self {
        Self {
            sort: SortBy::Board,
            descending: false,
            group: GroupBy::Status,
            show_archived: false,
            selected: BTreeSet::new(),
            collapsed_groups: HashSet::new(),
            editing_title: None,
            focus_title: false,
        }
    }
}

/// The list settings worth keeping between sessions.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ListPrefs {
    sort: SortBy,
    descending: bool,
    group: GroupBy,
    show_archived: bool,
}

impl Default for ListPrefs {
    fn default() -> Self {
        ListState::default().prefs()
    }
}

impl ListState {
    pub fn prefs(&self) -> ListPrefs {
        ListPrefs { sort: self.sort, descending: self.descending, group: self.group, show_archived: self.show_archived }
    }

    pub fn set_prefs(&mut self, p: &ListPrefs) {
        (self.sort, self.descending, self.group, self.show_archived) = (p.sort, p.descending, p.group, p.show_archived);
    }
}

enum Row<'a> {
    Group { key: String, label: String, count: usize, color: Option<Color32> },
    Ticket(&'a Ticket),
}

pub(crate) fn empty_state(ui: &mut egui::Ui, title: &str, hint: &str) {
    ui.add_space(48.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(title).heading().weak());
        ui.add_space(4.0);
        ui.weak(hint);
    });
}

/// Ticket ids in the order the list shows them.
pub(crate) fn visible_ids(view: &BoardView) -> Vec<i64> {
    build_rows(&view.data, &view.list, &view.filter)
        .iter()
        .filter_map(|r| if let Row::Ticket(t) = r { Some(t.id) } else { None })
        .collect()
}

pub fn list_ui(ui: &mut egui::Ui, view: &mut BoardView, acts: &mut Vec<BoardAction>) {
    if let Some((column, _)) = view.adding.clone() {
        quick_add(ui, view, column, acts);
        ui.add_space(4.0);
    }
    let open = view.editor.as_ref().map(|e| e.ticket_id());
    let data = &view.data;
    let state = &mut view.list;
    state.selected.retain(|id| data.tickets.iter().any(|t| t.id == *id));

    controls(ui, data, state);
    bulk_bar(ui, data, state, acts);

    let rows = build_rows(data, state, &view.filter);
    let visible: Vec<i64> = rows.iter().filter_map(|r| if let Row::Ticket(t) = r { Some(t.id) } else { None }).collect();
    if !ui.ctx().wants_keyboard_input() && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::A)) {
        state.selected.extend(visible.iter().copied());
    }
    // Status grouping lists every column, so check for tickets (shown or in a collapsed group).
    let any = rows.iter().any(|r| match r {
        Row::Ticket(_) => true,
        Row::Group { count, .. } => *count > 0,
    });
    if !any {
        let (title, hint) = if view.filter.active() {
            ("No matching tickets", "Change the search or filters, or clear them with 🗙 Clear.")
        } else if data.tickets.is_empty() {
            ("No tickets yet", "Press N or click \"New ticket\" to add the first one.")
        } else {
            ("Nothing to show", "Every ticket is archived. Tick \"Show archived\" to see them.")
        };
        empty_state(ui, title, hint);
        return;
    }

    ui.style_mut().interaction.selectable_labels = false;
    TableBuilder::new(ui)
        .id_salt("ticket_list")
        .striped(true)
        .resizable(true)
        .sense(Sense::click())
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Col::exact(22.0))
        .column(Col::initial(72.0))
        .column(Col::exact(22.0))
        .column(Col::remainder().at_least(180.0).clip(true))
        .column(Col::initial(120.0))
        .column(Col::initial(100.0))
        .column(Col::initial(110.0).clip(true))
        .column(Col::initial(56.0))
        .column(Col::initial(96.0))
        .column(Col::initial(150.0).clip(true))
        .column(Col::initial(90.0))
        .header(24.0, |mut header| {
            header.col(|ui| {
                let all = !visible.is_empty() && visible.iter().all(|id| state.selected.contains(id));
                let mut on = all;
                if ui.checkbox(&mut on, "").on_hover_text("Select all (Ctrl+A)").changed() {
                    if on {
                        state.selected.extend(visible.iter().copied());
                    } else {
                        state.selected.clear();
                    }
                }
            });
            for (sort, label) in [
                (Some(SortBy::Key), "Key"),
                (None, ""),
                (Some(SortBy::Title), "Title"),
                (Some(SortBy::Status), "Status"),
                (Some(SortBy::Priority), "Priority"),
                (Some(SortBy::Assignee), "Assignee"),
                (Some(SortBy::Estimate), "Est."),
                (Some(SortBy::Due), "Due"),
                (None, "Labels"),
                (Some(SortBy::Updated), "Updated"),
            ] {
                header.col(|ui| match sort {
                    Some(sort) => sort_header(ui, state, sort, label),
                    None => {
                        ui.strong(label);
                    }
                });
            }
        })
        .body(|body| {
            body.rows(ROW_HEIGHT, rows.len(), |mut row| match &rows[row.index()] {
                Row::Group { key, label, count, color } => {
                    let collapsed = state.collapsed_groups.contains(key);
                    row.col(|ui| {
                        ui.label(if collapsed { "▶" } else { "▼" });
                    });
                    row.col(|_| {});
                    row.col(|_| {});
                    row.col(|ui| {
                        if let Some(color) = color {
                            let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                            ui.painter().circle_filled(dot.center(), 4.0, *color);
                        }
                        ui.strong(label);
                        ui.weak(count.to_string());
                    });
                    if row.response().clicked() && !state.collapsed_groups.remove(key) {
                        state.collapsed_groups.insert(key.clone());
                    }
                }
                Row::Ticket(t) => {
                    let t = *t;
                    row.set_selected(open == Some(t.id) || state.selected.contains(&t.id));
                    ticket_row(&mut row, data, state, t, acts);
                    let resp = row.response();
                    if resp.clicked() {
                        if resp.ctx.input(|i| i.modifiers.command) {
                            toggle(&mut state.selected, t.id);
                        } else {
                            acts.push(if open == Some(t.id) { BoardAction::CloseTicket } else { BoardAction::OpenTicket(t.id) });
                        }
                    }
                }
            });
        });
}

fn ticket_row(
    row: &mut egui_extras::TableRow<'_, '_>,
    data: &BoardData,
    state: &mut ListState,
    t: &Ticket,
    acts: &mut Vec<BoardAction>,
) {
    let column = data.columns.iter().find(|c| c.id == t.column_id);
    let done = column.is_some_and(|c| c.is_done);

    row.col(|ui| {
        let mut on = state.selected.contains(&t.id);
        if ui.checkbox(&mut on, "").changed() {
            toggle(&mut state.selected, t.id);
        }
    });
    row.col(|ui| {
        ui.label(RichText::new(&t.key).monospace().weak());
    });
    row.col(|ui| {
        ui.label(RichText::new(kind_icon(t.kind)).color(kind_color(t.kind))).on_hover_text(t.kind.label());
    });
    row.col(|ui| title_cell(ui, state, t, done, acts));
    row.col(|ui| {
        let name = column.map_or("?", |c| c.name.as_str());
        egui::ComboBox::from_id_salt(("list_status", t.id)).width(108.0).selected_text(name).show_ui(ui, |ui| {
            for c in data.columns.iter().filter(|c| !c.archived) {
                if ui.selectable_label(c.id == t.column_id, &c.name).clicked() && c.id != t.column_id {
                    acts.push(BoardAction::MoveTicket { ticket: t.id, column: c.id, before: None });
                }
            }
        });
    });
    row.col(|ui| {
        let marker = |p: Priority| RichText::new(format!("{} {}", priority_marker(p).0, p.label())).color(priority_marker(p).1);
        egui::ComboBox::from_id_salt(("list_priority", t.id)).width(88.0).selected_text(marker(t.priority)).show_ui(ui, |ui| {
            for &p in Priority::ALL {
                if ui.selectable_label(p == t.priority, marker(p)).clicked() && p != t.priority {
                    acts.push(BoardAction::UpdateTicket(Ticket { priority: p, ..t.clone() }));
                }
            }
        });
    });
    row.col(|ui| {
        if t.assignee.is_empty() {
            ui.weak("—");
        } else {
            ui.label(&t.assignee);
        }
    });
    row.col(|ui| {
        match t.estimate {
            Some(e) => ui.label(e.to_string()),
            None => ui.weak("—"),
        };
    });
    row.col(|ui| match &t.due_date {
        Some(due) if !done && due.as_str() < today().as_str() => {
            ui.label(RichText::new(due).color(pal().red)).on_hover_text("Overdue");
        }
        Some(due) => {
            ui.label(due);
        }
        None => {
            ui.weak("—");
        }
    });
    row.col(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        for label in t.label_ids.iter().filter_map(|id| data.labels.iter().find(|l| l.id == *id)) {
            label_chip(ui, &label.name, rgb(label.color));
        }
    });
    row.col(|ui| {
        ui.weak(ago(t.updated_at));
    });
}

/// The title, or a text box after a double-click. Enter or clicking away saves; Escape cancels.
fn title_cell(ui: &mut egui::Ui, state: &mut ListState, t: &Ticket, done: bool, acts: &mut Vec<BoardAction>) {
    if let Some((_, text)) = state.editing_title.as_mut().filter(|(id, _)| *id == t.id) {
        let resp = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY));
        if std::mem::take(&mut state.focus_title) {
            resp.request_focus();
        }
        if resp.lost_focus() {
            let title = text.trim();
            if !ui.input(|i| i.key_pressed(egui::Key::Escape)) && !title.is_empty() && title != t.title {
                acts.push(BoardAction::UpdateTicket(Ticket { title: title.to_string(), ..t.clone() }));
            }
            state.editing_title = None;
        }
        return;
    }
    let mut text = RichText::new(&t.title);
    if done || t.archived {
        text = text.weak();
    }
    if t.archived {
        text = text.italics();
    }
    let resp = ui.add(egui::Label::new(text).truncate().sense(Sense::click()));
    if resp.double_clicked() {
        state.editing_title = Some((t.id, t.title.clone()));
        state.focus_title = true;
    }
    resp.on_hover_text("Double-click to rename");
}

fn sort_header(ui: &mut egui::Ui, state: &mut ListState, sort: SortBy, label: &str) {
    let arrow = match (state.sort == sort, state.descending) {
        (true, false) => " ⏶",
        (true, true) => " ⏷",
        _ => "",
    };
    let button = egui::Button::new(RichText::new(format!("{label}{arrow}")).strong()).frame(false);
    if ui.add(button).on_hover_text("Sort").clicked() {
        if state.sort == sort {
            state.descending = !state.descending;
        } else {
            state.sort = sort;
            state.descending = false;
        }
    }
}

fn controls(ui: &mut egui::Ui, data: &BoardData, state: &mut ListState) {
    ui.horizontal(|ui| {
        ui.weak("Group by");
        egui::ComboBox::from_id_salt("list_group").selected_text(state.group.label()).show_ui(ui, |ui| {
            for g in GroupBy::ALL {
                ui.selectable_value(&mut state.group, g, g.label());
            }
        });
        if state.sort != SortBy::Board && ui.button("Board order").on_hover_text("Clear sorting").clicked() {
            state.sort = SortBy::Board;
            state.descending = false;
        }
        let archived = data.tickets.iter().filter(|t| hidden(data, t)).count();
        if archived > 0 {
            ui.checkbox(&mut state.show_archived, format!("Show archived ({archived})"));
        }
    });
}

/// Actions for the checked rows, applied as one undoable batch.
fn bulk_bar(ui: &mut egui::Ui, data: &BoardData, state: &mut ListState, acts: &mut Vec<BoardAction>) {
    if state.selected.is_empty() {
        return;
    }
    let tickets: Vec<&Ticket> = data.tickets.iter().filter(|t| state.selected.contains(&t.id)).collect();
    let n = tickets.len();
    let batch = |f: &dyn Fn(&Ticket) -> Option<BoardAction>| {
        BoardAction::Batch(tickets.iter().filter_map(|t| f(t)).collect())
    };
    // Set by whichever control is used; menus can't push directly while atch borrows.
    let mut chosen: Option<BoardAction> = None;

    ui.horizontal_wrapped(|ui| {
        ui.strong(format!("{n} selected"));
        ui.menu_button("Move to", |ui| {
            for c in data.columns.iter().filter(|c| !c.archived) {
                if ui.button(&c.name).clicked() {
                    let action = batch(&|t| {
                        (t.column_id != c.id).then_some(BoardAction::MoveTicket { ticket: t.id, column: c.id, before: None })
                    });
                    { chosen = Some(action); ui.close_menu(); }
                }
            }
        });
        ui.menu_button("Priority", |ui| {
            for &p in Priority::ALL {
                if ui.button(p.label()).clicked() {
                    { chosen = Some(batch(&|t| (t.priority != p).then(|| BoardAction::UpdateTicket(Ticket { priority: p, ..t.clone() })))); ui.close_menu(); }
                }
            }
        });
        ui.menu_button("Type", |ui| {
            for &k in TicketKind::ALL {
                if ui.button(format!("{} {}", kind_icon(k), k.label())).clicked() {
                    { chosen = Some(batch(&|t| (t.kind != k).then(|| BoardAction::UpdateTicket(Ticket { kind: k, ..t.clone() })))); ui.close_menu(); }
                }
            }
        });
        if !data.labels.is_empty() {
            ui.menu_button("Add label", |ui| {
                for l in &data.labels {
                    if ui.button(&l.name).clicked() {
                        let action = batch(&|t| {
                            (!t.label_ids.contains(&l.id)).then(|| BoardAction::SetLabels {
                                ticket: t.id,
                                labels: [t.label_ids.clone(), vec![l.id]].concat(),
                            })
                        });
                        { chosen = Some(action); ui.close_menu(); }
                    }
                }
            });
            ui.menu_button("Remove label", |ui| {
                for l in &data.labels {
                    if ui.button(&l.name).clicked() {
                        let action = batch(&|t| {
                            t.label_ids.contains(&l.id).then(|| BoardAction::SetLabels {
                                ticket: t.id,
                                labels: t.label_ids.iter().copied().filter(|x| *x != l.id).collect(),
                            })
                        });
                        { chosen = Some(action); ui.close_menu(); }
                    }
                }
            });
        }
        if tickets.iter().any(|t| !t.archived) && ui.button("Archive").clicked() {
            chosen = Some(batch(&|t| (!t.archived).then(|| BoardAction::UpdateTicket(Ticket { archived: true, ..t.clone() }))));
        }
        if tickets.iter().any(|t| t.archived) && ui.button("Restore").clicked() {
            chosen = Some(batch(&|t| t.archived.then(|| BoardAction::UpdateTicket(Ticket { archived: false, ..t.clone() }))));
        }
        if ui.button(RichText::new("Delete…").color(pal().red)).clicked() {
            chosen = Some(BoardAction::Confirm {
                spec: crate::widgets::ConfirmSpec::danger(
                    "Delete tickets",
                    format!("Delete {n} ticket(s) with their checklists and comments?\nYou can bring them back with Undo."),
                    format!("Delete {n} ticket(s)"),
                ),
                then: Box::new(batch(&|t| Some(BoardAction::DeleteTicket(t.id)))),
            });
        }
        if ui.button("Clear selection").clicked() {
            state.selected.clear();
        }
    });
    acts.extend(chosen);
    ui.add_space(4.0);
}

// ---------------------------------------------------------------- rows

fn build_rows<'a>(data: &'a BoardData, state: &ListState, filter: &Filter) -> Vec<Row<'a>> {
    let mut tickets: Vec<&Ticket> = data.tickets.iter().filter(|t| (state.show_archived || !hidden(data, t)) && filter.matches(data, t))
        .collect();
    tickets.sort_by(|a, b| {
        let order = compare(data, state.sort, a, b);
        if state.descending { order.reverse() } else { order }
    });
    if state.group == GroupBy::None {
        return tickets.into_iter().map(Row::Ticket).collect();
    }

    // (sort key, group key, label, colour), in display order.
    let mut groups: Vec<(i64, String, String, Option<Color32>)> = match state.group {
        GroupBy::Status => data
            .columns
            .iter()
            .filter(|c| state.show_archived || !c.archived)
            .enumerate()
            .map(|(i, c)| {
                let label = if c.archived { format!("{} (archived)", c.name) } else { c.name.clone() };
                (i as i64, format!("s{}", c.id), label, Some(rgb(c.color)))
            })
            .collect(),
        GroupBy::Priority => Priority::ALL
            .iter()
            .rev()
            .enumerate()
            .map(|(i, p)| (i as i64, format!("p{}", p.as_str()), p.label().to_string(), Some(priority_marker(*p).1)))
            .collect(),
        GroupBy::Type => TicketKind::ALL
            .iter()
            .enumerate()
            .map(|(i, k)| (i as i64, format!("k{}", k.as_str()), format!("{} {}", kind_icon(*k), k.label()), None))
            .collect(),
        GroupBy::Assignee => {
            let mut names: Vec<&str> = tickets.iter().map(|t| t.assignee.as_str()).filter(|a| !a.is_empty()).collect();
            names.sort_by_key(|a| a.to_lowercase());
            names.dedup();
            let mut groups: Vec<_> =
                names.into_iter().enumerate().map(|(i, a)| (i as i64, format!("a{a}"), a.to_string(), None)).collect();
            groups.push((i64::MAX, "a".into(), "Unassigned".into(), None));
            groups
        }
        GroupBy::None => unreachable!(),
    };
    groups.sort_by_key(|g| g.0);

    let mut rows = Vec::new();
    for (_, key, label, color) in groups {
        let members: Vec<&Ticket> = tickets.iter().copied().filter(|t| group_key(state.group, t) == key).collect();
        // Every status column is listed so empty ones stay visible; other groupings hide empty groups.
        if members.is_empty() && state.group != GroupBy::Status {
            continue;
        }
        let collapsed = state.collapsed_groups.contains(&key);
        rows.push(Row::Group { key, label, count: members.len(), color });
        if !collapsed {
            rows.extend(members.into_iter().map(Row::Ticket));
        }
    }
    rows
}

fn group_key(group: GroupBy, t: &Ticket) -> String {
    match group {
        GroupBy::Status => format!("s{}", t.column_id),
        GroupBy::Priority => format!("p{}", t.priority.as_str()),
        GroupBy::Type => format!("k{}", t.kind.as_str()),
        GroupBy::Assignee => format!("a{}", t.assignee),
        GroupBy::None => String::new(),
    }
}

fn compare(data: &BoardData, sort: SortBy, a: &Ticket, b: &Ticket) -> Ordering {
    let column_index = |t: &Ticket| data.columns.iter().position(|c| c.id == t.column_id).unwrap_or(usize::MAX);
    let priority_index = |t: &Ticket| Priority::ALL.iter().position(|p| *p == t.priority);
    let board = || column_index(a).cmp(&column_index(b)).then(a.rank.total_cmp(&b.rank));
    let order = match sort {
        SortBy::Board | SortBy::Status => board(),
        SortBy::Key => a.number.cmp(&b.number),
        SortBy::Title => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
        SortBy::Priority => priority_index(a).cmp(&priority_index(b)),
        // Empty values sort last.
        SortBy::Assignee => (a.assignee.is_empty(), a.assignee.to_lowercase())
            .cmp(&(b.assignee.is_empty(), b.assignee.to_lowercase())),
        SortBy::Estimate => match (a.estimate, b.estimate) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (x, y) => y.is_some().cmp(&x.is_some()),
        },
        SortBy::Due => (a.due_date.is_none(), &a.due_date).cmp(&(b.due_date.is_none(), &b.due_date)),
        SortBy::Updated => a.updated_at.cmp(&b.updated_at),
    };
    order.then(a.number.cmp(&b.number))
}

/// Archived tickets, and every ticket in an archived column.
fn hidden(data: &BoardData, t: &Ticket) -> bool {
    t.archived || !data.columns.iter().any(|c| c.id == t.column_id && !c.archived)
}

fn toggle(set: &mut BTreeSet<i64>, id: i64) {
    if !set.remove(&id) {
        set.insert(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn sample() -> (Db, BoardData) {
        let mut db = Db::open_in_memory().unwrap();
        let board = db.ensure_board("p", "Demo").unwrap();
        let cols = db.load_board(board.id).unwrap().columns;
        for (col, title, priority, assignee) in [
            (1, "b-doing", Priority::High, "zoe"),
            (0, "a-todo", Priority::Low, ""),
            (0, "c-todo", Priority::Urgent, "amy"),
        ] {
            let mut t = db.create_ticket(cols[col].id, title).unwrap();
            t.priority = priority;
            t.assignee = assignee.into();
            db.update_ticket(&t).unwrap();
        }
        let data = db.load_board(board.id).unwrap();
        (db, data)
    }

    fn shape(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                Row::Group { label, count, .. } => format!("[{label} {count}]"),
                Row::Ticket(t) => t.title.clone(),
            })
            .collect()
    }

    #[test]
    fn groups_by_status_in_board_order_including_empty_columns() {
        let (_db, data) = sample();
        let rows = build_rows(&data, &ListState::default(), &Filter::default());
        assert_eq!(
            shape(&rows),
            ["[To Do 2]", "a-todo", "c-todo", "[In Progress 1]", "b-doing", "[Review 0]", "[Done 0]"]
        );
    }

    #[test]
    fn archived_columns_hide_their_tickets_unless_shown() {
        let (mut db, mut data) = sample();
        let mut doing = data.columns[1].clone();
        doing.archived = true;
        db.update_column(&doing).unwrap();
        data = db.load_board(data.board.id).unwrap();

        let mut state = ListState::default();
        assert_eq!(shape(&build_rows(&data, &state, &Filter::default())), ["[To Do 2]", "a-todo", "c-todo", "[Review 0]", "[Done 0]"]);
        state.show_archived = true;
        assert!(shape(&build_rows(&data, &state, &Filter::default())).contains(&"[In Progress (archived) 1]".to_string()));
    }

    #[test]
    fn sorting_grouping_and_collapsing() {
        let (_db, data) = sample();
        let mut state = ListState { group: GroupBy::None, sort: SortBy::Priority, descending: true, ..Default::default() };
        assert_eq!(shape(&build_rows(&data, &state, &Filter::default())), ["c-todo", "b-doing", "a-todo"]);

        state.sort = SortBy::Assignee;
        state.descending = false;
        assert_eq!(shape(&build_rows(&data, &state, &Filter::default())), ["c-todo", "b-doing", "a-todo"]);

        state.group = GroupBy::Assignee;
        state.collapsed_groups.insert("azoe".into());
        assert_eq!(shape(&build_rows(&data, &state, &Filter::default())), ["[amy 1]", "c-todo", "[zoe 1]", "[Unassigned 1]", "a-todo"]);
    }
}
