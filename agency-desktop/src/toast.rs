//! Short notifications in the bottom-right corner, saying what an action did.
//!
//! A toast fades out by itself (errors stay longer) and pauses while hovered. One can
//! carry a button such as "Undo"; `Toasts::show` returns that action when clicked.

use crate::theme::palette as pal;
use eframe::egui::{self, RichText};
use std::time::Duration;

const MAX_SHOWN: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToastKind {
    Success,
    Info,
    Error,
}

impl ToastKind {
    fn seconds(self) -> f32 {
        match self {
            ToastKind::Error => 8.0,
            _ => 4.0,
        }
    }
}

/// What a toast's button does; the app carries it out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToastAction {
    OpenActivity,
    BoardUndo,
}

struct Toast {
    kind: ToastKind,
    text: String,
    button: Option<(&'static str, ToastAction)>,
    remaining: f32,
}

#[derive(Default)]
pub struct Toasts {
    items: Vec<Toast>,
}

impl Toasts {
    pub fn push(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.push_with(kind, text, None);
    }

    pub fn push_with(&mut self, kind: ToastKind, text: impl Into<String>, button: Option<(&'static str, ToastAction)>) {
        let text = text.into();
        // The same message again (say, a repeated failure) restarts the old toast instead of stacking.
        self.items.retain(|t| t.text != text);
        self.items.push(Toast { kind, text, button, remaining: kind.seconds() });
        if self.items.len() > MAX_SHOWN {
            self.items.remove(0);
        }
    }

    #[cfg(test)]
    pub fn texts(&self) -> Vec<&str> {
        self.items.iter().map(|t| t.text.as_str()).collect()
    }

    /// Draws the toasts and ages them. Returns the action of a clicked button, if any.
    pub fn show(&mut self, ctx: &egui::Context) -> Option<ToastAction> {
        if self.items.is_empty() {
            return None;
        }
        let dt = ctx.input(|i| i.stable_dt).min(0.1);
        let mut clicked = None;
        let mut dismissed = Vec::new();
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-14.0, -14.0])
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                for (i, t) in self.items.iter_mut().enumerate() {
                    let (icon, color) = match t.kind {
                        ToastKind::Success => ("✔", pal().green),
                        ToastKind::Info => ("ℹ", pal().blue),
                        ToastKind::Error => ("⚠", pal().red),
                    };
                    let frame = egui::Frame::popup(ui.style()).stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.6)));
                    let resp = frame
                        .show(ui, |ui| {
                            ui.set_min_width(240.0);
                            ui.set_max_width(380.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(icon).color(color).strong());
                                ui.add(egui::Label::new(&t.text).wrap());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("×").on_hover_text("Dismiss").clicked() {
                                        dismissed.push(i);
                                    }
                                    if let Some((label, action)) = t.button {
                                        if ui.small_button(label).clicked() {
                                            clicked = Some(action);
                                            dismissed.push(i);
                                        }
                                    }
                                });
                            });
                        })
                        .response;
                    // Reading a toast keeps it on screen.
                    if !resp.contains_pointer() {
                        t.remaining -= dt;
                    }
                    ui.add_space(6.0);
                }
            });
        let mut i = 0;
        self.items.retain(|t| {
            let keep = t.remaining > 0.0 && !dismissed.contains(&i);
            i += 1;
            keep
        });
        if !self.items.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        clicked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_replace_and_the_oldest_drop_off() {
        let mut toasts = Toasts::default();
        for n in 0..6 {
            toasts.push(ToastKind::Info, format!("t{n}"));
        }
        toasts.push(ToastKind::Error, "t3");
        assert_eq!(toasts.texts(), ["t2", "t4", "t5", "t3"]);
    }

    #[test]
    fn toasts_expire() {
        let ctx = egui::Context::default();
        let mut toasts = Toasts::default();
        toasts.push(ToastKind::Success, "done");
        for _ in 0..60 {
            let input = egui::RawInput { predicted_dt: 0.1, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                toasts.show(ctx);
            });
        }
        assert!(toasts.texts().is_empty());
    }
}
