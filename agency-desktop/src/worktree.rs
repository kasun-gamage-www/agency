//! Creating one branch as a `git worktree` across the repositories of a project.
//!
//! The dialog here only collects a `WorktreeRequest`; `app.rs` runs it on a background
//! thread and reports each repository to the Activity panel on its own.

use crate::git;
use crate::theme::palette as pal;
use eframe::egui::{self, RichText, TextStyle};
use std::path::{Path, PathBuf};

/// Folder beside the repositories that holds worktrees unless the user picks another.
pub const DEFAULT_LOCATION: &str = "z-work-trees";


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

/// What the dialog shows about a repository, read from git in the background.
#[derive(Clone, Debug, Default)]
pub struct RepoInfo {
    /// Branch checked out now, where new branches start by default; `None` when detached.
    pub current: Option<String>,
    pub branches: Vec<String>,
}

/// Reads every repository at once. Blocking.
pub fn load_info(repos: &[PathBuf]) -> Vec<(PathBuf, RepoInfo)> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = repos
            .iter()
            .map(|r| {
                s.spawn(move || {
                    let branches = git::local_branches(r).unwrap_or_default();
                    (r.clone(), RepoInfo { current: git::head_branch(r), branches })
                })
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    })
}

/// A repository offered in the dialog.
#[derive(Clone, Debug)]
pub struct RepoChoice {
    pub path: PathBuf,
    pub on: bool,
    /// Included in every new worktree of the project.
    pub always: bool,
    pub info: Option<RepoInfo>,
    /// Something is already at the destination.
    taken: bool,
}

impl RepoChoice {
    /// Why `branch` can't be created here, as far as is known.
    fn blocked(&self, branch: &str) -> Option<String> {
        if branch.is_empty() {
            return None;
        }
        if self.taken {
            return Some("folder already exists".into());
        }
        // Git stores `a/b` in a folder `a`, so it can't exist beside a branch `a`.
        let clash = |b: &&String| {
            b.as_str() == branch
                || b.strip_prefix(branch).is_some_and(|r| r.starts_with('/'))
                || branch.strip_prefix(b.as_str()).is_some_and(|r| r.starts_with('/'))
        };
        self.info.as_ref()?.branches.iter().find(clash).map(|b| format!("branch {b} already exists"))
    }

    fn included(&self, branch: &str) -> bool {
        (self.on || self.always) && self.blocked(branch).is_none()
    }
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
    /// Include a repository in every new worktree of the project, or stop doing so.
    SetAlways(PathBuf, bool),
    Close,
}

/// State of the New-worktree dialog.
pub struct WorktreeDialog {
    pub project: Option<usize>,
    /// Project or repository name: shown in the title and the start of the new project's name.
    pub base_name: String,
    /// Candidate repositories.
    pub repos: Vec<RepoChoice>,
    /// The project's working branch, offered as the start point.
    pub working_branch: Option<String>,
    pub name: String,
    pub start_point: String,
    pub fetch_first: bool,
    pub location: String,
    pub add_project: bool,
    focused: bool,
    /// The name and location the `taken` flags were worked out for.
    checked: Option<(String, String)>,
}

impl WorktreeDialog {
    /// Everything starts ticked, unless some repositories are marked "always": then the
    /// others are left for the user to add.
    pub fn new(project: Option<usize>, base_name: String, repos: Vec<PathBuf>, always: &[PathBuf], location: String) -> Self {
        let any_always = repos.iter().any(|r| always.contains(r));
        let choice = |path: PathBuf| {
            let always = always.contains(&path);
            RepoChoice { path, on: always || !any_always, always, info: None, taken: false }
        };
        Self {
            project,
            base_name,
            repos: repos.into_iter().map(choice).collect(),
            working_branch: None,
            name: String::new(),
            start_point: String::new(),
            fetch_first: false,
            location,
            add_project: true,
            focused: false,
            checked: None,
        }
    }

    pub fn set_info(&mut self, infos: Vec<(PathBuf, RepoInfo)>) {
        for (path, info) in infos {
            if let Some(r) = self.repos.iter_mut().find(|r| r.path == path) {
                r.info = Some(info);
            }
        }
    }

    /// Looks for existing destinations, once per name and location rather than every frame.
    fn check_destinations(&mut self) {
        let key = (self.name.trim().to_string(), self.location.trim().to_string());
        if self.checked.as_ref() == Some(&key) {
            return;
        }
        let folder = folder_name(&key.0);
        let location = if key.1.is_empty() { DEFAULT_LOCATION } else { &key.1 };
        for r in &mut self.repos {
            // Git accepts an existing folder as long as it is empty.
            r.taken = folder.as_ref().is_some_and(|f| {
                std::fs::read_dir(destination(&r.path, location, f)).is_ok_and(|mut entries| entries.next().is_some())
            });
        }
        self.checked = Some(key);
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
        let repos: Vec<PathBuf> = self.repos.iter().filter(|r| r.included(&branch)).map(|r| r.path.clone()).collect();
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
    dlg.check_destinations();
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
                        ui.colored_label(pal().red, *err);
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
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut dlg.start_point)
                            .font(TextStyle::Monospace)
                            .desired_width(360.0)
                            .hint_text("branch, tag or commit; blank = current HEAD"),
                    );
                    if let Some(b) = dlg.working_branch.as_ref().filter(|b| **b != dlg.start_point.trim()) {
                        if ui.button(format!("Use {b}")).on_hover_text("Start from the project's working branch").clicked() {
                            dlg.start_point = b.clone();
                        }
                    }
                });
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
                        dlg.repos.iter_mut().for_each(|r| r.on = true);
                    }
                    if ui.small_button("None").clicked() {
                        dlg.repos.iter_mut().for_each(|r| r.on = false);
                    }
                });
                let in_project = dlg.project.is_some();
                let from_head = dlg.start_point.trim().is_empty();
                let working = dlg.working_branch.as_deref().filter(|_| from_head);
                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                    egui::Grid::new("worktree_repos").num_columns(4).spacing([12.0, 4.0]).show(ui, |ui| {
                        for r in &mut dlg.repos {
                            let blocked = r.blocked(&name);
                            let mut on = r.included(&name);
                            let tick = egui::Checkbox::new(&mut on, repo_name(&r.path));
                            if ui.add_enabled(blocked.is_none() && !r.always, tick).changed() {
                                r.on = on;
                            }
                            current_branch(ui, r.info.as_ref(), working);
                            if in_project {
                                let hint = "Include this repository in every new worktree of the project";
                                if ui.toggle_value(&mut r.always, RichText::new("always").small()).on_hover_text(hint).changed() {
                                    r.on = true;
                                    acts.push(WorktreeAction::SetAlways(r.path.clone(), r.always));
                                }
                            } else {
                                ui.label("");
                            }
                            match blocked {
                                Some(why) => {
                                    ui.label(RichText::new(why).color(pal().yellow).small());
                                }
                                None => path_hint(ui, &destination(&r.path, &location, &preview)),
                            }
                            ui.end_row();
                        }
                    });
                });
            } else if let Some(r) = dlg.repos.first() {
                ui.horizontal(|ui| {
                    ui.strong("Repository");
                    ui.label(repo_name(&r.path));
                    match r.blocked(&name) {
                        Some(why) => {
                            ui.label(RichText::new(why).color(pal().yellow).small());
                        }
                        None => path_hint(ui, &destination(&r.path, &location, &preview)),
                    }
                });
            }

            ui.separator();
            let add_label = format!("Add to the workspace as project \"{}\" and open it", dlg.project_name());
            ui.checkbox(&mut dlg.add_project, add_label);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let valid = name_error.is_none() && folder.is_some() && dlg.repos.iter().any(|r| r.included(&name));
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

/// The branch a repository is on, which its new branch starts from; it stands out when
/// that isn't the `working` branch.
fn current_branch(ui: &mut egui::Ui, info: Option<&RepoInfo>, working: Option<&str>) {
    let Some(info) = info else {
        ui.weak("…");
        return;
    };
    let current = info.current.as_deref().unwrap_or("detached");
    let text = RichText::new(current).monospace().small();
    match working {
        Some(w) if w != current => ui
            .label(text.color(pal().yellow))
            .on_hover_text(format!("Not on the working branch {w}. The new branch starts from {current} unless you set a start point.")),
        _ => ui.label(text.weak()).on_hover_text("Branch checked out now"),
    };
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

pub(crate) use crate::git::repo_name;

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
            let mut dlg = WorktreeDialog::new(Some(0), "Shop".into(), repos, std::slice::from_ref(&b), DEFAULT_LOCATION.into());
            dlg.working_branch = Some("v1".into());
            let info = RepoInfo { current: Some("main".into()), branches: vec!["main".into(), "feature".into()] };
            dlg.set_info(vec![(a.clone(), info)]);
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
        let mut dlg = WorktreeDialog::new(Some(3), "Shop".into(), repos.clone(), &[], DEFAULT_LOCATION.into());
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
        dlg.repos[0].on = false;
        let req = dlg.request().unwrap();
        assert_eq!(req.start_point.as_deref(), Some("origin/main"));
        assert_eq!(req.location, DEFAULT_LOCATION, "blank location means the default");
        assert_eq!(req.repos, vec![repos[1].clone()]);

        dlg.repos[1].on = false;
        assert!(dlg.request().is_none(), "nothing ticked");
        dlg.repos[1].on = true;
        dlg.name = "bad name".into();
        assert!(dlg.request().is_none(), "invalid branch name");
    }

    #[test]
    fn always_repositories_and_known_clashes_decide_what_is_included() {
        let ws = git::testing::temp_dir("wt-dialog");
        let repos = ["a", "b", "c"].map(|n| ws.join(n)).to_vec();
        let mut dlg = WorktreeDialog::new(Some(0), "Shop".into(), repos.clone(), &repos[..1], DEFAULT_LOCATION.into());
        dlg.name = "login".into();
        assert_eq!(dlg.request().unwrap().repos, [repos[0].clone()], "only the always one starts ticked");
        dlg.repos[0].on = false;
        dlg.repos[1].on = true;
        assert_eq!(dlg.request().unwrap().repos, repos[..2], "always wins over an unticked box");

        let on = |branches: &[&str]| RepoInfo { current: None, branches: branches.iter().map(|b| b.to_string()).collect() };
        dlg.set_info(vec![(repos[0].clone(), on(&["main", "login"])), (repos[1].clone(), on(&["log", "login-2"]))]);
        assert_eq!(dlg.request().unwrap().repos, [repos[1].clone()], "the branch exists in a");
        dlg.name = "login/x".into();
        assert!(dlg.repos[0].blocked("login/x").unwrap().contains("branch login "), "login is in the way of login/x");
        dlg.set_info(vec![(repos[1].clone(), on(&["login/x/y"]))]);
        assert!(dlg.request().is_none());

        // A folder that is in use blocks the repository; an empty one does not.
        dlg.name = "taken".into();
        let dest = destination(&repos[1], DEFAULT_LOCATION, "taken");
        std::fs::create_dir_all(&dest).unwrap();
        dlg.check_destinations();
        assert_eq!(dlg.request().unwrap().repos, repos[..2]);
        std::fs::write(dest.join("file"), "x").unwrap();
        dlg.checked = None;
        dlg.check_destinations();
        assert_eq!(dlg.request().unwrap().repos, repos[..1]);
        let _ = std::fs::remove_dir_all(&ws);
    }
}
