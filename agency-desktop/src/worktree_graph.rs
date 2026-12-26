//! The project Graph: each repository's main checkout as the root node, with one node
//! per worktree branch growing out of it. A branch created across several repositories
//! (as the New-worktree dialog does) is one node listing every repository that has it.
//!
//! `load` gathers the data on a background thread; drawing only emits `GraphAction`s.
//! Worktrees whose folders are gone pile up over time, so they are hidden until asked for.

use crate::git::{self, OpKind, RepoStatus, Worktree};
use crate::theme::palette as pal;
use crate::worktree::repo_name;
use crate::worktree_ops::{TreeOp, ALL_OPS};
use eframe::egui::{self, epaint::CubicBezierShape, pos2, vec2, Color32, Pos2, Rect, RichText, Sense, Stroke};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};


const NODE_W: f32 = 300.0;
const COL_GAP: f32 = 140.0;
const ROW_GAP: f32 = 24.0;
const HEADER_H: f32 = 30.0;
const MEMBER_H: f32 = 22.0;
/// The row of buttons under a branch node's repositories.
const ACTIONS_H: f32 = 30.0;
const MARGIN: f32 = 24.0;

/// What `load` found in one repository.
#[derive(Clone, Debug, Default)]
pub struct RepoTrees {
    pub repo: PathBuf,
    /// Why the repository's worktrees could not be listed.
    pub error: Option<String>,
    pub main: Option<Worktree>,
    pub main_status: Option<RepoStatus>,
    /// What the worktrees are compared with: the working branch, or else whatever the
    /// main checkout is on.
    pub base: String,
    pub trees: Vec<TreeInfo>,
}

/// A linked (non-main) working tree and how it compares with the base branch.
#[derive(Clone, Debug)]
pub struct TreeInfo {
    pub wt: Worktree,
    /// `(ahead, behind)` against `RepoTrees::base`.
    pub ahead_behind: Option<(u32, u32)>,
    pub status: Option<RepoStatus>,
}

/// Lists the worktrees of every repository with their sync and change state. Blocking, but
/// reads the repositories in parallel.
pub fn load(repos: &[PathBuf], working_branch: Option<&str>) -> Vec<RepoTrees> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = repos.iter().map(|r| s.spawn(move || load_repo(r, working_branch))).collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    })
}

fn load_repo(repo: &Path, working_branch: Option<&str>) -> RepoTrees {
    // A project of worktrees still has the repositories' own checkouts at its root.
    let repo = &git::main_checkout(repo).unwrap_or_else(|| repo.to_path_buf());
    let mut out = RepoTrees { repo: repo.clone(), ..Default::default() };
    let list = match git::worktrees(repo) {
        Ok(list) => list,
        Err(e) => {
            out.error = Some(e);
            return out;
        }
    };
    let mut list = list.into_iter();
    let main = list.next();
    let working = working_branch.filter(|b| git::commit_of(repo, &format!("refs/heads/{b}")).is_some());
    let on_main = || main.as_ref().and_then(|m| m.branch.clone().or_else(|| Some(m.head.clone()).filter(|h| !h.is_empty())));
    out.base = working.map(str::to_string).or_else(on_main).unwrap_or_default();
    out.main_status = git::status(repo).ok();
    out.trees = list
        .map(|mut wt| {
            if wt.prunable {
                return TreeInfo { wt, ahead_behind: None, status: None };
            }
            let ahead_behind = git::ahead_behind(repo, &out.base, &wt.head).ok();
            let status = git::status(&wt.path).ok();
            // A rebase detaches HEAD; keep the worktree with its branch meanwhile.
            if wt.branch.is_none() {
                wt.branch = status.as_ref().and_then(|s| s.unfinished.as_ref()?.branch.clone());
            }
            TreeInfo { wt, ahead_behind, status }
        })
        .collect();
    out.main = main;
    out
}

/// One repository's main checkout, in the root node.
#[derive(Clone, Debug, PartialEq)]
pub struct RootRow {
    pub repo: PathBuf,
    pub branch: String,
    pub changes: Option<usize>,
    pub unfinished: Option<OpKind>,
    pub error: Option<String>,
}

/// One repository's worktree in a branch node.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub repo: PathBuf,
    pub path: PathBuf,
    /// The branch `ahead_behind` compares with.
    pub base: String,
    pub ahead_behind: Option<(u32, u32)>,
    pub changes: Option<usize>,
    pub unfinished: Option<OpKind>,
    pub locked: bool,
    pub prunable: bool,
}

/// A branch checked out as a worktree in one or more repositories.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchNode {
    pub name: String,
    pub detached: bool,
    pub members: Vec<Member>,
}

impl BranchNode {
    /// The worktrees that are really there, for operations on the whole branch.
    fn present(&self) -> Vec<PathBuf> {
        self.members.iter().filter(|m| !m.prunable).map(|m| m.path.clone()).collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Graph {
    pub root: Vec<RootRow>,
    pub nodes: Vec<BranchNode>,
}

impl Graph {
    pub fn worktree_count(&self) -> usize {
        self.nodes.iter().map(|n| n.members.len()).sum()
    }
}

fn unfinished(status: &Option<RepoStatus>) -> Option<OpKind> {
    status.as_ref()?.unfinished.as_ref().map(|u| u.kind)
}

/// Groups worktrees by branch; detached ones by their worktree folder. Sorted by name.
pub fn build(data: &[RepoTrees], show_missing: bool) -> Graph {
    let mut root = Vec::new();
    let mut nodes: BTreeMap<(String, bool), Vec<Member>> = BTreeMap::new();
    for r in data {
        root.push(RootRow {
            repo: r.repo.clone(),
            branch: r.main.as_ref().map(branch_label).unwrap_or_default(),
            changes: r.main_status.as_ref().map(|s| s.files.len()),
            unfinished: unfinished(&r.main_status),
            error: r.error.clone(),
        });
        for t in r.trees.iter().filter(|t| show_missing || !t.wt.prunable) {
            let key = match &t.wt.branch {
                Some(b) => (b.clone(), false),
                None => (repo_name(t.wt.path.parent().unwrap_or(&t.wt.path)), true),
            };
            nodes.entry(key).or_default().push(Member {
                repo: r.repo.clone(),
                path: t.wt.path.clone(),
                base: r.base.clone(),
                ahead_behind: t.ahead_behind,
                changes: t.status.as_ref().map(|s| s.files.len()),
                unfinished: unfinished(&t.status),
                locked: t.wt.locked,
                prunable: t.wt.prunable,
            });
        }
    }
    let nodes = nodes
        .into_iter()
        .map(|((name, detached), mut members)| {
            members.sort_by_key(|m| repo_name(&m.repo));
            BranchNode { name, detached, members }
        })
        .collect();
    Graph { root, nodes }
}

fn branch_label(wt: &Worktree) -> String {
    match &wt.branch {
        Some(b) => b.clone(),
        None => format!("detached {}", wt.head.chars().take(7).collect::<String>()),
    }
}

fn node_height(rows: usize) -> f32 {
    HEADER_H + MEMBER_H * rows.max(1) as f32 + 12.0
}

/// Root on the left, branch nodes stacked in a column to its right, the root vertically
/// centred against them. Returns the root's rect and one rect per node.
pub fn layout(graph: &Graph) -> (Rect, Vec<Rect>) {
    let height = |n: &BranchNode| node_height(n.members.len()) + if n.present().is_empty() { 0.0 } else { ACTIONS_H };
    let heights: Vec<f32> = graph.nodes.iter().map(height).collect();
    let column_h = heights.iter().sum::<f32>() + ROW_GAP * heights.len().saturating_sub(1) as f32;
    let root_h = node_height(graph.root.len());
    let total_h = column_h.max(root_h);
    let root = Rect::from_min_size(pos2(MARGIN, MARGIN + (total_h - root_h) / 2.0), vec2(NODE_W, root_h));
    let x = MARGIN + NODE_W + COL_GAP;
    let mut y = MARGIN + (total_h - column_h) / 2.0;
    let rects = heights
        .iter()
        .map(|h| {
            let r = Rect::from_min_size(pos2(x, y), vec2(NODE_W, *h));
            y += h + ROW_GAP;
            r
        })
        .collect();
    (root, rects)
}

#[derive(Clone, Debug, PartialEq)]
pub enum GraphAction {
    Refresh,
    NewWorktree,
    OpenRepo(PathBuf),
    OpenFolder(PathBuf),
    OpenTerminal(PathBuf),
    /// Open the dialog for an operation on a branch's worktrees; the name is for its title.
    TreeOp(TreeOp, String, Vec<PathBuf>),
    /// Forget the missing worktrees of these repositories; the count is for the question.
    PruneMissing(Vec<PathBuf>, usize),
}

/// State of the Graph page for one project.
pub struct GraphView {
    pub project_id: String,
    pub loading: bool,
    show_missing: bool,
    data: Vec<RepoTrees>,
    graph: Option<Graph>,
    /// Visible part of the scene; `Rect::ZERO` makes the next frame fit everything.
    scene_rect: Rect,
}

impl GraphView {
    pub fn new(project_id: String) -> Self {
        Self {
            project_id,
            loading: false,
            show_missing: false,
            data: Vec::new(),
            graph: None,
            scene_rect: Rect::ZERO,
        }
    }

    pub fn set_data(&mut self, data: Vec<RepoTrees>) {
        self.data = data;
        self.loading = false;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        let graph = build(&self.data, self.show_missing);
        // Refit when the shape changes, so new nodes are not left off-screen.
        if self.graph.as_ref().is_none_or(|g| layout(g) != layout(&graph)) {
            self.scene_rect = Rect::ZERO;
        }
        self.graph = Some(graph);
    }

    /// Repositories that list worktrees whose folders are gone, and how many those are.
    fn missing(&self) -> (Vec<PathBuf>, usize) {
        let count = |r: &RepoTrees| r.trees.iter().filter(|t| t.wt.prunable).count();
        let repos = self.data.iter().filter(|r| count(r) > 0).map(|r| r.repo.clone()).collect();
        (repos, self.data.iter().map(count).sum())
    }
}

pub fn graph_ui(ui: &mut egui::Ui, view: &mut GraphView, acts: &mut Vec<GraphAction>) {
    ui.horizontal(|ui| {
        if ui.button("Refresh").clicked() {
            acts.push(GraphAction::Refresh);
        }
        let hint = "Create one branch as a git worktree in the repositories you choose";
        if ui.button("New worktree…").on_hover_text(hint).clicked() {
            acts.push(GraphAction::NewWorktree);
        }
        if ui.button("Fit view").on_hover_text("Show the whole graph").clicked() {
            view.scene_rect = Rect::ZERO;
        }
        ui.separator();
        if let Some(g) = &view.graph {
            ui.weak(format!("{} worktree(s) on {} branch(es)", g.worktree_count(), g.nodes.len()));
        }
        let (repos, missing) = view.missing();
        if missing > 0 {
            let toggle = ui.checkbox(&mut view.show_missing, format!("{missing} missing"));
            if toggle.on_hover_text("Show worktrees whose folders are gone").changed() {
                view.rebuild();
            }
            let hint = "Make git forget the worktrees whose folders are gone. Their branches are kept.";
            if ui.button("Prune missing…").on_hover_text(hint).clicked() {
                acts.push(GraphAction::PruneMissing(repos, missing));
            }
        }
        if view.loading {
            ui.spinner();
        }
    });
    ui.separator();
    let Some(graph) = &view.graph else {
        if !view.loading {
            ui.weak("Nothing loaded yet.");
        }
        return;
    };
    if graph.nodes.is_empty() {
        ui.weak("No worktrees yet. Use \"New worktree…\" to branch off main into a separate working tree.");
    }

    let (root_rect, rects) = layout(graph);
    egui::Scene::new().zoom_range(0.25..=2.0).show(ui, &mut view.scene_rect, |ui| {
        // Edges go under the nodes: reserve their slots now, fill them once nodes are placed.
        let edge_slots: Vec<_> = rects.iter().map(|_| ui.painter().add(egui::Shape::Noop)).collect();
        let (border, weak) = (ui.visuals().widgets.noninteractive.bg_stroke.color, ui.visuals().weak_text_color());
        let root = node(ui, root_rect, pal().blue, |ui| root_node(ui, graph, acts));
        for ((n, rect), slot) in graph.nodes.iter().zip(&rects).zip(edge_slots) {
            let placed = node(ui, *rect, border, |ui| branch_node(ui, n, acts));
            let color = if n.members.iter().any(|m| m.prunable) { pal().red } else { weak };
            ui.painter().set(slot, edge(root.right_center(), placed.left_center(), color));
        }
    });
}

/// A framed box at `rect`; returns the rect it actually took.
fn node(ui: &mut egui::Ui, rect: Rect, accent: Color32, body: impl FnOnce(&mut egui::Ui)) -> Rect {
    let builder = egui::UiBuilder::new().max_rect(rect).sense(Sense::hover());
    ui.scope_builder(builder, |ui| {
        egui::Frame::new()
            .fill(ui.visuals().window_fill)
            .stroke(Stroke::new(1.5_f32, accent))
            .corner_radius(6.0)
            .inner_margin(8.0)
            .show(ui, |ui| {
                ui.set_width(rect.width() - 16.0);
                body(ui);
            })
            .response
            .rect
    })
    .inner
}

fn edge(from: Pos2, to: Pos2, color: Color32) -> egui::Shape {
    let dx = (to.x - from.x) * 0.5;
    let points = [from, pos2(from.x + dx, from.y), pos2(to.x - dx, to.y), to];
    CubicBezierShape::from_points_stroke(points, false, Color32::TRANSPARENT, Stroke::new(1.5_f32, color)).into()
}

fn root_node(ui: &mut egui::Ui, graph: &Graph, acts: &mut Vec<GraphAction>) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("●").color(pal().blue));
        // Name the branch when every checkout is on the same one; otherwise each row shows its own.
        let mut branches = graph.root.iter().filter(|r| r.error.is_none()).map(|r| r.branch.as_str());
        let first = branches.next();
        match first.filter(|b| branches.all(|o| o == *b)) {
            Some(branch) => ui.strong(branch),
            None => ui.strong("Main checkouts"),
        };
        ui.weak("each repository's own folder");
    });
    ui.separator();
    for row in &graph.root {
        ui.horizontal(|ui| {
            repo_link(ui, &row.repo, &row.repo, acts);
            match &row.error {
                Some(e) => {
                    ui.label(RichText::new("unavailable").color(pal().red)).on_hover_text(e);
                }
                None => {
                    ui.monospace(&row.branch);
                    changes(ui, row.changes);
                    unfinished_tag(ui, row.unfinished);
                }
            }
        });
    }
}

fn branch_node(ui: &mut egui::Ui, n: &BranchNode, acts: &mut Vec<GraphAction>) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("🔀").color(pal().green));
        if n.detached {
            ui.strong(&n.name);
            ui.weak("detached");
        } else {
            ui.strong(RichText::new(&n.name).monospace());
        }
    });
    ui.separator();
    for m in &n.members {
        ui.horizontal(|ui| {
            if m.prunable {
                ui.label(RichText::new(repo_name(&m.repo)).strikethrough().weak())
                    .on_hover_text(format!("{}\nThe folder is missing; `git worktree prune` removes it.", m.path.display()));
                ui.label(RichText::new("missing").color(pal().red).small());
                return;
            }
            repo_link(ui, &m.repo, &m.path, acts);
            if let Some((ahead, behind)) = m.ahead_behind {
                let text = format!("↑{ahead} ↓{behind}");
                let color = if behind > 0 { pal().yellow } else { ui.visuals().weak_text_color() };
                ui.label(RichText::new(text).color(color).small())
                    .on_hover_text(format!("{ahead} commit(s) not on {0}, {behind} on {0} not here", m.base));
            }
            changes(ui, m.changes);
            unfinished_tag(ui, m.unfinished);
            if m.locked {
                ui.label(RichText::new("locked").small().weak());
            }
        });
    }
    let present = n.present();
    if !present.is_empty() {
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            for op in ALL_OPS {
                if ui.small_button(format!("{}…", op.label())).on_hover_text(op.hint()).clicked() {
                    acts.push(GraphAction::TreeOp(op, n.name.clone(), present.clone()));
                }
            }
        });
    }
}

/// Marks a checkout where a rebase or merge stopped halfway.
fn unfinished_tag(ui: &mut egui::Ui, kind: Option<OpKind>) {
    if let Some(kind) = kind {
        let text = RichText::new(kind.stopped()).color(pal().red).small();
        ui.label(text).on_hover_text("Open the repository to continue or abort it");
    }
}

/// Repository name that opens `path`, with a context menu for its folder and terminal.
fn repo_link(ui: &mut egui::Ui, repo: &Path, path: &Path, acts: &mut Vec<GraphAction>) {
    let resp = ui.link(RichText::new(repo_name(repo)).strong()).on_hover_text(path.display().to_string());
    if resp.clicked() {
        acts.push(GraphAction::OpenRepo(path.to_path_buf()));
    }
    resp.context_menu(|ui| {
        for (label, act) in [
            ("Open", GraphAction::OpenRepo(path.to_path_buf())),
            ("Open terminal", GraphAction::OpenTerminal(path.to_path_buf())),
            ("Open folder", GraphAction::OpenFolder(path.to_path_buf())),
        ] {
            if ui.button(label).clicked() {
                acts.push(act);
                ui.close_menu();
            }
        }
    });
}

fn changes(ui: &mut egui::Ui, count: Option<usize>) {
    match count {
        Some(0) => ui.label(RichText::new("clean").color(pal().green).small()),
        Some(n) => ui.label(RichText::new(format!("+{n}")).color(pal().yellow).small()).on_hover_text(format!("{n} changed file(s)")),
        None => ui.label(""),
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wt(path: &str, branch: Option<&str>, is_main: bool) -> Worktree {
        Worktree {
            path: PathBuf::from(path),
            head: "abcdef1234".into(),
            branch: branch.map(str::to_string),
            is_main,
            locked: false,
            prunable: false,
            bare: false,
        }
    }

    fn tree(path: &str, branch: Option<&str>, ahead_behind: (u32, u32), changed: usize) -> TreeInfo {
        let status = RepoStatus { files: vec![Default::default(); changed], ..Default::default() };
        TreeInfo { wt: wt(path, branch, false), ahead_behind: Some(ahead_behind), status: Some(status) }
    }

    fn sample() -> Vec<RepoTrees> {
        vec![
            RepoTrees {
                repo: PathBuf::from("ws/web"),
                main: Some(wt("ws/web", Some("main"), true)),
                main_status: Some(RepoStatus::default()),
                trees: vec![
                    tree("ws/z/login/web", Some("feature/login"), (2, 0), 1),
                    tree("ws/z/spike/web", None, (0, 3), 0),
                ],
                ..Default::default()
            },
            RepoTrees {
                repo: PathBuf::from("ws/api"),
                main: Some(wt("ws/api", Some("develop"), true)),
                trees: vec![tree("ws/z/login/api", Some("feature/login"), (1, 1), 0)],
                ..Default::default()
            },
            RepoTrees { repo: PathBuf::from("ws/gone"), error: Some("not a git repository".into()), ..Default::default() },
        ]
    }

    #[test]
    fn worktrees_group_by_branch_across_repositories() {
        let g = build(&sample(), false);
        assert_eq!(g.root.len(), 3);
        assert_eq!((g.root[0].branch.as_str(), g.root[0].changes), ("main", Some(0)));
        assert_eq!((g.root[1].branch.as_str(), g.root[1].changes), ("develop", None));
        assert!(g.root[2].error.is_some());

        assert_eq!(g.nodes.len(), 2);
        let login = g.nodes.iter().find(|n| n.name == "feature/login").unwrap();
        assert!(!login.detached);
        let repos: Vec<_> = login.members.iter().map(|m| repo_name(&m.repo)).collect();
        assert_eq!(repos, ["api", "web"], "members sorted by repository");
        assert_eq!(login.members[1].ahead_behind, Some((2, 0)));
        assert_eq!(login.members[1].changes, Some(1));
        let spike = g.nodes.iter().find(|n| n.detached).unwrap();
        assert_eq!(spike.name, "spike", "detached trees are named after their folder");
        assert_eq!(g.worktree_count(), 3);
    }

    #[test]
    fn layout_places_nodes_right_of_the_root_without_overlap() {
        let g = build(&sample(), false);
        let (root, rects) = layout(&g);
        assert_eq!(rects.len(), g.nodes.len());
        assert!(rects.iter().all(|r| r.left() > root.right() && r.top() >= 0.0));
        assert!(rects.windows(2).all(|w| w[0].bottom() < w[1].top()));
        let (root, rects) = layout(&Graph::default());
        assert!(rects.is_empty() && root.is_positive());
    }

    #[test]
    fn missing_worktrees_are_hidden_until_asked_for() {
        let mut data = sample();
        let mut gone = tree("ws/z/old/api", Some("old"), (0, 0), 0);
        gone.wt.prunable = true;
        data[1].trees.push(gone);
        let mut view = GraphView::new("p".into());
        view.set_data(data);
        let names = |v: &GraphView| v.graph.as_ref().unwrap().nodes.iter().map(|n| n.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&view), ["feature/login", "spike"]);
        assert_eq!(view.missing(), (vec![PathBuf::from("ws/api")], 1));
        view.show_missing = true;
        view.rebuild();
        assert_eq!(names(&view), ["feature/login", "old", "spike"]);
        assert!(view.graph.as_ref().unwrap().nodes[1].present().is_empty(), "nothing to operate on");
    }

    /// Reads a real repository: compared with the working branch, and kept in one node while
    /// a rebase is stopped.
    #[test]
    fn load_compares_with_the_working_branch() {
        use crate::git::testing::*;
        let ws = temp_dir("graph-load");
        let repo = seeded_repo(&ws, "shop");
        let path = ws.join("trees").join("x").join("shop");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git::worktree_add(&repo, &path, "x", None).unwrap();
        commit_file(&path, "a.txt", "x\n", "on x");
        git::run(&repo, &["branch", "v1"]).unwrap();
        commit_file(&repo, "a.txt", "main\n", "on main");

        let compare = |branch| {
            let data = load(std::slice::from_ref(&repo), branch);
            (data[0].base.clone(), data[0].trees[0].ahead_behind)
        };
        assert_eq!(compare(None), ("main".to_string(), Some((1, 1))));
        assert_eq!(compare(Some("v1")), ("v1".to_string(), Some((1, 0))));
        assert_eq!(compare(Some("nope")), ("main".to_string(), Some((1, 1))), "not in this repository");

        git::rebase(&path, "main").unwrap_err();
        let g = build(&load(std::slice::from_ref(&path), None), false);
        assert_eq!((g.root[0].repo.as_path(), g.root[0].branch.as_str()), (repo.as_path(), "main"), "the root is the main checkout");
        assert_eq!((g.nodes[0].name.as_str(), g.nodes[0].detached), ("x", false));
        assert_eq!(g.nodes[0].members[0].unfinished, Some(OpKind::Rebase));
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Draws loading, empty and populated graphs headlessly: nothing is clicked, so
    /// nothing may be emitted and nothing may panic.
    #[test]
    fn graph_renders_headlessly() {
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0))),
            ..Default::default()
        };
        let mut view = GraphView::new("p".into());
        view.loading = true;
        for data in [None, Some(Vec::new()), Some(sample())] {
            if let Some(d) = data {
                view.set_data(d);
            }
            for _ in 0..3 {
                let mut acts = Vec::new();
                let _ = ctx.run(input(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| graph_ui(ui, &mut view, &mut acts));
                });
                assert!(acts.is_empty());
            }
        }
        assert!(view.scene_rect.is_positive(), "the scene was fitted to the graph");
    }
}
