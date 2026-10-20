//! Creating one branch as a `git worktree` across the repositories of a project.
//!
//! The dialog here only collects a `WorktreeRequest`; `app.rs` runs it on a background
//! thread and reports each repository to the Activity panel on its own.

use eframe::egui::{self, Color32, RichText, TextStyle};
use std::path::{Path, PathBuf};

/// Folder beside the repositories that holds worktrees unless the user picks another.
pub const DEFAULT_LOCATION: &str = "z-work-trees";

const RED: Color32 = Color32::from_rgb(0xe0, 0x55, 0x55);

/// Why `name` is not a valid branch name, following the rules of
/// `git check-ref-format --branch`. `None` means it looks valid; git has the final say.
pub fn branch_name_error(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("Enter a branch name.");
    }
    if name == "@" {
        return Some("'@' is not a valid branch name.");
    }
    if name.starts_with('-') {
        return Some("A branch name cannot start with '-'.");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Some("A branch name cannot start or end with '/'.");
    }
    if name.ends_with('.') {
        return Some("A branch name cannot end with '.'.");
    }
    if name.contains("..") {
        return Some("A branch name cannot contain '..'.");
    }
    if name.contains("//") {
        return Some("A branch name cannot contain '//'.");
    }
    if name.contains("@{") {
        return Some("A branch name cannot contain '@{'.");
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Some("A branch name cannot contain spaces or control characters.");
    }
    if name.chars().any(|c| matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')) {
        return Some("A branch name cannot contain ~ ^ : ? * [ or \\.");
    }
    for part in name.split('/') {
        if part.starts_with('.') {
            return Some("No part of a branch name can start with '.'.");
        }
        if part.ends_with(".lock") {
            return Some("No part of a branch name can end with '.lock'.");
        }
    }
    None
}

/// One folder name for a branch: slashes and other characters a path cannot hold
/// become `-`, so `feature/login` lands in `feature-login` rather than nested folders.
pub fn folder_name(branch: &str) -> Option<String> {
    let folder: String = branch
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '-'
            } else {
                c
            }
        })
        .collect();
    if folder.is_empty() || folder == "." || folder == ".." {
        None
    } else {
        Some(folder)
    }
}

/// `<location>/<folder>/<repository name>`. An absolute location is used as given; a
/// relative one is taken from the repository's parent folder, so sibling repositories
/// share one root such as `<workspace>/z-work-trees`.
pub fn destination(repo: &Path, location: &str, folder: &str) -> PathBuf {
    let location = Path::new(location.trim());
    let base = if location.is_absolute() {
        location.to_path_buf()
    } else {
        repo.parent().unwrap_or(repo).join(location)
    };
    base.join(folder).join(repo_name(repo))
}

/// Everything needed to create the worktrees, as confirmed in the dialog.
#[derive(Clone, Debug)]
pub struct WorktreeRequest {
    /// Project the dialog was opened from; `None` for a single repository.
    pub project: Option<usize>,
    /// Name for the project the new worktrees are grouped into, if `add_project`.
    pub project_name: String,
    pub repos: Vec<PathBuf>,
    pub branch: String,
    /// Folder under `location` that holds one subfolder per repository.
    pub folder: String,
    /// Branch, tag or commit the new branch starts from; `None` is each repository's HEAD.
    pub start_point: Option<String>,
    pub fetch_first: bool,
    pub location: String,
    pub add_project: bool,
}

impl WorktreeRequest {
    pub fn destination(&self, repo: &Path) -> PathBuf {
        destination(repo, &self.location, &self.folder)
    }
}

#[derive(Clone, Debug)]
pub enum WorktreeAction {
    Create(WorktreeRequest),
    /// Pick the location with a folder dialog.
    Browse,
    /// Make this location the default for every project.
    SaveDefault(String),
    Close,
}

/// State of the New-worktree dialog.
pub struct WorktreeDialog {
    pub project: Option<usize>,
    /// Project or repository name: shown in the title and the start of the new project's name.
    pub base_name: String,
    /// Candidate repositories and whether each is ticked.
    pub repos: Vec<(PathBuf, bool)>,
    pub name: String,
    pub start_point: String,
    pub fetch_first: bool,
    pub location: String,
    pub add_project: bool,
    focused: bool,
}

impl WorktreeDialog {
    pub fn new(project: Option<usize>, base_name: String, repos: Vec<PathBuf>, location: String) -> Self {
        Self {
            project,
            base_name,
            repos: repos.into_iter().map(|r| (r, true)).collect(),
            name: String::new(),
            start_point: String::new(),
            fetch_first: false,
            location,
            add_project: true,
            focused: false,
        }
    }

    /// `<project> – <name>`: the project the new worktrees are grouped into.
    pub fn project_name(&self) -> String {
        format!("{} – {}", self.base_name, self.name.trim())
    }

    /// The request the dialog describes, or `None` while it is incomplete or invalid.
    pub fn request(&self) -> Option<WorktreeRequest> {
        let branch = self.name.trim().to_string();
        if branch_name_error(&branch).is_some() {
            return None;
        }
        let folder = folder_name(&branch)?;
        let repos: Vec<PathBuf> = self.repos.iter().filter(|(_, on)| *on).map(|(r, _)| r.clone()).collect();
        if repos.is_empty() {
            return None;
        }
        let start_point = Some(self.start_point.trim()).filter(|s| !s.is_empty()).map(str::to_string);
        let location = match self.location.trim() {
            "" => DEFAULT_LOCATION.to_string(),
            l => l.to_string(),
        };
        Some(WorktreeRequest {
            project: self.project,
            project_name: self.project_name(),
            repos,
            branch,
            folder,
            start_point,
            fetch_first: self.fetch_first,
            location,
            add_project: self.add_project,
        })
    }
}

/// Draws the dialog and reports what the user did through `acts`.
pub fn dialog_ui(ctx: &egui::Context, dlg: &mut WorktreeDialog, acts: &mut Vec<WorktreeAction>) {
    let mut open = true;
    let (mut create, mut cancel, mut enter) = (false, false, false);
    egui::Window::new(format!("New worktree in \"{}\"", dlg.base_name))
        .id(egui::Id::new("worktree_dialog"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(620.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            let name = dlg.name.trim().to_string();
            let name_error = branch_name_error(&name);
            let folder = folder_name(&name);
            egui::Grid::new("worktree_fields").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                ui.label("Branch and worktree name");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut dlg.name)
                        .font(TextStyle::Monospace)
                        .desired_width(360.0)
                        .hint_text("feature/login"),
                );
                if !dlg.focused {
                    resp.request_focus();
                    dlg.focused = true;
                }
                enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.end_row();

                ui.label("");
                match (&name_error, &folder) {
                    (Some(err), _) if !name.is_empty() => {
                        ui.colored_label(RED, *err);
                    }
                    (None, Some(f)) if *f != name => {
                        ui.weak(format!("Folder: {f}"));
                    }
                    _ => {
                        ui.weak("Created as a new branch in every ticked repository.");
                    }
                }
                ui.end_row();

                ui.label("Start point");
                ui.add(
                    egui::TextEdit::singleline(&mut dlg.start_point)
                        .font(TextStyle::Monospace)
                        .desired_width(360.0)
                        .hint_text("branch, tag or commit – blank uses each repository's current HEAD"),
                );
                ui.end_row();

                ui.label("");
                ui.checkbox(&mut dlg.fetch_first, "Fetch first").on_hover_text(
                    "Run git fetch --all --prune in each repository before creating its worktree, \
                     so a remote start point such as origin/main is current.",
                );
                ui.end_row();

                ui.label("Location");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut dlg.location).desired_width(240.0));
                    if ui.button("Browse…").clicked() {
                        acts.push(WorktreeAction::Browse);
                    }
                    let has_location = !dlg.location.trim().is_empty();
                    if ui
                        .add_enabled(has_location, egui::Button::new("Save as default"))
                        .on_hover_text("Use this location for every project")
                        .clicked()
                    {
                        acts.push(WorktreeAction::SaveDefault(dlg.location.trim().to_string()));
                    }
                });
                ui.end_row();

                ui.label("");
                ui.weak(if Path::new(dlg.location.trim()).is_absolute() {
                    "Absolute: used as given for every repository."
                } else {
                    "Relative: resolved against each repository's parent folder."
                });
                ui.end_row();
            });

            ui.separator();
            let location = dlg.location.clone();
            let preview = folder.clone().unwrap_or_else(|| "<name>".to_string());
            if dlg.repos.len() > 1 {
                ui.horizontal(|ui| {
                    ui.strong("Repositories");
                    if ui.small_button("All").clicked() {
                        dlg.repos.iter_mut().for_each(|r| r.1 = true);
                    }
                    if ui.small_button("None").clicked() {
                        dlg.repos.iter_mut().for_each(|r| r.1 = false);
                    }
                });
                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                    for (repo, on) in &mut dlg.repos {
                        ui.horizontal(|ui| {
                            ui.checkbox(on, repo_name(repo));
                            path_hint(ui, &destination(repo, &location, &preview));
                        });
                    }
                });
            } else if let Some((repo, _)) = dlg.repos.first() {
                ui.horizontal(|ui| {
                    ui.strong("Repository");
                    ui.label(repo_name(repo));
                    path_hint(ui, &destination(repo, &location, &preview));
                });
            }

            ui.separator();
            let add_label = format!("Add to the workspace as project \"{}\" and open it", dlg.project_name());
            ui.checkbox(&mut dlg.add_project, add_label);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let valid = name_error.is_none() && folder.is_some() && dlg.repos.iter().any(|(_, on)| *on);
                create = (ui.add_enabled(valid, egui::Button::new("Create")).clicked() || enter) && valid;
                cancel = ui.button("Cancel").clicked();
            });
        });
    if create {
        if let Some(req) = dlg.request() {
            acts.push(WorktreeAction::Create(req));
        }
    }
    if cancel || !open {
        acts.push(WorktreeAction::Close);
    }
}

/// The tail of a path in weak text, with the whole path on hover.
fn path_hint(ui: &mut egui::Ui, path: &Path) {
    let full = path.display().to_string();
    let shown: String = if full.chars().count() > 64 {
        let tail: String = full.chars().rev().take(63).collect::<Vec<_>>().into_iter().rev().collect();
        format!("…{tail}")
    } else {
        full.clone()
    };
    ui.label(RichText::new(shown).weak().small()).on_hover_text(full);
}

pub(crate) fn repo_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_follow_git_rules() {
        for ok in ["main", "feature/login", "AD-12-fix-login", "release-1.2", "a/b/c", "x.y", "v1.0.0"] {
            assert!(branch_name_error(ok).is_none(), "{ok} should be valid");
        }
        for bad in [
            "", " ", "a b", "a\tb", "a..b", "-x", "x/", "/x", "x.lock", "a.lock/b", "a//b", "@", "a~b", "a^b",
            "a:b", "a?b", "a*b", "a[b", "a\\b", "a/.b", ".x", "a@{b", "x.",
        ] {
            assert!(branch_name_error(bad).is_some(), "{bad:?} should be invalid");
        }
    }

    #[test]
    fn folder_names_are_flat_and_safe() {
        assert_eq!(folder_name("feature/login").as_deref(), Some("feature-login"));
        assert_eq!(folder_name("a\\b:c*d?e\"f<g>h|i").as_deref(), Some("a-b-c-d-e-f-g-h-i"));
        assert_eq!(folder_name("  plain  ").as_deref(), Some("plain"));
        assert_eq!(folder_name("../x").as_deref(), Some("..-x"));
        for empty in ["", "   ", ".", ".."] {
            assert!(folder_name(empty).is_none(), "{empty:?}");
        }
    }

    #[test]
    fn destinations_follow_the_location_rules() {
        let repo = PathBuf::from("ws").join("sn-ee");
        assert_eq!(
            destination(&repo, DEFAULT_LOCATION, "feat"),
            PathBuf::from("ws").join("z-work-trees").join("feat").join("sn-ee")
        );
        assert_eq!(
            destination(&repo, "  trees ", "feat"),
            PathBuf::from("ws").join("trees").join("feat").join("sn-ee"),
            "surrounding whitespace is ignored"
        );
        let abs = std::env::temp_dir();
        assert_eq!(destination(&repo, &abs.to_string_lossy(), "feat"), abs.join("feat").join("sn-ee"));
        assert_eq!(destination(Path::new("solo"), "wt", "f"), PathBuf::from("wt").join("f").join("solo"));
    }

    /// Renders the dialog headlessly with one and with several repositories: nothing is
    /// clicked, so nothing may be emitted and nothing may panic.
    #[test]
    fn dialog_renders_headlessly() {
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))),
            ..Default::default()
        };
        let (a, b) = (PathBuf::from("ws").join("a"), PathBuf::from("ws").join("b"));
        for repos in [vec![a.clone()], vec![a.clone(), b.clone()]] {
            let mut dlg = WorktreeDialog::new(Some(0), "Shop".into(), repos, DEFAULT_LOCATION.into());
            for name in ["", "feature/x", "bad name"] {
                dlg.name = name.into();
                for _ in 0..2 {
                    let mut acts = Vec::new();
                    let _ = ctx.run(input(), |ctx| dialog_ui(ctx, &mut dlg, &mut acts));
                    assert!(acts.is_empty(), "nothing was clicked for {name:?}");
                }
            }
        }
    }

    #[test]
    fn request_needs_a_valid_name_and_a_ticked_repo() {
        let repos = vec![PathBuf::from("ws").join("a"), PathBuf::from("ws").join("b")];
        let mut dlg = WorktreeDialog::new(Some(3), "Shop".into(), repos.clone(), DEFAULT_LOCATION.into());
        assert!(dlg.request().is_none(), "no name yet");
        dlg.name = " feature/login ".into();
        dlg.start_point = "  ".into();
        let req = dlg.request().expect("valid");
        assert_eq!(req.project, Some(3));
        assert_eq!(req.project_name, "Shop – feature/login");
        assert_eq!(req.branch, "feature/login");
        assert_eq!(req.folder, "feature-login");
        assert_eq!(req.repos, repos);
        assert!(req.start_point.is_none() && !req.fetch_first && req.add_project);
        assert_eq!(req.destination(&repos[1]), PathBuf::from("ws").join("z-work-trees").join("feature-login").join("b"));

        dlg.start_point = "origin/main".into();
        dlg.location = String::new();
        dlg.repos[0].1 = false;
        let req = dlg.request().unwrap();
        assert_eq!(req.start_point.as_deref(), Some("origin/main"));
        assert_eq!(req.location, DEFAULT_LOCATION, "blank location means the default");
        assert_eq!(req.repos, vec![repos[1].clone()]);

        dlg.repos[1].1 = false;
        assert!(dlg.request().is_none(), "nothing ticked");
        dlg.repos[1].1 = true;
        dlg.name = "bad name".into();
        assert!(dlg.request().is_none(), "invalid branch name");
    }
}
