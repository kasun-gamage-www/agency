//! The egui front end. Rendering code never mutates the workspace directly:
//! it emits `Action`s, which are applied after the frame is laid out.

use crate::board::{self, BoardAction, BoardView, GitRef, ViewPrefs};
use crate::db::{BoardData, Db, LinkKind};
use crate::git::{self, repo_name, Branch, FileStatus, LogLine, OpKind, RepoStatus, Stash, Upstream};
use crate::store::{Project, Store};
use crate::terminal::{self, Terminal};
use crate::theme::{self, palette as pal};
use crate::toast::{ToastAction, ToastKind, Toasts};
use crate::widgets::{self, ConfirmSpec, ModalResult};
use crate::worktree::{self, RepoInfo, WorktreeAction, WorktreeDialog, WorktreeRequest};
use crate::worktree_graph::{self, GraphAction, GraphView, RepoTrees};
use crate::worktree_ops::{self, ForcePush, Phase, TreeDialog, TreeOp, TreeOpAction, TreeOutcome, TreePlan, ALL_OPS};
use eframe::egui::{
    self, text::LayoutJob, Color32, FontId, RichText, Sense, TextFormat, TextStyle, TextWrapMode,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};


const SHOW_ACTIVITY_KEY: &str = "show_activity";
const BOARD_PREFS_KEY: &str = "board_prefs";
const SELECTION_KEY: &str = "last_selection";
const WORKING_BRANCH_HINT: &str = "The branch this project's worktrees are synced onto and merged into";

#[derive(Clone, PartialEq)]
enum Selection {
    None,
    Project(usize),
    Board(usize),
    Graph(usize),
    Repo(PathBuf),
}

/// A `Selection` that survives restarts and project reordering: projects by id, not index.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
enum SavedSelection {
    None,
    Project(String),
    Board(String),
    Graph(String),
    Repo(PathBuf),
}

/// The ⋯ menu with a project's less frequent actions, in the sidebar and the page header.
fn project_menu(ui: &mut egui::Ui, i: usize, project: &Project, acts: &mut Vec<Action>) {
    ui.menu_button("⋯", |ui| {
        if ui.button("Choose repositories…").clicked() {
            acts.push(Action::OpenManage(i));
            ui.close_menu();
        }
        if ui.button("Add repository…").clicked() {
            acts.push(Action::AddRepos(Some(i)));
            ui.close_menu();
        }
        let worktree = ui.add_enabled(!project.repos.is_empty(), egui::Button::new("New worktree…"));
        if worktree
            .on_hover_text("Create one branch as a git worktree in the project's repositories")
            .on_disabled_hover_text("Add a repository first")
            .clicked()
        {
            acts.push(Action::OpenWorktree { project: Some(i), repo: None });
            ui.close_menu();
        }
        if ui.button("Working branch…").on_hover_text(WORKING_BRANCH_HINT).clicked() {
            acts.push(Action::OpenWorkingBranch(i));
            ui.close_menu();
        }
        if project.working_branch.is_some() && ui.button("Clear working branch").clicked() {
            acts.push(Action::SetWorkingBranch(i, None));
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Rename…").clicked() {
            acts.push(Action::OpenRename(i));
            ui.close_menu();
        }
        if ui.button(RichText::new("Delete project…").color(pal().red)).clicked() {
            acts.push(Action::AskDeleteProject(i));
            ui.close_menu();
        }
    })
    .response
    .on_hover_text("Project actions");
}

/// The modes of a project page, in switcher order.
fn project_modes(i: usize) -> [(Selection, &'static str); 3] {
    [(Selection::Project(i), "Overview"), (Selection::Board(i), "Board"), (Selection::Graph(i), "Graph")]
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    History,
    Changes,
    Branches,
    Terminal,
}

#[derive(Clone, Copy)]
enum RemoteOp {
    Fetch,
    Pull,
    Push,
}

impl RemoteOp {
    fn label(self) -> &'static str {
        match self {
            RemoteOp::Fetch => "Fetch",
            RemoteOp::Pull => "Pull",
            RemoteOp::Push => "Push",
        }
    }
}

#[derive(Clone)]
enum Action {
    // Workspace
    Select(Selection),
    OpenNewProject,
    OpenRename(usize),
    OpenManage(usize),
    AddRepos(Option<usize>),
    ScanFolder(Option<usize>),
    RemoveRepo(PathBuf),
    SetRepoInProject(usize, PathBuf, bool),
    CreateProject(String),
    RenameProject(usize, String),
    DeleteProject(usize),
    Remote(PathBuf, RemoteOp),
    RemoteAll(usize, RemoteOp),
    RefreshSummaries(Vec<PathBuf>),
    OpenFolder(PathBuf),
    OpenTerminal(PathBuf),
    NewTerminal(PathBuf),
    CloseTerminal(PathBuf, usize),
    RestartTerminal(PathBuf, usize),
    SelectTerminal(PathBuf, usize),
    Confirm(ConfirmSpec, Box<Action>),
    /// Ask before deleting project `i`, saying how much of its board goes with it.
    AskDeleteProject(usize),
    /// Open the New-worktree dialog for a project's repositories, or for one repository.
    OpenWorktree { project: Option<usize>, repo: Option<PathBuf> },
    Worktree(WorktreeAction),
    OpenWorkingBranch(usize),
    SetWorkingBranch(usize, Option<String>),
    /// Open the Sync, Merge or Remove dialog for some worktrees; `title` names them.
    OpenTreeOp { op: TreeOp, title: String, project: Option<usize>, trees: Vec<PathBuf> },
    TreeOp(TreeOpAction),
    AskForcePush(Vec<ForcePush>),
    ForcePush(Vec<ForcePush>),
    PruneWorktrees(Vec<PathBuf>),
    // Current project board
    Board(BoardAction),
    // Current project graph
    Graph(GraphAction),
    // Current repository
    ReloadRepo,
    LoadLog,
    SelectCommit(String),
    SelectFile(String, bool),
    Stage(Vec<String>),
    Unstage(Vec<String>),
    Discard(FileStatus),
    Commit,
    Checkout(String),
    CheckoutRemote(String),
    CreateBranch(String),
    DeleteBranch(String, bool),
    Merge(String),
    /// Finish or give up on an operation that stopped on a conflict.
    ContinueOp(OpKind),
    AbortOp(OpKind),
    StashPush,
    StashApply(String, bool),
    StashDrop(String),
}

/// What to do in the UI once a background git operation finishes.
#[derive(Clone, Debug, PartialEq)]
enum OpFollow {
    None,
    /// Part of a batch that sums itself up in one toast, so this only goes to Activity.
    Batch,
    /// Clear the commit box after a successful commit, unless it was edited meanwhile.
    ClearCommitMsg(String),
    ClearNewBranch(String),
    /// After a failed delete, offer a force delete if the branch isn't merged.
    OfferForceDelete(String),
    /// Link a branch just made from a ticket to that ticket.
    LinkTicketBranch { ticket: i64, name: String },
}

/// The parts of a repository view read from git on a background thread.
struct RepoLoad {
    log: Result<Vec<LogLine>, String>,
    status: Result<RepoStatus, String>,
    branches: Vec<Branch>,
    stashes: Vec<Stash>,
    /// Set when the branch was rewritten since it was pushed, and may replace its upstream.
    force_push: Option<Upstream>,
}

impl RepoLoad {
    fn read(path: &Path, all_branches: bool, limit: usize) -> Self {
        let status = git::status(path);
        let diverged = status.as_ref().ok().filter(|s| s.ahead > 0 && s.behind > 0 && s.unfinished.is_none());
        Self {
            log: git::log(path, all_branches, limit),
            force_push: diverged.and_then(|s| git::replaceable_upstream(path, &s.branch)),
            status,
            branches: git::branches(path).unwrap_or_default(),
            stashes: git::stashes(path).unwrap_or_default(),
        }
    }
}

enum TaskMsg {
    Op { repo: PathBuf, label: String, result: Result<String, String>, follow: OpFollow },
    /// Fresh contents for the repository view; `gen` drops answers to older requests.
    RepoLoaded { path: PathBuf, gen: u64, load: Box<RepoLoad> },
    Summary { repo: PathBuf, result: Result<RepoStatus, String> },
    /// Branches and commits found in a project's repositories, for linking to tickets.
    BoardRefs { project_id: String, refs: Vec<GitRef>, manual: bool },
    /// A worktree batch finished; `created` holds the new working trees that succeeded.
    WorktreesDone {
        project_name: String,
        /// Id of the project the worktrees were made from.
        source: Option<String>,
        branch: String,
        add_project: bool,
        attempted: usize,
        created: Vec<PathBuf>,
    },
    /// Branches of the repositories in the New-worktree dialog.
    WorktreeInfo(Vec<(PathBuf, RepoInfo)>),
    /// What the Sync, Merge or Remove dialog would do; `gen` drops answers to older requests.
    TreePlans { gen: u64, plans: Vec<TreePlan> },
    /// One worktree of a Sync, Merge or Remove is done.
    TreeRow { gen: u64, op: TreeOp, plan: Box<TreePlan>, outcome: TreeOutcome },
    TreeOpDone { gen: u64, op: TreeOp, done: usize, attempted: usize },
    Pruned { failed: usize },
    /// A board read on a worker thread; gen drops answers to older requests.
    BoardLoaded { project_id: String, gen: u64, result: Result<Box<BoardData>, String> },
    /// The worktrees of a project's repositories, for its Graph.
    Graph { project_id: String, gen: u64, data: Vec<RepoTrees> },
}

struct LogEntry {
    /// The repository, or another short name for where it happened ("Board").
    context: String,
    label: String,
    ok: bool,
    output: String,
}

struct RepoView {
    path: PathBuf,
    tab: Tab,
    log: Vec<LogLine>,
    log_all: bool,
    log_limit: usize,
    log_error: Option<String>,
    filter: String,
    selected_commit: Option<String>,
    commit_detail: Vec<String>,
    status: Option<RepoStatus>,
    status_error: Option<String>,
    selected_file: Option<(String, bool)>,
    file_diff: Vec<String>,
    commit_msg: String,
    amend: bool,
    branches: Vec<Branch>,
    stashes: Vec<Stash>,
    new_branch: String,
    force_push: Option<Upstream>,
    /// True until the first background load arrives, and again while reloading.
    loading: bool,
    /// Bumped by every load request, so only the newest answer is applied.
    gen: u64,
}

impl RepoView {
    /// An empty view; `AgencyApp::spawn_repo_load` fills it in the background.
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            tab: Tab::History,
            log: Vec::new(),
            log_all: true,
            log_limit: 500,
            log_error: None,
            filter: String::new(),
            selected_commit: None,
            commit_detail: Vec::new(),
            status: None,
            status_error: None,
            selected_file: None,
            file_diff: Vec::new(),
            commit_msg: String::new(),
            amend: false,
            branches: Vec::new(),
            stashes: Vec::new(),
            new_branch: String::new(),
            force_push: None,
            loading: true,
            gen: 0,
        }
    }

    fn apply(&mut self, load: RepoLoad) {
        self.loading = false;
        match load.log {
            Ok(log) => {
                self.log = log;
                self.log_error = None;
            }
            Err(e) => {
                self.log.clear();
                self.log_error = Some(e);
            }
        }
        self.branches = load.branches;
        self.stashes = load.stashes;
        self.force_push = load.force_push;
        match load.status {
            Ok(s) => {
                self.status = Some(s);
                self.status_error = None;
            }
            Err(e) => {
                self.status = None;
                self.status_error = Some(e);
            }
        }
        // Keep the diff pane in sync, or clear it if the file is no longer in that list.
        if let Some((path, staged)) = self.selected_file.clone() {
            let still_listed = self.status.as_ref().is_some_and(|s| {
                s.files
                    .iter()
                    .any(|f| f.path == path && if staged { f.has_staged() } else { f.has_unstaged() })
            });
            if still_listed {
                self.select_file(path, staged);
            } else {
                self.selected_file = None;
                self.file_diff.clear();
            }
        }
    }

    fn select_commit(&mut self, hash: String) {
        self.commit_detail = git::show(&self.path, &hash).unwrap_or_else(|e| vec![e]);
        self.selected_commit = Some(hash);
    }

    fn select_file(&mut self, path: String, staged: bool) {
        let untracked = self
            .status
            .as_ref()
            .and_then(|s| s.files.iter().find(|f| f.path == path))
            .is_some_and(|f| f.is_untracked());
        self.file_diff = git::file_diff(&self.path, &path, staged, untracked);
        self.selected_file = Some((path, staged));
    }
}

/// The terminals open in one repository. They live outside `RepoView` so they
/// keep running while another repository is selected.
#[derive(Default)]
struct TermSet {
    tabs: Vec<Terminal>,
    active: usize,
}

impl TermSet {
    fn alive(&self) -> usize {
        self.tabs.iter().filter(|t| t.is_alive()).count()
    }

    fn has_unseen_output(&self) -> bool {
        self.tabs.iter().any(Terminal::has_unseen_output)
    }
}

pub struct AgencyApp {
    store: Store,
    /// Board storage; `None` if the database could not be opened (the error is shown at startup).
    db: Option<Db>,
    selection: Selection,
    /// The project page a repository was opened from, for its breadcrumb.
    came_from: Option<SavedSelection>,
    repo_view: Option<RepoView>,
    board_view: Option<BoardView>,
    /// The board being read in the background, and its request number.
    board_loading: Option<(String, u64)>,
    board_gen: u64,
    graph_view: Option<GraphView>,
    /// Bumped by every Graph request, so only the newest answer is shown.
    graph_gen: u64,
    /// View settings per project id, saved with the window state.
    board_prefs: HashMap<String, ViewPrefs>,
    summaries: HashMap<PathBuf, Result<RepoStatus, String>>,
    loading: HashSet<PathBuf>,
    running: HashMap<PathBuf, usize>,
    terminals: HashMap<PathBuf, TermSet>,
    tx: Sender<TaskMsg>,
    rx: Receiver<TaskMsg>,
    ctx: egui::Context,
    activity: Vec<LogEntry>,
    show_activity: bool,
    /// Failures logged since the Activity panel was last opened.
    unseen_errors: usize,
    toasts: Toasts,
    new_project: Option<String>,
    rename_project: Option<(usize, String)>,
    manage_project: Option<usize>,
    worktree_dialog: Option<WorktreeDialog>,
    /// A project's working branch being typed.
    working_branch: Option<(usize, String)>,
    /// The open Sync, Merge or Remove dialog.
    tree_dialog: Option<TreeDialog>,
    tree_gen: u64,
    /// The open confirmation: what it asks, what runs on confirm, and whether it is armed.
    confirm: Option<(ConfirmSpec, Action, bool)>,
    error: Option<String>,
}

impl AgencyApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install(&cc.egui_ctx);
        let (tx, rx) = channel();
        let (store, load_error) = Store::load();
        let (db, db_error) = match Db::open() {
            Ok(db) => (Some(db), None),
            Err(e) => (None, Some(format!("Could not open the board database; boards are unavailable:\n{e}"))),
        };
        let mut app = Self {
            store,
            db,
            selection: Selection::None,
            came_from: None,
            repo_view: None,
            board_view: None,
            board_loading: None,
            board_gen: 0,
            graph_view: None,
            graph_gen: 0,
            summaries: HashMap::new(),
            loading: HashSet::new(),
            running: HashMap::new(),
            terminals: HashMap::new(),
            tx,
            rx,
            ctx: cc.egui_ctx.clone(),
            activity: Vec::new(),
            unseen_errors: 0,
            toasts: Toasts::default(),
            show_activity: cc
                .storage
                .and_then(|s| eframe::get_value(s, SHOW_ACTIVITY_KEY))
                .unwrap_or(false),
            board_prefs: cc.storage.and_then(|s| eframe::get_value(s, BOARD_PREFS_KEY)).unwrap_or_default(),
            new_project: None,
            rename_project: None,
            manage_project: None,
            worktree_dialog: None,
            working_branch: None,
            tree_dialog: None,
            tree_gen: 0,
            confirm: None,
            error: None,
        };
        if git::version().is_none() {
            app.error = Some(
                "Could not run `git`. Install Git and make sure it is on your PATH.".to_string(),
            );
        }
        for msg in [load_error, db_error].into_iter().flatten() {
            app.report_error(msg);
        }
        for repo in app.store.repos.clone() {
            app.refresh_summary(repo);
        }
        // Come back to where the user left off; loading runs in the background.
        let saved: Option<SavedSelection> = cc.storage.and_then(|s| eframe::get_value(s, SELECTION_KEY));
        if let Some(sel) = saved.and_then(|s| app.restore_selection(&s)) {
            app.select(sel);
        }
        app
    }

    // ---------------------------------------------------------------- state

    fn save_selection(&self, sel: &Selection) -> SavedSelection {
        let id = |i: &usize| self.store.projects.get(*i).map(|p| p.id.clone());
        match sel {
            Selection::None => SavedSelection::None,
            Selection::Project(i) => id(i).map_or(SavedSelection::None, SavedSelection::Project),
            Selection::Board(i) => id(i).map_or(SavedSelection::None, SavedSelection::Board),
            Selection::Graph(i) => id(i).map_or(SavedSelection::None, SavedSelection::Graph),
            Selection::Repo(p) => SavedSelection::Repo(p.clone()),
        }
    }

    /// The live selection for a saved one, if its project or repository still exists.
    fn restore_selection(&self, saved: &SavedSelection) -> Option<Selection> {
        let index = |id: &str| self.store.projects.iter().position(|p| p.id == id);
        match saved {
            SavedSelection::None => None,
            SavedSelection::Project(id) => index(id).map(Selection::Project),
            SavedSelection::Board(id) => index(id).map(Selection::Board),
            SavedSelection::Graph(id) => index(id).map(Selection::Graph),
            SavedSelection::Repo(p) => self.store.repos.contains(p).then(|| Selection::Repo(p.clone())),
        }
    }

    /// The project page to offer as "back" from a repository: the one it was opened from,
    /// or else the first project that contains it.
    fn breadcrumb(&self, repo: &Path) -> Option<(String, Selection)> {
        let from = self.came_from.as_ref().and_then(|s| self.restore_selection(s));
        let from = from.filter(|s| match s {
            Selection::Project(i) | Selection::Board(i) | Selection::Graph(i) => {
                self.store.projects[*i].repos.iter().any(|r| r == repo)
            }
            _ => false,
        });
        let sel = from.or_else(|| {
            self.store.projects.iter().position(|p| p.repos.iter().any(|r| r == repo)).map(Selection::Project)
        })?;
        let (Selection::Project(i) | Selection::Board(i) | Selection::Graph(i)) = sel else { return None };
        Some((self.store.projects[i].name.clone(), sel))
    }

    fn save(&mut self) {
        if let Err(e) = self.store.save() {
            self.error = Some(format!("Could not save workspace: {e}"));
        }
    }

    fn report_error(&mut self, msg: String) {
        match &mut self.error {
            Some(existing) => {
                existing.push_str("\n\n");
                existing.push_str(&msg);
            }
            None => self.error = Some(msg),
        }
    }

    /// Logs a git operation's outcome to Activity and, unless it is part of a batch, says
    /// how it went in a toast.
    fn record(&mut self, repo: &Path, label: &str, result: Result<String, String>, batch: bool) {
        let name = repo_name(repo);
        match result {
            Ok(output) => {
                // Staging shows up in the file lists straight away, so it needs no toast.
                if !batch && !matches!(label, "Stage" | "Unstage") {
                    self.toasts.push(ToastKind::Success, format!("{label} done in {name}"));
                }
                self.activity.push(LogEntry { context: name, label: label.to_string(), ok: true, output });
            }
            Err(e) if batch => self.log_failure(name, label, e),
            Err(e) => self.log_error(name.clone(), label, &format!("{label} failed in {name}"), e),
        }
    }

    /// Reports a failure that doesn't stop the app: a toast with the short text, and
    /// the full error in Activity.
    fn notify_error(&mut self, context: &str, msg: String) {
        let (headline, detail) = match msg.split_once('\n') {
            Some((first, rest)) => (first.trim_end_matches(':').to_string(), rest.to_string()),
            None => (msg.clone(), String::new()),
        };
        self.log_error(context.to_string(), &headline, &headline, if detail.is_empty() { msg } else { detail });
    }

    fn log_error(&mut self, context: String, label: &str, toast: &str, output: String) {
        let button = (!self.show_activity).then_some(("Details", ToastAction::OpenActivity));
        self.toasts.push_with(ToastKind::Error, toast, button);
        self.log_failure(context, label, output);
    }

    /// Adds a failure to Activity without a toast.
    fn log_failure(&mut self, context: String, label: &str, output: String) {
        self.activity.push(LogEntry { context, label: label.to_string(), ok: false, output });
        if !self.show_activity {
            self.unseen_errors += 1;
        }
    }

    fn handle_toast_action(&mut self, action: ToastAction) {
        match action {
            ToastAction::OpenActivity => {
                self.show_activity = true;
                self.unseen_errors = 0;
            }
            ToastAction::BoardUndo => self.handle(Action::Board(BoardAction::Undo)),
        }
    }

    fn refresh_summary(&mut self, repo: PathBuf) {
        if !self.loading.insert(repo.clone()) {
            return;
        }
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let result = git::status(&repo);
            let _ = tx.send(TaskMsg::Summary { repo, result });
            ctx.request_repaint();
        });
    }

    fn spawn_remote(&mut self, repo: PathBuf, op: RemoteOp) {
        *self.running.entry(repo.clone()).or_default() += 1;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let result = match op {
                RemoteOp::Fetch => git::fetch(&repo),
                RemoteOp::Pull => git::pull(&repo),
                RemoteOp::Push => git::push(&repo),
            };
            let _ = tx.send(TaskMsg::Op { repo, label: op.label().to_string(), result, follow: OpFollow::None });
            ctx.request_repaint();
        });
    }

    /// Runs a git operation on a background thread; `poll_tasks` records it, reloads the
    /// repository and carries out `follow`.
    fn spawn_repo_op(
        &mut self,
        repo: PathBuf,
        label: &str,
        follow: OpFollow,
        job: impl FnOnce(&Path) -> Result<String, String> + Send + 'static,
    ) {
        *self.running.entry(repo.clone()).or_default() += 1;
        let (tx, ctx, label) = (self.tx.clone(), self.ctx.clone(), label.to_string());
        std::thread::spawn(move || {
            let result = job(&repo);
            let _ = tx.send(TaskMsg::Op { repo, label, result, follow });
            ctx.request_repaint();
        });
    }

    /// Reads the open repository's history, status and branches on a background thread.
    fn spawn_repo_load(&mut self) {
        let Some(view) = self.repo_view.as_mut() else { return };
        view.gen += 1;
        view.loading = true;
        let (path, gen, all, limit) = (view.path.clone(), view.gen, view.log_all, view.log_limit);
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let load = Box::new(RepoLoad::read(&path, all, limit));
            let _ = tx.send(TaskMsg::RepoLoaded { path, gen, load });
            ctx.request_repaint();
        });
    }

    fn is_busy(&self, repo: &Path) -> bool {
        self.running.get(repo).copied().unwrap_or(0) > 0
    }

    fn mark_done(&mut self, repo: &Path) {
        if let Some(n) = self.running.get_mut(repo) {
            *n = n.saturating_sub(1);
        }
    }

    fn finish_op(&mut self, repo: &Path, ok: bool, follow: OpFollow) {
        match follow {
            OpFollow::None | OpFollow::Batch => {}
            OpFollow::ClearCommitMsg(sent) => {
                if let Some(view) = self.repo_view.as_mut().filter(|v| ok && v.path == repo && v.commit_msg.trim() == sent) {
                    view.commit_msg.clear();
                    view.amend = false;
                }
            }
            OpFollow::ClearNewBranch(sent) => {
                if let Some(view) = self.repo_view.as_mut().filter(|v| ok && v.path == repo && v.new_branch.trim() == sent) {
                    view.new_branch.clear();
                }
            }
            OpFollow::OfferForceDelete(name) => {
                // A failed delete most often means unmerged work; ask git rather than parse its (localised) message.
                if !ok && git::merged_branches(repo).is_ok_and(|merged| !merged.contains(&name)) {
                    self.confirm = Some((
                        ConfirmSpec::danger(
                            "Branch not merged",
                            format!("{name} has commits that aren't merged into the current branch.\nDelete it anyway? Those commits will only be reachable from the reflog."),
                            "Force delete",
                        ),
                        Action::DeleteBranch(name, true),
                        false,
                    ));
                }
            }
            OpFollow::LinkTicketBranch { ticket, name } => {
                if !ok {
                    return;
                }
                if let (Some(db), Some(view)) = (self.db.as_mut(), self.board_view.as_mut()) {
                    if let Err(e) = view.link_branch(db, ticket, repo, &name) {
                        self.notify_error("Board", format!("The branch was created but could not be linked to the ticket:\n{e}"));
                    }
                }
            }
        }
    }

    fn spawn_terminal(&mut self, repo: &Path) {
        match Terminal::spawn(repo, self.ctx.clone()) {
            Ok(t) => {
                let set = self.terminals.entry(repo.to_path_buf()).or_default();
                set.tabs.push(t);
                set.active = set.tabs.len() - 1;
            }
            Err(e) => self.notify_error(&repo_name(repo), format!("Could not open a terminal in {}:\n{e}", repo_name(repo))),
        }
    }

    fn poll_tasks(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                TaskMsg::Summary { repo, result } => {
                    self.loading.remove(&repo);
                    self.summaries.insert(repo, result);
                }
                TaskMsg::BoardRefs { project_id, refs, manual } => {
                    let Some(db) = self.db.as_mut() else { continue };
                    let Some(view) = self.board_view.as_mut().filter(|v| v.project_id == project_id) else { continue };
                    view.syncing = false;
                    match view.link_git_refs(db, &refs) {
                        // The automatic scan on opening a board stays quiet unless it finds something.
                        Ok(0) if manual => self.toasts.push(ToastKind::Info, "Git sync: no new branches or commits to link"),
                        Ok(0) => {}
                        Ok(n) => self.toasts.push(ToastKind::Success, format!("Git sync: linked {n} branch(es) or commit(s)")),
                        Err(e) => self.notify_error("Board", format!("Could not link git refs:\n{e}")),
                    }
                }
                TaskMsg::Op { repo, label, result, follow } => {
                    self.mark_done(&repo);
                    let ok = result.is_ok();
                    self.record(&repo, &label, result, follow == OpFollow::Batch);
                    self.finish_op(&repo, ok, follow);
                    self.after_change(&repo);
                }
                TaskMsg::RepoLoaded { path, gen, load } => {
                    let Some(view) = self.repo_view.as_mut().filter(|v| v.path == path && v.gen == gen) else { continue };
                    // The load read the status anyway, so the sidebar needn't ask again.
                    self.summaries.insert(path, load.status.clone());
                    view.apply(*load);
                }
                TaskMsg::BoardLoaded { project_id, gen, result } => {
                    if self.board_loading.as_ref() != Some(&(project_id.clone(), gen)) {
                        continue;
                    }
                    self.board_loading = None;
                    let Some(project) = self.store.projects.iter().find(|p| p.id == project_id).cloned() else { continue };
                    match result {
                        Ok(data) => self.install_board(&project, *data),
                        Err(e) => self.notify_error("Board", format!("Could not load the board:\n{e}")),
                    }
                }
                TaskMsg::Graph { project_id, gen, data } => {
                    let newest = gen == self.graph_gen;
                    if let Some(view) = self.graph_view.as_mut().filter(|v| newest && v.project_id == project_id) {
                        view.set_data(data);
                    }
                }
                TaskMsg::WorktreeInfo(infos) => {
                    if let Some(dlg) = self.worktree_dialog.as_mut() {
                        dlg.set_info(infos);
                    }
                }
                TaskMsg::TreePlans { gen, plans } => {
                    if let Some(dlg) = self.tree_dialog.as_mut().filter(|d| d.gen == gen) {
                        dlg.set_plans(plans);
                    }
                }
                TaskMsg::TreeRow { gen, op, plan, outcome } => self.finish_tree(gen, op, &plan, outcome),
                TaskMsg::TreeOpDone { gen, op, done, attempted } => {
                    if let Some(dlg) = self.tree_dialog.as_mut().filter(|d| d.gen == gen) {
                        dlg.phase = Phase::Done;
                    }
                    self.refresh_graph();
                    self.batch_toast(op.summary(done, attempted), done == attempted);
                }
                TaskMsg::Pruned { failed } => {
                    self.refresh_graph();
                    let text = match failed {
                        0 => "Pruned missing worktrees".to_string(),
                        n => format!("Could not prune worktrees in {n} repositories"),
                    };
                    self.batch_toast(text, failed == 0);
                }
                TaskMsg::WorktreesDone { project_name, source, branch, add_project, attempted, created } => {
                    self.refresh_graph();
                    let made = created.len();
                    let (kind, mut text) = match made {
                        n if n == attempted && n == 1 => (ToastKind::Success, format!("Created a worktree for {branch}")),
                        n if n == attempted => (ToastKind::Success, format!("Created {n} worktrees for {branch}")),
                        0 => (ToastKind::Error, format!("No worktrees were created for {branch}")),
                        n => (ToastKind::Error, format!("Created {n} of {attempted} worktrees for {branch}")),
                    };
                    if add_project && made > 0 {
                        // More repositories for a branch made earlier join the project it has.
                        let same = |p: &Project| p.name == project_name && source.is_some() && p.source_project == source;
                        let i = match self.store.projects.iter().position(same) {
                            Some(i) => {
                                text.push_str(&format!(" in \"{project_name}\""));
                                i
                            }
                            None => {
                                text.push_str(&format!(" in the new project \"{project_name}\""));
                                self.store.projects.push(Project { source_project: source, ..Project::new(project_name) });
                                self.store.projects.len() - 1
                            }
                        };
                        self.add_repos(created, Some(i));
                        self.select(Selection::Project(i));
                    }
                    self.batch_toast(text, kind != ToastKind::Error);
                }
            }
        }
    }

    /// Sums up a batch whose failures are already in Activity, one per repository.
    fn batch_toast(&mut self, text: String, ok: bool) {
        if ok {
            self.toasts.push(ToastKind::Success, text);
        } else {
            self.toasts.push_with(ToastKind::Error, text, Some(("Details", ToastAction::OpenActivity)));
        }
    }

    fn after_change(&mut self, repo: &Path) {
        if self.repo_view.as_ref().is_some_and(|v| v.path == repo) {
            // The load refreshes the sidebar summary too.
            self.spawn_repo_load();
        } else {
            self.refresh_summary(repo.to_path_buf());
        }
    }

    fn select(&mut self, sel: Selection) {
        match &sel {
            Selection::Repo(path) => {
                if matches!(self.selection, Selection::Project(_) | Selection::Board(_) | Selection::Graph(_)) {
                    self.came_from = Some(self.save_selection(&self.selection));
                }
                if self.repo_view.as_ref().map(|v| &v.path) != Some(path) {
                    let mut view = RepoView::new(path.clone());
                    if self.terminals.get(path).is_some_and(|t| !t.tabs.is_empty()) {
                        view.tab = Tab::Terminal;
                    }
                    self.repo_view = Some(view);
                    self.spawn_repo_load();
                } else {
                    self.refresh_summary(path.clone());
                }
            }
            Selection::Project(i) => {
                let repos = self.store.projects.get(*i).map(|p| p.repos.clone()).unwrap_or_default();
                for r in repos {
                    self.refresh_summary(r);
                }
            }
            Selection::Board(i) => self.open_board(*i),
            Selection::Graph(i) => self.open_graph(*i),
            Selection::None => {}
        }
        self.selection = sel;
    }

    /// Loads project `i`'s board into `board_view`, keeping view state such as collapsed
    /// columns when it is already the open board.
    fn open_board(&mut self, i: usize) {
        let reopened = self
            .board_view
            .as_ref()
            .is_some_and(|v| self.store.projects.get(i).is_some_and(|p| p.id == v.project_id));
        if !reopened {
            self.stash_board_prefs();
        }
        let (Some(db), Some(project)) = (self.db.as_mut(), self.store.projects.get(i)) else { return };
        if reopened {
            let Some(view) = self.board_view.as_mut() else { return };
            view.repos = project.repos.clone();
            if let Err(e) = view.reload(db) {
                self.notify_error("Board", format!("Could not reload the board:\n{e}"));
            }
            return;
        }
        // A big board takes a moment to read, so do it on a worker with its own connection.
        if let Ok(Some(mut worker)) = db.sibling() {
            self.board_gen += 1;
            let (project, gen) = (project.clone(), self.board_gen);
            self.board_loading = Some((project.id.clone(), gen));
            let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
            std::thread::spawn(move || {
                let result = BoardView::read(&mut worker, &project).map_err(|e| e.to_string());
                let _ = tx.send(TaskMsg::BoardLoaded { project_id: project.id, gen, result: result.map(Box::new) });
                ctx.request_repaint();
            });
            return;
        }
        let project = project.clone();
        match BoardView::read(db, &project) {
            Ok(data) => self.install_board(&project, data),
            Err(e) => self.notify_error("Board", format!("Could not load the board:\n{e}")),
        }
    }

    /// Shows a freshly read board, restoring how it was last viewed.
    fn install_board(&mut self, project: &Project, data: BoardData) {
        let mut view = BoardView::from_data(project, data);
        if let Some(prefs) = self.board_prefs.get(&project.id) {
            view.set_prefs(prefs);
        }
        self.board_view = Some(view);
        // Pick up branches and commits made since the board was last open.
        self.scan_board_refs(false);
    }

    /// Shows project `i`'s Graph, keeping pan and zoom when it is already the open one,
    /// and lists its worktrees again on a background thread.
    fn open_graph(&mut self, i: usize) {
        let Some(project) = self.store.projects.get(i) else { return };
        let working = self.store.working_branch_for(Some(i));
        if self.graph_view.as_ref().is_none_or(|v| v.project_id != project.id) {
            self.graph_view = Some(GraphView::new(project.id.clone()));
        }
        if let Some(view) = self.graph_view.as_mut() {
            view.loading = true;
        }
        let (project_id, repos) = (project.id.clone(), project.repos.clone());
        self.graph_gen += 1;
        let gen = self.graph_gen;
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let data = worktree_graph::load(&repos, working.as_deref());
            let _ = tx.send(TaskMsg::Graph { project_id, gen, data });
            ctx.request_repaint();
        });
    }

    /// Reads the Graph again if it is on screen.
    fn refresh_graph(&mut self) {
        if let Selection::Graph(i) = self.selection {
            self.open_graph(i);
        }
    }

    fn handle_graph_action(&mut self, action: GraphAction) {
        let Selection::Graph(i) = self.selection else { return };
        match action {
            GraphAction::Refresh => self.open_graph(i),
            GraphAction::NewWorktree => self.open_worktree_dialog(Some(i), None),
            GraphAction::OpenRepo(path) => self.select(Selection::Repo(path)),
            GraphAction::OpenFolder(path) => open_folder(&path),
            GraphAction::OpenTerminal(path) => self.handle(Action::OpenTerminal(path)),
            GraphAction::TreeOp(op, title, trees) => self.open_tree_dialog(op, title, Some(i), trees),
            GraphAction::PruneMissing(repos, count) => {
                let message = format!(
                    "Forget {count} missing worktree(s) in {} repositories?\n\
                     Their folders are already gone and their branches are kept. If a folder is only on a drive \
                     that isn't connected, cancel and connect it first.",
                    repos.len()
                );
                self.confirm = Some((ConfirmSpec::plain("Prune missing worktrees", message, "Prune"), Action::PruneWorktrees(repos), false));
            }
        }
    }

    /// Remembers how the open board is viewed, so it comes back that way next time.
    fn stash_board_prefs(&mut self) {
        if let Some(view) = &self.board_view {
            self.board_prefs.insert(view.project_id.clone(), view.prefs());
        }
    }

    fn handle_board_action(&mut self, action: BoardAction) {
        let (Some(db), Some(view)) = (self.db.as_mut(), self.board_view.as_mut()) else { return };
        let undoing = matches!(action, BoardAction::Undo);
        let undo_label = view.undo_label();
        let result = view.apply(db, action);
        let feedback = std::mem::take(&mut view.feedback);
        if let Err(e) = result {
            self.notify_error("Board", format!("That change could not be saved:\n{e}"));
        }
        if undoing {
            if let Some(label) = undo_label {
                self.toasts.push(ToastKind::Info, format!("Undid {label}"));
            }
            return;
        }
        // A bulk archive reports once, not once per ticket.
        let text = match feedback.as_slice() {
            [] => return,
            [(one, _)] => one.clone(),
            many => format!("{} {} tickets", many[0].0.split(' ').next().unwrap_or("Changed"), many.len()),
        };
        let undoable = feedback.iter().any(|(_, u)| *u);
        self.toasts.push_with(ToastKind::Success, text, undoable.then_some(("Undo", ToastAction::BoardUndo)));
    }

    /// Opens another ticket or closes the panel without losing work: field edits still
    /// being typed are saved first, and unsaved text (description, comment, checklist
    /// item) is only dropped after asking.
    fn switch_ticket(&mut self, action: BoardAction) {
        let target = match action {
            BoardAction::OpenTicket(id) => Some(id),
            _ => None,
        };
        if let Some(editor) = self.board_view.as_ref().and_then(|v| v.editor.as_ref()) {
            if Some(editor.ticket_id()) == target {
                return;
            }
            if let Some(ticket) = editor.pending_save() {
                self.handle_board_action(BoardAction::UpdateTicket(ticket));
            }
        }
        let unsaved = self.board_view.as_ref().and_then(|v| v.editor.as_ref()).is_some_and(|e| e.unsaved_text());
        if unsaved {
            let spec = ConfirmSpec::danger(
                "Discard unsaved text?",
                "This ticket has text you haven't saved yet (description, comment or checklist item).\nDiscard it?",
                "Discard",
            );
            self.confirm = Some((spec, Action::Board(BoardAction::OpenTicketDiscarding(target)), false));
            return;
        }
        self.handle_board_action(action);
    }

    /// Lists branches and recent commits in the open board's repositories on a background
    /// thread; `poll_tasks` links the ones that mention ticket keys.
    fn scan_board_refs(&mut self, manual: bool) {
        let Some(view) = self.board_view.as_mut() else { return };
        view.syncing |= manual;
        let (project_id, repos) = (view.project_id.clone(), view.repos.clone());
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let mut refs = Vec::new();
            for repo in repos {
                for b in git::branches(&repo).unwrap_or_default() {
                    // Local and remote copies of a branch share one link: "origin/AD-1-x" → "AD-1-x".
                    let name = match b.name.split_once('/') {
                        Some((_, short)) if b.is_remote => short.to_string(),
                        _ => b.name.clone(),
                    };
                    refs.push(GitRef { repo: repo.clone(), kind: LinkKind::Branch, target: name.clone(), text: name });
                }
                for (hash, subject) in git::recent_commits(&repo, 500).unwrap_or_default() {
                    refs.push(GitRef { repo: repo.clone(), kind: LinkKind::Commit, target: hash, text: subject });
                }
            }
            let _ = tx.send(TaskMsg::BoardRefs { project_id, refs, manual });
            ctx.request_repaint();
        });
    }

    fn create_ticket_branch(&mut self, ticket: i64, repo: PathBuf, name: String) {
        let label = format!("Create branch {name}");
        let follow = OpFollow::LinkTicketBranch { ticket, name: name.clone() };
        self.spawn_repo_op(repo, &label, follow, move |repo| git::create_branch(repo, &name));
    }

    /// Shows a linked branch or commit in its repository's view.
    fn open_ref(&mut self, repo: PathBuf, kind: LinkKind, target: String) {
        if !self.store.repos.contains(&repo) {
            self.toasts.push(ToastKind::Error, format!("{} is no longer in the workspace", repo.display()));
            return;
        }
        self.select(Selection::Repo(repo));
        if let Some(view) = self.repo_view.as_mut() {
            match kind {
                LinkKind::Branch => view.tab = Tab::Branches,
                LinkKind::Commit => {
                    view.tab = Tab::History;
                    view.select_commit(target);
                }
            }
        }
    }

    fn add_repos(&mut self, dirs: Vec<PathBuf>, project: Option<usize>) {
        let mut failures = Vec::new();
        for dir in dirs {
            match git::repo_root(&dir) {
                Ok(root) => {
                    self.store.add_repo(root.clone());
                    if let Some(p) = project {
                        self.store.set_repo_in_project(p, &root, true);
                    }
                    self.refresh_summary(root);
                }
                Err(_) => failures.push(dir.display().to_string()),
            }
        }
        self.save();
        if !failures.is_empty() {
            self.notify_error("Workspace", format!("{} folder(s) skipped: not git repositories:\n{}", failures.len(), failures.join("\n")));
        }
    }

    // ------------------------------------------------------------ worktrees

    fn open_worktree_dialog(&mut self, project: Option<usize>, repo: Option<PathBuf>) {
        let (base_name, repos) = match (project, repo) {
            (Some(i), _) => match self.store.projects.get(i) {
                Some(p) => (p.name.clone(), p.repos.clone()),
                None => return,
            },
            (None, Some(r)) => (repo_name(&r), vec![r]),
            (None, None) => return,
        };
        if repos.is_empty() {
            self.toasts.push(ToastKind::Info, "Add a repository to the project before creating a worktree");
            return;
        }
        let location = self.store.worktree_root_for(project);
        let settings = project.or_else(|| self.store.project_of(&repos[0], None));
        let always = project.map(|i| self.store.projects[i].always_repos.clone()).unwrap_or_default();
        let mut dlg = WorktreeDialog::new(project, base_name, repos.clone(), &always, location);
        dlg.working_branch = self.store.working_branch_for(settings);
        self.worktree_dialog = Some(dlg);
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(TaskMsg::WorktreeInfo(worktree::load_info(&repos)));
            ctx.request_repaint();
        });
    }

    fn handle_worktree_action(&mut self, action: WorktreeAction) {
        match action {
            WorktreeAction::Create(req) => {
                self.worktree_dialog = None;
                if let Some(i) = req.project {
                    // Keep the location for this project when it differs from the workspace default.
                    let default = self.store.worktree_root_for(None);
                    if let Some(p) = self.store.projects.get_mut(i) {
                        p.worktree_root = (req.location != default).then(|| req.location.clone());
                        self.save();
                    }
                }
                self.spawn_worktrees(req);
            }
            WorktreeAction::Browse => {
                if let Some(dir) =
                    rfd::FileDialog::new().set_title("Choose where worktrees are created").pick_folder()
                {
                    if let Some(dlg) = self.worktree_dialog.as_mut() {
                        dlg.location = dir.display().to_string();
                    }
                }
            }
            WorktreeAction::SaveDefault(location) => {
                self.store.worktree_root = (location != worktree::DEFAULT_LOCATION).then_some(location);
                self.save();
                self.toasts.push(ToastKind::Success, "Saved as the default worktree location");
            }
            WorktreeAction::SetAlways(repo, always) => {
                if let Some(i) = self.worktree_dialog.as_ref().and_then(|d| d.project) {
                    self.store.set_always(i, &repo, always);
                    self.save();
                }
            }
            WorktreeAction::Close => self.worktree_dialog = None,
        }
    }

    /// Creates the worktrees one repository at a time on a background thread. Each
    /// repository reports as its own `Op`, so one failure never stops the others;
    /// `WorktreesDone` then groups the successes into a project.
    fn spawn_worktrees(&mut self, req: WorktreeRequest) {
        let n = req.repos.len();
        self.toasts.push(
            ToastKind::Info,
            format!("Creating {} for {}…", if n == 1 { "a worktree".to_string() } else { format!("{n} worktrees") }, req.branch),
        );
        for repo in &req.repos {
            *self.running.entry(repo.clone()).or_default() += 1;
        }
        let made_from = req.project.or_else(|| self.store.project_of(&req.repos[0], None));
        let source = made_from
            .and_then(|i| self.store.projects.get(i))
            .map(|p| p.source_project.clone().unwrap_or_else(|| p.id.clone()));
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let label = format!("New worktree {}", req.branch);
            let mut created = Vec::new();
            for repo in &req.repos {
                let dest = req.destination(repo);
                let result = (|| {
                    if req.fetch_first {
                        git::fetch(repo).map_err(|e| format!("fetch failed, so no worktree was created:\n{e}"))?;
                    }
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
                    }
                    git::worktree_add(repo, &dest, &req.branch, req.start_point.as_deref())
                })();
                let result = result.map(|out| format!("{}\n{out}", dest.display()));
                if result.is_ok() {
                    created.push(dest);
                }
                let _ = tx.send(TaskMsg::Op { repo: repo.clone(), label: label.clone(), result, follow: OpFollow::Batch });
                ctx.request_repaint();
            }
            let _ = tx.send(TaskMsg::WorktreesDone {
                project_name: req.project_name,
                source,
                branch: req.branch,
                add_project: req.add_project,
                attempted: req.repos.len(),
                created,
            });
            ctx.request_repaint();
        });
    }

    /// Opens the Sync, Merge or Remove dialog and starts checking the worktrees.
    fn open_tree_dialog(&mut self, op: TreeOp, title: String, project: Option<usize>, trees: Vec<PathBuf>) {
        let mut dlg = TreeDialog::new(
            op,
            title,
            project.and_then(|i| self.store.projects.get(i)).map(|p| p.id.clone()),
            trees,
            self.store.working_branch_for(project),
        );
        let owner = project.and_then(|i| self.store.working_branch_owner(i));
        dlg.base_owner = owner.map(|i| self.store.projects[i].name.clone());
        dlg.terminals = dlg.trees.iter().filter_map(|t| self.terminals.get(t)).map(|t| t.tabs.len()).sum();
        self.tree_dialog = Some(dlg);
        self.spawn_tree_plan();
    }

    fn spawn_tree_plan(&mut self) {
        let Some(dlg) = self.tree_dialog.as_mut() else { return };
        self.tree_gen += 1;
        let gen = self.tree_gen;
        dlg.start_planning(gen);
        let (op, trees, base) = (dlg.op, dlg.trees.clone(), dlg.base.trim().to_string());
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let plans = worktree_ops::plan(op, &trees, &base);
            let _ = tx.send(TaskMsg::TreePlans { gen, plans });
            ctx.request_repaint();
        });
    }

    fn handle_tree_op(&mut self, action: TreeOpAction) {
        match action {
            TreeOpAction::Plan => self.spawn_tree_plan(),
            TreeOpAction::Run => self.run_tree_op(),
            TreeOpAction::Close => self.tree_dialog = None,
            TreeOpAction::Open(path) => {
                self.tree_dialog = None;
                self.select(Selection::Repo(path));
                if let Some(view) = self.repo_view.as_mut() {
                    view.tab = Tab::Changes;
                }
            }
            TreeOpAction::ForcePush(pushes) => self.ask_force_push(pushes),
            TreeOpAction::Next(op, trees) => {
                let Some(old) = self.tree_dialog.take() else { return };
                let project = self.store.projects.iter().position(|p| Some(&p.id) == old.project_id.as_ref());
                self.open_tree_dialog(op, old.title, project, trees);
                // Carry on with the same branch even if it wasn't saved to the project.
                if let Some(dlg) = self.tree_dialog.as_mut().filter(|d| d.base != old.base) {
                    dlg.base = old.base;
                    dlg.save_base = old.save_base;
                    self.spawn_tree_plan();
                }
            }
        }
    }

    /// Runs the dialog's ticked worktrees one after another on a background thread. Each
    /// reports on its own, so one failure never stops the others.
    fn run_tree_op(&mut self) {
        let Some(dlg) = self.tree_dialog.as_ref() else { return };
        let (gen, op, jobs) = (dlg.gen, dlg.op, dlg.jobs());
        if jobs.is_empty() {
            return;
        }
        if let Some(j) = jobs.iter().find(|j| self.is_busy(&j.plan.path) || self.is_busy(j.plan.affected())) {
            let name = repo_name(&j.plan.path);
            self.toasts.push(ToastKind::Info, format!("Wait for the running git operation in {name} to finish"));
            return;
        }
        if let (Some(base), Some(id)) = (dlg.base_to_save(), dlg.project_id.clone()) {
            let project = self.store.projects.iter().position(|p| p.id == id);
            if let Some(owner) = project.and_then(|i| self.store.working_branch_owner(i)) {
                self.store.projects[owner].working_branch = Some(base);
                self.save();
            }
        }
        if let Some(dlg) = self.tree_dialog.as_mut() {
            dlg.phase = Phase::Running;
        }
        let mut closed_terminals = false;
        for j in &jobs {
            *self.running.entry(j.plan.affected().to_path_buf()).or_default() += 1;
            // A shell keeps its folder in use, so Windows would refuse to delete it.
            closed_terminals |= op == TreeOp::Remove && self.terminals.remove(&j.plan.path).is_some();
        }
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            if closed_terminals {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            let attempted = jobs.len();
            let mut done = 0;
            for job in jobs {
                let outcome = worktree_ops::run(&job);
                done += usize::from(outcome.result.is_ok());
                let _ = tx.send(TaskMsg::TreeRow { gen, op, plan: Box::new(job.plan), outcome });
                ctx.request_repaint();
            }
            let _ = tx.send(TaskMsg::TreeOpDone { gen, op, done, attempted });
            ctx.request_repaint();
        });
    }

    /// Records one finished worktree of a Sync, Merge or Remove.
    fn finish_tree(&mut self, gen: u64, op: TreeOp, plan: &TreePlan, outcome: TreeOutcome) {
        self.mark_done(plan.affected());
        let label = format!("{} {}", op.label(), if plan.branch.is_empty() { "worktree" } else { &plan.branch });
        self.record(&plan.path, &label, outcome.result.clone(), true);
        if let Some(dlg) = self.tree_dialog.as_mut().filter(|d| d.gen == gen) {
            dlg.set_outcome(&plan.path, outcome);
        }
        if op == TreeOp::Remove && !plan.path.exists() {
            self.handle(Action::RemoveRepo(plan.path.clone()));
            self.after_change(&plan.main);
            return;
        }
        self.after_change(&plan.path);
        if plan.affected() != plan.path {
            self.after_change(plan.affected());
        }
    }

    fn prune_worktrees(&mut self, repos: Vec<PathBuf>) {
        for repo in &repos {
            *self.running.entry(repo.clone()).or_default() += 1;
        }
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let mut failed = 0;
            for repo in repos {
                let result = git::worktree_prune(&repo);
                failed += usize::from(result.is_err());
                let _ = tx.send(TaskMsg::Op { repo, label: "Prune worktrees".into(), result, follow: OpFollow::Batch });
                ctx.request_repaint();
            }
            let _ = tx.send(TaskMsg::Pruned { failed });
            ctx.request_repaint();
        });
    }

    fn ask_force_push(&mut self, pushes: Vec<ForcePush>) {
        let names: Vec<String> =
            pushes.iter().map(|p| format!("{} in {}", p.upstream.label, repo_name(&p.path))).collect();
        let message = format!(
            "Replace what was pushed before with the rewritten local branch?\n\n{}\n\n\
             The push is refused if someone else has pushed there in the meantime.",
            names.join("\n")
        );
        self.confirm = Some((ConfirmSpec::danger("Force push", message, "Force push"), Action::ForcePush(pushes), false));
    }

    fn force_push(&mut self, pushes: Vec<ForcePush>) {
        for ForcePush { path, branch, upstream } in pushes {
            if self.is_busy(&path) {
                let name = repo_name(&path);
                self.toasts.push(ToastKind::Info, format!("Wait for the running git operation in {name} to finish"));
                continue;
            }
            if let Some(dlg) = self.tree_dialog.as_mut() {
                dlg.clear_force_push(&path);
            }
            self.spawn_repo_op(path, "Force push", OpFollow::None, move |r| git::push_with_lease(r, &branch, &upstream));
        }
    }

    fn open_working_branch(&mut self, i: usize) {
        let Some(p) = self.store.projects.get(i) else { return };
        // Suggest the branch every repository's own checkout is on, if they agree.
        let known: Vec<&RepoStatus> = p.repos.iter().filter_map(|r| self.summaries.get(r)?.as_ref().ok()).collect();
        let shared = known.first().map(|s| s.branch.clone()).filter(|b| {
            known.iter().all(|s| s.main_checkout.is_none() && s.branch == *b) && worktree::branch_name_error(b).is_none()
        });
        let text = self.store.working_branch_for(Some(i)).or(shared).unwrap_or_default();
        self.working_branch = Some((i, text));
    }

    fn set_working_branch(&mut self, i: usize, branch: Option<String>) {
        let Some(p) = self.store.projects.get_mut(i) else { return };
        p.working_branch = branch;
        let name = p.name.clone();
        self.save();
        self.refresh_graph();
        let text = match self.store.working_branch_for(Some(i)) {
            Some(b) => format!("The working branch of \"{name}\" is {b}"),
            None => format!("\"{name}\" no longer has a working branch"),
        };
        self.toasts.push(ToastKind::Success, text);
    }

    // -------------------------------------------------------------- actions

    fn handle(&mut self, action: Action) {
        match action {
            Action::Select(sel) => self.select(sel),
            Action::OpenNewProject => self.new_project = Some(String::new()),
            Action::OpenRename(i) => {
                self.rename_project = self.store.projects.get(i).map(|p| (i, p.name.clone()));
            }
            Action::OpenManage(i) => self.manage_project = Some(i),
            Action::AddRepos(project) => {
                if let Some(dirs) =
                    rfd::FileDialog::new().set_title("Select git repositories").pick_folders()
                {
                    self.add_repos(dirs, project);
                }
            }
            Action::ScanFolder(project) => {
                if let Some(dir) = rfd::FileDialog::new()
                    .set_title("Scan a folder for git repositories")
                    .pick_folder()
                {
                    let found = git::find_repos(&dir, 2);
                    if found.is_empty() {
                        self.toasts.push(ToastKind::Info, format!("No git repositories found under {}", dir.display()));
                    } else {
                        self.add_repos(found, project);
                    }
                }
            }
            Action::RemoveRepo(path) => {
                self.store.remove_repo(&path);
                self.summaries.remove(&path);
                self.terminals.remove(&path);
                if self.selection == Selection::Repo(path.clone()) {
                    self.selection = Selection::None;
                }
                // Not kept for later: a new worktree can appear at the same path.
                if self.repo_view.as_ref().is_some_and(|v| v.path == path) {
                    self.repo_view = None;
                }
                self.save();
            }
            Action::SetRepoInProject(i, path, member) => {
                self.store.set_repo_in_project(i, &path, member);
                self.save();
            }
            Action::CreateProject(name) => {
                self.store.projects.push(Project::new(name));
                let i = self.store.projects.len() - 1;
                self.save();
                self.select(Selection::Project(i));
                self.manage_project = Some(i);
            }
            Action::RenameProject(i, name) => {
                if let Some(p) = self.store.projects.get_mut(i) {
                    p.name = name;
                }
                self.save();
            }
            Action::DeleteProject(i) => {
                if i < self.store.projects.len() {
                    let project = self.store.remove_project(i);
                    if let Some(Err(e)) = self.db.as_mut().map(|db| db.delete_board_for_project(&project.id)) {
                        self.notify_error("Board", format!("Could not delete the board for {}:\n{e}", project.name));
                    }
                    if self.board_view.as_ref().is_some_and(|v| v.project_id == project.id) {
                        self.board_view = None;
                    }
                    if self.graph_view.as_ref().is_some_and(|v| v.project_id == project.id) {
                        self.graph_view = None;
                    }
                    self.board_prefs.remove(&project.id);
                    self.selection = match self.selection.clone() {
                        Selection::Project(j) | Selection::Board(j) | Selection::Graph(j) if j == i => Selection::None,
                        Selection::Project(j) if j > i => Selection::Project(j - 1),
                        Selection::Board(j) if j > i => Selection::Board(j - 1),
                        Selection::Graph(j) if j > i => Selection::Graph(j - 1),
                        other => other,
                    };
                    self.manage_project = None;
                    self.save();
                }
            }
            Action::Remote(path, op) => self.spawn_remote(path, op),
            Action::RemoteAll(i, op) => {
                let repos = self.store.projects.get(i).map(|p| p.repos.clone()).unwrap_or_default();
                for r in repos {
                    self.spawn_remote(r, op);
                }
            }
            Action::RefreshSummaries(paths) => {
                for p in paths {
                    self.refresh_summary(p);
                }
            }
            Action::OpenFolder(path) => open_folder(&path),
            Action::OpenTerminal(path) => {
                self.select(Selection::Repo(path.clone()));
                if let Some(view) = self.repo_view.as_mut() {
                    view.tab = Tab::Terminal;
                }
                match self.terminals.get_mut(&path).filter(|t| !t.tabs.is_empty()) {
                    Some(set) => {
                        let active = set.active.min(set.tabs.len() - 1);
                        set.tabs[active].focus_requested = true;
                    }
                    None => self.spawn_terminal(&path),
                }
            }
            Action::NewTerminal(path) => self.spawn_terminal(&path),
            Action::CloseTerminal(path, i) => {
                if let Some(set) = self.terminals.get_mut(&path) {
                    if i < set.tabs.len() {
                        set.tabs.remove(i);
                    }
                    set.active = set.active.min(set.tabs.len().saturating_sub(1));
                    if set.tabs.is_empty() {
                        self.terminals.remove(&path);
                    }
                }
            }
            Action::RestartTerminal(path, i) => match Terminal::spawn(&path, self.ctx.clone()) {
                Ok(t) => {
                    if let Some(slot) = self.terminals.get_mut(&path).and_then(|s| s.tabs.get_mut(i)) {
                        *slot = t;
                    }
                }
                Err(e) => self.notify_error(&repo_name(&path), format!("Could not restart the terminal:\n{e}")),
            },
            Action::SelectTerminal(path, i) => {
                if let Some(set) = self.terminals.get_mut(&path) {
                    set.active = i.min(set.tabs.len().saturating_sub(1));
                    if let Some(t) = set.tabs.get_mut(set.active) {
                        t.focus_requested = true;
                    }
                }
            }
            Action::Confirm(spec, action) => self.confirm = Some((spec, *action, false)),
            Action::AskDeleteProject(i) => {
                let Some(project) = self.store.projects.get(i) else { return };
                let tickets = self.db.as_ref().and_then(|db| db.ticket_count_for_project(&project.id).ok()).unwrap_or(0);
                let board = match tickets {
                    0 => "its board".to_string(),
                    1 => "its board with 1 ticket".to_string(),
                    n => format!("its board with {n} tickets"),
                };
                let message = format!(
                    "Delete project \"{}\" and {board} (checklists, comments and links included)?\n\
                     Its repositories stay in the workspace and nothing on disk is touched. This can't be undone.",
                    project.name
                );
                self.confirm = Some((ConfirmSpec::danger("Delete project", message, "Delete project"), Action::DeleteProject(i), false));
            }
            Action::OpenWorktree { project, repo } => self.open_worktree_dialog(project, repo),
            Action::Worktree(action) => self.handle_worktree_action(action),
            Action::OpenWorkingBranch(i) => self.open_working_branch(i),
            Action::SetWorkingBranch(i, branch) => self.set_working_branch(i, branch),
            Action::OpenTreeOp { op, title, project, trees } => self.open_tree_dialog(op, title, project, trees),
            Action::TreeOp(action) => self.handle_tree_op(action),
            Action::AskForcePush(pushes) => self.ask_force_push(pushes),
            Action::ForcePush(pushes) => self.force_push(pushes),
            Action::PruneWorktrees(repos) => self.prune_worktrees(repos),
            Action::Board(BoardAction::Confirm { spec, then }) => {
                self.confirm = Some((spec, Action::Board(*then), false));
            }
            Action::Board(BoardAction::ScanGit) => self.scan_board_refs(true),
            Action::Board(BoardAction::CreateBranch { ticket, repo, name }) => self.create_ticket_branch(ticket, repo, name),
            Action::Board(BoardAction::OpenRef { repo, kind, target }) => self.open_ref(repo, kind, target),
            Action::Board(action @ (BoardAction::OpenTicket(_) | BoardAction::CloseTicket)) => self.switch_ticket(action),
            Action::Board(action) => self.handle_board_action(action),
            Action::Graph(action) => self.handle_graph_action(action),
            other => self.handle_repo_action(other),
        }
    }

    fn handle_repo_action(&mut self, action: Action) {
        let Some(view) = self.repo_view.as_mut() else { return };
        let repo = view.path.clone();
        match action {
            Action::ReloadRepo | Action::LoadLog => return self.spawn_repo_load(),
            Action::SelectCommit(hash) => return view.select_commit(hash),
            Action::SelectFile(path, staged) => return view.select_file(path, staged),
            _ => {}
        }
        // One operation at a time per repository, so two never fight over git's index lock.
        if self.running.get(&repo).copied().unwrap_or(0) > 0 {
            self.toasts.push(ToastKind::Info, "Wait for the running git operation to finish");
            return;
        }
        let none = OpFollow::None;
        match action {
            Action::Stage(paths) => self.spawn_repo_op(repo, "Stage", none, move |r| git::stage(r, &paths)),
            Action::Unstage(paths) => self.spawn_repo_op(repo, "Unstage", none, move |r| git::unstage(r, &paths)),
            Action::Discard(file) => self.spawn_repo_op(repo, "Discard", none, move |r| git::discard(r, &file)),
            Action::Commit => {
                let (msg, amend) = (view.commit_msg.trim().to_string(), view.amend);
                if msg.is_empty() {
                    return;
                }
                let follow = OpFollow::ClearCommitMsg(msg.clone());
                let label = if amend { "Amend commit" } else { "Commit" };
                self.spawn_repo_op(repo, label, follow, move |r| git::commit(r, &msg, amend));
            }
            Action::Checkout(b) => self.spawn_repo_op(repo, "Checkout", none, move |r| git::checkout(r, &b)),
            Action::CheckoutRemote(b) => self.spawn_repo_op(repo, "Checkout", none, move |r| git::checkout_remote(r, &b)),
            Action::CreateBranch(b) => {
                let follow = OpFollow::ClearNewBranch(b.clone());
                self.spawn_repo_op(repo, "Create branch", follow, move |r| git::create_branch(r, &b));
            }
            Action::DeleteBranch(b, force) => {
                let follow = if force { none } else { OpFollow::OfferForceDelete(b.clone()) };
                self.spawn_repo_op(repo, "Delete branch", follow, move |r| git::delete_branch(r, &b, force));
            }
            Action::Merge(b) => self.spawn_repo_op(repo, "Merge", none, move |r| git::merge(r, &b)),
            Action::ContinueOp(kind) => {
                let label = format!("Continue {}", kind.label().to_lowercase());
                self.spawn_repo_op(repo, &label, none, move |r| git::continue_op(r, kind));
            }
            Action::AbortOp(kind) => {
                let label = format!("Abort {}", kind.label().to_lowercase());
                self.spawn_repo_op(repo, &label, none, move |r| git::abort_op(r, kind));
            }
            Action::StashPush => self.spawn_repo_op(repo, "Stash", none, git::stash_push),
            Action::StashApply(s, pop) => {
                let label = if pop { "Stash pop" } else { "Stash apply" };
                self.spawn_repo_op(repo, label, none, move |r| git::stash_apply(r, &s, pop));
            }
            Action::StashDrop(s) => self.spawn_repo_op(repo, "Stash drop", none, move |r| git::stash_drop(r, &s)),
            _ => {}
        }
    }

    // ------------------------------------------------------------------- UI

    fn top_bar(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            ui.heading("Agency Desktop");
            ui.separator();
            if ui.button("Add repository…").clicked() {
                acts.push(Action::AddRepos(None));
            }
            if ui.button("Scan folder…").on_hover_text("Add every git repo found in a folder").clicked() {
                acts.push(Action::ScanFolder(None));
            }
            if ui.button("New project").clicked() {
                acts.push(Action::OpenNewProject);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let busy: usize = self.running.values().sum();
                let label = match self.unseen_errors {
                    0 => RichText::new(format!("Activity ({})", self.activity.len())),
                    n => RichText::new(format!("Activity ({}) · {n} failed", self.activity.len())).color(pal().red),
                };
                let toggle = ui.toggle_value(&mut self.show_activity, label);
                if toggle.on_hover_text("Results and output of git operations").changed() && self.show_activity {
                    self.unseen_errors = 0;
                }
                let terms: usize = self.terminals.values().map(TermSet::alive).sum();
                if terms > 0 {
                    ui.weak(format!(">_ {terms}")).on_hover_text(format!("{terms} open terminal(s)"));
                }
                if busy > 0 {
                    ui.label(format!("{busy} running"));
                    ui.spinner();
                }
            });
        });
    }

    fn activity_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Activity");
            if ui.add_enabled(!self.activity.is_empty(), egui::Button::new("Clear").small()).clicked() {
                self.activity.clear();
                self.unseen_errors = 0;
            }
        });
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            if self.activity.is_empty() {
                widgets::empty_hint(ui, "Nothing yet. Fetches, commits and other git operations are listed here with their output.");
            }
            for e in &self.activity {
                let mark = if e.ok { RichText::new("OK ").color(pal().green) } else { RichText::new("ERR").color(pal().red) };
                ui.horizontal(|ui| {
                    ui.label(mark.monospace());
                    ui.strong(&e.context);
                    ui.label(&e.label);
                });
                if !e.output.is_empty() {
                    ui.label(RichText::new(&e.output).monospace().weak());
                }
            }
        });
    }

    fn summary_text(&self, repo: &Path) -> RichText {
        match self.summaries.get(repo) {
            None => RichText::new("…").weak(),
            Some(Err(_)) => RichText::new("unavailable").color(pal().red),
            Some(Ok(RepoStatus { unfinished: Some(u), .. })) => {
                let text = format!("{} {}", u.branch.as_deref().unwrap_or_default(), u.kind.stopped());
                RichText::new(text.trim()).color(pal().red).small()
            }
            Some(Ok(s)) => {
                let mut t = s.branch.clone();
                if s.ahead > 0 {
                    t.push_str(&format!(" ↑{}", s.ahead));
                }
                if s.behind > 0 {
                    t.push_str(&format!(" ↓{}", s.behind));
                }
                if !s.files.is_empty() {
                    t.push_str(&format!(" +{}", s.files.len()));
                    RichText::new(t).color(pal().yellow).small()
                } else {
                    RichText::new(t).weak().small()
                }
            }
        }
    }

    fn repo_entry(&self, ui: &mut egui::Ui, repo: &Path, project: Option<usize>, acts: &mut Vec<Action>) {
        let selected = self.selection == Selection::Repo(repo.to_path_buf());
        ui.horizontal(|ui| {
            let resp = ui
                .selectable_label(selected, repo_name(repo))
                .on_hover_text(repo.display().to_string());
            if resp.clicked() {
                acts.push(Action::Select(Selection::Repo(repo.to_path_buf())));
            }
            resp.context_menu(|ui| {
                for op in [RemoteOp::Fetch, RemoteOp::Pull, RemoteOp::Push] {
                    if ui.button(op.label()).clicked() {
                        acts.push(Action::Remote(repo.to_path_buf(), op));
                        ui.close_menu();
                    }
                }
                ui.separator();
                if ui.button("Open terminal").clicked() {
                    acts.push(Action::OpenTerminal(repo.to_path_buf()));
                    ui.close_menu();
                }
                if ui.button("Open folder").clicked() {
                    acts.push(Action::OpenFolder(repo.to_path_buf()));
                    ui.close_menu();
                }
                if ui.button("New worktree…").clicked() {
                    acts.push(Action::OpenWorktree { project: None, repo: Some(repo.to_path_buf()) });
                    ui.close_menu();
                }
                if let Some(p) = project {
                    if ui.button("Remove from project…").clicked() {
                        let project_name = self.store.projects.get(p).map_or("", |p| p.name.as_str());
                        acts.push(Action::Confirm(
                            ConfirmSpec::plain(
                                "Remove from project",
                                format!(
                                    "Remove {} from \"{project_name}\"?\nIt stays in the workspace and files on disk are not touched.",
                                    repo_name(repo)
                                ),
                                "Remove",
                            ),
                            Box::new(Action::SetRepoInProject(p, repo.to_path_buf(), false)),
                        ));
                        ui.close_menu();
                    }
                } else if ui.button("Remove from workspace…").clicked() {
                    acts.push(Action::Confirm(
                        ConfirmSpec::plain(
                            "Remove repository",
                            format!(
                                "Remove {} from the workspace and all projects?\nFiles on disk are not touched.",
                                repo.display()
                            ),
                            "Remove",
                        ),
                        Box::new(Action::RemoveRepo(repo.to_path_buf())),
                    ));
                    ui.close_menu();
                }
            });
            if self.running.get(repo).copied().unwrap_or(0) > 0 {
                ui.spinner();
            }
            if let Some(set) = self.terminals.get(repo).filter(|s| !s.tabs.is_empty()) {
                let unseen = set.has_unseen_output();
                let badge = if unseen { RichText::new(">_ ●").color(pal().blue) } else { RichText::new(">_").weak() };
                let hover = format!(
                    "{} terminal(s), {} running{}",
                    set.tabs.len(),
                    set.alive(),
                    if unseen { ", new output" } else { "" }
                );
                let resp = ui.add(egui::Label::new(badge.small().monospace()).sense(Sense::click()));
                if resp.on_hover_text(hover).clicked() {
                    acts.push(Action::OpenTerminal(repo.to_path_buf()));
                }
            }
            ui.label(self.summary_text(repo));
        });
    }

    /// A collapsible sidebar section: toggle arrow, clickable heading and a "+" button.
    fn sidebar_section(
        ui: &mut egui::Ui,
        id: &str,
        title: &str,
        add_hint: &str,
        add_action: Action,
        acts: &mut Vec<Action>,
        add_body: impl FnOnce(&mut egui::Ui, &mut Vec<Action>),
    ) {
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
            ui.ctx(),
            ui.make_persistent_id(("sidebar_section", id)),
            true,
        );
        ui.horizontal(|ui| {
            state.show_toggle_button(ui, egui::collapsing_header::paint_default_icon);
            let heading = egui::Label::new(RichText::new(title).heading()).sense(Sense::click());
            if ui.add(heading).clicked() {
                state.toggle(ui);
            }
            if ui.small_button("+").on_hover_text(add_hint).clicked() {
                acts.push(add_action);
            }
        });
        state.show_body_unindented(ui, |ui| add_body(ui, acts));
    }

    fn sidebar(&self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            Self::sidebar_section(ui, "projects", "Projects", "New project", Action::OpenNewProject, acts, |ui, acts| {
                self.project_list(ui, acts);
            });

            ui.add_space(8.0);
            ui.separator();
            Self::sidebar_section(ui, "repos", "Repositories", "Add repository", Action::AddRepos(None), acts, |ui, acts| {
                if self.store.repos.is_empty() {
                    widgets::empty_hint(ui, "Add a repository to get started.");
                }
                for repo in &self.store.repos {
                    self.repo_entry(ui, repo, None, acts);
                }
            });
        });
    }

    fn project_list(&self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        if self.store.projects.is_empty() {
            widgets::empty_hint(ui, "No projects yet. A project groups repositories and gives them a board.");
        }
        for (i, project) in self.store.projects.iter().enumerate() {
            let title = format!("{}  ({})", project.name, project.repos.len());
            egui::CollapsingHeader::new(RichText::new(title).strong())
                .id_salt(("project", i))
                .default_open(true)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (sel, label) in project_modes(i) {
                            if ui.selectable_label(self.selection == sel, label).clicked() {
                                acts.push(Action::Select(sel));
                            }
                        }
                        project_menu(ui, i, project, acts);
                    });
                    if project.repos.is_empty() {
                        widgets::empty_hint(ui, "No repositories. Use ⋯ to add some.");
                    }
                    for repo in &project.repos {
                        self.repo_entry(ui, repo, Some(i), acts);
                    }
                });
        }
    }

    fn welcome(&self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.18);
            ui.heading(RichText::new("Welcome to Agency Desktop").size(26.0));
            ui.label("Group related git repositories into projects and work with them side by side.");
            ui.add_space(20.0);
        });
        let has_repos = !self.store.repos.is_empty();
        let has_projects = !self.store.projects.is_empty();
        // Steps already done are ticked, so the next one stands out.
        let steps: [(&str, &str, bool); 3] = [
            ("Add your repositories", "Pick folders one by one, or scan a folder for every repository in it.", has_repos),
            ("Group them into a project", "A project shows its repositories' status together and gets a board.", has_projects),
            ("Plan and branch", "Track work on the Board, then create matching worktrees across repositories from the Graph.", false),
        ];
        let width = 520.0_f32.min(ui.available_width());
        ui.horizontal(|ui| {
            ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
            ui.vertical(|ui| {
                ui.set_width(width);
                for (n, (title, hint, done)) in steps.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let mark = if *done { RichText::new("✔").color(pal().green) } else { RichText::new(format!("{}", n + 1)).strong() };
                        ui.label(mark.size(18.0));
                        ui.vertical(|ui| {
                            let title = RichText::new(*title).strong();
                            ui.label(if *done { title.weak() } else { title });
                            ui.weak(*hint);
                        });
                    });
                    ui.add_space(8.0);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if !has_repos {
                        if ui.add(widgets::primary_button("Add a repository…", false)).clicked() {
                            acts.push(Action::AddRepos(None));
                        }
                        if ui.button("Scan a folder…").clicked() {
                            acts.push(Action::ScanFolder(None));
                        }
                    } else if !has_projects {
                        if ui.add(widgets::primary_button("Create a project", false)).clicked() {
                            acts.push(Action::OpenNewProject);
                        }
                        if ui.button("Add more repositories…").clicked() {
                            acts.push(Action::AddRepos(None));
                        }
                    } else {
                        ui.weak("Pick a project or repository in the sidebar to begin.");
                    }
                });
                if has_projects {
                    ui.add_space(12.0);
                    ui.strong("Projects");
                    for (i, p) in self.store.projects.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.link(&p.name).clicked() {
                                acts.push(Action::Select(Selection::Project(i)));
                            }
                            ui.weak(format!("{} repositories", p.repos.len()));
                            if ui.small_button("Board").clicked() {
                                acts.push(Action::Select(Selection::Board(i)));
                            }
                        });
                    }
                }
            });
        });
    }

    /// Project name with the Overview | Board | Graph switcher shared by the project pages.
    fn project_header(&self, ui: &mut egui::Ui, i: usize, acts: &mut Vec<Action>) {
        let Some(project) = self.store.projects.get(i) else { return };
        ui.horizontal(|ui| {
            ui.heading(&project.name);
            ui.weak(format!("{} repositories", project.repos.len()));
            ui.separator();
            for (sel, label) in project_modes(i) {
                if ui.selectable_label(self.selection == sel, label).clicked() && self.selection != sel {
                    acts.push(Action::Select(sel));
                }
            }
            ui.separator();
            project_menu(ui, i, project, acts);
        });
    }

    fn project_board(&mut self, ui: &mut egui::Ui, i: usize, acts: &mut Vec<Action>) {
        self.project_header(ui, i, acts);
        ui.separator();
        let current = self.store.projects.get(i).map(|p| p.id.as_str());
        match self.board_view.as_mut().filter(|v| Some(v.project_id.as_str()) == current) {
            Some(view) => {
                let mut board_acts = Vec::new();
                board::board_ui(ui, view, &mut board_acts);
                acts.extend(board_acts.into_iter().map(Action::Board));
            }
            None if self.db.is_none() => {
                widgets::empty_state(ui, "Boards are unavailable", "The board database could not be opened when the app started.");
            }
            None if self.board_loading.as_ref().is_some_and(|(id, _)| Some(id.as_str()) == current) => {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.weak("Loading the board…");
                });
            }
            None => {
                if widgets::empty_state_action(ui, "The board could not be loaded", "Details are in Activity.", &["Try again"]).is_some() {
                    acts.push(Action::Select(Selection::Board(i)));
                }
            }
        }
    }

    fn project_graph(&mut self, ui: &mut egui::Ui, i: usize, acts: &mut Vec<Action>) {
        self.project_header(ui, i, acts);
        ui.separator();
        let current = self.store.projects.get(i).map(|p| p.id.as_str());
        match self.graph_view.as_mut().filter(|v| Some(v.project_id.as_str()) == current) {
            Some(view) => {
                let mut graph_acts = Vec::new();
                worktree_graph::graph_ui(ui, view, &mut graph_acts);
                acts.extend(graph_acts.into_iter().map(Action::Graph));
            }
            None => {
                ui.spinner();
            }
        }
    }

    /// The project's working branch and, if it has worktrees among its repositories, what
    /// can be done with them.
    fn working_branch_bar(&self, ui: &mut egui::Ui, i: usize, project: &Project, acts: &mut Vec<Action>) {
        let linked = |r: &&PathBuf| matches!(self.summaries.get(*r), Some(Ok(s)) if s.main_checkout.is_some());
        let trees: Vec<PathBuf> = project.repos.iter().filter(linked).cloned().collect();
        ui.horizontal(|ui| {
            ui.weak("Working branch:").on_hover_text(WORKING_BRANCH_HINT);
            match self.store.working_branch_for(Some(i)) {
                Some(b) => {
                    ui.monospace(b);
                    if project.working_branch.is_none() {
                        ui.weak("(from the project it was made from)");
                    }
                }
                None => {
                    ui.weak("not set");
                }
            }
            if ui.small_button("Change…").on_hover_text(WORKING_BRANCH_HINT).clicked() {
                acts.push(Action::OpenWorkingBranch(i));
            }
            if !trees.is_empty() {
                ui.separator();
                ui.weak("Worktrees:");
                for op in ALL_OPS {
                    if ui.button(format!("{}…", op.label())).on_hover_text(op.hint()).clicked() {
                        let (title, trees) = (project.name.clone(), trees.clone());
                        acts.push(Action::OpenTreeOp { op, title, project: Some(i), trees });
                    }
                }
            }
        });
    }

    fn project_overview(&self, ui: &mut egui::Ui, i: usize, acts: &mut Vec<Action>) {
        let Some(project) = self.store.projects.get(i) else { return };
        self.project_header(ui, i, acts);
        ui.horizontal(|ui| {
            for op in [RemoteOp::Fetch, RemoteOp::Pull, RemoteOp::Push] {
                if ui.button(format!("{} all", op.label())).clicked() {
                    acts.push(Action::RemoteAll(i, op));
                }
            }
            if ui.button("Refresh").clicked() {
                acts.push(Action::RefreshSummaries(project.repos.clone()));
            }
            ui.separator();
            if ui.button("Add repository…").clicked() {
                acts.push(Action::AddRepos(Some(i)));
            }
            if ui.button("Choose repositories…").clicked() {
                acts.push(Action::OpenManage(i));
            }
            ui.separator();
            let hint = "Create one branch as a git worktree in the repositories you choose";
            if ui
                .add_enabled(!project.repos.is_empty(), egui::Button::new("New worktree…"))
                .on_hover_text(hint)
                .clicked()
            {
                acts.push(Action::OpenWorktree { project: Some(i), repo: None });
            }
        });
        self.working_branch_bar(ui, i, project, acts);
        ui.separator();
        if project.repos.is_empty() {
            let hint = "Add the git repositories that make up this project to see their status side by side.";
            match widgets::empty_state_action(ui, "No repositories yet", hint, &["Add repository…", "Choose from the workspace…"]) {
                Some(0) => acts.push(Action::AddRepos(Some(i))),
                Some(_) => acts.push(Action::OpenManage(i)),
                None => {}
            }
            return;
        }
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("project_grid").striped(true).num_columns(5).spacing([16.0, 6.0]).show(ui, |ui| {
                for h in ["Repository", "Branch", "Sync", "Changes", ""] {
                    ui.strong(h);
                }
                ui.end_row();
                for repo in &project.repos {
                    let link = ui.link(RichText::new(repo_name(repo)).strong());
                    if link.on_hover_text(repo.display().to_string()).clicked() {
                        acts.push(Action::Select(Selection::Repo(repo.clone())));
                    }
                    match self.summaries.get(repo) {
                        None => {
                            ui.spinner();
                            ui.label("");
                            ui.label("");
                        }
                        Some(Err(e)) => {
                            ui.label(RichText::new("unavailable").color(pal().red)).on_hover_text(e);
                            ui.label("");
                            ui.label("");
                        }
                        Some(Ok(s)) => {
                            ui.horizontal(|ui| {
                                ui.monospace(s.working_on());
                                if let Some(u) = &s.unfinished {
                                    ui.colored_label(pal().red, u.kind.stopped())
                                        .on_hover_text("Open the repository to continue or abort it");
                                }
                            });
                            match &s.upstream {
                                Some(up) => {
                                    let text = if s.ahead == 0 && s.behind == 0 {
                                        RichText::new("up to date").color(pal().green)
                                    } else {
                                        RichText::new(format!("↑{} ↓{}", s.ahead, s.behind)).color(pal().yellow)
                                    };
                                    ui.label(text).on_hover_text(format!("tracking {up}"));
                                }
                                None => {
                                    ui.weak("no upstream");
                                }
                            }
                            if s.files.is_empty() {
                                ui.label(RichText::new("clean").color(pal().green));
                            } else {
                                ui.label(
                                    RichText::new(format!("{} changed ({} staged)", s.files.len(), s.staged_count()))
                                        .color(pal().yellow),
                                );
                            }
                        }
                    }
                    ui.horizontal(|ui| {
                        if self.running.get(repo).copied().unwrap_or(0) > 0 {
                            ui.spinner();
                        }
                        for op in [RemoteOp::Fetch, RemoteOp::Pull, RemoteOp::Push] {
                            if ui.small_button(op.label()).clicked() {
                                acts.push(Action::Remote(repo.clone(), op));
                            }
                        }
                        if ui.small_button("Terminal").clicked() {
                            acts.push(Action::OpenTerminal(repo.clone()));
                        }
                        if ui.small_button("Folder").clicked() {
                            acts.push(Action::OpenFolder(repo.clone()));
                        }
                    });
                    ui.end_row();
                }
            });
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context, acts: &mut Vec<Action>) {
        if let Some(name) = self.new_project.as_mut() {
            if let Some(result) = widgets::prompt_modal(ctx, "New project", "Project name", "Create", name) {
                if let Some(name) = result {
                    acts.push(Action::CreateProject(name));
                }
                self.new_project = None;
            }
        }

        if let Some((i, name)) = self.rename_project.as_mut() {
            if let Some(result) = widgets::prompt_modal(ctx, "Rename project", "New name", "Rename", name) {
                if let Some(name) = result {
                    acts.push(Action::RenameProject(*i, name));
                }
                self.rename_project = None;
            }
        }

        if let Some((i, text)) = self.working_branch.as_mut() {
            match widgets::prompt_modal(ctx, "Working branch", WORKING_BRANCH_HINT, "Save", text) {
                Some(Some(b)) => match worktree::branch_name_error(&b) {
                    Some(why) => self.toasts.push(ToastKind::Error, why),
                    None => {
                        acts.push(Action::SetWorkingBranch(*i, Some(b)));
                        self.working_branch = None;
                    }
                },
                Some(None) => self.working_branch = None,
                None => {}
            }
        }

        if let Some(i) = self.manage_project {
            let mut open = true;
            if let Some(project) = self.store.projects.get(i) {
                egui::Window::new(format!("Repositories in \"{}\"", project.name))
                    .id(egui::Id::new("manage_project"))
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(460.0)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.label("Tick the repositories that belong to this project.");
                        ui.separator();
                        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                            if self.store.repos.is_empty() {
                                ui.weak("The workspace has no repositories yet.");
                            }
                            for repo in &self.store.repos {
                                let mut member = project.repos.contains(repo);
                                let label = format!("{}   {}", repo_name(repo), repo.display());
                                if ui.checkbox(&mut member, label).changed() {
                                    acts.push(Action::SetRepoInProject(i, repo.clone(), member));
                                }
                            }
                        });
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("Add repository…").clicked() {
                                acts.push(Action::AddRepos(Some(i)));
                            }
                            if ui.button("Scan folder…").clicked() {
                                acts.push(Action::ScanFolder(Some(i)));
                            }
                        });
                    });
            } else {
                open = false;
            }
            if !open {
                self.manage_project = None;
            }
        }

        if let Some(dlg) = self.worktree_dialog.as_mut() {
            let mut wt_acts = Vec::new();
            worktree::dialog_ui(ctx, dlg, &mut wt_acts);
            acts.extend(wt_acts.into_iter().map(Action::Worktree));
        }

        if let Some(dlg) = self.tree_dialog.as_mut() {
            let mut op_acts = Vec::new();
            worktree_ops::dialog_ui(ctx, dlg, &mut op_acts);
            acts.extend(op_acts.into_iter().map(Action::TreeOp));
        }

        if let Some((spec, action, armed)) = self.confirm.as_mut() {
            match widgets::confirm_modal(ctx, "app", spec, armed) {
                ModalResult::Pending => {}
                ModalResult::Confirmed => {
                    acts.push(action.clone());
                    self.confirm = None;
                }
                ModalResult::Cancelled => self.confirm = None,
            }
        }

        if let Some(err) = &self.error {
            if widgets::error_modal(ctx, err) {
                self.error = None;
            }
        }
    }
}

impl eframe::App for AgencyApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, SHOW_ACTIVITY_KEY, &self.show_activity);
        self.stash_board_prefs();
        eframe::set_value(storage, BOARD_PREFS_KEY, &self.board_prefs);
        eframe::set_value(storage, SELECTION_KEY, &self.save_selection(&self.selection));
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        theme::track(ctx);
        self.poll_tasks();
        let mut acts = Vec::new();

        egui::TopBottomPanel::top("top").show(ctx, |ui| self.top_bar(ui, &mut acts));
        if self.show_activity {
            egui::TopBottomPanel::bottom("activity")
                .resizable(true)
                .default_height(180.0)
                .show(ctx, |ui| self.activity_panel(ui));
        }
        egui::SidePanel::left("sidebar")
            .resizable(true)
            .default_width(300.0)
            .show(ctx, |ui| self.sidebar(ui, &mut acts));
        egui::CentralPanel::default().show(ctx, |ui| match self.selection.clone() {
            Selection::None => self.welcome(ui, &mut acts),
            Selection::Project(i) => self.project_overview(ui, i, &mut acts),
            Selection::Board(i) => self.project_board(ui, i, &mut acts),
            Selection::Graph(i) => self.project_graph(ui, i, &mut acts),
            Selection::Repo(_) => {
                let context = self.repo_view.as_ref().map(|v| {
                    let main = v.status.as_ref().and_then(|s| s.main_checkout.as_deref());
                    let project = self.store.project_of(&v.path, main);
                    let working = self.store.working_branch_for(project);
                    RepoContext { busy: self.is_busy(&v.path), crumb: self.breadcrumb(&v.path), project, working }
                });
                if let (Some(view), Some(context)) = (self.repo_view.as_mut(), context) {
                    let terms = self.terminals.get_mut(&view.path);
                    repo_ui(ui, view, terms, context, &mut acts);
                }
            }
        });
        self.dialogs(ctx, &mut acts);
        let toast_action = self.toasts.show(ctx);

        for a in acts {
            self.handle(a);
        }
        if let Some(action) = toast_action {
            self.handle_toast_action(action);
        }
    }
}

// --------------------------------------------------------------- repo view

/// What a repository page needs to know about the rest of the app.
struct RepoContext {
    /// A git operation is running here.
    busy: bool,
    /// The project page to go back to.
    crumb: Option<(String, Selection)>,
    /// The project whose settings apply, and its working branch.
    project: Option<usize>,
    working: Option<String>,
}

fn repo_ui(
    ui: &mut egui::Ui,
    view: &mut RepoView,
    terms: Option<&mut TermSet>,
    context: RepoContext,
    acts: &mut Vec<Action>,
) {
    let RepoContext { busy, crumb, project: owner, working } = context;
    let path = view.path.clone();
    egui::TopBottomPanel::top("repo_header").show_inside(ui, |ui| {
        if let Some((project, sel)) = crumb {
            ui.horizontal(|ui| {
                let back = ui.link(format!("← {project}")).on_hover_text("Back to the project");
                if back.clicked() {
                    acts.push(Action::Select(sel));
                }
                ui.weak("›");
                ui.weak(repo_name(&path));
            });
        }
        ui.horizontal(|ui| {
            ui.heading(repo_name(&path));
            if let Some(s) = &view.status {
                ui.label(RichText::new(s.working_on()).monospace().color(pal().green).strong());
                if let Some(up) = &s.upstream {
                    ui.weak(format!("→ {up}  ↑{} ↓{}", s.ahead, s.behind));
                } else {
                    ui.weak("(no upstream)");
                }
            }
            if busy {
                ui.spinner().on_hover_text("A git operation is running");
            } else if view.loading {
                ui.spinner();
                ui.weak("Loading…");
            }
        });
        ui.weak(path.display().to_string());
        if let Some(e) = &view.status_error {
            ui.colored_label(pal().red, e);
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(!view.loading, egui::Button::new("Refresh")).clicked() {
                acts.push(Action::ReloadRepo);
            }
            for op in [RemoteOp::Fetch, RemoteOp::Pull, RemoteOp::Push] {
                if ui.add_enabled(!busy, egui::Button::new(op.label())).clicked() {
                    acts.push(Action::Remote(path.clone(), op));
                }
            }
            let branch = view.status.as_ref().map(|s| s.branch.as_str()).unwrap_or_default();
            // The working branch is shared, so it is never offered for rewriting.
            if let Some(up) = view.force_push.as_ref().filter(|_| working.as_deref() != Some(branch)) {
                let hint = format!("The branch was rewritten since it was pushed: replace {}", up.label);
                if ui.add_enabled(!busy, egui::Button::new("Force push…")).on_hover_text(hint).clicked() {
                    let push = ForcePush { path: path.clone(), branch: branch.to_string(), upstream: up.clone() };
                    acts.push(Action::AskForcePush(vec![push]));
                }
            }
            if ui.add_enabled(!busy, egui::Button::new("Stash")).on_hover_text("Stash all changes, including untracked files").clicked() {
                acts.push(Action::StashPush);
            }
            if ui.button("Open folder").clicked() {
                acts.push(Action::OpenFolder(path.clone()));
            }
            if ui
                .button("New worktree…")
                .on_hover_text("Create a branch as a git worktree beside this repository")
                .clicked()
            {
                acts.push(Action::OpenWorktree { project: None, repo: Some(path.clone()) });
            }
            if view.status.as_ref().is_some_and(|s| s.main_checkout.is_some()) {
                ui.menu_button("Worktree", |ui| {
                    for op in ALL_OPS {
                        if ui.button(format!("{}…", op.label())).on_hover_text(op.hint()).clicked() {
                            let (title, trees) = (repo_name(&path), vec![path.clone()]);
                            acts.push(Action::OpenTreeOp { op, title, project: owner, trees });
                            ui.close_menu();
                        }
                    }
                });
            }
            ui.separator();
            let changes = view.status.as_ref().map_or(0, |s| s.files.len());
            ui.selectable_value(&mut view.tab, Tab::History, "History");
            ui.selectable_value(&mut view.tab, Tab::Changes, format!("Changes ({changes})"));
            ui.selectable_value(&mut view.tab, Tab::Branches, format!("Branches ({})", view.branches.len()));
            let n = terms.as_ref().map_or(0, |t| t.tabs.len());
            let unseen = view.tab != Tab::Terminal && terms.as_ref().is_some_and(|t| t.has_unseen_output());
            let label = match (n, unseen) {
                (0, _) => "Terminal".to_string(),
                (n, false) => format!("Terminal ({n})"),
                (n, true) => format!("Terminal ({n}) ●"),
            };
            ui.selectable_value(&mut view.tab, Tab::Terminal, label);
        });
        if let Some(s) = &view.status {
            unfinished_banner(ui, s, busy, acts);
        }
        ui.add_space(2.0);
    });
    match view.tab {
        Tab::History => history_ui(ui, view, busy, acts),
        Tab::Changes => changes_ui(ui, view, busy, acts),
        Tab::Branches => branches_ui(ui, view, busy, acts),
        Tab::Terminal => terminal_tab_ui(ui, &path, terms, acts),
    }
}

/// Explains an operation that stopped on a conflict, with buttons to finish or abort it.
fn unfinished_banner(ui: &mut egui::Ui, status: &RepoStatus, busy: bool, acts: &mut Vec<Action>) {
    let Some(u) = &status.unfinished else { return };
    let (kind, conflicts) = (u.kind, status.conflict_count());
    let what = kind.label().to_lowercase();
    let on = u.branch.as_ref().map(|b| format!(" of {b}")).unwrap_or_default();
    let next = match conflicts {
        _ if !kind.can_resume() => "Finish or abort it in the terminal.".to_string(),
        0 => "No conflicts are left.".to_string(),
        n => format!("{n} file(s) in conflict: fix them, stage them in Changes, then continue."),
    };
    ui.add_space(4.0);
    egui::Frame::new()
        .fill(pal().red.gamma_multiply(0.12))
        .stroke(egui::Stroke::new(1.0_f32, pal().red.gamma_multiply(0.4)))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{}{on} stopped.", kind.label())).color(pal().red).strong());
                ui.label(next);
                if !kind.can_resume() {
                    return;
                }
                let go = ui.add_enabled(!busy && conflicts == 0, egui::Button::new(format!("Continue {what}")));
                if go.on_disabled_hover_text("Resolve and stage the conflicts first").clicked() {
                    acts.push(Action::ContinueOp(kind));
                }
                if ui.add_enabled(!busy, egui::Button::new("Abort…")).clicked() {
                    let message = format!(
                        "Abort the {what}{on}?\nThe branch goes back to how it was before, and conflicts resolved so far are lost."
                    );
                    let spec = ConfirmSpec::danger(format!("Abort {what}"), message, format!("Abort {what}"));
                    acts.push(Action::Confirm(spec, Box::new(Action::AbortOp(kind))));
                }
            });
        });
}

fn terminal_tab_ui(ui: &mut egui::Ui, path: &Path, terms: Option<&mut TermSet>, acts: &mut Vec<Action>) {
    let Some(set) = terms.filter(|s| !s.tabs.is_empty()) else {
        egui::CentralPanel::default().show_inside(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.3);
                ui.weak("No terminal open in this repository.");
                ui.add_space(8.0);
                if ui.button("Open PowerShell here").clicked() {
                    acts.push(Action::NewTerminal(path.to_path_buf()));
                }
            });
        });
        return;
    };
    let active = set.active.min(set.tabs.len() - 1);
    egui::TopBottomPanel::top("terminal_tabs").show_inside(ui, |ui| {
        ui.horizontal(|ui| {
            for (i, t) in set.tabs.iter().enumerate() {
                let title = t.title().map(|s| shell_title(&s)).unwrap_or_else(|| "shell".to_string());
                let mut label = format!("{}: {}", i + 1, truncate(&title, 28));
                if !t.is_alive() {
                    label.push_str(" (exited)");
                } else if i != active && t.has_unseen_output() {
                    label.push_str(" ●");
                }
                if ui.selectable_label(i == active, label).clicked() {
                    acts.push(Action::SelectTerminal(path.to_path_buf(), i));
                }
                if ui.small_button("🗙").on_hover_text("Close terminal").clicked() {
                    let action = Action::CloseTerminal(path.to_path_buf(), i);
                    acts.push(if t.is_alive() {
                        Action::Confirm(
                            ConfirmSpec::danger(
                                "Close terminal",
                                "Close this terminal?\nAnything running in it will be stopped.",
                                "Close terminal",
                            ),
                            Box::new(action),
                        )
                    } else {
                        action
                    });
                }
                ui.separator();
            }
            if ui.small_button("+").on_hover_text("New terminal").clicked() {
                acts.push(Action::NewTerminal(path.to_path_buf()));
            }
            if !set.tabs[active].is_alive() && ui.button("Restart").clicked() {
                acts.push(Action::RestartTerminal(path.to_path_buf(), active));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if set.tabs[active].is_focused() {
                    ui.weak("Shift+Esc or Ctrl+Tab to leave the terminal");
                } else {
                    ui.weak("Click the terminal to type");
                }
            });
        });
    });
    egui::CentralPanel::default().show_inside(ui, |ui| {
        let term = &mut set.tabs[active];
        terminal::terminal_ui(ui, term);
        term.mark_seen();
    });
}

/// Shortens a window title like `C:\Windows\...\powershell.exe` to its last component.
fn shell_title(title: &str) -> String {
    let t = title.trim();
    t.rsplit(['\\', '/']).next().filter(|s| !s.is_empty()).unwrap_or(t).to_string()
}

fn history_ui(ui: &mut egui::Ui, view: &mut RepoView, busy: bool, acts: &mut Vec<Action>) {
    egui::TopBottomPanel::top("history_controls").show_inside(ui, |ui| {
        ui.horizontal(|ui| {
            if ui.checkbox(&mut view.log_all, "All branches").changed() {
                acts.push(Action::LoadLog);
            }
            ui.label("Show");
            let before = view.log_limit;
            egui::ComboBox::from_id_salt("log_limit")
                .selected_text(view.log_limit.to_string())
                .show_ui(ui, |ui| {
                    for n in [200, 500, 2000, 10000] {
                        ui.selectable_value(&mut view.log_limit, n, n.to_string());
                    }
                });
            if view.log_limit != before {
                acts.push(Action::LoadLog);
            }
            ui.label("commits");
            ui.separator();
            ui.add(
                egui::TextEdit::singleline(&mut view.filter)
                    .hint_text("Filter by message, author, hash or ref")
                    .desired_width(280.0),
            );
        });
    });
    egui::TopBottomPanel::bottom("commit_detail")
        .resizable(true)
        .default_height(300.0)
        .show_inside(ui, |ui| {
            if view.selected_commit.is_none() {
                ui.weak("Select a commit to see its details.");
            } else {
                text_view(ui, "commit_detail_text", &view.commit_detail);
            }
        });
    egui::CentralPanel::default().show_inside(ui, |ui| {
        if let Some(e) = &view.log_error {
            ui.colored_label(pal().red, e);
            return;
        }
        if view.log.is_empty() {
            if view.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.weak("Reading history…");
                });
            } else {
                widgets::empty_state(ui, "No commits yet", "Commits appear here once you make the first one.");
            }
            return;
        }
        let needle = view.filter.trim().to_lowercase();
        let rows: Vec<usize> = if needle.is_empty() {
            (0..view.log.len()).collect()
        } else {
            (0..view.log.len())
                .filter(|&i| {
                    view.log[i].commit.as_ref().is_some_and(|c| {
                        c.subject.to_lowercase().contains(&needle)
                            || c.author.to_lowercase().contains(&needle)
                            || c.hash.starts_with(&needle)
                            || c.refs.to_lowercase().contains(&needle)
                    })
                })
                .collect()
        };
        let font = TextStyle::Monospace.resolve(ui.style());
        let row_h = ui.text_style_height(&TextStyle::Monospace);
        let sel_bg = ui.visuals().selection.bg_fill;
        let text = ui.visuals().text_color();
        let weak = ui.visuals().weak_text_color();
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.style_mut().wrap_mode = Some(TextWrapMode::Extend);
            egui::ScrollArea::both()
                .id_salt("history_rows")
                .auto_shrink([false, false])
                .show_rows(ui, row_h, rows.len(), |ui, range| {
                    for &i in &rows[range] {
                        let line = &view.log[i];
                        let selected = line.commit.as_ref().is_some_and(|c| Some(&c.hash) == view.selected_commit.as_ref());
                        let job = log_row(line, &font, selected.then_some(sel_bg), text, weak);
                        let resp = ui.add(egui::Label::new(job).sense(Sense::click()).selectable(false));
                        if let Some(c) = &line.commit {
                            if resp.clicked() {
                                acts.push(Action::SelectCommit(c.hash.clone()));
                            }
                            let hash = c.hash.clone();
                            resp.on_hover_cursor(egui::CursorIcon::PointingHand).context_menu(|ui| {
                                if ui.button("Copy hash").clicked() {
                                    ui.ctx().copy_text(hash.clone());
                                    ui.close_menu();
                                }
                                if ui.add_enabled(!busy, egui::Button::new("Check out this commit (detached)")).clicked() {
                                    acts.push(Action::Checkout(hash.clone()));
                                    ui.close_menu();
                                }
                            });
                        }
                    }
                });
        });
    });
}

fn log_row(line: &LogLine, font: &FontId, bg: Option<Color32>, text: Color32, weak: Color32) -> LayoutJob {
    let bg = bg.unwrap_or(Color32::TRANSPARENT);
    let fmt = |color: Color32| TextFormat { font_id: font.clone(), color, background: bg, ..Default::default() };
    let mut job = LayoutJob::default();
    match &line.commit {
        Some(c) => {
            job.append(&format!("{:<10}", c.short), 0.0, fmt(pal().yellow));
            job.append(&format!("{:<18}", c.date), 0.0, fmt(weak));
            job.append(&format!("{:<18}", truncate(&c.author, 16)), 0.0, fmt(weak));
        }
        None => job.append(&" ".repeat(46), 0.0, fmt(weak)),
    }
    for (col, ch) in line.graph.chars().enumerate() {
        let color = if ch == ' ' { weak } else { pal().graph[(col / 2) % pal().graph.len()] };
        job.append(&ch.to_string(), 0.0, fmt(color));
    }
    if let Some(c) = &line.commit {
        for r in c.refs.split(", ").filter(|r| !r.is_empty()) {
            let color = if r.starts_with("HEAD") {
                pal().green
            } else if r.starts_with("tag:") {
                pal().yellow
            } else if r.contains('/') {
                pal().magenta
            } else {
                pal().blue
            };
            job.append(&format!("[{r}]"), 0.0, fmt(color));
            job.append(" ", 0.0, fmt(text));
        }
        job.append(&c.subject, 0.0, fmt(text));
    }
    job
}

fn changes_ui(ui: &mut egui::Ui, view: &mut RepoView, busy: bool, acts: &mut Vec<Action>) {
    let files = view.status.as_ref().map(|s| s.files.clone()).unwrap_or_default();
    let staged: Vec<&FileStatus> = files.iter().filter(|f| f.has_staged()).collect();
    let unstaged: Vec<&FileStatus> = files.iter().filter(|f| f.has_unstaged()).collect();

    egui::SidePanel::left("changes_files")
        .resizable(true)
        .default_width(420.0)
        .show_inside(ui, |ui| {
            egui::TopBottomPanel::bottom("commit_box").show_inside(ui, |ui| {
                ui.add_space(4.0);
                let can_commit = !busy && !view.commit_msg.trim().is_empty() && (!staged.is_empty() || view.amend);
                // Taken before the text box sees it, so Ctrl+Enter doesn't also add a newline.
                let msg_id = egui::Id::new("commit_msg");
                if ui.memory(|m| m.has_focus(msg_id))
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter))
                    && can_commit
                {
                    acts.push(Action::Commit);
                }
                ui.add(
                    egui::TextEdit::multiline(&mut view.commit_msg)
                        .id(msg_id)
                        .hint_text("Commit message (Ctrl+Enter to commit)")
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    let label = if view.amend {
                        "Amend last commit".to_string()
                    } else {
                        format!("Commit {} file(s)", staged.len())
                    };
                    let button = ui.add_enabled(can_commit, egui::Button::new(label));
                    let why = if busy {
                        "Wait for the running git operation"
                    } else if view.commit_msg.trim().is_empty() {
                        "Write a commit message first"
                    } else {
                        "Stage some changes first"
                    };
                    if button.on_disabled_hover_text(why).clicked() {
                        acts.push(Action::Commit);
                    }
                    if busy {
                        ui.spinner();
                    }
                    ui.checkbox(&mut view.amend, "Amend");
                });
                ui.add_space(4.0);
            });
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(format!("Staged ({})", staged.len()));
                    if !staged.is_empty() && ui.add_enabled(!busy, egui::Button::new("Unstage all").small()).clicked() {
                        acts.push(Action::Unstage(staged.iter().map(|f| f.path.clone()).collect()));
                    }
                });
                for f in &staged {
                    file_row(ui, f, true, view.selected_file.as_ref(), busy, acts);
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.strong(format!("Unstaged ({})", unstaged.len()));
                    if !unstaged.is_empty() && ui.add_enabled(!busy, egui::Button::new("Stage all").small()).clicked() {
                        acts.push(Action::Stage(unstaged.iter().map(|f| f.path.clone()).collect()));
                    }
                });
                for f in &unstaged {
                    file_row(ui, f, false, view.selected_file.as_ref(), busy, acts);
                }
                if files.is_empty() {
                    ui.add_space(10.0);
                    if view.loading && view.status.is_none() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.weak("Reading status…");
                        });
                    } else {
                        widgets::empty_hint(ui, "Working tree clean: nothing to commit.");
                    }
                }
            });
        });
    egui::CentralPanel::default().show_inside(ui, |ui| match &view.selected_file {
        Some((path, staged)) => {
            ui.horizontal(|ui| {
                ui.strong(path);
                ui.weak(if *staged { "staged" } else { "unstaged" });
            });
            ui.separator();
            text_view(ui, "file_diff_text", &view.file_diff);
        }
        None => {
            ui.weak("Select a file to see its diff.");
        }
    });
}

fn file_row(
    ui: &mut egui::Ui,
    f: &FileStatus,
    staged: bool,
    selected: Option<&(String, bool)>,
    busy: bool,
    acts: &mut Vec<Action>,
) {
    ui.horizontal(|ui| {
        if staged {
            if ui.add_enabled(!busy, egui::Button::new(" - ").small()).on_hover_text("Unstage").clicked() {
                acts.push(Action::Unstage(vec![f.path.clone()]));
            }
        } else if ui.add_enabled(!busy, egui::Button::new(" + ").small()).on_hover_text("Stage").clicked() {
            acts.push(Action::Stage(vec![f.path.clone()]));
        }
        let code = if f.conflicted {
            'U'
        } else if staged {
            f.index
        } else {
            f.worktree
        };
        ui.label(RichText::new(code.to_string()).monospace().strong().color(status_color(code)));
        let is_sel = selected.is_some_and(|(p, s)| p == &f.path && *s == staged);
        let mut label = f.path.clone();
        if let Some(orig) = &f.orig_path {
            label = format!("{orig} → {label}");
        }
        let resp = ui.selectable_label(is_sel, label).on_hover_text("Right-click for more");
        if resp.clicked() {
            acts.push(Action::SelectFile(f.path.clone(), staged));
        }
        resp.context_menu(|ui| {
            if busy {
                ui.weak("A git operation is running…");
            } else if staged {
                if ui.button("Unstage").clicked() {
                    acts.push(Action::Unstage(vec![f.path.clone()]));
                    ui.close_menu();
                }
            } else {
                if ui.button(if f.conflicted { "Mark resolved (stage)" } else { "Stage" }).clicked() {
                    acts.push(Action::Stage(vec![f.path.clone()]));
                    ui.close_menu();
                }
                if !f.conflicted && ui.button(RichText::new("Discard changes…").color(pal().red)).clicked() {
                    let what = if f.is_untracked() { "Delete untracked file" } else { "Discard all unstaged changes to" };
                    let button = if f.is_untracked() { "Delete file" } else { "Discard changes" };
                    acts.push(Action::Confirm(
                        ConfirmSpec::danger("Discard changes", format!("{what} {}?\nThis cannot be undone.", f.path), button),
                        Box::new(Action::Discard(f.clone())),
                    ));
                    ui.close_menu();
                }
            }
            if ui.button("Copy path").clicked() {
                ui.ctx().copy_text(f.path.clone());
                ui.close_menu();
            }
        });
    });
}

fn branches_ui(ui: &mut egui::Ui, view: &mut RepoView, busy: bool, acts: &mut Vec<Action>) {
    egui::CentralPanel::default().show_inside(ui, |ui| {
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("New branch from HEAD:");
                let resp = ui.add(egui::TextEdit::singleline(&mut view.new_branch).desired_width(220.0));
                let name = view.new_branch.trim().to_string();
                let valid = !name.is_empty() && !name.contains(char::is_whitespace);
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let valid = valid && !busy;
                if (ui.add_enabled(valid, egui::Button::new("Create & check out")).clicked() || enter) && valid {
                    acts.push(Action::CreateBranch(name));
                }
            });
            ui.add_space(8.0);

            let head = view.branches.iter().find(|b| b.is_head).map(|b| b.name.clone());
            ui.heading("Local branches");
            egui::Grid::new("local_branches").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                for b in view.branches.iter().filter(|b| !b.is_remote) {
                    let name = if b.is_head {
                        RichText::new(format!("● {}", b.name)).strong().color(pal().green)
                    } else {
                        RichText::new(&b.name)
                    };
                    ui.label(name.monospace());
                    let track = if b.upstream.is_empty() {
                        String::new()
                    } else {
                        format!("{} {}", b.upstream, b.track)
                    };
                    ui.weak(track);
                    ui.monospace(&b.short_hash);
                    ui.weak(&b.date);
                    ui.label(truncate(&b.subject, 60));
                    ui.horizontal(|ui| {
                        if busy {
                            ui.disable();
                        }
                        if !b.is_head {
                            if ui.small_button("Check out").clicked() {
                                acts.push(Action::Checkout(b.name.clone()));
                            }
                            if let Some(h) = &head {
                                if ui.small_button("Merge").on_hover_text(format!("Merge {} into {h}", b.name)).clicked() {
                                    acts.push(Action::Confirm(
                                        ConfirmSpec::plain("Merge branch", format!("Merge {} into {h}?", b.name), "Merge"),
                                        Box::new(Action::Merge(b.name.clone())),
                                    ));
                                }
                            }
                            if ui.small_button("Delete").clicked() {
                                acts.push(Action::Confirm(
                                    ConfirmSpec::danger(
                                        "Delete branch",
                                        format!("Delete local branch {}?", b.name),
                                        "Delete branch",
                                    ),
                                    Box::new(Action::DeleteBranch(b.name.clone(), false)),
                                ));
                            }
                        }
                    });
                    ui.end_row();
                }
            });

            ui.add_space(12.0);
            ui.heading("Remote branches");
            if !view.branches.iter().any(|b| b.is_remote) {
                widgets::empty_hint(ui, "No remote branches. Add a remote and fetch to see them here.");
            }
            egui::Grid::new("remote_branches").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                for b in view.branches.iter().filter(|b| b.is_remote) {
                    ui.label(RichText::new(&b.name).monospace().color(pal().magenta));
                    ui.monospace(&b.short_hash);
                    ui.weak(&b.date);
                    ui.label(truncate(&b.subject, 60));
                    ui.horizontal(|ui| {
                        if busy {
                            ui.disable();
                        }
                        if ui.small_button("Check out").on_hover_text("Create a local tracking branch").clicked() {
                            acts.push(Action::CheckoutRemote(b.name.clone()));
                        }
                        if let Some(h) = &head {
                            if ui.small_button("Merge").on_hover_text(format!("Merge {} into {h}", b.name)).clicked() {
                                acts.push(Action::Confirm(
                                    ConfirmSpec::plain("Merge branch", format!("Merge {} into {h}?", b.name), "Merge"),
                                    Box::new(Action::Merge(b.name.clone())),
                                ));
                            }
                        }
                    });
                    ui.end_row();
                }
            });

            ui.add_space(12.0);
            ui.heading(format!("Stashes ({})", view.stashes.len()));
            if view.stashes.is_empty() {
                widgets::empty_hint(ui, "No stashes. Use Stash in the toolbar to set changes aside.");
            }
            egui::Grid::new("stashes").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                for s in &view.stashes {
                    ui.monospace(&s.name);
                    ui.label(&s.subject);
                    ui.horizontal(|ui| {
                        if busy {
                            ui.disable();
                        }
                        if ui.small_button("Apply").clicked() {
                            acts.push(Action::StashApply(s.name.clone(), false));
                        }
                        if ui.small_button("Pop").clicked() {
                            acts.push(Action::StashApply(s.name.clone(), true));
                        }
                        if ui.small_button("Drop").clicked() {
                            acts.push(Action::Confirm(
                                ConfirmSpec::danger(
                                    "Drop stash",
                                    format!("Drop {} ({})?\nThe stashed changes are lost.", s.name, s.subject),
                                    "Drop stash",
                                ),
                                Box::new(Action::StashDrop(s.name.clone())),
                            ));
                        }
                    });
                    ui.end_row();
                }
            });
        });
    });
}

// ----------------------------------------------------------------- helpers

/// Virtualised, colourised view of diff / `git show` output.
fn text_view(ui: &mut egui::Ui, id: &str, lines: &[String]) {
    let font = TextStyle::Monospace.resolve(ui.style());
    let row_h = ui.text_style_height(&TextStyle::Monospace);
    let text = ui.visuals().text_color();
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.style_mut().wrap_mode = Some(TextWrapMode::Extend);
        egui::ScrollArea::both()
            .id_salt(id)
            .auto_shrink([false, false])
            .show_rows(ui, row_h, lines.len(), |ui, range| {
                for line in &lines[range] {
                    let color = if line.starts_with("+++") || line.starts_with("---") {
                        text
                    } else if line.starts_with('+') {
                        pal().green
                    } else if line.starts_with('-') {
                        pal().red
                    } else if line.starts_with("@@") {
                        pal().blue
                    } else if line.starts_with("commit ") || line.starts_with("diff ") {
                        pal().yellow
                    } else {
                        text
                    };
                    ui.label(RichText::new(line).font(font.clone()).color(color));
                }
            });
    });
}

fn status_color(code: char) -> Color32 {
    match code {
        'A' | '?' => pal().green,
        'D' => pal().red,
        'M' | 'T' => pal().yellow,
        'R' | 'C' => pal().blue,
        _ => pal().magenta,
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn open_folder(path: &Path) {
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    let _ = std::process::Command::new(program).arg(path).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::*;
    use egui::accesskit::Role;
    use egui::{pos2, Event, PointerButton, Pos2, Rect};
    use std::fs;
    use std::time::{Duration, Instant};

    /// Runs the app without a window, finding buttons by their accessible label.
    struct Driver {
        app: AgencyApp,
        ctx: egui::Context,
        frame: eframe::Frame,
        /// Label, position and whether it is enabled, of every button on screen.
        buttons: Vec<(String, Pos2, bool)>,
    }

    impl Driver {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let app = AgencyApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
            Self { app, ctx, frame: eframe::Frame::_new_kittest(), buttons: Vec::new() }
        }

        fn step(&mut self, events: Vec<Event>) {
            let screen_rect = Some(Rect::from_min_max(Pos2::ZERO, pos2(1400.0, 900.0)));
            let input = egui::RawInput { screen_rect, events, focused: true, ..Default::default() };
            let (app, frame) = (&mut self.app, &mut self.frame);
            let out = self.ctx.run(input, |ctx| eframe::App::update(app, ctx, frame));
            let Some(update) = out.platform_output.accesskit_update else { return };
            self.buttons.clear();
            for (_, node) in update.nodes {
                if !matches!(node.role(), Role::Button | Role::CheckBox | Role::Link) {
                    continue;
                }
                let (Some(label), Some(b)) = (node.label(), node.bounds()) else { continue };
                let center = pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32);
                self.buttons.push((label.to_string(), center, !node.is_disabled()));
            }
        }

        /// Draws frames until `done`, giving background work time to finish.
        fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
            let start = Instant::now();
            loop {
                self.step(Vec::new());
                if done(self) {
                    return;
                }
                let labels: Vec<_> = self.buttons.iter().map(|b| &b.0).collect();
                assert!(start.elapsed() < Duration::from_secs(60), "timed out waiting for {what}; on screen: {labels:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn enabled(&self, label: &str) -> bool {
            self.buttons.iter().any(|(l, _, on)| l == label && *on)
        }

        /// Waits for an enabled button and clicks it.
        fn click(&mut self, label: &str) {
            self.wait(label, |d| d.enabled(label));
            // Let windows that size themselves over a few frames settle first.
            for _ in 0..3 {
                self.step(Vec::new());
            }
            let pos = self.buttons.iter().rev().find(|(l, _, on)| l == label && *on).expect("still there").1;
            let press = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() };
            self.step(vec![Event::PointerMoved(pos)]);
            self.step(vec![press(true)]);
            self.step(vec![press(false)]);
        }

        fn idle(&self) -> bool {
            self.app.running.values().all(|n| *n == 0)
        }

        fn phase(&self) -> Option<Phase> {
            self.app.tree_dialog.as_ref().map(|d| d.phase)
        }
    }

    /// One branch across two repositories, from New worktree to Remove, by clicking.
    #[test]
    fn worktrees_from_create_to_remove() {
        let ws = temp_dir("app-cycle");
        // Keeps this away from the real workspace. No other test opens the app's own files.
        std::env::set_var("AGENCY_DESKTOP_DATA", ws.join("data"));
        let (api, shop) = (seeded_repo(&ws, "api"), seeded_repo(&ws, "shop"));
        let bare = add_remote(&api);

        let mut d = Driver::new();
        d.app.store.projects.push(Project::new("Shop".into()));
        d.app.add_repos(vec![api.clone(), shop.clone()], Some(0));
        d.app.select(Selection::Project(0));
        d.wait("summaries", |d| d.app.summaries.len() == 2);

        // The working branch is suggested from the repositories.
        d.click("Change…");
        assert_eq!(d.app.working_branch, Some((0, "main".to_string())));
        d.click("Save");
        d.wait("the working branch", |d| d.app.store.projects[0].working_branch.as_deref() == Some("main"));

        d.app.handle(Action::OpenWorktree { project: Some(0), repo: None });
        d.step(Vec::new());
        d.step(vec![Event::Text("login".into())]);
        d.click("Create");
        d.wait("the new project", |d| d.app.store.projects.len() == 2 && d.idle());
        let p = &d.app.store.projects[1];
        assert_eq!((p.name.as_str(), p.repos.len(), p.working_branch.as_deref()), ("Shop – login", 2, None));
        assert_eq!(d.app.store.working_branch_for(Some(1)).as_deref(), Some("main"));
        let (api_tree, shop_tree) = (p.repos[0].clone(), p.repos[1].clone());
        assert!(shop_tree.ends_with(Path::new("z-work-trees").join("login").join("shop")), "{shop_tree:?}");

        // Work in both: api was already pushed and is behind, shop will conflict.
        commit_file(&api_tree, "api.txt", "1\n", "api work");
        git::push(&api_tree).unwrap();
        commit_file(&api, "other.txt", "o\n", "other api work");
        fs::write(shop_tree.join("a.txt"), "login\n").unwrap();
        commit_file(&shop, "a.txt", "main\n", "main work");

        d.click("Sync…");
        d.click("Sync 2 worktrees");
        d.wait("the sync", |d| d.phase() == Some(Phase::Done));
        let rows = &d.app.tree_dialog.as_ref().unwrap().rows;
        assert!(rows[0].outcome.as_ref().unwrap().result.is_ok());
        assert_eq!(rows[1].outcome.as_ref().unwrap().stopped_in.as_deref(), Some(shop_tree.as_path()));
        assert!(d.app.toasts.texts().contains(&"Synced 1 of 2 worktrees"));

        d.click("Force push…");
        d.click("Force push");
        d.wait("the push", |d| d.idle() && git::commit_of(&bare, "login") == git::commit_of(&api_tree, "HEAD"));
        assert!(!d.enabled("Force push…"), "offered once");

        // Resolve the conflict on the repository page.
        d.click("Resolve");
        assert!(d.app.tree_dialog.is_none());
        d.wait("the banner", |d| d.enabled("Abort…"));
        assert!(!d.enabled("Continue rebase"));
        fs::write(shop_tree.join("a.txt"), "both\n").unwrap();
        d.click("Stage all");
        d.click("Continue rebase");
        d.wait("the rebase", |d| {
            let status = d.app.repo_view.as_ref().and_then(|v| v.status.as_ref());
            d.idle() && status.is_some_and(|s| s.unfinished.is_none() && s.branch == "login")
        });

        // The Graph has both worktrees on one node, compared with the working branch.
        d.app.select(Selection::Graph(0));
        d.wait("the graph", |d| d.app.graph_view.as_ref().is_some_and(|v| !v.loading));

        d.app.select(Selection::Project(1));
        d.click("Merge…");
        d.click("Merge 2 worktrees");
        d.wait("the merge", |d| d.phase() == Some(Phase::Done));
        assert_eq!(fs::read_to_string(shop.join("a.txt")).unwrap(), "both\n");
        assert!(api.join("api.txt").exists());

        d.click("Remove 2 merged worktrees…");
        d.click("Remove 2 worktrees");
        d.wait("the removal", |d| d.phase() == Some(Phase::Done) && d.idle());
        assert!(!ws.join("z-work-trees").join("login").exists());
        for repo in [&api, &shop] {
            assert_eq!(git::local_branches(repo).unwrap(), ["main"]);
        }
        assert_eq!(d.app.store.repos, [api, shop]);
        assert_eq!(d.app.store.projects.len(), 2, "the emptied project may have a board, so it stays");
        assert!(d.app.store.projects[1].repos.is_empty());
        d.click("Close");
        assert!(d.app.tree_dialog.is_none());
        assert!(Store::file().unwrap().starts_with(&ws));
        drop(d);
        let _ = fs::remove_dir_all(&ws);
    }
}
