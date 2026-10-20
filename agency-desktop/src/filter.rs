//! Search and filter chips shared by the board and list views. The search box runs a
//! full-text query through `BoardAction::Search`; the chips filter in memory.

use crate::board::{kind_icon, priority_marker, rgb, today, BoardAction};
use crate::db::{BoardData, Priority, Ticket, TicketKind};
use eframe::egui::{self, Id, RichText};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const SEARCH_ID: &str = "board_search";

#[derive(Default)]
pub(crate) struct Filter {
    pub query: String,
    /// Ids matching `query`; `None` when there is no query.
    pub hits: Option<HashSet<i64>>,
    labels: HashSet<i64>,
    priorities: HashSet<Priority>,
    kinds: HashSet<TicketKind>,
    /// Assignee names; the empty string stands for unassigned.
    assignees: HashSet<String>,
    overdue: bool,
    /// When the typed query should run, in egui time; typing pushes it back.
    pending: Option<f64>,
}

/// The filter chips, saved with a board's view settings. The search text is not kept.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterPrefs {
    labels: Vec<i64>,
    priorities: Vec<String>,
    kinds: Vec<String>,
    assignees: Vec<String>,
    overdue: bool,
}

/// Sorted, so saved prefs don't change with hash order.
fn sorted<T: Ord>(items: impl Iterator<Item = T>) -> Vec<T> {
    let mut v: Vec<T> = items.collect();
    v.sort();
    v
}

impl Filter {
    pub fn prefs(&self) -> FilterPrefs {
        FilterPrefs {
            labels: sorted(self.labels.iter().copied()),
            priorities: sorted(self.priorities.iter().map(|p| p.as_str().to_string())),
            kinds: sorted(self.kinds.iter().map(|k| k.as_str().to_string())),
            assignees: sorted(self.assignees.iter().cloned()),
            overdue: self.overdue,
        }
    }

    /// Labels deleted since the prefs were saved are simply never matched.
    pub fn set_prefs(&mut self, prefs: &FilterPrefs) {
        self.labels = prefs.labels.iter().copied().collect();
        self.priorities = prefs.priorities.iter().filter_map(|s| Priority::parse(s)).collect();
        self.kinds = prefs.kinds.iter().filter_map(|s| TicketKind::parse(s)).collect();
        self.assignees = prefs.assignees.iter().cloned().collect();
        self.overdue = prefs.overdue;
    }
}

/// How long typing must pause before the search runs.
const SEARCH_DELAY: f64 = 0.2;

impl Filter {
    /// True once, when a pending search is due at time `now`.
    fn take_due(&mut self, now: f64) -> bool {
        match self.pending {
            Some(at) if now >= at => {
                self.pending = None;
                true
            }
            _ => false,
        }
    }

    pub fn active(&self) -> bool {
        self.hits.is_some()
            || !self.labels.is_empty()
            || !self.priorities.is_empty()
            || !self.kinds.is_empty()
            || !self.assignees.is_empty()
            || self.overdue
    }

    /// Within each chip the choices are alternatives (any label); across chips all must hold.
    pub fn matches(&self, data: &BoardData, t: &Ticket) -> bool {
        self.hits.as_ref().is_none_or(|hits| hits.contains(&t.id))
            && (self.labels.is_empty() || t.label_ids.iter().any(|l| self.labels.contains(l)))
            && (self.priorities.is_empty() || self.priorities.contains(&t.priority))
            && (self.kinds.is_empty() || self.kinds.contains(&t.kind))
            && (self.assignees.is_empty() || self.assignees.contains(&t.assignee))
            && (!self.overdue || is_overdue(data, t))
    }

    pub(crate) fn clear(&mut self) {
        *self = Filter::default();
    }
}

pub(crate) fn is_overdue(data: &BoardData, t: &Ticket) -> bool {
    let done = data.columns.iter().any(|c| c.id == t.column_id && c.is_done);
    !done && t.due_date.as_deref().is_some_and(|d| d < today().as_str())
}

pub(crate) fn focus_search(ctx: &egui::Context) {
    ctx.memory_mut(|m| m.request_focus(Id::new(SEARCH_ID)));
}

/// The search box for the toolbar. Ctrl+F focuses it; Escape clears it.
pub(crate) fn search_box(ui: &mut egui::Ui, filter: &mut Filter, acts: &mut Vec<BoardAction>) {
    let id = Id::new(SEARCH_ID);
    if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
        focus_search(ui.ctx());
    }
    let resp = ui.add(
        egui::TextEdit::singleline(&mut filter.query)
            .id(id)
            .hint_text("🔍 Search tickets (Ctrl+F)")
            .desired_width(220.0),
    );
    // egui drops focus on the frame Escape is pressed, so check `lost_focus`.
    // Consumed so the board's own Escape (close the ticket panel) doesn't fire as well.
    let escaped = resp.lost_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let entered = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let now = ui.input(|i| i.time);
    if escaped && !filter.query.is_empty() {
        filter.query.clear();
        filter.pending = None;
        acts.push(BoardAction::Search(String::new()));
    } else if entered && filter.pending.take().is_some() {
        acts.push(BoardAction::Search(filter.query.clone()));
    } else if resp.changed() {
        // Wait for a pause in typing instead of querying on every keystroke.
        filter.pending = Some(now + SEARCH_DELAY);
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(SEARCH_DELAY));
    } else if filter.take_due(now) {
        acts.push(BoardAction::Search(filter.query.clone()));
    } else if filter.pending.is_some() {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
    }
}

/// Filter chips: each opens a menu of choices; active chips are highlighted.
pub(crate) fn chips(ui: &mut egui::Ui, filter: &mut Filter, data: &BoardData, acts: &mut Vec<BoardAction>) {
    ui.horizontal_wrapped(|ui| {
        ui.weak("Filter");
        if !data.labels.is_empty() {
            chip(ui, "Labels", filter.labels.len(), |ui| {
                for l in &data.labels {
                    toggle_box(ui, &mut filter.labels, l.id, RichText::new(&l.name).color(rgb(l.color)));
                }
            });
        }
        chip(ui, "Priority", filter.priorities.len(), |ui| {
            for &p in Priority::ALL.iter().rev() {
                let (icon, color) = priority_marker(p);
                toggle_box(ui, &mut filter.priorities, p, RichText::new(format!("{icon} {}", p.label())).color(color));
            }
        });
        chip(ui, "Type", filter.kinds.len(), |ui| {
            for &k in TicketKind::ALL {
                toggle_box(ui, &mut filter.kinds, k, format!("{} {}", kind_icon(k), k.label()).into());
            }
        });
        let mut people: Vec<&str> = data.tickets.iter().map(|t| t.assignee.as_str()).filter(|a| !a.is_empty()).collect();
        people.sort_by_key(|a| a.to_lowercase());
        people.dedup();
        chip(ui, "Assignee", filter.assignees.len(), |ui| {
            for name in people {
                toggle_box(ui, &mut filter.assignees, name.to_string(), name.into());
            }
            toggle_box(ui, &mut filter.assignees, String::new(), RichText::new("Unassigned").italics());
        });
        let overdue = egui::Button::new("Overdue").selected(filter.overdue);
        if ui.add(overdue).clicked() {
            filter.overdue = !filter.overdue;
        }
        if filter.active() && ui.button("🗙 Clear").on_hover_text("Clear search and filters").clicked() {
            let had_query = filter.hits.is_some();
            filter.clear();
            if had_query {
                acts.push(BoardAction::Search(String::new()));
            }
        }
    });
}

fn chip(ui: &mut egui::Ui, name: &str, active: usize, menu: impl FnOnce(&mut egui::Ui)) {
    let text = if active > 0 { RichText::new(format!("{name} ({active}) ▾")).strong() } else { format!("{name} ▾").into() };
    ui.menu_button(text, |ui| {
        ui.set_min_width(160.0);
        menu(ui);
    });
}

fn toggle_box<T: Eq + std::hash::Hash>(ui: &mut egui::Ui, set: &mut HashSet<T>, value: T, text: RichText) {
    let mut on = set.contains(&value);
    if ui.checkbox(&mut on, text).changed() {
        if on {
            set.insert(value);
        } else {
            set.remove(&value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn chips_combine_with_and_choices_with_or() {
        let mut db = Db::open_in_memory().unwrap();
        let board = db.ensure_board("p", "Demo").unwrap();
        let col = db.load_board(board.id).unwrap().columns[0].id;
        let mut a = db.create_ticket(col, "a").unwrap();
        a.priority = Priority::High;
        a.assignee = "amy".into();
        a.due_date = Some("2000-01-01".into());
        db.update_ticket(&a).unwrap();
        let mut b = db.create_ticket(col, "b").unwrap();
        b.kind = TicketKind::Bug;
        db.update_ticket(&b).unwrap();
        let data = db.load_board(board.id).unwrap();
        let shown = |f: &Filter| -> Vec<String> {
            data.tickets.iter().filter(|t| f.matches(&data, t)).map(|t| t.title.clone()).collect()
        };

        let mut f = Filter::default();
        assert!(!f.active());
        assert_eq!(shown(&f), ["a", "b"]);
        f.priorities.extend([Priority::High, Priority::Medium]);
        assert_eq!(shown(&f), ["a", "b"]);
        f.kinds.insert(TicketKind::Bug);
        assert_eq!(shown(&f), ["b"]);
        f.clear();
        f.assignees.insert(String::new());
        assert_eq!(shown(&f), ["b"]);
        f.clear();
        f.overdue = true;
        assert_eq!(shown(&f), ["a"]);
        f.clear();
        f.hits = Some(HashSet::from([b.id]));
        assert!(f.active());
        assert_eq!(shown(&f), ["b"]);
    }

    #[test]
    fn chips_round_trip_through_prefs() {
        let mut f = Filter::default();
        f.labels.extend([3, 1]);
        f.priorities.insert(Priority::Urgent);
        f.kinds.insert(TicketKind::Bug);
        f.assignees.extend(["amy".to_string(), String::new()]);
        f.overdue = true;
        f.query = "not kept".into();
        let json = serde_json::to_string(&f.prefs()).unwrap();
        let mut g = Filter::default();
        g.set_prefs(&serde_json::from_str(&json).unwrap());
        assert_eq!(g.prefs(), f.prefs());
        assert!(g.query.is_empty());
        // Unknown values from a newer or edited save are skipped.
        g.set_prefs(&serde_json::from_str(r#"{"priorities":["urgent","bogus"]}"#).unwrap());
        assert_eq!(g.priorities, HashSet::from([Priority::Urgent]));
        assert!(g.labels.is_empty() && !g.overdue);
    }

    #[test]
    fn a_pending_search_runs_once_when_due() {
        let mut f = Filter { pending: Some(1.0), ..Filter::default() };
        assert!(!f.take_due(0.9));
        assert!(f.take_due(1.0));
        assert!(!f.take_due(2.0));
    }
}
