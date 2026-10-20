//! Small widgets shared across views: modal dialogs and empty states.

use crate::theme::palette as pal;
use eframe::egui::{self, Color32, Id, Key, RichText};

/// What a confirmation dialog says, and how its confirm button looks.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfirmSpec {
    pub title: String,
    pub message: String,
    /// The confirm button's label, naming the action ("Delete branch", "Merge").
    pub button: String,
    /// Draws the confirm button in red, for actions that lose data.
    pub danger: bool,
}

impl ConfirmSpec {
    pub fn danger(title: impl Into<String>, message: impl Into<String>, button: impl Into<String>) -> Self {
        Self { title: title.into(), message: message.into(), button: button.into(), danger: true }
    }

    pub fn plain(title: impl Into<String>, message: impl Into<String>, button: impl Into<String>) -> Self {
        Self { title: title.into(), message: message.into(), button: button.into(), danger: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ModalResult {
    Pending,
    Confirmed,
    Cancelled,
}

/// A blocking confirmation dialog. Esc or a click outside cancels; Enter confirms.
///
/// `armed` starts false and is set after the first frame, so the key press that opened
/// the dialog (Enter, or Delete on the board) cannot also confirm it.
pub fn confirm_modal(ctx: &egui::Context, id: impl std::hash::Hash, spec: &ConfirmSpec, armed: &mut bool) -> ModalResult {
    let resp = egui::Modal::new(Id::new(("confirm", id))).show(ctx, |ui| {
        ui.set_max_width(440.0);
        ui.heading(&spec.title);
        ui.add_space(6.0);
        ui.label(&spec.message);
        ui.add_space(14.0);
        let mut result = ModalResult::Pending;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.add(primary_button(&spec.button, spec.danger)).clicked() {
                result = ModalResult::Confirmed;
            }
            if ui.button("Cancel").clicked() {
                result = ModalResult::Cancelled;
            }
            ui.weak("Enter / Esc");
        });
        result
    });
    let mut result = resp.inner;
    if result == ModalResult::Pending {
        if resp.should_close() {
            result = ModalResult::Cancelled;
        } else if *armed && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter)) {
            result = ModalResult::Confirmed;
        }
    }
    *armed = true;
    result
}

/// A blocking error dialog. Returns true once the user dismisses it (OK, Enter or Esc).
pub fn error_modal(ctx: &egui::Context, text: &str) -> bool {
    let resp = egui::Modal::new(Id::new("error_modal")).show(ctx, |ui| {
        ui.set_max_width(560.0);
        ui.heading(RichText::new("Something went wrong").color(pal().red));
        ui.add_space(6.0);
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            ui.label(RichText::new(text).monospace());
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let ok = ui.add(primary_button("OK", false)).clicked();
            if ui.button("Copy").on_hover_text("Copy the error text").clicked() {
                ui.ctx().copy_text(text.to_string());
            }
            ok
        })
        .inner
    });
    resp.inner || resp.should_close() || ctx.input(|i| i.key_pressed(Key::Enter))
}

/// A dialog that asks for one line of text, such as a project name. Returns
/// `Some(Some(text))` when submitted, `Some(None)` when cancelled, `None` while open.
pub fn prompt_modal(ctx: &egui::Context, title: &str, label: &str, button: &str, text: &mut String) -> Option<Option<String>> {
    let resp = egui::Modal::new(Id::new(("prompt", title))).show(ctx, |ui| {
        ui.set_min_width(320.0);
        ui.heading(title);
        ui.add_space(6.0);
        ui.label(label);
        let edit = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY));
        if !edit.has_focus() && !edit.lost_focus() {
            edit.request_focus();
        }
        let valid = !text.trim().is_empty();
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if !valid && !text.is_empty() {
            ui.label(RichText::new("The name can't be blank.").color(pal().red).small());
        }
        ui.add_space(10.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let submit = ui.add_enabled(valid, primary_button(button, false)).clicked() || (enter && valid);
            let cancel = ui.button("Cancel").clicked();
            (submit, cancel)
        })
        .inner
    });
    let (submit, cancel) = resp.inner;
    if submit {
        Some(Some(text.trim().to_string()))
    } else if cancel || resp.should_close() {
        Some(None)
    } else {
        None
    }
}

/// The highlighted button of a dialog: filled with the accent colour, or red for a
/// destructive action.
pub fn primary_button(label: &str, danger: bool) -> egui::Button<'static> {
    let fill = if danger { pal().red } else { pal().blue };
    egui::Button::new(RichText::new(label.to_string()).color(Color32::WHITE).strong()).fill(fill)
}

/// A centred placeholder for an empty list or view.
pub fn empty_state(ui: &mut egui::Ui, title: &str, hint: &str) {
    empty_state_action(ui, title, hint, &[]);
}

/// Like `empty_state`, with buttons underneath. Returns the index of the clicked button.
pub fn empty_state_action(ui: &mut egui::Ui, title: &str, hint: &str, buttons: &[&str]) -> Option<usize> {
    let mut clicked = None;
    ui.vertical_centered(|ui| {
        ui.add_space(40.0);
        ui.label(RichText::new(title).heading().weak());
        if !hint.is_empty() {
            ui.add_space(4.0);
            ui.weak(hint);
        }
        // Stacked rather than in a row, which `vertical_centered` can centre exactly.
        if !buttons.is_empty() {
            ui.add_space(12.0);
        }
        for (i, b) in buttons.iter().enumerate() {
            let button = if i == 0 { primary_button(b, false) } else { egui::Button::new(*b) };
            if ui.add(button).clicked() {
                clicked = Some(i);
            }
        }
        ui.add_space(40.0);
    });
    clicked
}

/// A tinted strip with a hint and an optional button. Returns true when the button is clicked.
pub fn banner(ui: &mut egui::Ui, text: &str, button: Option<&str>) -> bool {
    let mut clicked = false;
    egui::Frame::new()
        .fill(pal().blue.gamma_multiply(0.12))
        .stroke(egui::Stroke::new(1.0_f32, pal().blue.gamma_multiply(0.4)))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("ℹ").color(pal().blue));
                ui.add(egui::Label::new(text).wrap());
                if let Some(label) = button {
                    clicked = ui.button(label).clicked();
                }
            });
        });
    ui.add_space(6.0);
    clicked
}

/// A one-line note for an empty section inside a panel.
pub fn empty_hint(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).weak().italics());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, mut f: impl FnMut(&egui::Context)) {
        let input = egui::RawInput { events, ..Default::default() };
        let _ = ctx.run(input, |ctx| f(ctx));
    }

    fn enter() -> egui::Event {
        egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn enter_on_the_opening_frame_does_not_confirm() {
        let ctx = egui::Context::default();
        let spec = ConfirmSpec::danger("Delete", "Delete it?", "Delete");
        let mut armed = false;
        let mut result = ModalResult::Pending;
        frame(&ctx, vec![enter()], |ctx| result = confirm_modal(ctx, 1, &spec, &mut armed));
        assert_eq!(result, ModalResult::Pending);
        assert!(armed);
        frame(&ctx, vec![enter()], |ctx| result = confirm_modal(ctx, 1, &spec, &mut armed));
        assert_eq!(result, ModalResult::Confirmed);
    }

    #[test]
    fn escape_cancels() {
        let ctx = egui::Context::default();
        let spec = ConfirmSpec::plain("Merge", "Merge it?", "Merge");
        let mut armed = false;
        let mut result = ModalResult::Pending;
        frame(&ctx, vec![], |ctx| result = confirm_modal(ctx, 2, &spec, &mut armed));
        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&ctx, vec![esc], |ctx| result = confirm_modal(ctx, 2, &spec, &mut armed));
        assert_eq!(result, ModalResult::Cancelled);
    }
}
