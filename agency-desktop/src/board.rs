//! The project board: kanban columns of ticket cards with drag and drop. Like the rest
//! of the UI, rendering never writes to the database; it emits `BoardAction`s, which the
//! app applies through `BoardView::apply` after the frame.

use crate::db::{self, BoardData, Column, Db, Priority, Ticket, TicketKind};
use crate::store::Project;
use eframe::egui::{
    self, emath::TSTransform, Color32, CornerRadius, CursorIcon, Id, LayerId, Margin, Order, Rect,
    RichText, Sense, Stroke, UiBuilder,
};
use std::collections::HashSet;

const COLUMN_WIDTH: f32 = 272.0;
const COLLAPSED_WIDTH: f32 = 40.0;
const CARD_GAP: f32 = 6.0;
const RED: Color32 = Color32::from_rgb(0xe0, 0x55, 0x55);
const YELLOW: Color32 = Color32::from_rgb(0xd8, 0xa6, 0x2a);
const DROP_LINE: Color32 = Color32::from_rgb(0x4e, 0x9a, 0xf1);

#[derive(Clone, Debug)]
pub enum BoardAction {
    CreateTicket { column: i64, title: String },
    /// Places the ticket in `column` just above `before`, or at the bottom when `None`.
    MoveTicket { ticket: i64, column: i64, before: Option<i64> },
    /// Places the column just left of `before`, or at the right end when `None`.
    MoveColumn { column: i64, before: Option<i64> },
    DeleteTicket(i64),
    Reload,
    /// Ask the user before applying `then`.
    Confirm { title: String, message: String, then: Box<BoardAction> },
}

/// Drag payloads; kept distinct so a card can't be dropped between columns and vice versa.
struct TicketDrag(i64);
struct ColumnDrag(i64);

pub struct BoardView {
    pub project_id: String,
    data: BoardData,
    /// Column with an open quick-add box, and the text typed so far.
    adding: Option<(i64, String)>,
    collapsed: HashSet<i64>,
}

impl BoardView {
    /// Loads the project's board, creating it with default columns on first use.
    pub fn open(db: &mut Db, project: &Project) -> db::Result<Self> {
        let board = db.ensure_board(&project.id, &project.name)?;
        Ok(Self {
            project_id: project.id.clone(),
            data: db.load_board(board.id)?,
            adding: None,
            collapsed: HashSet::new(),
        })
    }

    pub fn reload(&mut self, db: &Db) -> db::Result<()> {
        self.data = db.load_board(self.data.board.id)?;
        Ok(())
    }

    /// Writes the action to the database and reloads. `Confirm` is the app's job and
    /// is ignored here.
    pub fn apply(&mut self, db: &mut Db, action: BoardAction) -> db::Result<()> {
        match action {
            BoardAction::CreateTicket { column, title } => {
                db.create_ticket(column, &title)?;
            }
            BoardAction::MoveTicket { ticket, column, before } => {
                let index = self.index_before(column, ticket, before);
                db.move_ticket(ticket, column, index)?;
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
            BoardAction::DeleteTicket(id) => db.delete_ticket(id)?,
            BoardAction::Reload | BoardAction::Confirm { .. } => {}
        }
        self.reload(db)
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
    let open_tickets = view.data.tickets.iter().filter(|t| !t.archived).count();
    ui.horizontal(|ui| {
        ui.weak(format!("{open_tickets} tickets"));
        if ui.button("New ticket").on_hover_text("Add a ticket to the first column").clicked() {
            if let Some(first) = view.data.columns.iter().find(|c| !c.archived) {
                view.collapsed.remove(&first.id);
                view.adding = Some((first.id, String::new()));
            }
        }
        if ui.button("Refresh").clicked() {
            acts.push(BoardAction::Reload);
        }
    });
    ui.add_space(4.0);

    let columns: Vec<Column> = view.data.columns.iter().filter(|c| !c.archived).cloned().collect();
    let mut column_rects: Vec<(i64, Rect)> = Vec::new();

    egui::ScrollArea::horizontal().id_salt("board_columns").auto_shrink([false, false]).show(ui, |ui| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let height = ui.available_height();
            for column in &columns {
                let rect = column_ui(ui, view, column, height, acts);
                column_rects.push((column.id, rect));
            }
        });
    });

    column_drop(ui, &column_rects, acts);
}

/// Draws one column and handles ticket drops onto it. Returns the column's rect.
fn column_ui(
    ui: &mut egui::Ui,
    view: &mut BoardView,
    column: &Column,
    height: f32,
    acts: &mut Vec<BoardAction>,
) -> Rect {
    // Cloned so the closures below can borrow `view` mutably for quick-add and collapse.
    let tickets: Vec<Ticket> =
        view.data.tickets.iter().filter(|t| t.column_id == column.id && !t.archived).cloned().collect();
    let menu = columns_for_menu(&view.data);
    let count = tickets.len();
    let over_limit = column.wip_limit.is_some_and(|n| count > n as usize);
    let collapsed = view.collapsed.contains(&column.id);
    let dragging_column = ui.ctx().is_being_dragged(Id::new(("column", column.id)));
    let color = rgb(column.color);

    let fill = ui.visuals().faint_bg_color;
    let stroke = if over_limit { Stroke::new(1.0_f32, RED) } else { Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color) };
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
            frame.show(ui, |ui| {
                let width = if collapsed { COLLAPSED_WIDTH } else { COLUMN_WIDTH } - 16.0;
                ui.set_width(width);
                ui.set_min_height(height - 18.0);
                ui.style_mut().interaction.selectable_labels = false;

                if collapsed {
                    header_rect = collapsed_header(ui, view, column, count, over_limit, color);
                    return;
                }
                header_rect = column_header(ui, view, column, count, over_limit, color);
                ui.add_space(4.0);

                let list_height = (ui.available_height() - 34.0).max(60.0);
                egui::ScrollArea::vertical()
                    .id_salt(("column_cards", column.id))
                    .max_height(list_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = CARD_GAP;
                        for ticket in &tickets {
                            let rect = ticket_card(ui, &view.data, &menu, ticket, column.is_done, acts);
                            card_rects.push((ticket.id, rect));
                        }
                        if tickets.is_empty() {
                            ui.add_space(8.0);
                            ui.vertical_centered(|ui| ui.weak("No tickets"));
                        }
                    });

                quick_add(ui, view, column.id, acts);
            })
        })
        .inner
        .response;

    column_drag_source(ui, column, header_rect);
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
) -> Rect {
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(egui::vec2(4.0, 16.0), Sense::hover());
        ui.painter().rect_filled(bar, CornerRadius::same(2), color);
        ui.label(RichText::new(&column.name).strong());
        let count_text = match column.wip_limit {
            Some(limit) => format!("{count} / {limit}"),
            None => count.to_string(),
        };
        let count_label = if over_limit { RichText::new(count_text).color(RED) } else { RichText::new(count_text).weak() };
        let resp = ui.label(count_label);
        if over_limit {
            resp.on_hover_text("Over the work-in-progress limit");
        }
        if column.is_done {
            ui.weak("✔").on_hover_text("Tickets here count as done");
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
        ui.label(if over_limit { count.color(RED) } else { count });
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

/// Draws a ticket card that can be dragged to another position. Returns where it was laid out.
fn ticket_card(
    ui: &mut egui::Ui,
    data: &BoardData,
    columns: &[(i64, String)],
    ticket: &Ticket,
    done: bool,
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
        card_body(ui, data, ticket, done)
    });
    let rect = inner.response.rect;
    let resp = ui.interact(rect, id, Sense::click_and_drag()).on_hover_cursor(CursorIcon::Grab);

    if dragging {
        // Draw a copy on a floating layer that follows the pointer.
        let layer = LayerId::new(Order::Tooltip, id);
        let ghost = ui.scope_builder(UiBuilder::new().layer_id(layer).max_rect(rect), |ui| {
            card_body(ui, data, ticket, done)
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
        ui.separator();
        if ui.button(RichText::new("Delete…").color(RED)).clicked() {
            acts.push(BoardAction::Confirm {
                title: "Delete ticket".into(),
                message: format!("Delete {} \"{}\"?\nThis cannot be undone.", ticket.key, ticket.title),
                then: Box::new(BoardAction::DeleteTicket(ticket.id)),
            });
            ui.close_menu();
        }
    });
    rect
}

fn card_body(ui: &mut egui::Ui, data: &BoardData, ticket: &Ticket, done: bool) {
    let visuals = ui.visuals();
    egui::Frame::new()
        .fill(visuals.window_fill)
        .stroke(visuals.widgets.noninteractive.bg_stroke)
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
                        ui.label(if overdue { text.color(RED) } else { text.weak() });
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

fn label_chip(ui: &mut egui::Ui, name: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.25))
        .stroke(Stroke::new(1.0_f32, color))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(6, 1))
        .show(ui, |ui| ui.label(RichText::new(name).small()));
}

/// The "+ Add ticket" button, or the text box it opens. Enter adds the ticket and keeps
/// the box open for the next one; Escape or clicking away closes it.
fn quick_add(ui: &mut egui::Ui, view: &mut BoardView, column: i64, acts: &mut Vec<BoardAction>) {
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
    painter.hline((rect.left() + 6.0)..=(rect.right() - 6.0), y, Stroke::new(2.0_f32, DROP_LINE));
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
    painter.vline(x, top..=bottom, Stroke::new(3.0_f32, DROP_LINE));
    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);

    if ui.input(|i| i.pointer.any_released()) {
        egui::DragAndDrop::clear_payload(&ctx);
        acts.push(BoardAction::MoveColumn { column: drag.0, before: before.map(|(id, _)| *id) });
    }
}

// ---------------------------------------------------------------- helpers

fn rgb(c: u32) -> Color32 {
    Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

fn kind_icon(kind: TicketKind) -> &'static str {
    match kind {
        TicketKind::Task => "☑",
        TicketKind::Story => "📖",
        TicketKind::Bug => "🐛",
        TicketKind::Epic => "⚡",
    }
}

fn kind_color(kind: TicketKind) -> Color32 {
    match kind {
        TicketKind::Task => Color32::from_rgb(0x4e, 0x9a, 0xf1),
        TicketKind::Story => Color32::from_rgb(0x3f, 0xb9, 0x50),
        TicketKind::Bug => RED,
        TicketKind::Epic => Color32::from_rgb(0xc0, 0x5a, 0xd8),
    }
}

fn priority_marker(p: Priority) -> (&'static str, Color32) {
    match p {
        Priority::Low => ("⏷", Color32::from_rgb(0x5a, 0x9b, 0xe6)),
        Priority::Medium => ("=", YELLOW),
        Priority::High => ("⏶", Color32::from_rgb(0xe6, 0x82, 0x3c)),
        Priority::Urgent => ("⏫", RED),
    }
}

/// Today's local-agnostic UTC date as `YYYY-MM-DD`, for comparing with due dates.
fn today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 to a Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_736), (2026, 10, 10));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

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
}
