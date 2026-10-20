//! The project board: kanban columns of ticket cards with drag and drop. Like the rest
//! of the UI, rendering never writes to the database; it emits `BoardAction`s, which the
//! app applies through `BoardView::apply` after the frame.

use crate::columns::{self, ColumnsUi};
use crate::db::{
    self, BoardData, ChecklistItem, Column, Db, Label, LinkKind, Priority, Ticket, TicketDetail, TicketKind,
};
use crate::filter::{self, Filter, FilterPrefs};
use crate::theme::palette as pal;
use crate::widgets::{self, ConfirmSpec};
use crate::store::Project;
use crate::ticket_list::{self, ListPrefs, ListState};
use crate::ticket_panel::{self, Editor};
use serde::{Deserialize, Serialize};
use eframe::egui::{
    self, emath::TSTransform, Color32, CornerRadius, CursorIcon, Id, LayerId, Margin, Order, Rect,
    RichText, Sense, Stroke, UiBuilder,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const COLUMN_WIDTH: f32 = 272.0;
const COLLAPSED_WIDTH: f32 = 40.0;
const CARD_GAP: f32 = 6.0;
const UNDO_LIMIT: usize = 50;

#[derive(Clone, Debug)]
pub enum BoardAction {
    CreateTicket { column: i64, title: String },
    /// Places the ticket in `column` just above `before`, or at the bottom when `None`.
    MoveTicket { ticket: i64, column: i64, before: Option<i64> },
    /// Places the column just left of `before`, or at the right end when `None`.
    MoveColumn { column: i64, before: Option<i64> },
    CreateColumn { name: String, color: u32 },
    /// Saves name, colour, WIP limit, done flag and archived flag.
    UpdateColumn(Column),
    /// Deletes a column, first moving its tickets to `move_to`.
    DeleteColumn { column: i64, move_to: Option<i64> },
    SetKeyPrefix(String),
    /// Runs a full-text search; an empty query clears it.
    Search(String),
    UpdateLabel(Label),
    DeleteLabel(i64),
    // Handled by the app, which owns the project's repositories and runs git:
    /// Scan the project's repositories for branches and commits that mention ticket keys.
    ScanGit,
    /// Create and check out a branch for the ticket, and link it.
    CreateBranch { ticket: i64, repo: PathBuf, name: String },
    /// Show a linked branch or commit in its repository.
    OpenRef { repo: PathBuf, kind: LinkKind, target: String },
    /// Saves the editable fields (title, description, type, priority, assignee,
    /// estimate, due date, archived).
    UpdateTicket(Ticket),
    DeleteTicket(i64),
    SetLabels { ticket: i64, labels: Vec<i64> },
    /// Creates a board label, optionally adding it to `ticket`.
    CreateLabel { name: String, color: u32, ticket: Option<i64> },
    AddChecklistItem { ticket: i64, text: String },
    UpdateChecklistItem(ChecklistItem),
    DeleteChecklistItem(i64),
    /// Places the item at `index` among the ticket's other checklist items.
    MoveChecklistItem { id: i64, index: usize },
    RemoveLink(i64),
    AddComment { ticket: i64, body: String },
    UpdateComment { id: i64, body: String },
    DeleteComment(i64),
    OpenTicket(i64),
    CloseTicket,
    /// Several changes applied together and undone as one step (bulk edits).
    Batch(Vec<BoardAction>),
    Undo,
    Reload,
    /// Opens a ticket (or closes the panel) even though the open one has unsaved text;
    /// the app sends it after the user agrees to discard.
    OpenTicketDiscarding(Option<i64>),
    /// Ask the user before applying `then`.
    Confirm { spec: ConfirmSpec, then: Box<BoardAction> },
}

/// How to reverse one change to a ticket. Comment edits and checklist edits other than a
/// removal are not undoable.
enum Undo {
    Created { ticket: i64, key: String },
    Moved { ticket: i64, key: String, column: i64, before: Option<i64> },
    Updated { previous: Ticket },
    Labels { ticket: i64, key: String, labels: Vec<i64> },
    Deleted(Box<TicketDetail>),
    ChecklistRemoved { key: String, item: ChecklistItem },
    /// Reverted last-first.
    Batch(Vec<Undo>),
}

impl Undo {
    fn describe(&self) -> String {
        match self {
            Undo::Batch(items) => format!("bulk change to {} tickets", items.len()),
            Undo::Created { key, .. } => format!("creating {key}"),
            Undo::Moved { key, .. } => format!("moving {key}"),
            Undo::Updated { previous } => format!("editing {}", previous.key),
            Undo::Labels { key, .. } => format!("label change on {key}"),
            Undo::Deleted(d) => format!("deleting {}", d.ticket.key),
            Undo::ChecklistRemoved { key, item } => format!("removing \"{}\" from {key}", item.text),
        }
    }
}

/// A branch or commit found in one of the project's repositories. `text` (the branch
/// name or commit subject) is searched for ticket keys.
pub struct GitRef {
    pub repo: PathBuf,
    pub kind: LinkKind,
    pub target: String,
    pub text: String,
}

/// Drag payloads; kept distinct so a card can't be dropped between columns and vice versa.
struct TicketDrag(i64);
struct ColumnDrag(i64);

#[derive(Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub(crate) enum ViewMode {
    #[default]
    Board,
    List,
}

/// How a board is viewed, remembered per project between sessions.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewPrefs {
    mode: ViewMode,
    collapsed: Vec<i64>,
    list: ListPrefs,
    filter: FilterPrefs,
}

pub struct BoardView {
    pub project_id: String,
    pub(crate) data: BoardData,
    /// Column with an open quick-add box, and the text typed so far.
    pub(crate) adding: Option<(i64, String)>,
    collapsed: HashSet<i64>,
    /// The ticket open in the side panel.
    pub(crate) editor: Option<Editor>,
    undo: Vec<Undo>,
    mode: ViewMode,
    pub(crate) list: ListState,
    columns_ui: ColumnsUi,
    pub(crate) filter: Filter,
    /// The project's repositories, offered when creating a branch for a ticket.
    pub repos: Vec<PathBuf>,
    /// True while a git sync started from the toolbar is running.
    pub syncing: bool,
    /// Messages for the app to show as toasts, such as "Archived AD-12"; 	rue marks undoable ones.
    pub feedback: Vec<(String, bool)>,
    show_shortcuts: bool,
}

impl BoardView {
    /// Loads the project's board, creating it with default columns on first use.
    #[cfg(test)]
    pub fn open(db: &mut Db, project: &Project) -> db::Result<Self> {
        Ok(Self::from_data(project, Self::read(db, project)?))
    }

    /// Reads the project's board, creating it on first use; safe to run on a worker thread
    /// with its own connection.
    pub fn read(db: &mut Db, project: &Project) -> db::Result<BoardData> {
        let board = db.ensure_board(&project.id, &project.name)?;
        db.load_board(board.id)
    }

    pub fn from_data(project: &Project, data: BoardData) -> Self {
        Self {
            project_id: project.id.clone(),
            data,
            adding: None,
            collapsed: HashSet::new(),
            editor: None,
            undo: Vec::new(),
            mode: ViewMode::Board,
            list: ListState::default(),
            columns_ui: ColumnsUi::default(),
            filter: Filter::default(),
            repos: project.repos.clone(),
            syncing: false,
            feedback: Vec::new(),
            show_shortcuts: false,
        }
    }

    pub fn prefs(&self) -> ViewPrefs {
        let mut collapsed: Vec<i64> = self.collapsed.iter().copied().collect();
        collapsed.sort_unstable();
        ViewPrefs { mode: self.mode, collapsed, list: self.list.prefs(), filter: self.filter.prefs() }
    }

    /// Ids of columns deleted since the prefs were saved are simply never matched.
    pub fn set_prefs(&mut self, prefs: &ViewPrefs) {
        self.mode = prefs.mode;
        self.collapsed = prefs.collapsed.iter().copied().collect();
        self.list.set_prefs(&prefs.list);
        self.filter.set_prefs(&prefs.filter);
    }

    /// Re-reads the board and the open ticket, closing the panel if the ticket is gone.
    pub fn reload(&mut self, db: &Db) -> db::Result<()> {
        self.data = db.load_board(self.data.board.id)?;
        self.run_search(db)?;
        if let Some(editor) = self.editor.as_mut() {
            if self.data.tickets.iter().any(|t| t.id == editor.ticket_id()) {
                editor.refresh(db.ticket_detail(editor.ticket_id())?);
            } else {
                self.editor = None;
            }
        }
        Ok(())
    }

    /// Writes the action to the database, records how to undo it, and reloads.
    /// `Confirm` is the app's job and is ignored here.
    pub fn apply(&mut self, db: &mut Db, action: BoardAction) -> db::Result<()> {
        // A search changes nothing stored, so it only needs the new hits, not a full reload.
        if let BoardAction::Search(query) = action {
            self.filter.query = query;
            return self.run_search(db);
        }
        let result = self.apply_one(db, action);
        if self.undo.len() > UNDO_LIMIT {
            self.undo.drain(..self.undo.len() - UNDO_LIMIT);
        }
        // Reload even after a failure, which may have left part of a batch applied.
        self.reload(db).and(result)
    }

    fn apply_one(&mut self, db: &mut Db, action: BoardAction) -> db::Result<()> {
        match action {
            BoardAction::Batch(actions) => {
                let mark = self.undo.len();
                let mut result = Ok(());
                for action in actions {
                    // Each step works from fresh data, since earlier steps move tickets.
                    result = self.apply_one(db, action).and_then(|_| self.reload(db));
                    if result.is_err() {
                        break;
                    }
                }
                let steps = self.undo.split_off(mark);
                if !steps.is_empty() {
                    self.undo.push(Undo::Batch(steps));
                }
                return result;
            }
            BoardAction::CreateTicket { column, title } => {
                let t = db.create_ticket(column, &title)?;
                self.push_undo(Undo::Created { ticket: t.id, key: t.key });
            }
            BoardAction::MoveTicket { ticket, column, before } => {
                if let Some(t) = self.ticket(ticket) {
                    let undo = Undo::Moved {
                        ticket,
                        key: t.key.clone(),
                        column: t.column_id,
                        before: self.next_in_column(t),
                    };
                    db.move_ticket(ticket, column, self.index_before(column, ticket, before))?;
                    self.push_undo(undo);
                }
            }
            BoardAction::MoveColumn { column, before } => {
                let index = self
                    .data
                    .columns
                    .iter()
                    .filter(|c| c.id != column)
                    .position(|c| Some(c.id) == before)
                    .unwrap_or(usize::MAX);
                db.move_column(column, index)?;
            }
            BoardAction::CreateColumn { name, color } => {
                db.create_column(self.data.board.id, &name, color)?;
            }
            BoardAction::UpdateColumn(column) => db.update_column(&column)?,
            BoardAction::DeleteColumn { column, move_to } => {
                db.delete_column(column, move_to)?;
                self.collapsed.remove(&column);
            }
            BoardAction::SetKeyPrefix(prefix) => db.set_key_prefix(self.data.board.id, &prefix)?,
            // `reload` (run after every action) refreshes the hits.
            BoardAction::Search(query) => self.filter.query = query,
            BoardAction::UpdateLabel(label) => db.update_label(&label)?,
            BoardAction::DeleteLabel(id) => db.delete_label(id)?,
            BoardAction::ScanGit | BoardAction::CreateBranch { .. } | BoardAction::OpenRef { .. } => {}
            BoardAction::UpdateTicket(ticket) => {
                if let Some(previous) = self.ticket(ticket.id).cloned() {
                    if !db::describe_changes(&previous, &ticket).is_empty() {
                        db.update_ticket(&ticket)?;
                        if ticket.archived != previous.archived {
                            let verb = if ticket.archived { "Archived" } else { "Restored" };
                            self.feedback.push((format!("{verb} {}", ticket.key), true));
                        }
                        self.push_undo(Undo::Updated { previous });
                    }
                }
            }
            BoardAction::DeleteTicket(id) => {
                let snapshot = db.ticket_detail(id)?;
                db.delete_ticket(id)?;
                self.push_undo(Undo::Deleted(Box::new(snapshot)));
            }
            BoardAction::SetLabels { ticket, labels } => {
                if let Some(t) = self.ticket(ticket) {
                    let undo = Undo::Labels { ticket, key: t.key.clone(), labels: t.label_ids.clone() };
                    db.set_ticket_labels(ticket, &labels)?;
                    self.push_undo(undo);
                }
            }
            BoardAction::CreateLabel { name, color, ticket } => {
                let label = db.create_label(self.data.board.id, &name, color)?;
                if let Some(t) = ticket.and_then(|id| self.ticket(id)) {
                    let mut labels = t.label_ids.clone();
                    labels.push(label.id);
                    db.set_ticket_labels(t.id, &labels)?;
                }
            }
            BoardAction::AddChecklistItem { ticket, text } => {
                db.add_checklist_item(ticket, &text)?;
            }
            BoardAction::UpdateChecklistItem(item) => db.update_checklist_item(&item)?,
            BoardAction::DeleteChecklistItem(id) => {
                let item = db.checklist_item(id)?;
                let key = self.ticket(item.ticket_id).map(|t| t.key.clone()).unwrap_or_default();
                db.delete_checklist_item(id)?;
                self.feedback.push((format!("Removed \"{}\"", item.text), true));
                self.push_undo(Undo::ChecklistRemoved { key, item });
            }
            BoardAction::MoveChecklistItem { id, index } => db.move_checklist_item(id, index)?,
            BoardAction::RemoveLink(id) => db.remove_link(id)?,
            BoardAction::AddComment { ticket, body } => {
                db.add_comment(ticket, &body)?;
            }
            BoardAction::UpdateComment { id, body } => db.update_comment(id, &body)?,
            BoardAction::DeleteComment(id) => db.delete_comment(id)?,
            BoardAction::OpenTicket(id) => self.editor = Some(Editor::new(db.ticket_detail(id)?)),
            BoardAction::CloseTicket | BoardAction::OpenTicketDiscarding(None) => self.editor = None,
            BoardAction::OpenTicketDiscarding(Some(id)) => self.editor = Some(Editor::new(db.ticket_detail(id)?)),
            BoardAction::Undo => {
                if let Some(undo) = self.undo.pop() {
                    self.revert(db, undo)?;
                }
            }
            BoardAction::Reload | BoardAction::Confirm { .. } => {}
        }
        Ok(())
    }

    fn revert(&mut self, db: &mut Db, undo: Undo) -> db::Result<()> {
        match undo {
            Undo::Batch(steps) => {
                for step in steps.into_iter().rev() {
                    self.revert(db, step)?;
                    self.reload(db)?;
                }
                Ok(())
            }
            Undo::Created { ticket, .. } => db.delete_ticket(ticket),
            Undo::Moved { ticket, column, before, .. } => {
                db.move_ticket(ticket, column, self.index_before(column, ticket, before))
            }
            Undo::Updated { previous } => db.update_ticket(&previous),
            Undo::Labels { ticket, labels, .. } => db.set_ticket_labels(ticket, &labels),
            Undo::Deleted(snapshot) => db.restore_ticket(&snapshot),
            Undo::ChecklistRemoved { item, .. } => db.restore_checklist_item(&item).map(|_| ()),
        }
    }

    /// What Undo would reverse next, e.g. "moving AD-3".
    pub fn undo_label(&self) -> Option<String> {
        self.undo.last().map(Undo::describe)
    }

    /// Trimmed to `UNDO_LIMIT` by `apply`, so a batch can't lose its own earlier steps.
    fn push_undo(&mut self, undo: Undo) {
        self.undo.push(undo);
    }

    fn run_search(&mut self, db: &Db) -> db::Result<()> {
        self.filter.hits = if self.filter.query.trim().is_empty() {
            None
        } else {
            Some(db.search(self.data.board.id, &self.filter.query)?.into_iter().collect())
        };
        Ok(())
    }

    /// Links each ticket to the branches and commits whose text mentions its key.
    /// Returns how many new links were made.
    pub fn link_git_refs(&mut self, db: &mut Db, refs: &[GitRef]) -> db::Result<usize> {
        let mut added = 0;
        for r in refs {
            for number in ticket_numbers(&r.text, &self.data.board.key_prefix) {
                if let Some(t) = self.data.tickets.iter().find(|t| t.number == number) {
                    added += usize::from(db.add_link(t.id, &r.repo, r.kind, &r.target)?);
                }
            }
        }
        if added > 0 {
            self.reload(db)?;
        }
        Ok(added)
    }

    /// Records a branch just created for a ticket.
    pub fn link_branch(&mut self, db: &mut Db, ticket: i64, repo: &Path, name: &str) -> db::Result<()> {
        db.add_link(ticket, repo, LinkKind::Branch, name)?;
        self.reload(db)
    }

    /// Opens the quick-add box in the first visible column.
    fn start_new_ticket(&mut self) {
        if let Some(first) = self.data.columns.iter().find(|c| !c.archived) {
            self.collapsed.remove(&first.id);
            self.adding = Some((first.id, String::new()));
        }
    }

    /// Tickets as they appear on the board, column by column, skipping any the
    /// filters or collapsed columns hide.
    fn board_order(&self) -> Vec<i64> {
        self.data
            .columns
            .iter()
            .filter(|c| !c.archived && !self.collapsed.contains(&c.id))
            .flat_map(|c| {
                self.data.tickets.iter().filter(move |t| {
                    t.column_id == c.id && !t.archived && self.filter.matches(&self.data, t)
                })
            })
            .map(|t| t.id)
            .collect()
    }

    /// False for archived columns, whose tickets are hidden with them.
    pub(crate) fn column_visible(&self, id: i64) -> bool {
        self.data.columns.iter().any(|c| c.id == id && !c.archived)
    }

    pub(crate) fn ticket(&self, id: i64) -> Option<&Ticket> {
        self.data.tickets.iter().find(|t| t.id == id)
    }

    /// The unarchived ticket directly below `t` in its column, if any.
    fn next_in_column(&self, t: &Ticket) -> Option<i64> {
        self.data
            .tickets
            .iter()
            .filter(|o| o.column_id == t.column_id && !o.archived)
            .skip_while(|o| o.id != t.id)
            .nth(1)
            .map(|o| o.id)
    }

    /// Converts "above ticket `before`" into the index `Db::move_ticket` expects: a
    /// position among the column's unarchived tickets, not counting the moved one.
    /// Working from a neighbour keeps drops correct even when the view hides tickets.
    fn index_before(&self, column: i64, moving: i64, before: Option<i64>) -> usize {
        self.data
            .tickets
            .iter()
            .filter(|t| t.column_id == column && !t.archived && t.id != moving)
            .position(|t| Some(t.id) == before)
            .unwrap_or(usize::MAX)
    }
}

// ---------------------------------------------------------------- rendering

pub fn board_ui(ui: &mut egui::Ui, view: &mut BoardView, acts: &mut Vec<BoardAction>) {
    toolbar(ui, view, acts);
    ui.add_space(4.0);

    shortcuts(ui, view, acts);
    shortcuts_window(ui.ctx(), &mut view.show_shortcuts);

    if let Some(editor) = view.editor.as_mut() {
        egui::SidePanel::right("ticket_panel")
            .resizable(true)
            .default_width(440.0)
            .min_width(320.0)
            .show_inside(ui, |ui| ticket_panel::panel_ui(ui, editor, &view.data, &view.repos, acts));
    }
    columns::windows(ui.ctx(), &mut view.columns_ui, &view.data, acts);

    if view.mode == ViewMode::List {
        ticket_list::list_ui(ui, view, acts);
        return;
    }

    let columns: Vec<Column> = view.data.columns.iter().filter(|c| !c.archived).cloned().collect();
    let mut column_rects: Vec<(i64, Rect)> = Vec::new();

    // Hints for an empty board; the columns stay visible below so they can still be used.
    let none_match = view.filter.active()
        && !view.data.tickets.iter().any(|t| {
            !t.archived && view.column_visible(t.column_id) && view.filter.matches(&view.data, t)
        });
    if columns.is_empty() {
        widgets::empty_state(ui, "No columns", "Add a column on the right, or restore one in ⚙ Settings.");
    } else if view.data.tickets.is_empty() {
        let text = "This board is empty. Drag cards between columns once you have some, and use ⚙ Settings \
                    to rename, recolour or add columns. Press ? for shortcuts.";
        if widgets::banner(ui, text, Some("New ticket (N)")) {
            view.start_new_ticket();
        }
    } else if none_match && widgets::banner(ui, "No tickets match the search and filters.", Some("Clear filters")) {
        let had_query = view.filter.hits.is_some();
        view.filter.clear();
        if had_query {
            acts.push(BoardAction::Search(String::new()));
        }
    }

    egui::ScrollArea::horizontal().id_salt("board_columns").auto_shrink([false, false]).show(ui, |ui| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let height = ui.available_height();
            for column in &columns {
                let rect = column_ui(ui, view, column, height, acts);
                column_rects.push((column.id, rect));
            }
            columns::add_column(ui, &mut view.columns_ui, &view.data, COLUMN_WIDTH - 40.0, acts);
        });
    });

    column_drop(ui, &column_rects, acts);
}

/// Keys, and what they do, for the help window.
const SHORTCUTS: &[(&str, &str)] = &[
    ("N", "New ticket"),
    ("/  or  Ctrl+F", "Search"),
    ("V", "Switch between board and list"),
    ("J / K  or  ↓ / ↑", "Open the next / previous ticket"),
    ("Esc", "Close the ticket panel, or clear the search"),
    ("Delete", "Delete the open ticket"),
    ("Ctrl+Z", "Undo"),
    ("F5", "Refresh"),
    ("Ctrl+A", "Select all rows (list)"),
    ("Ctrl+click", "Add a row to the selection (list)"),
    ("?", "Show these shortcuts"),
];

/// Board-wide keys. They apply only while no text field has focus, so typing is never hijacked.
fn shortcuts(ui: &mut egui::Ui, view: &mut BoardView, acts: &mut Vec<BoardAction>) {
    use egui::{Key, Modifiers};
    // Nor while a dialog is open: its keys belong to it.
    if ui.ctx().wants_keyboard_input() || ui.ctx().memory(|m| m.top_modal_layer().is_some()) {
        return;
    }
    let pressed = |key: Key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Z)) && !view.undo.is_empty() {
        acts.push(BoardAction::Undo);
    }
    // Escape is left alone otherwise, for menus and dialogs.
    if view.editor.is_some() && pressed(Key::Escape) {
        acts.push(BoardAction::CloseTicket);
    }
    if pressed(Key::N) {
        view.start_new_ticket();
    }
    if pressed(Key::Slash) {
        filter::focus_search(ui.ctx());
    }
    if pressed(Key::V) {
        view.mode = if view.mode == ViewMode::Board { ViewMode::List } else { ViewMode::Board };
    }
    if pressed(Key::F5) {
        acts.push(BoardAction::Reload);
    }
    if ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Questionmark) || i.consume_key(Modifiers::NONE, Key::Questionmark)) {
        view.show_shortcuts = !view.show_shortcuts;
    }
    let open = view.editor.as_ref().map(Editor::ticket_id);
    if pressed(Key::Delete) {
        if let Some(t) = open.and_then(|id| view.ticket(id)) {
            acts.push(confirm_delete(t));
        }
    }
    let step = if pressed(Key::J) || pressed(Key::ArrowDown) {
        1
    } else if pressed(Key::K) || pressed(Key::ArrowUp) {
        -1
    } else {
        0
    };
    if step != 0 {
        let order = match view.mode {
            ViewMode::Board => view.board_order(),
            ViewMode::List => ticket_list::visible_ids(view),
        };
        let next = match open.and_then(|id| order.iter().position(|o| *o == id)) {
            Some(i) => order.get(i.wrapping_add_signed(step)).copied(),
            None => order.first().copied(),
        };
        if let Some(id) = next {
            acts.push(BoardAction::OpenTicket(id));
        }
    }
}

fn shortcuts_window(ctx: &egui::Context, open: &mut bool) {
    egui::Window::new("Keyboard shortcuts")
        .open(open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            egui::Grid::new("shortcuts").num_columns(2).spacing([24.0, 6.0]).striped(true).show(ui, |ui| {
                for (keys, what) in SHORTCUTS {
                    ui.label(RichText::new(*keys).monospace().strong());
                    ui.label(*what);
                    ui.end_row();
                }
            });
        });
}

fn toolbar(ui: &mut egui::Ui, view: &mut BoardView, acts: &mut Vec<BoardAction>) {
    let open: Vec<&Ticket> =
        view.data.tickets.iter().filter(|t| !t.archived && view.column_visible(t.column_id)).collect();
    let shown = open.iter().filter(|t| view.filter.matches(&view.data, t)).count();
    let count_text = if view.filter.active() {
        format!("{shown} of {} tickets", open.len())
    } else {
        format!("{} tickets", open.len())
    };
    // Cloned so the closure below can borrow `view` mutably.
    let archived: Vec<Ticket> = view.data.tickets.iter().filter(|t| t.archived).cloned().collect();
    ui.horizontal(|ui| {
        ui.selectable_value(&mut view.mode, ViewMode::Board, "▦ Board");
        ui.selectable_value(&mut view.mode, ViewMode::List, "☰ List");
        ui.separator();
        if ui.button("New ticket").on_hover_text("Add a ticket to the first column (N)").clicked() {
            view.start_new_ticket();
        }
        let undo_hint = view.undo.last().map(|u| format!("Undo {} (Ctrl+Z)", u.describe()));
        let undo = ui.add_enabled(undo_hint.is_some(), egui::Button::new("↶ Undo"));
        if undo.on_hover_text(undo_hint.as_deref().unwrap_or("Nothing to undo")).clicked() {
            acts.push(BoardAction::Undo);
        }
        if ui.button("Refresh").on_hover_text("Reload the board (F5)").clicked() {
            acts.push(BoardAction::Reload);
        }
        if ui.button("⚙ Settings").on_hover_text("Columns, labels, WIP limits and ticket keys").clicked() {
            view.columns_ui.open_settings();
        }
        let sync_label = if view.syncing { "🔀 Syncing…" } else { "🔀 Sync git" };
        let sync = ui.add_enabled(!view.repos.is_empty() && !view.syncing, egui::Button::new(sync_label));
        let sync = sync.on_hover_text(format!(
            "Link tickets to branches and commits that mention their key, e.g. {}-12",
            view.data.board.key_prefix
        ));
        if sync.on_disabled_hover_text("This project has no repositories").clicked() {
            acts.push(BoardAction::ScanGit);
        }
        if ui.button("⌨").on_hover_text("Keyboard shortcuts (?)").clicked() {
            view.show_shortcuts = !view.show_shortcuts;
        }
        ui.separator();
        filter::search_box(ui, &mut view.filter, acts);
        ui.weak(count_text);
        if !archived.is_empty() {
            ui.menu_button(format!("Archived ({})", archived.len()), |ui| {
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for t in &archived {
                        if ui.button(format!("{}  {}", t.key, t.title)).clicked() {
                            acts.push(BoardAction::OpenTicket(t.id));
                            ui.close_menu();
                        }
                    }
                });
            });
        }
    });
    filter::chips(ui, &mut view.filter, &view.data, acts);
}

/// Draws one column and handles ticket drops onto it. Returns the column's rect.
fn column_ui(
    ui: &mut egui::Ui,
    view: &mut BoardView,
    column: &Column,
    height: f32,
    acts: &mut Vec<BoardAction>,
) -> Rect {
    let in_column: Vec<&Ticket> =
        view.data.tickets.iter().filter(|t| t.column_id == column.id && !t.archived).collect();
    // The WIP count ignores filters: the limit is about the work, not the view.
    let count = in_column.len();
    // Cloned so the closures below can borrow `view` mutably for quick-add and collapse.
    let tickets: Vec<Ticket> =
        in_column.into_iter().filter(|t| view.filter.matches(&view.data, t)).cloned().collect();
    let filtered_out = count - tickets.len();
    let menu = columns_for_menu(&view.data);
    let selected = view.editor.as_ref().map(Editor::ticket_id);
    let over_limit = column.wip_limit.is_some_and(|n| count > n as usize);
    let collapsed = view.collapsed.contains(&column.id);
    let dragging_column = ui.ctx().is_being_dragged(Id::new(("column", column.id)));
    let color = rgb(column.color);

    let fill = ui.visuals().faint_bg_color;
    let stroke = if over_limit { Stroke::new(1.0_f32, pal().red) } else { Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color) };
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(8));

    let mut card_rects: Vec<(i64, Rect)> = Vec::new();
    let mut header_rect = Rect::NOTHING;

    let response = ui
        .scope(|ui| {
            if dragging_column {
                ui.set_opacity(0.4);
            }
            // The board lays columns out in a row; the column's own contents stack vertically.
            frame.show(ui, |ui| ui.vertical(|ui| {
                let width = if collapsed { COLLAPSED_WIDTH } else { COLUMN_WIDTH } - 16.0;
                ui.set_width(width);
                ui.set_min_height(height - 18.0);
                ui.style_mut().interaction.selectable_labels = false;

                if collapsed {
                    header_rect = collapsed_header(ui, view, column, count, over_limit, color);
                    return;
                }
                header_rect = column_header(ui, view, column, count, over_limit, color, acts);
                ui.add_space(4.0);

                let list_height = (ui.available_height() - 34.0).max(60.0);
                egui::ScrollArea::vertical()
                    .id_salt(("column_cards", column.id))
                    .max_height(list_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = CARD_GAP;
                        let visible = ui.clip_rect().expand(200.0);
                        for ticket in &tickets {
                            let selected = selected == Some(ticket.id);
                            // Cards scrolled out of sight only reserve their last known height,
                            // which keeps large columns cheap. A dragged card is always drawn.
                            let height_id = Id::new(("card_height", ticket.id));
                            let known = ui.data(|d| d.get_temp::<f32>(height_id));
                            let dragged = ui.ctx().is_being_dragged(Id::new(("ticket", ticket.id)));
                            let rect = match known {
                                Some(h) if !dragged && !visible.intersects(Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), h))) => {
                                    ui.allocate_exact_size(egui::vec2(ui.available_width(), h), Sense::hover()).0
                                }
                                _ => {
                                    let rect = ticket_card(ui, &view.data, &menu, ticket, column.is_done, selected, acts);
                                    ui.data_mut(|d| d.insert_temp(height_id, rect.height()));
                                    rect
                                }
                            };
                            card_rects.push((ticket.id, rect));
                        }
                        if filtered_out > 0 {
                            ui.vertical_centered(|ui| ui.weak(format!("{filtered_out} hidden by filters")));
                        } else if tickets.is_empty() {
                            ui.add_space(8.0);
                            ui.vertical_centered(|ui| ui.weak("No tickets"));
                        }
                    });

                quick_add(ui, view, column.id, acts);
            }))
        })
        .inner
        .response;

    // While renaming, drags in the header must select text instead of moving the column.
    if !view.columns_ui.is_renaming(column.id) {
        column_drag_source(ui, column, header_rect);
    }
    ticket_drop(ui, column.id, response.rect, &card_rects, acts);
    response.rect
}

fn column_header(
    ui: &mut egui::Ui,
    view: &mut BoardView,
    column: &Column,
    count: usize,
    over_limit: bool,
    color: Color32,
    acts: &mut Vec<BoardAction>,
) -> Rect {
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(egui::vec2(4.0, 16.0), Sense::hover());
        ui.painter().rect_filled(bar, CornerRadius::same(2), color);
        columns::header_name(ui, &mut view.columns_ui, column, acts);
        let count_text = match column.wip_limit {
            Some(limit) => format!("{count} / {limit}"),
            None => count.to_string(),
        };
        let count_label = if over_limit { RichText::new(count_text).color(pal().red) } else { RichText::new(count_text).weak() };
        let resp = ui.label(count_label);
        if over_limit {
            resp.on_hover_text("Over the work-in-progress limit");
        }
        if column.is_done {
            ui.weak("✔").on_hover_text("Tickets here count as done");
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.menu_button("⋯", |ui| columns::column_menu(ui, &mut view.columns_ui, &view.data, column, acts))
                .response
                .on_hover_text("Column options");
            if ui.small_button("◀").on_hover_text("Collapse column").clicked() {
                view.collapsed.insert(column.id);
            }
            if ui.small_button("+").on_hover_text("Add a ticket").clicked() {
                view.adding = Some((column.id, String::new()));
            }
        });
    })
    .response
    .rect
}

fn collapsed_header(
    ui: &mut egui::Ui,
    view: &mut BoardView,
    column: &Column,
    count: usize,
    over_limit: bool,
    color: Color32,
) -> Rect {
    ui.vertical_centered(|ui| {
        if ui.small_button("▶").on_hover_text(format!("Expand {}", column.name)).clicked() {
            view.collapsed.remove(&column.id);
        }
        let (bar, _) = ui.allocate_exact_size(egui::vec2(16.0, 4.0), Sense::hover());
        ui.painter().rect_filled(bar, CornerRadius::same(2), color);
        let count = RichText::new(count.to_string()).strong();
        ui.label(if over_limit { count.color(pal().red) } else { count });
        // Letters stacked vertically stand in for rotated text.
        let initials: String = column.name.chars().take(12).map(|c| format!("{c}\n")).collect();
        ui.weak(initials.trim_end()).on_hover_text(&column.name);
    })
    .response
    .rect
}

fn columns_for_menu(data: &BoardData) -> Vec<(i64, String)> {
    data.columns.iter().filter(|c| !c.archived).map(|c| (c.id, c.name.clone())).collect()
}

/// Draws a ticket card that opens on click and can be dragged to another position.
/// Returns where it was laid out.
fn ticket_card(
    ui: &mut egui::Ui,
    data: &BoardData,
    columns: &[(i64, String)],
    ticket: &Ticket,
    done: bool,
    selected: bool,
    acts: &mut Vec<BoardAction>,
) -> Rect {
    let id = Id::new(("ticket", ticket.id));
    let dragging = ui.ctx().is_being_dragged(id);
    if dragging {
        egui::DragAndDrop::set_payload(ui.ctx(), TicketDrag(ticket.id));
    }

    let inner = ui.scope(|ui| {
        if dragging {
            ui.set_opacity(0.35);
        }
        card_body(ui, data, ticket, done, selected)
    });
    let rect = inner.response.rect;
    let resp = ui.interact(rect, id, Sense::click_and_drag()).on_hover_cursor(CursorIcon::PointingHand);
    if resp.clicked() {
        acts.push(if selected { BoardAction::CloseTicket } else { BoardAction::OpenTicket(ticket.id) });
    }

    if dragging {
        // Draw a copy on a floating layer that follows the pointer.
        let layer = LayerId::new(Order::Tooltip, id);
        let ghost = ui.scope_builder(UiBuilder::new().layer_id(layer).max_rect(rect), |ui| {
            card_body(ui, data, ticket, done, false)
        });
        if let Some(pos) = ui.ctx().pointer_interact_pos() {
            let delta = pos - ghost.response.rect.center();
            ui.ctx().transform_layer_shapes(layer, TSTransform::from_translation(delta));
        }
    }

    resp.context_menu(|ui| {
        ui.menu_button("Move to", |ui| {
            for (col, name) in columns {
                if ui.add_enabled(*col != ticket.column_id, egui::Button::new(name)).clicked() {
                    acts.push(BoardAction::MoveTicket { ticket: ticket.id, column: *col, before: None });
                    ui.close_menu();
                }
            }
        });
        if ui.button("Open").clicked() {
            acts.push(BoardAction::OpenTicket(ticket.id));
            ui.close_menu();
        }
        if ui.button("Archive").clicked() {
            acts.push(BoardAction::UpdateTicket(Ticket { archived: true, ..ticket.clone() }));
            ui.close_menu();
        }
        ui.separator();
        if ui.button(RichText::new("Delete…").color(pal().red)).clicked() {
            acts.push(confirm_delete(ticket));
            ui.close_menu();
        }
    });
    rect
}

pub(crate) fn confirm_delete(ticket: &Ticket) -> BoardAction {
    BoardAction::Confirm {
        spec: ConfirmSpec::danger(
            "Delete ticket",
            format!(
                "Delete {} \"{}\" with its checklist and comments?\nYou can bring it back with Undo.",
                ticket.key, ticket.title
            ),
            "Delete ticket",
        ),
        then: Box::new(BoardAction::DeleteTicket(ticket.id)),
    }
}

fn card_body(ui: &mut egui::Ui, data: &BoardData, ticket: &Ticket, done: bool, selected: bool) {
    let visuals = ui.visuals();
    let stroke = if selected { Stroke::new(2.0_f32, pal().blue) } else { visuals.widgets.noninteractive.bg_stroke };
    egui::Frame::new()
        .fill(visuals.window_fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(kind_icon(ticket.kind)).color(kind_color(ticket.kind)))
                    .on_hover_text(ticket.kind.label());
                ui.label(RichText::new(&ticket.key).small().weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (icon, color) = priority_marker(ticket.priority);
                    ui.label(RichText::new(icon).color(color)).on_hover_text(format!("{} priority", ticket.priority.label()));
                });
            });
            let title = RichText::new(&ticket.title);
            ui.label(if done { title.weak() } else { title });

            let labels: Vec<_> = ticket
                .label_ids
                .iter()
                .filter_map(|id| data.labels.iter().find(|l| l.id == *id))
                .collect();
            if !labels.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    for label in labels {
                        label_chip(ui, &label.name, rgb(label.color));
                    }
                });
            }

            let has_meta = ticket.checklist_total > 0
                || ticket.due_date.is_some()
                || !ticket.assignee.is_empty()
                || ticket.estimate.is_some();
            if has_meta {
                ui.horizontal_wrapped(|ui| {
                    if ticket.checklist_total > 0 {
                        let text = format!("☑ {}/{}", ticket.checklist_done, ticket.checklist_total);
                        ui.label(RichText::new(text).small().weak());
                    }
                    if let Some(due) = &ticket.due_date {
                        let overdue = !done && due.as_str() < today().as_str();
                        let text = RichText::new(format!("Due {due}")).small();
                        ui.label(if overdue { text.color(pal().red) } else { text.weak() });
                    }
                    if let Some(points) = ticket.estimate {
                        ui.label(RichText::new(format!("{points} pt")).small().weak());
                    }
                    if !ticket.assignee.is_empty() {
                        ui.label(RichText::new(format!("@{}", ticket.assignee)).small());
                    }
                });
            }
        });
}

pub(crate) fn label_chip(ui: &mut egui::Ui, name: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.25))
        .stroke(Stroke::new(1.0_f32, color))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(6, 1))
        .show(ui, |ui| ui.label(RichText::new(name).small()));
}

/// The "+ Add ticket" button, or the text box it opens. Enter adds the ticket and keeps
/// the box open for the next one; Escape or clicking away closes it.
pub(crate) fn quick_add(ui: &mut egui::Ui, view: &mut BoardView, column: i64, acts: &mut Vec<BoardAction>) {
    ui.add_space(4.0);
    match &mut view.adding {
        Some((col, text)) if *col == column => {
            let resp = ui.add(
                egui::TextEdit::singleline(text).hint_text("Ticket title, then Enter").desired_width(f32::INFINITY),
            );
            let (enter, escape) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
            if resp.lost_focus() && enter && !text.trim().is_empty() {
                acts.push(BoardAction::CreateTicket { column, title: text.trim().to_string() });
                text.clear();
                resp.request_focus();
            } else if escape || (resp.lost_focus() && !enter) {
                view.adding = None;
            } else if !resp.has_focus() {
                resp.request_focus();
            }
        }
        _ => {
            if ui.add(egui::Button::new("+ Add ticket").frame(false)).clicked() {
                view.adding = Some((column, String::new()));
            }
        }
    }
}

// ---------------------------------------------------------------- drag and drop

/// While a ticket is dragged over this column, shows where it would land; on release,
/// emits the move. `cards` are the column's visible cards in order.
fn ticket_drop(ui: &mut egui::Ui, column: i64, rect: Rect, cards: &[(i64, Rect)], acts: &mut Vec<BoardAction>) {
    let ctx = ui.ctx().clone();
    let Some(drag) = egui::DragAndDrop::payload::<TicketDrag>(&ctx) else { return };
    let Some(pos) = ctx.pointer_interact_pos().filter(|p| rect.contains(*p)) else { return };

    let others: Vec<&(i64, Rect)> = cards.iter().filter(|(id, _)| *id != drag.0).collect();
    let before = others.iter().find(|(_, r)| pos.y < r.center().y);
    let y = match (before, others.last()) {
        (Some((_, r)), _) => r.top() - CARD_GAP / 2.0,
        (None, Some((_, r))) => r.bottom() + CARD_GAP / 2.0,
        (None, None) => rect.top() + 40.0,
    };
    let y = y.clamp(rect.top() + 4.0, rect.bottom() - 4.0);
    let painter = ui.ctx().layer_painter(LayerId::new(Order::Foreground, Id::new("ticket_drop_line")));
    painter.hline((rect.left() + 6.0)..=(rect.right() - 6.0), y, Stroke::new(2.0_f32, pal().blue));
    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);

    if ui.input(|i| i.pointer.any_released()) {
        egui::DragAndDrop::clear_payload(&ctx);
        acts.push(BoardAction::MoveTicket { ticket: drag.0, column, before: before.map(|(id, _)| *id) });
    }
}

/// Makes the column header draggable. The payload is picked up by `column_drop`.
fn column_drag_source(ui: &mut egui::Ui, column: &Column, header: Rect) {
    let id = Id::new(("column", column.id));
    let resp = ui.interact(header, id, Sense::drag());
    if resp.hovered() && !resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }
    if resp.dragged() {
        egui::DragAndDrop::set_payload(ui.ctx(), ColumnDrag(column.id));
        if let Some(pos) = ui.ctx().pointer_interact_pos() {
            let painter = ui.ctx().layer_painter(LayerId::new(Order::Tooltip, id));
            let galley = painter.layout_no_wrap(
                column.name.clone(),
                egui::FontId::proportional(14.0),
                ui.visuals().strong_text_color(),
            );
            let rect = Rect::from_min_size(pos + egui::vec2(12.0, 4.0), galley.size()).expand(6.0);
            painter.rect(rect, CornerRadius::same(4), ui.visuals().window_fill, ui.visuals().window_stroke, egui::StrokeKind::Outside);
            painter.galley(rect.min + egui::vec2(6.0, 6.0), galley, Color32::PLACEHOLDER);
        }
    }
}

/// While a column is dragged, shows the gap it would drop into; on release, emits the move.
fn column_drop(ui: &mut egui::Ui, columns: &[(i64, Rect)], acts: &mut Vec<BoardAction>) {
    let ctx = ui.ctx().clone();
    let Some(drag) = egui::DragAndDrop::payload::<ColumnDrag>(&ctx) else { return };
    let Some(pos) = ctx.pointer_interact_pos() else { return };

    let others: Vec<&(i64, Rect)> = columns.iter().filter(|(id, _)| *id != drag.0).collect();
    let before = others.iter().find(|(_, r)| pos.x < r.center().x);
    let x = match (before, others.last()) {
        (Some((_, r)), _) => r.left() - 5.0,
        (None, Some((_, r))) => r.right() + 5.0,
        (None, None) => return,
    };
    let (top, bottom) = columns.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(t, b), (_, r)| (t.min(r.top()), b.max(r.bottom())));
    let painter = ui.ctx().layer_painter(LayerId::new(Order::Foreground, Id::new("column_drop_line")));
    painter.vline(x, top..=bottom, Stroke::new(3.0_f32, pal().blue));
    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);

    if ui.input(|i| i.pointer.any_released()) {
        egui::DragAndDrop::clear_payload(&ctx);
        acts.push(BoardAction::MoveColumn { column: drag.0, before: before.map(|(id, _)| *id) });
    }
}

// ---------------------------------------------------------------- helpers

pub(crate) fn rgb(c: u32) -> Color32 {
    Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

pub(crate) fn kind_icon(kind: TicketKind) -> &'static str {
    match kind {
        TicketKind::Task => "☑",
        TicketKind::Story => "📖",
        TicketKind::Bug => "🐛",
        TicketKind::Epic => "⚡",
    }
}

pub(crate) fn kind_color(kind: TicketKind) -> Color32 {
    match kind {
        TicketKind::Task => pal().blue,
        TicketKind::Story => pal().green,
        TicketKind::Bug => pal().red,
        TicketKind::Epic => pal().magenta,
    }
}

pub(crate) fn priority_marker(p: Priority) -> (&'static str, Color32) {
    match p {
        Priority::Low => ("⏷", pal().priority_low),
        Priority::Medium => ("=", pal().yellow),
        Priority::High => ("⏶", pal().priority_high),
        Priority::Urgent => ("⏫", pal().red),
    }
}

/// Ticket numbers mentioned in `text` as `PREFIX-123` or `PREFIX_123`, ignoring case,
/// where the prefix doesn't continue an earlier word: `feature/AD-12-login` → [12].
pub(crate) fn ticket_numbers(text: &str, prefix: &str) -> Vec<i64> {
    let lower = text.to_ascii_lowercase();
    let prefix = prefix.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(&prefix).map(|p| p + from) {
        from = pos + prefix.len();
        let starts_word = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let separated = matches!(bytes.get(from), Some(b'-' | b'_'));
        if !starts_word || !separated {
            continue;
        }
        let digits: String = lower[from + 1..].chars().take_while(char::is_ascii_digit).collect();
        if let Ok(n) = digits.parse::<i64>() {
            if !found.contains(&n) {
                found.push(n);
            }
        }
    }
    found
}

/// A branch name for a ticket: its key and a slug of the title, e.g. `AD-12-fix-login-redirect`.
pub(crate) fn branch_name(ticket: &Ticket) -> String {
    let mut slug = String::new();
    for c in ticket.title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() { ticket.key.clone() } else { format!("{}-{slug}", ticket.key) }
}

/// Today's local date as `YYYY-MM-DD`, the format due dates are stored in.
pub(crate) fn today() -> String {
    chrono::Local::now().date_naive().format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_are_resolved_against_neighbours() {
        let mut db = Db::open_in_memory().unwrap();
        let project = Project::new("Demo".into());
        let mut view = BoardView::open(&mut db, &project).unwrap();
        let (todo, doing) = (view.data.columns[0].id, view.data.columns[1].id);
        for title in ["a", "b", "c"] {
            view.apply(&mut db, BoardAction::CreateTicket { column: todo, title: title.into() }).unwrap();
        }
        let id = |v: &BoardView, title: &str| v.data.tickets.iter().find(|t| t.title == title).unwrap().id;
        let titles = |v: &BoardView, col: i64| -> Vec<String> {
            v.data.tickets.iter().filter(|t| t.column_id == col).map(|t| t.title.clone()).collect()
        };

        // Drop "c" above "a".
        let (c, a) = (id(&view, "c"), id(&view, "a"));
        view.apply(&mut db, BoardAction::MoveTicket { ticket: c, column: todo, before: Some(a) }).unwrap();
        assert_eq!(titles(&view, todo), ["c", "a", "b"]);

        // Drop "a" at the end of another column.
        view.apply(&mut db, BoardAction::MoveTicket { ticket: a, column: doing, before: None }).unwrap();
        assert_eq!(titles(&view, doing), ["a"]);

        // Drop the "Done" column to the far left.
        let done = view.data.columns[3].id;
        view.apply(&mut db, BoardAction::MoveColumn { column: done, before: Some(todo) }).unwrap();
        assert_eq!(view.data.columns[0].name, "Done");
    }

    /// Renders a 1000-ticket board headlessly in both views. Run with
    /// `cargo test --release large_board -- --nocapture` to see the timings.
    #[test]
    fn large_board_renders_in_both_views() {
        use std::time::Instant;
        let mut db = Db::open_in_memory().unwrap();
        let mut view = BoardView::open(&mut db, &Project::new("Big".into())).unwrap();
        let cols: Vec<i64> = view.data.columns.iter().map(|c| c.id).collect();
        let label = db.create_label(view.data.board.id, "ui", db::PALETTE[0]).unwrap();
        let start = Instant::now();
        for i in 0..1000 {
            let mut t = db.create_ticket(cols[i % cols.len()], &format!("Ticket number {i} with a longer title")).unwrap();
            t.assignee = ["amy", "bo", ""][i % 3].into();
            t.due_date = Some("2026-01-01".into());
            db.update_ticket(&t).unwrap();
            if i % 2 == 0 {
                db.set_ticket_labels(t.id, &[label.id]).unwrap();
            }
        }
        println!("create 1000: {:?}", start.elapsed());
        let start = Instant::now();
        view.reload(&db).unwrap();
        println!("load board: {:?}", start.elapsed());
        assert_eq!(view.data.tickets.len(), 1000);
        let start = Instant::now();
        view.apply(&mut db, BoardAction::Search("number 99".into())).unwrap();
        println!("search: {:?} ({} hits)", start.elapsed(), view.filter.hits.as_ref().unwrap().len());
        view.apply(&mut db, BoardAction::Search(String::new())).unwrap();

        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 1000.0))),
            ..Default::default()
        };
        for mode in [ViewMode::Board, ViewMode::List] {
            view.mode = mode;
            for frame in 0..3 {
                let mut acts = Vec::new();
                let start = Instant::now();
                let _ = ctx.run(input(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| board_ui(ui, &mut view, &mut acts));
                });
                println!("{} frame {frame}: {:?}", if mode == ViewMode::Board { "board" } else { "list" }, start.elapsed());
                assert!(acts.is_empty());
            }
        }
    }

    #[test]
    fn checklist_items_reorder_and_links_unlink() {
        let mut db = Db::open_in_memory().unwrap();
        let mut view = BoardView::open(&mut db, &Project::new("Demo".into())).unwrap();
        let col = view.data.columns[0].id;
        view.apply(&mut db, BoardAction::CreateTicket { column: col, title: "t".into() }).unwrap();
        let t = view.data.tickets[0].id;
        for text in ["a", "b", "c"] {
            view.apply(&mut db, BoardAction::AddChecklistItem { ticket: t, text: text.into() }).unwrap();
        }
        let items = |db: &Db| -> Vec<String> { db.ticket_detail(t).unwrap().checklist.into_iter().map(|i| i.text).collect() };
        let c = db.ticket_detail(t).unwrap().checklist[2].id;
        // As the panel does for dropping "c" above "a": index 0 among the others.
        view.apply(&mut db, BoardAction::MoveChecklistItem { id: c, index: 0 }).unwrap();
        assert_eq!(items(&db), ["c", "a", "b"]);

        db.add_link(t, Path::new("C:/repo"), LinkKind::Branch, "AD-1-t").unwrap();
        let link = db.ticket_detail(t).unwrap().links[0].id;
        view.apply(&mut db, BoardAction::RemoveLink(link)).unwrap();
        assert!(db.ticket_detail(t).unwrap().links.is_empty());

        // Removing an item can be undone, bringing back its text, state and place.
        let mut a = db.ticket_detail(t).unwrap().checklist[1].clone();
        a.done = true;
        view.apply(&mut db, BoardAction::UpdateChecklistItem(a.clone())).unwrap();
        view.feedback.clear();
        view.apply(&mut db, BoardAction::DeleteChecklistItem(a.id)).unwrap();
        assert_eq!(items(&db), ["c", "b"]);
        assert_eq!(view.feedback, [("Removed \"a\"".to_string(), true)]);
        assert_eq!(view.undo_label().as_deref(), Some("removing \"a\" from DEM-1"));
        view.apply(&mut db, BoardAction::Undo).unwrap();
        assert_eq!(items(&db), ["c", "a", "b"]);
        assert!(db.ticket_detail(t).unwrap().checklist[1].done);
    }

    #[test]
    fn view_prefs_round_trip_through_json() {
        let mut db = Db::open_in_memory().unwrap();
        let mut view = BoardView::open(&mut db, &Project::new("Demo".into())).unwrap();
        view.mode = ViewMode::List;
        view.collapsed.insert(view.data.columns[1].id);
        let json = serde_json::to_string(&view.prefs()).unwrap();

        let mut fresh = BoardView::open(&mut db, &Project::new("Demo".into())).unwrap();
        fresh.set_prefs(&serde_json::from_str(&json).unwrap());
        assert!(fresh.mode == ViewMode::List && fresh.collapsed == view.collapsed);
        // Older or partial saves fall back to defaults.
        let partial: ViewPrefs = serde_json::from_str(r#"{"mode":"List"}"#).unwrap();
        assert!(partial.mode == ViewMode::List && partial.collapsed.is_empty());
    }

    #[test]
    fn finds_ticket_keys_in_branch_names_and_commit_subjects() {
        assert_eq!(ticket_numbers("feature/AD-12-login", "AD"), [12]);
        assert_eq!(ticket_numbers("ad_7: fix, closes AD-12 and AD-7", "AD"), [7, 12]);
        assert_eq!(ticket_numbers("BAD-12 HEAD-3 AD12 AD- AD-x", "AD"), Vec::<i64>::new());
        assert_eq!(ticket_numbers("[WEB-4] tweak", "web"), [4]);
    }

    #[test]
    fn branch_names_are_key_plus_slug() {
        let mut db = Db::open_in_memory().unwrap();
        let mut view = BoardView::open(&mut db, &Project::new("Agency Desktop".into())).unwrap();
        let col = view.data.columns[0].id;
        view.apply(&mut db, BoardAction::CreateTicket { column: col, title: "Fix login: redirect (again)!".into() }).unwrap();
        view.apply(&mut db, BoardAction::CreateTicket { column: col, title: "???".into() }).unwrap();
        assert_eq!(branch_name(&view.data.tickets[0]), "AD-1-fix-login-redirect-again");
        assert_eq!(branch_name(&view.data.tickets[1]), "AD-2");
    }

    #[test]
    fn git_refs_link_once_and_search_follows_edits() {
        let mut db = Db::open_in_memory().unwrap();
        let mut view = BoardView::open(&mut db, &Project::new("Agency Desktop".into())).unwrap();
        let col = view.data.columns[0].id;
        view.apply(&mut db, BoardAction::CreateTicket { column: col, title: "Login page".into() }).unwrap();
        let t = view.data.tickets[0].clone();
        let repo = PathBuf::from("C:/repo");
        let refs = [
            GitRef { repo: repo.clone(), kind: LinkKind::Branch, target: "AD-1-login".into(), text: "AD-1-login".into() },
            GitRef { repo: repo.clone(), kind: LinkKind::Commit, target: "abc123".into(), text: "AD-1: add form".into() },
            GitRef { repo: repo.clone(), kind: LinkKind::Commit, target: "def456".into(), text: "AD-99: unknown".into() },
            GitRef { repo, kind: LinkKind::Commit, target: "fff000".into(), text: "unrelated".into() },
        ];
        assert_eq!(view.link_git_refs(&mut db, &refs).unwrap(), 2);
        assert_eq!(view.link_git_refs(&mut db, &refs).unwrap(), 0);
        assert_eq!(db.ticket_detail(t.id).unwrap().links.len(), 2);

        view.apply(&mut db, BoardAction::Search("logi".into())).unwrap();
        assert_eq!(view.filter.hits, Some(HashSet::from([t.id])));
        view.apply(&mut db, BoardAction::UpdateTicket(Ticket { title: "Signup page".into(), ..t })).unwrap();
        assert_eq!(view.filter.hits, Some(HashSet::new()));
        view.apply(&mut db, BoardAction::Search(String::new())).unwrap();
        assert_eq!(view.filter.hits, None);
    }

    #[test]
    fn column_management_actions() {
        let mut db = Db::open_in_memory().unwrap();
        let project = Project::new("Demo".into());
        let mut view = BoardView::open(&mut db, &project).unwrap();
        let review = view.data.columns[2].clone();
        view.apply(&mut db, BoardAction::CreateTicket { column: review.id, title: "r".into() }).unwrap();

        view.apply(&mut db, BoardAction::CreateColumn { name: "Blocked".into(), color: db::PALETTE[5] }).unwrap();
        assert_eq!(view.data.columns.last().unwrap().name, "Blocked");

        let renamed = Column { name: "QA".into(), wip_limit: Some(2), ..review.clone() };
        view.apply(&mut db, BoardAction::UpdateColumn(renamed)).unwrap();
        assert_eq!((view.data.columns[2].name.as_str(), view.data.columns[2].wip_limit), ("QA", Some(2)));

        // Archiving hides the column and, with it, its tickets.
        let archived = Column { archived: true, ..view.data.columns[2].clone() };
        view.apply(&mut db, BoardAction::UpdateColumn(archived)).unwrap();
        let r = view.data.tickets[0].clone();
        assert!(!view.column_visible(r.column_id));

        // Deleting moves its tickets.
        let todo = view.data.columns[0].id;
        view.apply(&mut db, BoardAction::DeleteColumn { column: review.id, move_to: Some(todo) }).unwrap();
        assert_eq!(view.ticket(r.id).unwrap().column_id, todo);
        assert!(view.data.columns.iter().all(|c| c.id != review.id));

        view.apply(&mut db, BoardAction::SetKeyPrefix("dem".into())).unwrap();
        assert_eq!(view.ticket(r.id).unwrap().key, "DEM-1");
    }

    #[test]
    fn a_batch_is_undone_as_one_step() {
        let mut db = Db::open_in_memory().unwrap();
        let project = Project::new("Demo".into());
        let mut view = BoardView::open(&mut db, &project).unwrap();
        let (todo, done) = (view.data.columns[0].id, view.data.columns[3].id);
        for title in ["a", "b", "c"] {
            view.apply(&mut db, BoardAction::CreateTicket { column: todo, title: title.into() }).unwrap();
        }
        let snapshot = |v: &BoardView| -> Vec<(i64, String, Priority)> {
            v.data.tickets.iter().map(|t| (t.column_id, t.title.clone(), t.priority)).collect()
        };
        let before = snapshot(&view);
        let (a, c) = (view.data.tickets[0].clone(), view.data.tickets[2].clone());

        view.apply(
            &mut db,
            BoardAction::Batch(vec![
                BoardAction::MoveTicket { ticket: a.id, column: done, before: None },
                BoardAction::MoveTicket { ticket: c.id, column: done, before: None },
                BoardAction::UpdateTicket(Ticket { priority: Priority::High, ..a.clone() }),
            ]),
        )
        .unwrap();
        assert_eq!(view.data.tickets.iter().filter(|t| t.column_id == done).count(), 2);
        assert_eq!(view.undo.len(), 4);

        view.apply(&mut db, BoardAction::Undo).unwrap();
        assert_eq!(snapshot(&view), before);
    }

    #[test]
    fn undo_reverses_moves_edits_label_changes_and_deletes() {
        let mut db = Db::open_in_memory().unwrap();
        let project = Project::new("Demo".into());
        let mut view = BoardView::open(&mut db, &project).unwrap();
        let (todo, doing) = (view.data.columns[0].id, view.data.columns[1].id);
        for title in ["a", "b"] {
            view.apply(&mut db, BoardAction::CreateTicket { column: todo, title: title.into() }).unwrap();
        }
        let a = view.data.tickets[0].clone();
        let order = |v: &BoardView| -> Vec<(i64, String)> {
            v.data.tickets.iter().map(|t| (t.column_id, t.title.clone())).collect()
        };
        let undo = |v: &mut BoardView, db: &mut Db| v.apply(db, BoardAction::Undo).unwrap();

        // Move: "a" goes back above "b" in To Do.
        let before = order(&view);
        view.apply(&mut db, BoardAction::MoveTicket { ticket: a.id, column: doing, before: None }).unwrap();
        undo(&mut view, &mut db);
        assert_eq!(order(&view), before);

        // Edit, with an open panel that follows along.
        view.apply(&mut db, BoardAction::OpenTicket(a.id)).unwrap();
        let edited = Ticket { priority: Priority::Urgent, title: "A!".into(), ..view.ticket(a.id).unwrap().clone() };
        view.apply(&mut db, BoardAction::UpdateTicket(edited.clone())).unwrap();
        view.apply(&mut db, BoardAction::UpdateTicket(edited)).unwrap(); // unchanged: no undo entry
        assert_eq!(view.undo.len(), 3); // two creates + the edit
        undo(&mut view, &mut db);
        let restored = view.ticket(a.id).unwrap();
        assert_eq!((restored.title.as_str(), restored.priority), ("a", Priority::Medium));

        // Labels.
        view.apply(&mut db, BoardAction::CreateLabel { name: "ui".into(), color: 0, ticket: Some(a.id) }).unwrap();
        let label = view.data.labels[0].id;
        view.apply(&mut db, BoardAction::SetLabels { ticket: a.id, labels: vec![] }).unwrap();
        undo(&mut view, &mut db);
        assert_eq!(view.ticket(a.id).unwrap().label_ids, vec![label]);

        // Delete closes the open panel; undo brings the ticket back with its comment.
        view.apply(&mut db, BoardAction::AddComment { ticket: a.id, body: "hi".into() }).unwrap();
        view.apply(&mut db, BoardAction::DeleteTicket(a.id)).unwrap();
        assert!(view.editor.is_none() && view.ticket(a.id).is_none());
        undo(&mut view, &mut db);
        assert_eq!(order(&view), before);
        assert_eq!(db.ticket_detail(a.id).unwrap().comments.len(), 1);

        // Undoing a create removes the ticket; only the two creates are left on the stack.
        assert_eq!(view.undo.len(), 2);
        undo(&mut view, &mut db);
        assert_eq!(order(&view), [(todo, "a".to_string())]);
    }
}
