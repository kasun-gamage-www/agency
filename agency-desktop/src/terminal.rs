//! Embedded terminals: a shell running in a pseudo-terminal (ConPTY on
//! Windows), parsed by `vt100` and painted as a character grid with egui.

use eframe::egui::{self, text::LayoutJob, Color32, FontId, Key, Modifiers, Sense, TextFormat};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const SCROLLBACK: usize = 10_000;

/// Handles the escape sequences vt100 leaves to its embedder: the window title,
/// and status queries that must be answered (ConPTY waits for a cursor
/// position report before it starts drawing).
#[derive(Default)]
struct Callbacks {
    title: Option<String>,
    replies: Vec<u8>,
}

impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.replies.extend(format!("\x1b[{};{}R", row + 1, col + 1).bytes());
            }
            (None, 'n', 5) => self.replies.extend(b"\x1b[0n"),
            (None, 'c', 0) => self.replies.extend(b"\x1b[?1;2c"),
            _ => {}
        }
    }
}

type Parser = vt100::Parser<Callbacks>;

/// A selection in visible-screen cells, normalised so `start <= end`.
#[derive(Clone, Copy, PartialEq)]
struct Selection {
    start: (u16, u16),
    end: (u16, u16),
}

pub struct Terminal {
    parser: Arc<Mutex<Parser>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    size: (u16, u16),
    exited: Arc<AtomicBool>,
    output_gen: Arc<AtomicU64>,
    seen_gen: u64,
    drag_from: Option<(u16, u16)>,
    selection: Option<Selection>,
    /// Take keyboard focus the next time the terminal is drawn (new or selected tab).
    pub focus_requested: bool,
    /// Whether the terminal had keyboard focus when last drawn.
    focused: bool,
}

impl Terminal {
    pub fn spawn(cwd: &Path, ctx: egui::Context) -> Result<Self, String> {
        let (rows, cols) = (24, 80);
        let pair = native_pty_system()
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| format!("could not open a pseudo-terminal: {e}"))?;
        let mut cmd = shell_command();
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("could not start the shell: {e}"))?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer().map_err(|e| e.to_string())?));

        let parser = Arc::new(Mutex::new(Parser::new_with_callbacks(rows, cols, SCROLLBACK, Callbacks::default())));
        let exited = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));

        {
            let (parser, writer, output_gen, ctx) = (parser.clone(), writer.clone(), output_gen.clone(), ctx.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let replies = {
                        let mut p = parser.lock().unwrap();
                        p.process(&buf[..n]);
                        std::mem::take(&mut p.callbacks_mut().replies)
                    };
                    if !replies.is_empty() {
                        let mut w = writer.lock().unwrap();
                        let _ = w.write_all(&replies).and_then(|_| w.flush());
                    }
                    output_gen.fetch_add(1, Ordering::Relaxed);
                    ctx.request_repaint();
                }
            });
        }
        {
            // ConPTY keeps the output pipe open after the shell exits, so the
            // reader never sees EOF; watch the process itself instead.
            let exited = exited.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                exited.store(true, Ordering::Relaxed);
                ctx.request_repaint();
            });
        }

        Ok(Self {
            parser,
            writer,
            master: pair.master,
            killer,
            size: (rows, cols),
            exited,
            output_gen,
            seen_gen: 0,
            drag_from: None,
            selection: None,
            focus_requested: true,
            focused: false,
        })
    }

    pub fn is_alive(&self) -> bool {
        !self.exited.load(Ordering::Relaxed)
    }

    pub fn has_unseen_output(&self) -> bool {
        self.output_gen.load(Ordering::Relaxed) != self.seen_gen
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn mark_seen(&mut self) {
        self.seen_gen = self.output_gen.load(Ordering::Relaxed);
    }

    /// The title the shell set via OSC 0/2, if any.
    pub fn title(&self) -> Option<String> {
        self.parser.lock().unwrap().callbacks().title.clone()
    }

    pub fn write(&self, bytes: &[u8]) {
        let mut w = self.writer.lock().unwrap();
        let _ = w.write_all(bytes).and_then(|_| w.flush());
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        if (rows, cols) == self.size || rows == 0 || cols == 0 {
            return;
        }
        self.size = (rows, cols);
        self.selection = None;
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        self.parser.lock().unwrap().screen_mut().set_size(rows, cols);
    }

    #[cfg(test)]
    fn contents(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.killer.kill();
    }
}

fn shell_command() -> CommandBuilder {
    #[cfg(windows)]
    {
        let mut cmd = CommandBuilder::new("powershell.exe");
        cmd.arg("-NoLogo");
        cmd
    }
    #[cfg(not(windows))]
    {
        CommandBuilder::new(std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into()))
    }
}

// ------------------------------------------------------------------ widget

/// Paints the terminal into all available space and forwards input to it
/// while it has keyboard focus.
pub fn terminal_ui(ui: &mut egui::Ui, term: &mut Terminal) {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let cell_w = ui.fonts(|f| f.glyph_width(&font, 'M')).max(1.0);
    let cell_h = ui.fonts(|f| f.row_height(&font)).max(1.0);
    let avail = ui.available_size();
    let rows = ((avail.y / cell_h).floor() as u16).max(2);
    let cols = ((avail.x / cell_w).floor() as u16).max(10);
    term.resize(rows, cols);

    let (rect, resp) = ui.allocate_exact_size(avail, Sense::click_and_drag());
    let id = resp.id;
    let origin = rect.min;
    let cell_at = |pos: egui::Pos2| -> (u16, u16) {
        let r = ((pos.y - origin.y) / cell_h).floor().clamp(0.0, (rows - 1) as f32) as u16;
        let c = ((pos.x - origin.x) / cell_w).round().clamp(0.0, cols as f32) as u16;
        (r, c)
    };

    // Take focus on click, or when the tab was just opened or picked; never by itself,
    // so keyboard use elsewhere in the app isn't captured.
    if resp.clicked() || resp.drag_started() || resp.secondary_clicked() || std::mem::take(&mut term.focus_requested) {
        resp.request_focus();
    }
    if resp.drag_started() {
        term.drag_from = resp.interact_pointer_pos().map(cell_at);
        term.selection = None;
    }
    if resp.dragged() {
        if let (Some(from), Some(pos)) = (term.drag_from, resp.interact_pointer_pos()) {
            let to = cell_at(pos);
            let (start, end) = if from <= to { (from, to) } else { (to, from) };
            term.selection = (start != end).then_some(Selection { start, end });
        }
    }
    if resp.clicked() {
        term.selection = None;
    }

    // Tab and Escape belong to the shell (completion, vi, PSReadLine), so leaving takes
    // Shift+Esc or Ctrl+Tab.
    let mut focused = resp.has_focus();
    if focused
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::SHIFT, egui::Key::Escape)
                || i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab)
        })
    {
        resp.surrender_focus();
        focused = false;
    }
    term.focused = focused;
    if focused {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
            )
        });
    }

    let parser = term.parser.clone();
    let mut p = parser.lock().unwrap();

    // Mouse wheel: scrollback on the normal screen, arrow keys in full-screen apps.
    if resp.hovered() {
        let dy = ui.input(|i| i.raw_scroll_delta.y);
        let lines = (dy / cell_h).round() as i32;
        if lines != 0 {
            if p.screen().alternate_screen() {
                let seq: &[u8] = if lines > 0 { b"\x1b[A" } else { b"\x1b[B" };
                term.write(&seq.repeat(lines.unsigned_abs() as usize));
            } else {
                let cur = p.screen().scrollback() as i64;
                p.screen_mut().set_scrollback((cur + lines as i64).max(0) as usize);
                term.selection = None;
            }
        }
    }

    if focused {
        let events = ui.input(|i| i.events.clone());
        let mut out = Vec::new();
        for ev in &events {
            match ev {
                egui::Event::Copy => match term.selection {
                    Some(sel) => copy_selection(ui, p.screen(), sel),
                    None => out.push(0x03),
                },
                egui::Event::Paste(text) => out.extend(paste_bytes(text, p.screen().bracketed_paste())),
                other => {
                    if let Some(bytes) = input_to_bytes(other, p.screen().application_cursor()) {
                        out.extend(bytes);
                    }
                }
            }
        }
        if !out.is_empty() {
            p.screen_mut().set_scrollback(0);
            term.selection = None;
            term.write(&out);
        }
    }

    resp.context_menu(|ui| {
        if ui.add_enabled(term.selection.is_some(), egui::Button::new("Copy")).clicked() {
            if let Some(sel) = term.selection {
                copy_selection(ui, p.screen(), sel);
            }
            ui.close_menu();
        }
        if ui.button("Clear screen").clicked() {
            p.process(b"\x1b[H\x1b[2J");
            term.write(b"\x0c");
            ui.close_menu();
        }
    });

    paint(ui, rect, &font, cell_w, cell_h, p.screen(), term.selection, focused);

    if focused {
        let (cr, cc) = p.screen().cursor_position();
        let cursor = egui::Rect::from_min_size(
            origin + egui::vec2(cc as f32 * cell_w, cr as f32 * cell_h),
            egui::vec2(cell_w, cell_h),
        );
        ui.output_mut(|o| o.ime = Some(egui::output::IMEOutput { rect, cursor_rect: cursor }));
    }
    drop(p);

    if !term.is_alive() {
        let painter = ui.painter_at(rect);
        let band = egui::Rect::from_min_size(
            egui::pos2(rect.left(), rect.bottom() - cell_h * 1.6),
            egui::vec2(rect.width(), cell_h * 1.6),
        );
        painter.rect_filled(band, 0.0, Color32::from_black_alpha(200));
        painter.text(
            band.center(),
            egui::Align2::CENTER_CENTER,
            "[process exited]",
            font.clone(),
            Color32::LIGHT_GRAY,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint(
    ui: &egui::Ui,
    rect: egui::Rect,
    font: &FontId,
    cell_w: f32,
    cell_h: f32,
    screen: &vt100::Screen,
    selection: Option<Selection>,
    focused: bool,
) {
    let painter = ui.painter_at(rect);
    let default_bg = ui.visuals().extreme_bg_color;
    let default_fg = ui.visuals().text_color();
    let sel_bg = ui.visuals().selection.bg_fill;
    painter.rect_filled(rect, 0.0, default_bg);

    let (rows, cols) = screen.size();
    let in_selection = |r: u16, c: u16| {
        selection.is_some_and(|s| (r, c) >= s.start && (r, c) < s.end)
    };

    for r in 0..rows {
        let y = rect.top() + r as f32 * cell_h;
        let mut job = LayoutJob::default();
        let mut c = 0;
        while c < cols {
            let Some(cell) = screen.cell(r, c) else { break };
            let width = if cell.is_wide() { 2 } else { 1 };
            if cell.is_wide_continuation() {
                c += 1;
                continue;
            }
            let (mut fg, mut bg) = (
                to_color(cell.fgcolor(), default_fg),
                to_color(cell.bgcolor(), default_bg),
            );
            if cell.bold() {
                if let vt100::Color::Idx(i @ 0..=7) = cell.fgcolor() {
                    fg = palette(i + 8);
                }
            }
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.dim() {
                fg = fg.gamma_multiply(0.6);
            }
            if in_selection(r, c) {
                bg = sel_bg;
            }
            if bg != default_bg {
                let x = rect.left() + c as f32 * cell_w;
                painter.rect_filled(
                    egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(cell_w * width as f32, cell_h)),
                    0.0,
                    bg,
                );
            }
            let text = if cell.has_contents() { cell.contents() } else { " " };
            let format = TextFormat {
                font_id: font.clone(),
                color: fg,
                italics: cell.italic(),
                underline: if cell.underline() { egui::Stroke::new(1.0_f32, fg) } else { egui::Stroke::NONE },
                ..Default::default()
            };
            // Pad wide glyphs to two cells when the font renders them narrower.
            job.append(text, 0.0, format.clone());
            if width == 2 {
                let drawn = ui.fonts(|f| f.layout_no_wrap(text.to_string(), font.clone(), fg).size().x);
                if drawn < cell_w * 1.5 {
                    job.append(" ", 0.0, format);
                }
            }
            c += width;
        }
        let galley = ui.fonts(|f| f.layout_job(job));
        painter.galley(egui::pos2(rect.left(), y), galley, default_fg);
    }

    if !screen.hide_cursor() && screen.scrollback() == 0 {
        let (cr, cc) = screen.cursor_position();
        let cursor = egui::Rect::from_min_size(
            egui::pos2(rect.left() + cc as f32 * cell_w, rect.top() + cr as f32 * cell_h),
            egui::vec2(cell_w, cell_h),
        );
        let color = default_fg.gamma_multiply(if focused { 0.6 } else { 0.35 });
        if focused {
            painter.rect_filled(cursor, 0.0, color);
        } else {
            painter.rect_stroke(cursor, 0.0, egui::Stroke::new(1.0_f32, color), egui::StrokeKind::Inside);
        }
    }
}

fn copy_selection(ui: &egui::Ui, screen: &vt100::Screen, sel: Selection) {
    let text = screen.contents_between(sel.start.0, sel.start.1, sel.end.0, sel.end.1);
    ui.ctx().copy_text(text);
}

fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    // Terminals send carriage returns for line breaks.
    let body = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{body}\x1b[201~").into_bytes()
    } else {
        body.into_bytes()
    }
}

/// Translates a keyboard event into the bytes a VT terminal would send.
fn input_to_bytes(event: &egui::Event, app_cursor: bool) -> Option<Vec<u8>> {
    match event {
        egui::Event::Text(t) => Some(t.as_bytes().to_vec()),
        egui::Event::Ime(egui::ImeEvent::Commit(t)) => Some(t.as_bytes().to_vec()),
        egui::Event::Cut => Some(vec![0x18]),
        egui::Event::Key { key, pressed: true, modifiers, .. } => key_bytes(*key, *modifiers, app_cursor),
        _ => None,
    }
}

fn key_bytes(key: Key, m: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    // xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl.
    let modp = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8;
    let cursor = |c: char| -> Vec<u8> {
        if modp > 1 {
            format!("\x1b[1;{modp}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if modp > 1 {
            format!("\x1b[{n};{modp}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    let bytes = match key {
        Key::Enter => b"\r".to_vec(),
        Key::Backspace if m.ctrl => vec![0x08],
        Key::Backspace => vec![0x7f],
        Key::Tab if m.shift => b"\x1b[Z".to_vec(),
        Key::Tab => b"\t".to_vec(),
        Key::Escape => vec![0x1b],
        Key::ArrowUp => cursor('A'),
        Key::ArrowDown => cursor('B'),
        Key::ArrowRight => cursor('C'),
        Key::ArrowLeft => cursor('D'),
        Key::Home => cursor('H'),
        Key::End => cursor('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F1 => b"\x1bOP".to_vec(),
        Key::F2 => b"\x1bOQ".to_vec(),
        Key::F3 => b"\x1bOR".to_vec(),
        Key::F4 => b"\x1bOS".to_vec(),
        Key::F5 => tilde(15),
        Key::F6 => tilde(17),
        Key::F7 => tilde(18),
        Key::F8 => tilde(19),
        Key::F9 => tilde(20),
        Key::F10 => tilde(21),
        Key::F11 => tilde(23),
        Key::F12 => tilde(24),
        // Ctrl+letter → control character. egui sends no Text event for these.
        k if m.ctrl && !m.alt => {
            let name = k.name();
            let ch = name.chars().next().filter(|_| name.len() == 1)?;
            match ch {
                'A'..='Z' => vec![ch as u8 - b'A' + 1],
                '[' => vec![0x1b],
                '\\' => vec![0x1c],
                ']' => vec![0x1d],
                _ => return None,
            }
        }
        // Alt+letter → ESC prefix (meta).
        k if m.alt && !m.ctrl => {
            let name = k.name();
            let ch = name.chars().next().filter(|_| name.len() == 1)?;
            let ch = if m.shift { ch } else { ch.to_ascii_lowercase() };
            format!("\x1b{ch}").into_bytes()
        }
        _ => return None,
    };
    Some(bytes)
}

fn to_color(c: vt100::Color, default: Color32) -> Color32 {
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => palette(i),
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

/// The xterm 256-colour palette.
fn palette(i: u8) -> Color32 {
    const BASE: [(u8, u8, u8); 16] = [
        (0x1e, 0x1e, 0x1e),
        (0xcd, 0x31, 0x31),
        (0x0d, 0xbc, 0x79),
        (0xe5, 0xe5, 0x10),
        (0x24, 0x72, 0xc8),
        (0xbc, 0x3f, 0xbc),
        (0x11, 0xa8, 0xcd),
        (0xcc, 0xcc, 0xcc),
        (0x66, 0x66, 0x66),
        (0xf1, 0x4c, 0x4c),
        (0x23, 0xd1, 0x8b),
        (0xf5, 0xf5, 0x43),
        (0x3b, 0x8e, 0xea),
        (0xd6, 0x70, 0xd6),
        (0x29, 0xb8, 0xdb),
        (0xf2, 0xf2, 0xf2),
    ];
    match i {
        0..=15 => {
            let (r, g, b) = BASE[i as usize];
            Color32::from_rgb(r, g, b)
        }
        16..=231 => {
            let n = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Color32::from_rgb(level(n / 36), level((n / 6) % 6), level(n % 6))
        }
        232..=255 => {
            let v = 8 + (i - 232) * 10;
            Color32::from_rgb(v, v, v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn key(key: Key, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    #[test]
    fn key_mapping() {
        let none = Modifiers::NONE;
        assert_eq!(input_to_bytes(&key(Key::Enter, none), false), Some(b"\r".to_vec()));
        assert_eq!(input_to_bytes(&key(Key::ArrowUp, none), false), Some(b"\x1b[A".to_vec()));
        assert_eq!(input_to_bytes(&key(Key::ArrowUp, none), true), Some(b"\x1bOA".to_vec()));
        assert_eq!(input_to_bytes(&key(Key::ArrowLeft, Modifiers::CTRL), false), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(input_to_bytes(&key(Key::D, Modifiers::CTRL), false), Some(vec![0x04]));
        assert_eq!(input_to_bytes(&key(Key::Delete, none), false), Some(b"\x1b[3~".to_vec()));
        assert_eq!(input_to_bytes(&key(Key::B, Modifiers::ALT), false), Some(b"\x1bb".to_vec()));
        assert_eq!(input_to_bytes(&egui::Event::Text("é".into()), false), Some("é".as_bytes().to_vec()));
        assert_eq!(input_to_bytes(&key(Key::A, none), false), None, "plain letters arrive as Text");
    }

    #[test]
    fn paste_wrapping() {
        assert_eq!(paste_bytes("a\nb", false), b"a\rb".to_vec());
        assert_eq!(paste_bytes("x", true), b"\x1b[200~x\x1b[201~".to_vec());
    }

    #[test]
    fn colour_palette() {
        assert_eq!(palette(16), Color32::from_rgb(0, 0, 0));
        assert_eq!(palette(231), Color32::from_rgb(255, 255, 255));
        assert_eq!(palette(232), Color32::from_rgb(8, 8, 8));
        assert_eq!(to_color(vt100::Color::Rgb(1, 2, 3), Color32::RED), Color32::from_rgb(1, 2, 3));
    }

    #[test]
    fn device_status_reply() {
        let mut p = Parser::new_with_callbacks(5, 20, 0, Callbacks::default());
        p.process(b"ab\x1b[6n\x1b]0;my title\x07");
        assert_eq!(p.callbacks().replies, b"\x1b[1;3R".to_vec());
        assert_eq!(p.callbacks().title.as_deref(), Some("my title"));
    }

    #[test]
    fn shell_runs_commands() {
        let dir = std::env::temp_dir();
        let term = Terminal::spawn(&dir, egui::Context::default()).expect("spawn shell");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut sent = false;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
            if !sent && term.has_unseen_output() {
                term.write(b"echo agency-$((40+2))\r");
                #[cfg(windows)]
                term.write(b"echo agency-$(40+2)\r");
                sent = true;
            }
            if term.contents().contains("agency-42") {
                return;
            }
        }
        panic!("shell output never appeared:\n{}", term.contents());
    }
}
