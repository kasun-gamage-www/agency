//! Working on one branch's worktrees across several repositories at once: sync them onto
//! the working branch, merge them into it, and remove them when they are done.
//!
//! `plan` inspects every worktree without changing anything and the dialog shows the
//! result as a table. `run` handles one worktree, planning it again first, because other
//! tools may have worked in the same folders since the table was drawn. `app.rs` calls
//! both on background threads.

use crate::git::{self, repo_name, RepoStatus, Upstream};
use crate::theme::palette as pal;
use crate::widgets;
use crate::worktree::branch_name_error;
use eframe::egui::{self, Color32, RichText, TextStyle};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TreeOp {
    /// Commit everything, then rebase onto the working branch.
    Sync,
    /// Merge into the working branch, in the checkout that has it.
    Merge,
    /// Delete the worktrees and, if wanted, their merged branches.
    Remove,
}

impl TreeOp {
    pub fn label(self) -> &'static str {
        match self {
            TreeOp::Sync => "Sync",
            TreeOp::Merge => "Merge",
            TreeOp::Remove => "Remove",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            TreeOp::Sync => "Commit all changes in each worktree, then rebase it onto the working branch",
            TreeOp::Merge => "Merge each worktree's branch into the working branch",
            TreeOp::Remove => "Delete the worktree folders and, if you like, their merged branches",
        }
    }

    /// "Synced 3 of 4 worktrees".
    pub fn summary(self, done: usize, attempted: usize) -> String {
        let verb = match self {
            TreeOp::Sync => "Synced",
            TreeOp::Merge => "Merged",
            TreeOp::Remove => "Removed",
        };
        let trees = if attempted == 1 { "worktree" } else { "worktrees" };
        if done == attempted {
            format!("{verb} {done} {trees}")
        } else {
            format!("{verb} {done} of {attempted} {trees}")
        }
    }
}

pub const ALL_OPS: [TreeOp; 3] = [TreeOp::Sync, TreeOp::Merge, TreeOp::Remove];

#[derive(Clone, Debug, Default, PartialEq)]
pub enum PlanState {
    #[default]
    Ready,
    /// There is nothing to do, for this reason.
    Nothing(&'static str),
    Blocked(String),
}

/// What an operation would do to one worktree.
#[derive(Clone, Debug, Default)]
pub struct TreePlan {
    pub path: PathBuf,
    /// The repository's own checkout.
    pub main: PathBuf,
    /// Branch checked out in the worktree; empty when detached.
    pub branch: String,
    pub changes: usize,
    /// Commits the working branch lacks, and commits the worktree lacks.
    pub ahead_behind: Option<(u32, u32)>,
    /// Sync: the commit message used when the user gives none.
    pub message: String,
    /// Merge: the checkout the merge happens in.
    pub receiving: Option<PathBuf>,
    /// Merge: what `receiving` has checked out now, if it must switch to the working branch.
    pub switches_from: Option<String>,
    /// Merge: files expected to conflict.
    pub conflicts: Vec<String>,
    /// Remove: every commit of the branch is on the working branch.
    pub merged: bool,
    pub state: PlanState,
}

impl TreePlan {
    /// The checkout whose files change, which is busy while the operation runs.
    pub fn affected(&self) -> &Path {
        self.receiving.as_deref().unwrap_or(&self.path)
    }

    fn selectable(&self) -> bool {
        self.state == PlanState::Ready
    }
}

/// Plans `op` for every worktree at once. Blocking, and changes nothing.
pub fn plan(op: TreeOp, trees: &[PathBuf], base: &str) -> Vec<TreePlan> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = trees.iter().map(|t| s.spawn(move || plan_one(op, t, base))).collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    })
}

fn plan_one(op: TreeOp, path: &Path, base: &str) -> TreePlan {
    let mut plan = TreePlan { path: path.to_path_buf(), ..Default::default() };
    plan.state = inspect(op, base, &mut plan).unwrap_or_else(PlanState::Blocked);
    plan
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// Fills in `plan` and decides its state; an `Err` is why the worktree is blocked.
fn inspect(op: TreeOp, base: &str, plan: &mut TreePlan) -> Result<PlanState, String> {
    let path = plan.path.clone();
    let status = git::status(&path)?;
    plan.changes = status.files.len();
    plan.main = status.main_checkout.clone().ok_or("this is the repository's own checkout, not a worktree")?;
    plan.branch = status.working_on().to_string();
    if let Some(u) = &status.unfinished {
        return Err(format!("{} in progress; finish or abort it first", u.kind.label()));
    }
    let branch = git::head_branch(&path);
    plan.branch = branch.clone().unwrap_or_default();
    match op {
        TreeOp::Sync => inspect_sync(base, branch, plan),
        TreeOp::Merge => inspect_merge(base, branch, plan),
        TreeOp::Remove => inspect_remove(base, branch, plan),
    }
}

/// The working branch as a usable name, or why it isn't one.
fn checked_base(base: &str) -> Result<&str, String> {
    match branch_name_error(base) {
        Some(_) if base.is_empty() => Err("choose the working branch first".into()),
        Some(why) => Err(why.into()),
        None => Ok(base),
    }
}

fn inspect_sync(base: &str, branch: Option<String>, plan: &mut TreePlan) -> Result<PlanState, String> {
    let branch = branch.ok_or("HEAD is detached; check out a branch first")?;
    let base = checked_base(base)?;
    if branch == base {
        return Err(format!("already on {base} itself"));
    }
    let base_rev = git::resolve_base(&plan.path, base).ok_or_else(|| format!("no branch {base} in this repository"))?;
    plan.ahead_behind = Some(git::ahead_behind(&plan.path, &base_rev, "HEAD")?);
    let title = title_case(&branch);
    plan.message = next_subject(&title, &git::subjects_containing(&plan.path, &title, &base_rev)?);
    if plan.changes == 0 && plan.ahead_behind.is_some_and(|(_, behind)| behind == 0) {
        return Ok(PlanState::Nothing("up to date"));
    }
    Ok(PlanState::Ready)
}

fn inspect_merge(base: &str, branch: Option<String>, plan: &mut TreePlan) -> Result<PlanState, String> {
    let branch = branch.ok_or("HEAD is detached; check out a branch first")?;
    let base = checked_base(base)?;
    if branch == base {
        return Err(format!("already on {base} itself"));
    }
    let (source, target) = (format!("refs/heads/{branch}"), format!("refs/heads/{base}"));
    if git::commit_of(&plan.path, &target).is_none() {
        return Err(format!("no local branch {base} in this repository"));
    }
    plan.ahead_behind = Some(git::ahead_behind(&plan.path, &target, &source)?);
    if plan.changes > 0 {
        return Err(format!("{}; sync first", plural(plan.changes, "uncommitted change")));
    }
    if plan.ahead_behind.is_some_and(|(ahead, _)| ahead == 0) {
        return Ok(PlanState::Nothing("already merged"));
    }

    // Merge where the working branch is checked out, or switch the repository's own
    // checkout to it.
    let trees = git::worktrees(&plan.path)?;
    let receiving = match trees.iter().find(|t| t.branch.as_deref() == Some(base)) {
        Some(t) if t.prunable => return Err(format!("{base} belongs to a missing worktree; prune it first")),
        Some(t) => t.path.clone(),
        None => {
            let main = trees.first().filter(|t| !t.bare).ok_or_else(|| format!("{base} is not checked out anywhere"))?;
            plan.switches_from = Some(main.branch.clone().unwrap_or_else(|| "a detached HEAD".into()));
            main.path.clone()
        }
    };
    let RepoStatus { files, unfinished, .. } = git::status(&receiving)?;
    let place = receiving.display();
    if let Some(u) = unfinished {
        return Err(format!("{} in progress in {place}; finish or abort it first", u.kind.label()));
    }
    if !files.is_empty() {
        return Err(format!("{} in {place}; commit or stash first", plural(files.len(), "uncommitted change")));
    }
    plan.receiving = Some(receiving);
    plan.conflicts = git::predict_conflicts(&plan.path, &target, &source).unwrap_or_default();
    Ok(PlanState::Ready)
}

fn inspect_remove(base: &str, branch: Option<String>, plan: &mut TreePlan) -> Result<PlanState, String> {
    let base_rev = checked_base(base).ok().and_then(|b| git::resolve_base(&plan.path, b));
    if let Some(rev) = &base_rev {
        plan.ahead_behind = Some(git::ahead_behind(&plan.path, rev, "HEAD")?);
    }
    plan.merged = plan.ahead_behind.is_some_and(|(ahead, _)| ahead == 0);
    if plan.changes > 0 {
        return Err(plural(plan.changes, "uncommitted change"));
    }
    if git::worktrees(&plan.path)?.iter().any(|t| t.locked && t.path == plan.path) {
        return Err("locked; run git worktree unlock first".into());
    }
    // Without a branch, commits made here would be lost along with the worktree.
    if branch.is_none() && !plan.merged {
        return Err("HEAD is detached on commits that may not be on any branch".into());
    }
    Ok(PlanState::Ready)
}

/// `pdf-sections` becomes `Pdf Sections`.
pub fn title_case(branch: &str) -> String {
    let words = branch.split(|c: char| matches!(c, '-' | '_' | '/') || c.is_whitespace()).filter(|w| !w.is_empty());
    let title: Vec<String> = words
        .map(|w| {
            let mut chars = w.chars();
            chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        })
        .collect();
    if title.is_empty() {
        branch.to_string()
    } else {
        title.join(" ")
    }
}

/// `title`, or `title 2`, `title 3`… when commits with that subject already exist.
pub fn next_subject(title: &str, existing: &[String]) -> String {
    let number = |subject: &String| -> Option<u32> {
        match subject.strip_prefix(title)? {
            "" => Some(1),
            rest => {
                let digits = rest.strip_prefix(' ')?;
                let plain = (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
                plain.then(|| digits.parse().ok())?
            }
        }
    };
    match existing.iter().filter_map(number).max() {
        None => title.to_string(),
        Some(n) => format!("{title} {}", n + 1),
    }
}

/// One worktree to work on, as confirmed in the dialog.
#[derive(Clone, Debug)]
pub struct TreeJob {
    pub op: TreeOp,
    pub base: String,
    /// The plan the user saw.
    pub plan: TreePlan,
    /// Sync: the commit message; blank uses the default.
    pub message: String,
    /// Remove: also delete the branch if it is merged.
    pub delete_branch: bool,
}

#[derive(Clone, Debug)]
pub struct TreeOutcome {
    pub result: Result<String, String>,
    /// The checkout left with conflicts to resolve.
    pub stopped_in: Option<PathBuf>,
    /// Sync: the pushed branch that a normal push can no longer update.
    pub force_push: Option<Upstream>,
}

/// Carries out one job. Blocking.
pub fn run(job: &TreeJob) -> TreeOutcome {
    let result = recheck(job).and_then(|now| match job.op {
        TreeOp::Sync => run_sync(job, &now),
        TreeOp::Merge => run_merge(job, &now),
        TreeOp::Remove => run_remove(job, &now),
    });
    let place = job.plan.affected();
    let stopped_in = (result.is_err() && git::unfinished(place).is_some()).then(|| place.to_path_buf());
    let force_push = match (job.op, &result) {
        (TreeOp::Sync, Ok(_)) => git::replaceable_upstream(&job.plan.path, &job.plan.branch),
        _ => None,
    };
    TreeOutcome { result, stopped_in, force_push }
}

/// Plans the worktree again and refuses if that no longer matches what the user agreed to.
fn recheck(job: &TreeJob) -> Result<TreePlan, String> {
    let shown = &job.plan;
    let now = plan_one(job.op, &shown.path, &job.base);
    if let PlanState::Blocked(why) = now.state {
        return Err(why);
    }
    let new_switch = now.switches_from.is_some() && now.switches_from != shown.switches_from;
    let moved = now.receiving.is_some() && now.receiving != shown.receiving;
    if now.branch != shown.branch || new_switch || moved {
        return Err("a different branch was checked out since the check; check again".into());
    }
    Ok(now)
}

fn run_sync(job: &TreeJob, now: &TreePlan) -> Result<String, String> {
    let mut log = Vec::new();
    git::stage(&now.path, &[".".to_string()])?;
    if git::has_staged_changes(&now.path)? {
        let message = Some(job.message.trim()).filter(|m| !m.is_empty()).unwrap_or(&now.message);
        log.push(git::commit(&now.path, message, false)?);
    }
    let base = git::resolve_base(&now.path, &job.base).ok_or_else(|| format!("no branch {} in this repository", job.base))?;
    log.push(git::rebase(&now.path, &base)?);
    Ok(log.join("\n"))
}

fn run_merge(job: &TreeJob, now: &TreePlan) -> Result<String, String> {
    let Some(receiving) = &now.receiving else { return Ok("Already merged.".into()) };
    let mut log = vec![receiving.display().to_string()];
    if now.switches_from.is_some() {
        log.push(git::switch(receiving, &job.base)?);
    }
    // Never merge into whatever else happens to be checked out.
    if git::head_branch(receiving).as_deref() != Some(job.base.as_str()) {
        return Err(format!("{} is no longer on {}", receiving.display(), job.base));
    }
    log.push(git::merge(receiving, &format!("refs/heads/{}", now.branch))?);
    Ok(log.join("\n"))
}

fn run_remove(job: &TreeJob, now: &TreePlan) -> Result<String, String> {
    if let Err(e) = git::worktree_remove(&now.main, &now.path) {
        let listed = git::worktrees(&now.main).is_ok_and(|all| all.iter().any(|t| t.path == now.path));
        if listed || !now.path.exists() {
            return Err(e);
        }
        // Git has let go of the worktree, but something kept part of its folder.
        let place = now.path.display();
        return Err(format!("part of the folder is in use; close the programs using it, then delete {place}\n{e}"));
    }
    let mut log = vec![format!("Removed {}", now.path.display())];
    // The folder that held one branch's worktrees goes once it is empty.
    if let Some(parent) = now.path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    if job.delete_branch && !now.branch.is_empty() && now.branch != job.base {
        let merged = match git::resolve_base(&now.main, &job.base) {
            Some(base) => git::is_ancestor(&now.main, &format!("refs/heads/{}", now.branch), &base)?,
            None => false,
        };
        if merged {
            let deleted = git::delete_branch(&now.main, &now.branch, true);
            log.push(deleted.map_err(|e| format!("the worktree was removed, but not its branch:\n{e}"))?);
        } else {
            log.push(format!("Kept branch {}: it is not merged into {}", now.branch, job.base));
        }
    }
    Ok(log.join("\n"))
}

// ------------------------------------------------------------------ dialog

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Planning,
    Ready,
    Running,
    Done,
}

#[derive(Clone, Debug)]
pub struct TreeRow {
    pub plan: TreePlan,
    /// The user's own choice, kept when the worktrees are checked again.
    pub chosen: Option<bool>,
    pub message: String,
    pub outcome: Option<TreeOutcome>,
}

impl TreeRow {
    /// Whether the operation will run here. Expected conflicts have to be opted into.
    pub fn on(&self) -> bool {
        self.plan.selectable() && self.chosen.unwrap_or(self.plan.conflicts.is_empty())
    }
}

/// A rewritten branch to push: its worktree, name and the upstream commit it replaces.
#[derive(Clone, Debug, PartialEq)]
pub struct ForcePush {
    pub path: PathBuf,
    pub branch: String,
    pub upstream: Upstream,
}

#[derive(Clone, Debug)]
pub enum TreeOpAction {
    /// Inspect the worktrees again, for the branch now in the dialog.
    Plan,
    Run,
    Close,
    /// Open a repository, to resolve its conflicts.
    Open(PathBuf),
    ForcePush(Vec<ForcePush>),
    /// Go on to another operation with these worktrees.
    Next(TreeOp, Vec<PathBuf>),
}

/// State of the Sync, Merge or Remove dialog.
pub struct TreeDialog {
    pub op: TreeOp,
    /// The branch or project the worktrees belong to, for the title.
    pub title: String,
    pub project_id: Option<String>,
    pub trees: Vec<PathBuf>,
    /// The working branch, as typed.
    pub base: String,
    /// The working branch set for the project.
    pub saved_base: Option<String>,
    /// The project `save_base` would set it for.
    pub base_owner: Option<String>,
    pub save_base: bool,
    /// Commit message for every repository without one of its own.
    pub message: String,
    pub delete_branches: bool,
    /// Terminals open in the worktrees, which Remove has to close.
    pub terminals: usize,
    pub phase: Phase,
    pub rows: Vec<TreeRow>,
    /// Matches answers from background threads to this dialog and its latest request.
    pub gen: u64,
    planned_base: Option<String>,
}

impl TreeDialog {
    pub fn new(op: TreeOp, title: String, project_id: Option<String>, trees: Vec<PathBuf>, saved_base: Option<String>) -> Self {
        Self {
            op,
            title,
            project_id,
            trees,
            base: saved_base.clone().unwrap_or_default(),
            save_base: saved_base.is_none(),
            saved_base,
            base_owner: None,
            message: String::new(),
            delete_branches: true,
            terminals: 0,
            phase: Phase::Planning,
            rows: Vec::new(),
            gen: 0,
            planned_base: None,
        }
    }

    /// Call when a plan is requested; `gen` tells its answer from older ones.
    pub fn start_planning(&mut self, gen: u64) {
        self.gen = gen;
        self.phase = Phase::Planning;
        self.planned_base = Some(self.base.trim().to_string());
    }

    pub fn set_plans(&mut self, plans: Vec<TreePlan>) {
        let old = std::mem::take(&mut self.rows);
        self.rows = plans
            .into_iter()
            .map(|plan| {
                let before = old.iter().find(|r| r.plan.path == plan.path);
                TreeRow {
                    chosen: before.and_then(|r| r.chosen),
                    message: before.map(|r| r.message.clone()).unwrap_or_default(),
                    outcome: None,
                    plan,
                }
            })
            .collect();
        self.phase = Phase::Ready;
    }

    pub fn set_outcome(&mut self, path: &Path, outcome: TreeOutcome) {
        if let Some(row) = self.rows.iter_mut().find(|r| r.plan.path == path) {
            row.outcome = Some(outcome);
        }
    }

    /// Whether the table still describes the branch in the text box.
    fn is_current(&self) -> bool {
        self.phase == Phase::Ready && self.planned_base.as_deref() == Some(self.base.trim())
    }

    /// The jobs for the ticked rows; empty while the table is out of date.
    pub fn jobs(&self) -> Vec<TreeJob> {
        if !self.is_current() {
            return Vec::new();
        }
        let shared = self.message.trim();
        self.rows
            .iter()
            .filter(|r| r.on())
            .map(|r| TreeJob {
                op: self.op,
                base: self.base.trim().to_string(),
                plan: r.plan.clone(),
                message: Some(r.message.trim()).filter(|m| !m.is_empty()).unwrap_or(shared).to_string(),
                delete_branch: self.delete_branches,
            })
            .collect()
    }

    /// The branch to save as the project's working branch, if the user wants that.
    pub fn base_to_save(&self) -> Option<String> {
        let base = self.base.trim();
        (self.save_base && self.can_save_base()).then(|| base.to_string())
    }

    fn can_save_base(&self) -> bool {
        let base = self.base.trim();
        self.base_owner.is_some() && branch_name_error(base).is_none() && self.saved_base.as_deref() != Some(base)
    }

    pub fn force_pushes(&self) -> Vec<ForcePush> {
        let rows = self.rows.iter().filter_map(|r| {
            let upstream = r.outcome.as_ref()?.force_push.clone()?;
            Some(ForcePush { path: r.plan.path.clone(), branch: r.plan.branch.clone(), upstream })
        });
        rows.collect()
    }

    /// Drops the push offer for a branch that is being pushed.
    pub fn clear_force_push(&mut self, path: &Path) {
        for o in self.rows.iter_mut().filter(|r| r.plan.path == path).filter_map(|r| r.outcome.as_mut()) {
            o.force_push = None;
        }
    }

    /// The worktrees whose branch is now on the working branch: merged here or before.
    fn merged_trees(&self) -> Vec<PathBuf> {
        let merged = |r: &&TreeRow| match &r.outcome {
            Some(o) => o.result.is_ok(),
            None => matches!(r.plan.state, PlanState::Nothing(_)),
        };
        self.rows.iter().filter(merged).map(|r| r.plan.path.clone()).collect()
    }
}

/// Draws the dialog and reports what the user did through `acts`.
pub fn dialog_ui(ctx: &egui::Context, dlg: &mut TreeDialog, acts: &mut Vec<TreeOpAction>) {
    let mut open = true;
    egui::Window::new(format!("{} worktrees of \"{}\"", dlg.op.label(), dlg.title))
        .id(egui::Id::new("tree_op_dialog"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.set_width((ctx.screen_rect().width() - 60.0).clamp(400.0, 860.0));
            ui.weak(match dlg.op {
                TreeOp::Sync => "Commits every change in the ticked worktrees, then rebases each one. Nothing is pushed.",
                TreeOp::Merge => "Merges the committed work of the ticked worktrees. Nothing is pushed or deleted.",
                TreeOp::Remove => "Deletes the ticked worktree folders. Branches with unmerged commits are always kept.",
            });
            ui.add_space(6.0);
            fields(ui, dlg, acts);
            ui.separator();
            table(ui, dlg, acts);
            ui.separator();
            footer(ui, dlg, acts);
        });
    if !open {
        acts.push(TreeOpAction::Close);
    }
}

fn fields(ui: &mut egui::Ui, dlg: &mut TreeDialog, acts: &mut Vec<TreeOpAction>) {
    let editable = matches!(dlg.phase, Phase::Planning | Phase::Ready);
    ui.add_enabled_ui(editable, |ui| {
        egui::Grid::new("tree_op_fields").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            ui.label(match dlg.op {
                TreeOp::Sync => "Rebase onto",
                TreeOp::Merge => "Merge into",
                TreeOp::Remove => "Working branch",
            });
            ui.horizontal(|ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut dlg.base)
                        .font(TextStyle::Monospace)
                        .desired_width(220.0)
                        .hint_text("working branch, such as main"),
                );
                let stale = dlg.planned_base.as_deref() != Some(dlg.base.trim());
                let check = ui.button("Check again").on_hover_text("Look at the worktrees again").clicked();
                if check || (edit.lost_focus() && stale) {
                    acts.push(TreeOpAction::Plan);
                }
                let base = dlg.base.trim();
                match branch_name_error(base) {
                    Some(why) if !base.is_empty() => {
                        ui.colored_label(pal().red, why);
                    }
                    _ => {}
                }
                if dlg.can_save_base() {
                    if let Some(owner) = &dlg.base_owner {
                        ui.checkbox(&mut dlg.save_base, format!("Save as the working branch of \"{owner}\""));
                    }
                }
            });
            ui.end_row();

            match dlg.op {
                TreeOp::Sync => {
                    ui.label("Message for all");
                    ui.add(
                        egui::TextEdit::singleline(&mut dlg.message)
                            .desired_width(f32::INFINITY)
                            .hint_text("blank uses the message shown for each repository"),
                    );
                    ui.end_row();
                }
                TreeOp::Merge => {}
                TreeOp::Remove => {
                    ui.label("Branches");
                    ui.checkbox(&mut dlg.delete_branches, "Also delete branches that are merged into the working branch");
                    ui.end_row();
                }
            }
        });
    });
    if dlg.op == TreeOp::Remove && editable {
        let mut text = "Ignored files in these folders, such as .env or node_modules, are deleted too.".to_string();
        if dlg.terminals > 0 {
            text.push_str(&format!(" {} open here will be closed.", plural(dlg.terminals, "terminal")));
        }
        ui.add_space(4.0);
        widgets::banner(ui, &text, None);
    }
}

fn table(ui: &mut egui::Ui, dlg: &mut TreeDialog, acts: &mut Vec<TreeOpAction>) {
    if dlg.rows.is_empty() {
        if dlg.phase == Phase::Planning {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak(format!("Checking {}…", plural(dlg.trees.len(), "worktree")));
            });
        } else {
            widgets::empty_hint(ui, "There are no worktrees here.");
        }
        return;
    }
    let (op, phase, base) = (dlg.op, dlg.phase, dlg.base.trim().to_string());
    let (shared, delete) = (dlg.message.trim().to_string(), dlg.delete_branches);
    if phase == Phase::Ready && dlg.rows.iter().filter(|r| r.plan.selectable()).count() > 1 {
        ui.horizontal(|ui| {
            for (label, on) in [("All", true), ("None", false)] {
                if ui.small_button(label).clicked() {
                    dlg.rows.iter_mut().for_each(|r| r.chosen = Some(on));
                }
            }
        });
    }
    let last = match op {
        TreeOp::Sync => "Commit message",
        TreeOp::Merge => "Merges in",
        TreeOp::Remove => "Branch after",
    };
    egui::ScrollArea::both().max_height(340.0).show(ui, |ui| {
        egui::Grid::new("tree_op_rows").striped(true).num_columns(7).min_col_width(0.0).spacing([14.0, 6.0]).show(ui, |ui| {
            for h in ["", "Repository", "Branch", "Changes", "Commits", "Status", last] {
                ui.strong(h);
            }
            ui.end_row();
            for row in &mut dlg.rows {
                let mut on = row.on();
                let enabled = phase == Phase::Ready && row.plan.selectable();
                if ui.add_enabled(enabled, egui::Checkbox::without_text(&mut on)).changed() {
                    row.chosen = Some(on);
                }
                ui.strong(repo_name(&row.plan.path)).on_hover_text(row.plan.path.display().to_string());
                if row.plan.branch.is_empty() {
                    ui.weak("detached");
                } else {
                    ui.monospace(&row.plan.branch);
                }
                match row.plan.changes {
                    0 => ui.weak("none"),
                    n => ui.colored_label(pal().yellow, n.to_string()),
                };
                match row.plan.ahead_behind {
                    Some((ahead, behind)) => ui
                        .weak(format!("↑{ahead} ↓{behind}"))
                        .on_hover_text(format!("{ahead} not on {base}, {behind} on {base} not here")),
                    None => ui.label(""),
                };
                ui.horizontal(|ui| status_cell(ui, row, op, acts));
                last_cell(ui, row, op, phase, &shared, delete, &base);
                ui.end_row();
            }
        });
    });
}

fn status_cell(ui: &mut egui::Ui, row: &TreeRow, op: TreeOp, acts: &mut Vec<TreeOpAction>) {
    if let Some(o) = &row.outcome {
        match (&o.result, &o.stopped_in) {
            (Ok(out), _) => {
                let done = match op {
                    TreeOp::Sync => "synced",
                    TreeOp::Merge => "merged",
                    TreeOp::Remove => "removed",
                };
                ui.colored_label(pal().green, done).on_hover_text(out);
                if let Some(up) = &o.force_push {
                    ui.weak(format!("{} is outdated", up.label));
                }
            }
            (Err(e), Some(place)) => {
                ui.colored_label(pal().red, "conflicts").on_hover_text(e);
                if ui.small_button("Resolve").on_hover_text(place.display().to_string()).clicked() {
                    acts.push(TreeOpAction::Open(place.clone()));
                }
            }
            (Err(e), None) => {
                short_label(ui, e, pal().red);
            }
        }
        return;
    }
    match &row.plan.state {
        PlanState::Nothing(why) => {
            ui.weak(*why);
        }
        PlanState::Blocked(why) => {
            short_label(ui, why, pal().yellow);
        }
        PlanState::Ready if !row.plan.conflicts.is_empty() => {
            let n = row.plan.conflicts.len();
            ui.colored_label(pal().red, format!("will conflict in {}", plural(n, "file")))
                .on_hover_text(format!("{}\n\nTick it to merge anyway and resolve them.", row.plan.conflicts.join("\n")));
        }
        PlanState::Ready => {
            ui.colored_label(pal().green, "ready");
        }
    }
}

/// The first line of `text`, shortened, with all of it on hover.
fn short_label(ui: &mut egui::Ui, text: &str, color: Color32) {
    const MAX: usize = 70;
    let line = text.lines().next().unwrap_or_default();
    let shown = if line.chars().count() > MAX {
        format!("{}…", line.chars().take(MAX - 1).collect::<String>())
    } else {
        line.to_string()
    };
    ui.label(RichText::new(shown).color(color)).on_hover_text(text);
}

fn last_cell(ui: &mut egui::Ui, row: &mut TreeRow, op: TreeOp, phase: Phase, shared: &str, delete: bool, base: &str) {
    let plan = &row.plan;
    if !plan.selectable() {
        ui.label("");
        return;
    }
    match op {
        TreeOp::Sync if plan.changes == 0 => {
            ui.weak("nothing to commit");
        }
        TreeOp::Sync => {
            let default = if shared.is_empty() { plan.message.as_str() } else { shared };
            let edit = egui::TextEdit::singleline(&mut row.message).hint_text(default).desired_width(220.0);
            ui.add_enabled(phase == Phase::Ready, edit);
        }
        TreeOp::Merge => {
            let place = plan.receiving.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
            match &plan.switches_from {
                Some(from) => ui
                    .colored_label(pal().yellow, format!("switches from {from}"))
                    .on_hover_text(format!("{place}\nis on {from}. It is switched to {base} and stays there.")),
                None => ui.weak(format!("checkout on {base}")).on_hover_text(place),
            };
        }
        TreeOp::Remove => {
            let (text, why) = match (plan.branch.as_str(), plan.merged) {
                ("", _) => ("no branch", String::new()),
                (b, _) if b == base => ("kept", "It is the working branch.".to_string()),
                (_, true) if delete => ("deleted", format!("Every commit is on {base}.")),
                (_, true) => ("kept", format!("Every commit is on {base}.")),
                (_, false) => ("kept, not merged", "It has commits that are not known to be on the working branch.".into()),
            };
            ui.weak(text).on_hover_text(why);
        }
    }
}

fn footer(ui: &mut egui::Ui, dlg: &mut TreeDialog, acts: &mut Vec<TreeOpAction>) {
    ui.horizontal(|ui| match dlg.phase {
        Phase::Planning | Phase::Ready => {
            let n = dlg.jobs().len();
            let label = if n == 0 { dlg.op.label().to_string() } else { format!("{} {}", dlg.op.label(), plural(n, "worktree")) };
            let button = ui.add_enabled(n > 0, widgets::primary_button(&label, dlg.op == TreeOp::Remove));
            let why = if dlg.phase == Phase::Planning { "Checking the worktrees…" } else { "Nothing is ticked" };
            if button.on_disabled_hover_text(why).clicked() {
                acts.push(TreeOpAction::Run);
            }
            if ui.button("Cancel").clicked() {
                acts.push(TreeOpAction::Close);
            }
            if dlg.phase == Phase::Planning {
                ui.spinner();
            }
            // Uncommitted work can't be merged; syncing commits it.
            let dirty = dlg.rows.iter().any(|r| r.plan.changes > 0 && !r.plan.branch.is_empty());
            if dlg.op == TreeOp::Merge && dirty && ui.button("Sync first…").on_hover_text(TreeOp::Sync.hint()).clicked() {
                acts.push(TreeOpAction::Next(TreeOp::Sync, dlg.trees.clone()));
            }
        }
        Phase::Running => {
            ui.spinner();
            let ticked = dlg.rows.iter().filter(|r| r.on()).count();
            let done = dlg.rows.iter().filter(|r| r.outcome.is_some()).count();
            ui.label(format!("{done} of {ticked} done"));
            if ui.button("Hide").on_hover_text("It keeps running; Activity has the results").clicked() {
                acts.push(TreeOpAction::Close);
            }
        }
        Phase::Done => {
            if ui.button("Close").clicked() {
                acts.push(TreeOpAction::Close);
            }
            let pushes = dlg.force_pushes();
            if !pushes.is_empty() {
                let label = if pushes.len() == 1 { "Force push…".to_string() } else { format!("Force push {} branches…", pushes.len()) };
                let hint = "These branches were pushed before the rebase, so a normal push would be rejected";
                if ui.button(label).on_hover_text(hint).clicked() {
                    acts.push(TreeOpAction::ForcePush(pushes));
                }
            }
            match dlg.op {
                TreeOp::Sync => {
                    if ui.button("Merge…").on_hover_text(TreeOp::Merge.hint()).clicked() {
                        acts.push(TreeOpAction::Next(TreeOp::Merge, dlg.trees.clone()));
                    }
                }
                TreeOp::Merge => {
                    let merged = dlg.merged_trees();
                    let label = format!("Remove {}…", plural(merged.len(), "merged worktree"));
                    if !merged.is_empty() && ui.button(label).on_hover_text(TreeOp::Remove.hint()).clicked() {
                        acts.push(TreeOpAction::Next(TreeOp::Remove, merged));
                    }
                }
                TreeOp::Remove => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::*;
    use crate::git::OpKind;
    use std::fs;

    /// A workspace with repository `shop` on `main` and a worktree of it on `feat-x`.
    fn workspace(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let ws = temp_dir(name);
        let repo = seeded_repo(&ws, "shop");
        let tree = add_tree(&ws, &repo, "feat-x");
        (ws, repo, tree)
    }

    fn add_tree(ws: &Path, repo: &Path, branch: &str) -> PathBuf {
        let tree = ws.join("z-work-trees").join(branch).join(repo_name(repo));
        fs::create_dir_all(tree.parent().unwrap()).unwrap();
        git::worktree_add(repo, &tree, branch, None).unwrap();
        tree
    }

    fn one(op: TreeOp, tree: &Path, base: &str) -> TreePlan {
        plan(op, &[tree.to_path_buf()], base).remove(0)
    }

    fn job(op: TreeOp, tree: &Path, base: &str) -> TreeJob {
        TreeJob { op, base: base.into(), plan: one(op, tree, base), message: String::new(), delete_branch: true }
    }

    fn blocked(plan: &TreePlan) -> &str {
        match &plan.state {
            PlanState::Blocked(why) => why,
            other => panic!("expected a blocked plan, got {other:?}"),
        }
    }

    #[test]
    fn default_messages_come_from_the_branch() {
        for (branch, title) in [("pdf-sections", "Pdf Sections"), ("feature/login_page", "Feature Login Page"), ("été-x", "Été X"), ("--", "--")] {
            assert_eq!(title_case(branch), title);
        }
        let subjects = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(next_subject("Pdf Sections", &[]), "Pdf Sections");
        assert_eq!(next_subject("Pdf Sections", &subjects(&["Pdf Sections"])), "Pdf Sections 2");
        let messy = subjects(&["Pdf Sections 7", "Pdf Sections", "Pdf Sections 12 more", "Fix Pdf Sections 40", "Pdf Sections 1234567890"]);
        assert_eq!(next_subject("Pdf Sections", &messy), "Pdf Sections 8");
    }

    #[test]
    fn sync_commits_and_rebases() {
        let (ws, repo, tree) = workspace("sync");
        assert_eq!(one(TreeOp::Sync, &tree, "main").state, PlanState::Nothing("up to date"));
        commit_file(&repo, "m.txt", "m\n", "on main");
        fs::write(tree.join("new.txt"), "new\n").unwrap();
        let p = one(TreeOp::Sync, &tree, "main");
        assert_eq!((p.branch.as_str(), p.changes, p.ahead_behind, p.message.as_str()), ("feat-x", 1, Some((0, 1)), "Feat X"));
        assert_eq!(p.main, repo);
        let out = run(&job(TreeOp::Sync, &tree, "main"));
        assert!(out.result.is_ok() && out.stopped_in.is_none() && out.force_push.is_none(), "{out:?}");
        assert_eq!(one(TreeOp::Sync, &tree, "main").ahead_behind, Some((1, 0)));
        assert!(tree.join("m.txt").exists());

        // The next default message counts up; a given one is used as is.
        fs::write(tree.join("new.txt"), "newer\n").unwrap();
        let mut second = job(TreeOp::Sync, &tree, "main");
        assert_eq!(second.plan.message, "Feat X 2");
        second.message = " my words ".into();
        run(&second).result.unwrap();
        assert_eq!(git::recent_commits(&tree, 1).unwrap()[0].1, "my words");

        // Behind but clean: rebased without a commit.
        commit_file(&repo, "m.txt", "m2\n", "more on main");
        run(&job(TreeOp::Sync, &tree, "main")).result.unwrap();
        assert_eq!(one(TreeOp::Sync, &tree, "main").ahead_behind, Some((2, 0)));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn sync_refuses_what_it_cannot_do_safely() {
        let (ws, repo, tree) = workspace("sync-blocked");
        assert!(blocked(&one(TreeOp::Sync, &repo, "main")).contains("own checkout"));
        assert!(blocked(&one(TreeOp::Sync, &tree, "")).contains("choose"));
        assert!(blocked(&one(TreeOp::Sync, &tree, "nope")).contains("no branch nope"));
        assert!(blocked(&one(TreeOp::Sync, &tree, "feat-x")).contains("itself"));
        assert!(blocked(&one(TreeOp::Sync, &tree, "--exec=x")).contains("cannot start"));
        assert!(matches!(one(TreeOp::Sync, &ws.join("gone"), "main").state, PlanState::Blocked(_)));

        // The worktree moved to another branch after the table was drawn.
        commit_file(&repo, "m.txt", "m\n", "on main");
        let stale = job(TreeOp::Sync, &tree, "main");
        git::create_branch(&tree, "elsewhere").unwrap();
        assert!(run(&stale).result.unwrap_err().contains("check again"));
        git::run(&tree, &["switch", "-q", "--detach"]).unwrap();
        assert!(blocked(&one(TreeOp::Sync, &tree, "main")).contains("detached"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn a_sync_conflict_is_left_to_resolve() {
        let (ws, repo, tree) = workspace("sync-conflict");
        commit_file(&repo, "a.txt", "ours\n", "on main");
        fs::write(tree.join("a.txt"), "theirs\n").unwrap();
        let out = run(&job(TreeOp::Sync, &tree, "main"));
        assert!(out.result.is_err());
        assert_eq!(out.stopped_in.as_deref(), Some(tree.as_path()));
        let p = one(TreeOp::Sync, &tree, "main");
        assert!(blocked(&p).contains("Rebase in progress"));
        assert_eq!(p.branch, "feat-x", "the branch is known although HEAD is detached");
        assert!(blocked(&one(TreeOp::Remove, &tree, "main")).contains("Rebase in progress"));

        fs::write(tree.join("a.txt"), "both\n").unwrap();
        git::stage(&tree, &["a.txt".into()]).unwrap();
        git::continue_op(&tree, OpKind::Rebase).unwrap();
        assert_eq!(one(TreeOp::Sync, &tree, "main").state, PlanState::Nothing("up to date"));
        assert_eq!(git::recent_commits(&tree, 1).unwrap()[0].1, "Feat X");
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn sync_offers_to_replace_a_pushed_branch() {
        let (ws, repo, tree) = workspace("sync-push");
        add_remote(&repo);
        commit_file(&tree, "x.txt", "x\n", "on x");
        git::push(&tree).unwrap();
        commit_file(&repo, "m.txt", "m\n", "on main");
        let out = run(&job(TreeOp::Sync, &tree, "main"));
        let up = out.force_push.expect("the pushed branch was rewritten");
        git::push_with_lease(&tree, "feat-x", &up).unwrap();
        commit_file(&tree, "x.txt", "x2\n", "more");
        assert!(run(&job(TreeOp::Sync, &tree, "main")).force_push.is_none(), "a normal push will do");
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn merge_uses_the_checkout_that_has_the_branch() {
        let (ws, repo, tree) = workspace("merge");
        assert_eq!(one(TreeOp::Merge, &tree, "main").state, PlanState::Nothing("already merged"));
        commit_file(&tree, "x.txt", "x\n", "on x");
        let p = one(TreeOp::Merge, &tree, "main");
        assert_eq!((p.state.clone(), p.receiving.as_deref(), p.switches_from.clone()), (PlanState::Ready, Some(repo.as_path()), None));
        assert_eq!(p.affected(), repo);
        run(&job(TreeOp::Merge, &tree, "main")).result.unwrap();
        assert!(repo.join("x.txt").exists());

        // The branch is checked out in another worktree.
        let release = add_tree(&ws, &repo, "release");
        commit_file(&tree, "x.txt", "x2\n", "more on x");
        let p = one(TreeOp::Merge, &tree, "release");
        assert_eq!(p.receiving.as_deref(), Some(release.as_path()));
        run(&job(TreeOp::Merge, &tree, "release")).result.unwrap();
        assert_eq!(fs::read_to_string(release.join("x.txt")).unwrap(), "x2\n");
        assert_eq!(fs::read_to_string(repo.join("x.txt")).unwrap(), "x\n", "main is untouched");

        // Nobody has it: the repository's own checkout switches, and only if that was shown.
        git::run(&repo, &["branch", "v2"]).unwrap();
        let shown = job(TreeOp::Merge, &tree, "v2");
        assert_eq!((shown.plan.receiving.as_deref(), shown.plan.switches_from.as_deref()), (Some(repo.as_path()), Some("main")));
        git::run(&repo, &["switch", "-q", "-c", "other"]).unwrap();
        assert!(run(&shown).result.unwrap_err().contains("check again"));
        assert_eq!(git::head_branch(&repo).as_deref(), Some("other"));
        git::checkout(&repo, "main").unwrap();
        run(&shown).result.unwrap();
        assert_eq!(git::head_branch(&repo).as_deref(), Some("v2"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn merge_needs_clean_checkouts_and_a_local_branch() {
        let (ws, repo, tree) = workspace("merge-blocked");
        commit_file(&tree, "a.txt", "x\n", "on x");
        assert!(blocked(&one(TreeOp::Merge, &tree, "nope")).contains("no local branch"));
        assert!(blocked(&one(TreeOp::Merge, &repo, "main")).contains("own checkout"));
        fs::write(repo.join("stray.txt"), "s\n").unwrap();
        assert!(blocked(&one(TreeOp::Merge, &tree, "main")).contains("1 uncommitted change in"));
        fs::remove_file(repo.join("stray.txt")).unwrap();
        fs::write(tree.join("stray.txt"), "s\n").unwrap();
        assert!(blocked(&one(TreeOp::Merge, &tree, "main")).contains("sync first"));
        fs::remove_file(tree.join("stray.txt")).unwrap();

        // The prediction matches what then happens.
        commit_file(&repo, "a.txt", "main\n", "on main");
        let shown = job(TreeOp::Merge, &tree, "main");
        assert_eq!((shown.plan.state.clone(), shown.plan.conflicts.clone()), (PlanState::Ready, vec!["a.txt".to_string()]));
        let out = run(&shown);
        assert_eq!(out.stopped_in.as_deref(), Some(repo.as_path()));
        assert_eq!(git::status(&repo).unwrap().conflict_count(), 1);
        assert!(blocked(&one(TreeOp::Merge, &tree, "main")).contains("Merge in progress"));
        git::abort_op(&repo, OpKind::Merge).unwrap();
        assert_eq!(one(TreeOp::Merge, &tree, "main").state, PlanState::Ready);
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn remove_keeps_unfinished_and_unmerged_work() {
        let (ws, repo, tree) = workspace("remove");
        fs::write(tree.join("stray.txt"), "s\n").unwrap();
        assert!(blocked(&one(TreeOp::Remove, &tree, "main")).contains("1 uncommitted change"));
        let mut forced = job(TreeOp::Remove, &tree, "main");
        forced.plan.state = PlanState::Ready;
        assert!(run(&forced).result.is_err() && tree.exists(), "checked again before removing");
        fs::remove_file(tree.join("stray.txt")).unwrap();
        git::run(&repo, &["worktree", "lock", &tree.to_string_lossy()]).unwrap();
        assert!(blocked(&one(TreeOp::Remove, &tree, "main")).contains("locked"));
        git::run(&repo, &["worktree", "unlock", &tree.to_string_lossy()]).unwrap();

        let branches = || git::local_branches(&repo).unwrap();
        run(&job(TreeOp::Remove, &tree, "main")).result.unwrap();
        assert!(!tree.exists() && !tree.parent().unwrap().exists(), "the empty branch folder goes too");
        assert_eq!(branches(), ["main"]);
        assert!(ws.join("shop").exists());

        // Unmerged: the folder goes, the branch stays. The same without a known working branch.
        for (branch, base) in [("feat-y", "main"), ("feat-z", "")] {
            let tree = add_tree(&ws, &repo, branch);
            commit_file(&tree, "y.txt", branch, "work");
            let j = job(TreeOp::Remove, &tree, base);
            assert!(!j.plan.merged && j.plan.state == PlanState::Ready);
            run(&j).result.unwrap();
            assert!(!tree.exists());
        }
        assert_eq!(branches(), ["feat-y", "feat-z", "main"]);

        // Merged, but the user keeps branches; and the working branch itself is never deleted.
        let tree = add_tree(&ws, &repo, "feat-w");
        let mut keep = job(TreeOp::Remove, &tree, "main");
        keep.delete_branch = false;
        run(&keep).result.unwrap();
        let tree = add_tree(&ws, &repo, "v3");
        run(&job(TreeOp::Remove, &tree, "v3")).result.unwrap();
        assert_eq!(branches(), ["feat-w", "feat-y", "feat-z", "main", "v3"]);

        // Commits on a detached HEAD belong to no branch.
        let tree = add_tree(&ws, &repo, "loose");
        git::run(&tree, &["switch", "-q", "--detach"]).unwrap();
        assert_eq!(one(TreeOp::Remove, &tree, "main").state, PlanState::Ready);
        commit_file(&tree, "l.txt", "l\n", "loose");
        assert!(blocked(&one(TreeOp::Remove, &tree, "main")).contains("detached"));

        // Pruning forgets a missing worktree and keeps its branch.
        fs::remove_dir_all(&tree).unwrap();
        assert!(git::worktrees(&repo).unwrap()[1].prunable);
        git::worktree_prune(&repo).unwrap();
        assert_eq!(git::worktrees(&repo).unwrap().len(), 1);
        assert!(branches().contains(&"loose".to_string()));
        let _ = fs::remove_dir_all(&ws);
    }

    fn row(path: &str, state: PlanState, conflicts: &[&str]) -> TreePlan {
        TreePlan {
            path: PathBuf::from(path),
            branch: "feat-x".into(),
            changes: 2,
            ahead_behind: Some((1, 2)),
            message: "Feat X".into(),
            receiving: Some(PathBuf::from("ws/shop")),
            switches_from: Some("other".into()),
            conflicts: conflicts.iter().map(|s| s.to_string()).collect(),
            state,
            ..Default::default()
        }
    }

    fn dialog(op: TreeOp) -> TreeDialog {
        let trees = ["t/a", "t/b", "t/c", "t/d"].map(PathBuf::from).to_vec();
        let mut dlg = TreeDialog::new(op, "feat-x".into(), Some("p".into()), trees, Some("main".into()));
        dlg.start_planning(1);
        dlg.set_plans(vec![
            row("t/a", PlanState::Ready, &[]),
            row("t/b", PlanState::Ready, &["x.rs"]),
            row("t/c", PlanState::Nothing("up to date"), &[]),
            row("t/d", PlanState::Blocked("no branch main in this repository, and a long explanation of what to do about it".into()), &[]),
        ]);
        dlg
    }

    #[test]
    fn jobs_follow_the_ticks_and_messages() {
        let mut dlg = dialog(TreeOp::Sync);
        let paths = |d: &TreeDialog| d.jobs().iter().map(|j| j.plan.path.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(paths(&dlg), ["t/a"], "conflicts, finished and blocked rows start unticked");
        dlg.rows.iter_mut().for_each(|r| r.chosen = Some(true));
        assert_eq!(paths(&dlg), ["t/a", "t/b"], "only ready rows can be ticked");
        dlg.rows[0].message = " own ".into();
        dlg.message = " shared ".into();
        assert_eq!(dlg.jobs().iter().map(|j| j.message.clone()).collect::<Vec<_>>(), ["own", "shared"]);

        // Checking again keeps the user's choices.
        dlg.rows[0].chosen = Some(false);
        dlg.start_planning(2);
        assert!(dlg.jobs().is_empty(), "not while checking");
        dlg.set_plans(vec![row("t/b", PlanState::Ready, &["x.rs"]), row("t/a", PlanState::Ready, &[])]);
        assert_eq!(paths(&dlg), ["t/b"]);
        assert_eq!(dlg.rows[1].message, " own ");

        // The table no longer matches the branch that was typed.
        dlg.base = "other".into();
        assert!(dlg.jobs().is_empty());
        assert_eq!(dlg.base_to_save(), None, "nowhere to save it");
        dlg.base_owner = Some("Shop".into());
        assert_eq!(dlg.base_to_save(), None, "not ticked, as the project has a working branch");
        dlg.save_base = true;
        assert_eq!(dlg.base_to_save().as_deref(), Some("other"));
        dlg.base = "main".into();
        assert_eq!(dlg.base_to_save(), None, "already set");
    }

    #[test]
    fn follow_ups_depend_on_the_outcomes() {
        let upstream = Upstream { remote: "origin".into(), remote_ref: "refs/heads/feat-x".into(), commit: "1".into(), label: "origin/feat-x".into() };
        let mut dlg = dialog(TreeOp::Merge);
        let ok = TreeOutcome { result: Ok(String::new()), stopped_in: None, force_push: Some(upstream) };
        dlg.set_outcome(Path::new("t/a"), ok);
        dlg.set_outcome(Path::new("t/b"), TreeOutcome { result: Err("x".into()), stopped_in: None, force_push: None });
        assert_eq!(dlg.merged_trees(), [PathBuf::from("t/a"), PathBuf::from("t/c")]);
        assert_eq!(dlg.force_pushes().len(), 1);
        dlg.clear_force_push(Path::new("t/a"));
        assert!(dlg.force_pushes().is_empty());
    }

    /// Draws every operation in every phase headlessly: nothing is clicked, so nothing may
    /// be emitted and nothing may panic.
    #[test]
    fn dialog_renders_headlessly() {
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))),
            ..Default::default()
        };
        for op in ALL_OPS {
            let empty = TreeDialog::new(op, "feat-x".into(), None, vec![PathBuf::from("t/a")], None);
            let mut dialogs = vec![empty];
            for phase in [Phase::Planning, Phase::Ready, Phase::Running, Phase::Done] {
                let mut dlg = dialog(op);
                dlg.phase = phase;
                dlg.terminals = 1;
                dlg.base_owner = Some("Shop".into());
                if phase == Phase::Done {
                    dlg.base = "bad name".into();
                    let place = Some(PathBuf::from("t/a"));
                    dlg.set_outcome(Path::new("t/a"), TreeOutcome { result: Err("CONFLICT".into()), stopped_in: place, force_push: None });
                    dlg.set_outcome(Path::new("t/b"), TreeOutcome { result: Ok("done".into()), stopped_in: None, force_push: None });
                }
                dialogs.push(dlg);
            }
            for dlg in &mut dialogs {
                for _ in 0..2 {
                    let mut acts = Vec::new();
                    let _ = ctx.run(input(), |ctx| dialog_ui(ctx, dlg, &mut acts));
                    assert!(acts.is_empty(), "nothing was clicked: {acts:?}");
                }
            }
        }
    }
}
