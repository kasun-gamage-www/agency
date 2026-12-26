//! Thin wrapper around the `git` command-line tool.
//!
//! Shelling out (rather than linking libgit2) means the app uses the user's own
//! git configuration, credential helpers and SSH setup for fetch/pull/push.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

const FIELD: char = '\x1f';
const MAX_TEXT_LINES: usize = 20_000;

#[derive(Clone, Debug)]
pub struct CommitInfo {
    pub hash: String,
    pub short: String,
    pub author: String,
    pub date: String,
    pub refs: String,
    pub subject: String,
}

/// One line of `git log --graph` output: graph art plus, unless it is a
/// connector-only line, the commit drawn on it.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub graph: String,
    pub commit: Option<CommitInfo>,
}

#[derive(Clone, Debug, Default)]
pub struct FileStatus {
    pub path: String,
    pub orig_path: Option<String>,
    /// Index (staged) state, `.` when unchanged, `?` when untracked.
    pub index: char,
    /// Worktree (unstaged) state, `.` when unchanged, `?` when untracked.
    pub worktree: char,
    pub conflicted: bool,
}

impl FileStatus {
    pub fn is_untracked(&self) -> bool {
        self.index == '?'
    }
    pub fn has_staged(&self) -> bool {
        !self.is_untracked() && !self.conflicted && self.index != '.'
    }
    pub fn has_unstaged(&self) -> bool {
        self.is_untracked() || self.conflicted || self.worktree != '.'
    }
}

#[derive(Clone, Debug, Default)]
pub struct RepoStatus {
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub files: Vec<FileStatus>,
    /// A rebase, merge or similar that stopped halfway, usually on a conflict.
    pub unfinished: Option<Unfinished>,
    /// For a linked worktree, the repository's own checkout; `None` when this is it.
    pub main_checkout: Option<PathBuf>,
}

impl RepoStatus {
    pub fn staged_count(&self) -> usize {
        self.files.iter().filter(|f| f.has_staged()).count()
    }

    pub fn conflict_count(&self) -> usize {
        self.files.iter().filter(|f| f.conflicted).count()
    }

    /// The branch being worked on: during a rebase HEAD is detached, but the branch is known.
    pub fn working_on(&self) -> &str {
        self.unfinished.as_ref().and_then(|u| u.branch.as_deref()).unwrap_or(&self.branch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OpKind {
    Rebase,
    Merge,
    CherryPick,
    Revert,
    /// Something else, such as `git am`; it has to be finished in a terminal.
    Other,
}

impl OpKind {
    pub fn label(self) -> &'static str {
        match self {
            OpKind::Rebase => "Rebase",
            OpKind::Merge => "Merge",
            OpKind::CherryPick => "Cherry-pick",
            OpKind::Revert => "Revert",
            OpKind::Other => "Git operation",
        }
    }

    /// A short tag for a checkout where this stopped halfway.
    pub fn stopped(self) -> String {
        format!("{} stopped", self.label().to_lowercase())
    }

    fn command(self) -> Option<&'static str> {
        match self {
            OpKind::Rebase => Some("rebase"),
            OpKind::Merge => Some("merge"),
            OpKind::CherryPick => Some("cherry-pick"),
            OpKind::Revert => Some("revert"),
            OpKind::Other => None,
        }
    }

    pub fn can_resume(self) -> bool {
        self.command().is_some()
    }
}

/// A git operation waiting to be continued or aborted.
#[derive(Clone, Debug, PartialEq)]
pub struct Unfinished {
    pub kind: OpKind,
    /// The branch being rebased.
    pub branch: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Branch {
    pub name: String,
    pub is_remote: bool,
    pub is_head: bool,
    pub upstream: String,
    pub track: String,
    pub short_hash: String,
    pub date: String,
    pub subject: String,
}

#[derive(Clone, Debug)]
pub struct Stash {
    pub name: String,
    pub subject: String,
}

fn command(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(["-c", "color.ui=false", "-c", "core.quotepath=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        // There is no terminal to edit in: `:` makes git keep the message it prepared, instead
        // of waiting for the user's own editor (such as `code --wait`).
        .env("GIT_EDITOR", ":");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Runs git and returns its exit code, stdout and stderr, whatever the exit code is.
fn exec_raw<S: AsRef<std::ffi::OsStr>>(repo: &Path, args: &[S]) -> Result<(Option<i32>, String, String), String> {
    let out = command(repo)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((out.status.code(), stdout, stderr))
}

fn exec<S: AsRef<std::ffi::OsStr>>(repo: &Path, args: &[S]) -> Result<(String, String), String> {
    let (code, stdout, stderr) = exec_raw(repo, args)?;
    if code == Some(0) {
        Ok((stdout, stderr))
    } else {
        let msg = if stderr.trim().is_empty() { stdout } else { stderr };
        Err(msg.trim().to_string())
    }
}

/// Runs git and returns stdout (for commands whose output we parse).
pub fn run<S: AsRef<std::ffi::OsStr>>(repo: &Path, args: &[S]) -> Result<String, String> {
    exec(repo, args).map(|(out, _)| out)
}

/// Runs git and returns stdout+stderr (for operations whose progress git
/// reports on stderr, like fetch/pull/push).
pub fn run_op<S: AsRef<std::ffi::OsStr>>(repo: &Path, args: &[S]) -> Result<String, String> {
    exec(repo, args).map(|(out, err)| {
        let mut s = out.trim().to_string();
        if !err.trim().is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(err.trim());
        }
        s
    })
}

/// The folder name of a repository, for labels.
pub fn repo_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

pub fn version() -> Option<String> {
    run(Path::new("."), &["--version"]).ok().map(|s| s.trim().to_string())
}

/// The git directory of the working tree at `root`; a linked worktree has its own. Reads
/// `.git` directly, so checking many repositories starts no extra processes.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    Some(root.join(text.strip_prefix("gitdir:")?.trim()))
}

/// For a linked worktree, the repository's own checkout; `None` for that checkout itself.
pub fn main_checkout(root: &Path) -> Option<PathBuf> {
    let dir = git_dir(root)?;
    // Only linked worktrees have this file; a submodule's `.git` is a file too, but has none.
    let common = std::fs::read_to_string(dir.join("commondir")).ok()?;
    let mut path = PathBuf::new();
    for part in dir.join(common.trim()).components() {
        match part {
            std::path::Component::ParentDir => {
                path.pop();
            }
            std::path::Component::CurDir => {}
            other => path.push(other),
        }
    }
    if path.file_name().is_some_and(|n| n == ".git") {
        return path.parent().map(Path::to_path_buf);
    }
    worktrees(root).ok()?.into_iter().next().map(|t| t.path)
}

/// The operation that stopped halfway in the working tree at `root`, if any. A rebase is
/// checked first because it can leave the files of the others behind while it runs.
pub fn unfinished(root: &Path) -> Option<Unfinished> {
    let dir = git_dir(root)?;
    for state in ["rebase-merge", "rebase-apply"].map(|n| dir.join(n)) {
        if state.is_dir() {
            let head = std::fs::read_to_string(state.join("head-name")).unwrap_or_default();
            let branch = head.trim().strip_prefix("refs/heads/").map(str::to_string);
            let kind = if state.join("applying").exists() { OpKind::Other } else { OpKind::Rebase };
            return Some(Unfinished { kind, branch });
        }
    }
    let kind = [
        ("MERGE_HEAD", OpKind::Merge),
        ("CHERRY_PICK_HEAD", OpKind::CherryPick),
        ("REVERT_HEAD", OpKind::Revert),
        ("sequencer", OpKind::Other),
    ]
    .into_iter()
    .find(|(name, _)| dir.join(name).exists())?
    .1;
    Some(Unfinished { kind, branch: None })
}

/// Resolves any path inside a working tree to the repository's top-level directory.
pub fn repo_root(path: &Path) -> Result<PathBuf, String> {
    let out = run(path, &["rev-parse", "--show-toplevel"])?;
    let top = out.trim();
    if top.is_empty() {
        return Err(format!("{} is not inside a git working tree", path.display()));
    }
    #[cfg(windows)]
    let top = top.replace('/', "\\");
    Ok(PathBuf::from(top))
}

pub fn log(repo: &Path, all_branches: bool, limit: usize) -> Result<Vec<LogLine>, String> {
    let limit = format!("-n{limit}");
    let mut args = vec![
        "log",
        "--graph",
        "--date=format:%Y-%m-%d %H:%M",
        "--pretty=format:%x1f%H%x1f%h%x1f%an%x1f%ad%x1f%D%x1f%s",
        &limit,
    ];
    if all_branches {
        args.push("--all");
    }
    let out = match run(repo, &args) {
        Ok(out) => out,
        // A freshly initialised repo has no commits yet; that's not an error.
        Err(e) if e.contains("does not have any commits") => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(out
        .lines()
        .map(|line| match line.find(FIELD) {
            Some(idx) => {
                let f: Vec<&str> = line[idx + 1..].splitn(6, FIELD).collect();
                let get = |i: usize| f.get(i).copied().unwrap_or_default().to_string();
                LogLine {
                    graph: line[..idx].to_string(),
                    commit: Some(CommitInfo {
                        hash: get(0),
                        short: get(1),
                        author: get(2),
                        date: get(3),
                        refs: get(4),
                        subject: get(5),
                    }),
                }
            }
            None => LogLine { graph: line.to_string(), commit: None },
        })
        .collect())
}

/// `(full hash, subject)` of the newest `limit` commits on any branch.
pub fn recent_commits(repo: &Path, limit: usize) -> Result<Vec<(String, String)>, String> {
    let limit = format!("-n{limit}");
    let out = match run(repo, &["log", "--all", "--pretty=format:%H%x1f%s", &limit]) {
        Ok(out) => out,
        Err(e) if e.contains("does not have any commits") => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(out
        .lines()
        .filter_map(|line| line.split_once(FIELD))
        .map(|(hash, subject)| (hash.to_string(), subject.to_string()))
        .collect())
}

pub fn show(repo: &Path, hash: &str) -> Result<Vec<String>, String> {
    run(repo, &["show", "--stat", "--patch", "--format=fuller", hash]).map(|s| to_lines(&s))
}

pub fn status(repo: &Path) -> Result<RepoStatus, String> {
    let out = run(
        repo,
        &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all"],
    )?;
    let mut st = RepoStatus::default();
    let mut tokens = out.split('\0');
    while let Some(tok) = tokens.next() {
        if tok.is_empty() {
            continue;
        }
        if let Some(header) = tok.strip_prefix("# ") {
            if let Some(v) = header.strip_prefix("branch.head ") {
                st.branch = v.to_string();
            } else if let Some(v) = header.strip_prefix("branch.upstream ") {
                st.upstream = Some(v.to_string());
            } else if let Some(v) = header.strip_prefix("branch.ab ") {
                for part in v.split_whitespace() {
                    if let Some(n) = part.strip_prefix('+') {
                        st.ahead = n.parse().unwrap_or(0);
                    } else if let Some(n) = part.strip_prefix('-') {
                        st.behind = n.parse().unwrap_or(0);
                    }
                }
            }
            continue;
        }
        let xy = |s: &str| {
            let mut c = s.chars();
            (c.next().unwrap_or('.'), c.next().unwrap_or('.'))
        };
        match tok.as_bytes()[0] {
            // Ordinary change: 1 XY sub mH mI mW hH hI path
            b'1' => {
                let f: Vec<&str> = tok.splitn(9, ' ').collect();
                if f.len() == 9 {
                    let (x, y) = xy(f[1]);
                    st.files.push(FileStatus {
                        path: f[8].to_string(),
                        orig_path: None,
                        index: x,
                        worktree: y,
                        conflicted: false,
                    });
                }
            }
            // Rename/copy: 2 XY sub mH mI mW hH hI Xscore path \0 origPath
            b'2' => {
                let f: Vec<&str> = tok.splitn(10, ' ').collect();
                let orig = tokens.next().map(str::to_string);
                if f.len() == 10 {
                    let (x, y) = xy(f[1]);
                    st.files.push(FileStatus {
                        path: f[9].to_string(),
                        orig_path: orig,
                        index: x,
                        worktree: y,
                        conflicted: false,
                    });
                }
            }
            // Unmerged: u XY sub m1 m2 m3 mW h1 h2 h3 path
            b'u' => {
                let f: Vec<&str> = tok.splitn(11, ' ').collect();
                if f.len() == 11 {
                    let (x, y) = xy(f[1]);
                    st.files.push(FileStatus {
                        path: f[10].to_string(),
                        orig_path: None,
                        index: x,
                        worktree: y,
                        conflicted: true,
                    });
                }
            }
            b'?' if tok.len() > 2 => st.files.push(FileStatus {
                path: tok[2..].to_string(),
                orig_path: None,
                index: '?',
                worktree: '?',
                conflicted: false,
            }),
            _ => {}
        }
    }
    st.unfinished = unfinished(repo);
    st.main_checkout = main_checkout(repo);
    Ok(st)
}

pub fn file_diff(repo: &Path, path: &str, staged: bool, untracked: bool) -> Vec<String> {
    if untracked {
        let full = repo.join(path);
        return match std::fs::read(&full) {
            Ok(bytes) if bytes.iter().take(8000).any(|b| *b == 0) => {
                vec!["(new binary file)".to_string()]
            }
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let mut lines = vec![format!("new file: {path}"), String::new()];
                lines.extend(to_lines(&text).into_iter().map(|l| format!("+{l}")));
                lines
            }
            Err(e) => vec![format!("cannot read {}: {e}", full.display())],
        };
    }
    let mut args = vec!["diff"];
    if staged {
        args.push("--cached");
    }
    args.extend(["--", path]);
    match run(repo, &args) {
        Ok(out) if out.trim().is_empty() => vec!["(no textual changes)".to_string()],
        Ok(out) => to_lines(&out),
        Err(e) => vec![e],
    }
}

pub fn branches(repo: &Path) -> Result<Vec<Branch>, String> {
    let out = run(
        repo,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(HEAD)%1f%(refname)%1f%(refname:short)%1f%(upstream:short)%1f%(upstream:track)%1f%(objectname:short)%1f%(committerdate:relative)%1f%(contents:subject)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    Ok(out
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.splitn(8, FIELD).collect();
            if f.len() < 8 || f[1].ends_with("/HEAD") {
                return None;
            }
            Some(Branch {
                is_head: f[0] == "*",
                is_remote: f[1].starts_with("refs/remotes/"),
                name: f[2].to_string(),
                upstream: f[3].to_string(),
                track: f[4].to_string(),
                short_hash: f[5].to_string(),
                date: f[6].to_string(),
                subject: f[7].to_string(),
            })
        })
        .collect())
}

pub fn stashes(repo: &Path) -> Result<Vec<Stash>, String> {
    let out = run(repo, &["stash", "list", "--format=%gd%x1f%s"])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let (name, subject) = l.split_once(FIELD)?;
            Some(Stash { name: name.to_string(), subject: subject.to_string() })
        })
        .collect())
}

pub fn stage(repo: &Path, paths: &[String]) -> Result<String, String> {
    let mut args = vec!["add", "-A", "--"];
    args.extend(paths.iter().map(String::as_str));
    run_op(repo, &args)
}

pub fn unstage(repo: &Path, paths: &[String]) -> Result<String, String> {
    let mut args = vec!["restore", "--staged", "--"];
    args.extend(paths.iter().map(String::as_str));
    run_op(repo, &args).or_else(|_| {
        // `restore --staged` needs HEAD; before the first commit, drop from the index instead.
        let mut args = vec!["rm", "--cached", "-r", "-q", "--"];
        args.extend(paths.iter().map(String::as_str));
        run_op(repo, &args)
    })
}

pub fn discard(repo: &Path, file: &FileStatus) -> Result<String, String> {
    if file.is_untracked() {
        run_op(repo, &["clean", "-f", "--", &file.path])
    } else {
        run_op(repo, &["restore", "--worktree", "--", &file.path])
    }
}

pub fn commit(repo: &Path, message: &str, amend: bool) -> Result<String, String> {
    let mut args = vec!["commit", "-m", message];
    if amend {
        args.push("--amend");
    }
    run_op(repo, &args)
}

pub fn checkout(repo: &Path, branch: &str) -> Result<String, String> {
    run_op(repo, &["checkout", branch])
}

pub fn checkout_remote(repo: &Path, remote_branch: &str) -> Result<String, String> {
    run_op(repo, &["checkout", "--track", remote_branch])
}

pub fn create_branch(repo: &Path, name: &str) -> Result<String, String> {
    run_op(repo, &["checkout", "-b", name])
}

pub fn delete_branch(repo: &Path, name: &str, force: bool) -> Result<String, String> {
    run_op(repo, &["branch", if force { "-D" } else { "-d" }, name])
}

/// Local branches whose commits are all reachable from HEAD.
pub fn merged_branches(repo: &Path) -> Result<Vec<String>, String> {
    let out = run(repo, &["branch", "--merged", "HEAD", "--format=%(refname:short)"])?;
    Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
}

pub fn merge(repo: &Path, branch: &str) -> Result<String, String> {
    run_op(repo, &["merge", "--no-edit", branch])
}

/// Finishes a stopped operation once its conflicts are resolved and staged. Git keeps the
/// commit message it prepared.
pub fn continue_op(repo: &Path, kind: OpKind) -> Result<String, String> {
    let cmd = kind.command().ok_or("finish this operation in a terminal")?;
    run_op(repo, &[cmd, "--continue"]).map(|out| without_progress(&out))
}

/// Gives up on a stopped operation, going back to where the branch was before it.
pub fn abort_op(repo: &Path, kind: OpKind) -> Result<String, String> {
    let cmd = kind.command().ok_or("abort this operation in a terminal")?;
    run_op(repo, &[cmd, "--abort"])
}

/// The branch checked out in `repo`, or `None` when HEAD is detached.
pub fn head_branch(repo: &Path) -> Option<String> {
    let out = run(repo, &["symbolic-ref", "--quiet", "HEAD"]).ok()?;
    out.trim().strip_prefix("refs/heads/").map(str::to_string)
}

/// The commit `rev` names, or `None` if it doesn't exist.
pub fn commit_of(repo: &Path, rev: &str) -> Option<String> {
    let rev = format!("{rev}^{{commit}}");
    run(repo, &["rev-parse", "--verify", "--quiet", &rev]).ok().map(|s| s.trim().to_string())
}

/// `name` as an unambiguous revision: the local branch when there is one, else anything
/// git can resolve (a tag, a commit, `origin/main`).
pub fn resolve_base(repo: &Path, name: &str) -> Option<String> {
    let local = format!("refs/heads/{name}");
    if commit_of(repo, &local).is_some() {
        return Some(local);
    }
    commit_of(repo, name).map(|_| name.to_string())
}

pub fn local_branches(repo: &Path) -> Result<Vec<String>, String> {
    let out = run(repo, &["for-each-ref", "--format=%(refname)", "refs/heads"])?;
    Ok(out.lines().filter_map(|l| l.trim().strip_prefix("refs/heads/")).map(str::to_string).collect())
}

/// Subjects of the commits on HEAD or `base` whose message contains `text`.
pub fn subjects_containing(repo: &Path, text: &str, base: &str) -> Result<Vec<String>, String> {
    let grep = format!("--grep={text}");
    let out = run(repo, &["log", "--format=%s", "--fixed-strings", &grep, "HEAD", base, "--"])?;
    Ok(out.lines().map(str::to_string).collect())
}

pub fn has_staged_changes(repo: &Path) -> Result<bool, String> {
    match exec_raw(repo, &["diff", "--cached", "--quiet"])? {
        (Some(0), ..) => Ok(false),
        (Some(1), ..) => Ok(true),
        (_, _, err) => Err(err.trim().to_string()),
    }
}

/// Whether every commit of `rev` is also on `of`.
pub fn is_ancestor(repo: &Path, rev: &str, of: &str) -> Result<bool, String> {
    match exec_raw(repo, &["merge-base", "--is-ancestor", rev, of])? {
        (Some(0), ..) => Ok(true),
        (Some(1), ..) => Ok(false),
        (_, _, err) => Err(err.trim().to_string()),
    }
}

/// The files that would conflict if `source` were merged into `target`, worked out without
/// touching any checkout. `None` when git can't tell (it needs git 2.38 or newer).
pub fn predict_conflicts(repo: &Path, target: &str, source: &str) -> Option<Vec<String>> {
    let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", target, source];
    match exec_raw(repo, &args).ok()? {
        (Some(0), ..) => Some(Vec::new()),
        // The merged tree's id comes first, then the conflicted files.
        (Some(1), out, _) => Some(out.split('\0').skip(1).filter(|f| !f.is_empty()).map(str::to_string).collect()),
        _ => None,
    }
}

pub fn rebase(repo: &Path, base: &str) -> Result<String, String> {
    run_op(repo, &["rebase", base]).map(|out| without_progress(&out)).map_err(|e| without_progress(&e))
}

/// Checks out an existing local branch, never creating one from a remote.
pub fn switch(repo: &Path, branch: &str) -> Result<String, String> {
    run_op(repo, &["switch", "--no-guess", branch])
}

/// Drops the "Rebasing (1/3)" progress that git overwrites with carriage returns.
fn without_progress(text: &str) -> String {
    let lines = text.lines().map(|l| l.rsplit('\r').next().unwrap_or(l).trim_end());
    lines.filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

/// Where a branch was last pushed to, and the commit it had there as far as we know.
#[derive(Clone, Debug, PartialEq)]
pub struct Upstream {
    pub remote: String,
    /// The branch's full name on the remote, `refs/heads/…`.
    pub remote_ref: String,
    pub commit: String,
    /// Short name for display, such as `origin/login`.
    pub label: String,
}

pub fn upstream_of(repo: &Path, branch: &str) -> Option<Upstream> {
    let format = "--format=%(upstream:remotename)%1f%(upstream:remoteref)%1f%(upstream)%1f%(upstream:short)";
    let out = run(repo, &["for-each-ref", format, &format!("refs/heads/{branch}")]).ok()?;
    let f: Vec<&str> = out.trim().split(FIELD).collect();
    let [remote, remote_ref, tracking, label] = f[..] else { return None };
    // "." is an upstream inside this repository, which nothing is pushed to.
    if remote.is_empty() || remote == "." || remote_ref.is_empty() {
        return None;
    }
    let commit = commit_of(repo, tracking)?;
    Some(Upstream { remote: remote.into(), remote_ref: remote_ref.into(), commit, label: label.into() })
}

/// The upstream a rewritten `branch` can safely replace, or `None` when a normal push will
/// do or a forced one could lose work. Safe means it has the same name as the branch, and
/// its commits were all on the branch here at some point, so none came from someone else.
pub fn replaceable_upstream(repo: &Path, branch: &str) -> Option<Upstream> {
    let up = upstream_of(repo, branch)?;
    let local = format!("refs/heads/{branch}");
    if up.remote_ref != local || is_ancestor(repo, &up.commit, &local).ok()? {
        return None;
    }
    let reflog = run(repo, &["log", "--walk-reflogs", "-n200", "--format=%H", &local, "--"]).ok()?;
    let mut seen: Vec<&str> = reflog.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    seen.sort_unstable();
    seen.dedup();
    let mut args = vec!["rev-list", "--count", &up.commit, "--not"];
    args.extend(&seen);
    let foreign = run(repo, &args).ok()?;
    (!seen.is_empty() && foreign.trim() == "0").then_some(up)
}

/// Replaces `up` with the local `branch`, unless the remote has moved on from the commit
/// recorded in `up`.
pub fn push_with_lease(repo: &Path, branch: &str, up: &Upstream) -> Result<String, String> {
    let lease = format!("--force-with-lease={}:{}", up.remote_ref, up.commit);
    let refspec = format!("refs/heads/{branch}:{}", up.remote_ref);
    run_op(repo, &["push", &lease, &up.remote, &refspec])
}

/// Deletes a linked worktree's folder and its registration. Git refuses if it has
/// uncommitted changes or is locked. `repo` must be another checkout of the repository.
pub fn worktree_remove(repo: &Path, path: &Path) -> Result<String, String> {
    run_op(repo, &[OsStr::new("worktree"), OsStr::new("remove"), path.as_os_str()])
}

/// Forgets worktrees whose folders are gone. Their branches are kept.
pub fn worktree_prune(repo: &Path) -> Result<String, String> {
    run_op(repo, &["worktree", "prune", "--verbose"])
}

/// Creates `branch` from `start_point` (or HEAD) and checks it out in a new working tree
/// at `dest`. Fails if the branch exists or `dest` is a non-empty folder. `--no-track`
/// keeps a branch cut from `origin/main` from adopting it as upstream, which would make
/// a plain `git push` refuse; without an upstream `push` publishes it as `origin/<branch>`.
pub fn worktree_add(repo: &Path, dest: &Path, branch: &str, start_point: Option<&str>) -> Result<String, String> {
    let mut args = vec![
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("--no-track"),
        OsStr::new("-b"),
        OsStr::new(branch),
        dest.as_os_str(),
    ];
    if let Some(start) = start_point {
        args.push(OsStr::new(start));
    }
    run_op(repo, &args)
}

/// One working tree of a repository, as `git worktree list` reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    /// Commit checked out; empty in a repository with no commits yet.
    pub head: String,
    /// Branch checked out, without `refs/heads/`; `None` when detached.
    pub branch: Option<String>,
    /// The repository's own working tree (always listed first).
    pub is_main: bool,
    pub locked: bool,
    /// Its folder is gone; `git worktree prune` would remove it.
    pub prunable: bool,
    /// A bare repository, listed as the main entry but without any files checked out.
    pub bare: bool,
}

/// Every working tree of `repo`, the main one first.
pub fn worktrees(repo: &Path) -> Result<Vec<Worktree>, String> {
    run(repo, &["worktree", "list", "--porcelain"]).map(|out| parse_worktrees(&out))
}

fn parse_worktrees(out: &str) -> Vec<Worktree> {
    let mut trees: Vec<Worktree> = Vec::new();
    for line in out.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        if key == "worktree" {
            #[cfg(windows)]
            let value = value.replace('/', "\\");
            trees.push(Worktree {
                path: PathBuf::from(value),
                head: String::new(),
                branch: None,
                is_main: trees.is_empty(),
                locked: false,
                prunable: false,
                bare: false,
            });
            continue;
        }
        let Some(t) = trees.last_mut() else { continue };
        match key {
            "HEAD" => t.head = value.to_string(),
            "branch" => t.branch = Some(value.strip_prefix("refs/heads/").unwrap_or(value).to_string()),
            "locked" => t.locked = true,
            "prunable" => t.prunable = true,
            "bare" => t.bare = true,
            _ => {}
        }
    }
    trees
}

/// Commits on `branch` that `base` lacks, and commits on `base` that `branch` lacks.
pub fn ahead_behind(repo: &Path, base: &str, branch: &str) -> Result<(u32, u32), String> {
    let range = format!("{base}...{branch}");
    let out = run(repo, &["rev-list", "--left-right", "--count", &range])?;
    let mut counts = out.split_whitespace().map(|n| n.parse::<u32>().unwrap_or(0));
    let behind = counts.next().unwrap_or(0);
    let ahead = counts.next().unwrap_or(0);
    Ok((ahead, behind))
}

pub fn fetch(repo: &Path) -> Result<String, String> {
    run_op(repo, &["fetch", "--all", "--prune"])
}

pub fn pull(repo: &Path) -> Result<String, String> {
    run_op(repo, &["pull", "--no-edit"])
}

pub fn push(repo: &Path) -> Result<String, String> {
    let has_upstream = run(repo, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]).is_ok();
    if has_upstream {
        run_op(repo, &["push"])
    } else {
        // First push of a local branch: publish it to origin and track it.
        run_op(repo, &["push", "-u", "origin", "HEAD"])
    }
}

pub fn stash_push(repo: &Path) -> Result<String, String> {
    run_op(repo, &["stash", "push", "--include-untracked"])
}

pub fn stash_apply(repo: &Path, name: &str, pop: bool) -> Result<String, String> {
    run_op(repo, &["stash", if pop { "pop" } else { "apply" }, name])
}

pub fn stash_drop(repo: &Path, name: &str) -> Result<String, String> {
    run_op(repo, &["stash", "drop", name])
}

/// Finds git working trees at `dir` and up to `depth` levels below it.
pub fn find_repos(dir: &Path, depth: usize) -> Vec<PathBuf> {
    if dir.join(".git").exists() {
        return vec![dir.to_path_buf()];
    }
    if depth == 0 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path())
        .filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
        .collect();
    subdirs.sort();
    subdirs.iter().flat_map(|d| find_repos(d, depth - 1)).collect()
}

fn to_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .lines()
        .take(MAX_TEXT_LINES)
        .map(|l| l.replace('\t', "    "))
        .collect();
    if text.lines().nth(MAX_TEXT_LINES).is_some() {
        lines.push(format!("… output truncated after {MAX_TEXT_LINES} lines"));
    }
    lines
}

/// Throwaway repositories for tests.
#[cfg(test)]
pub mod testing {
    use super::*;
    use std::fs;

    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agency-desktop-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An empty repository on `main` at `dir`.
    pub fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Test User"],
            &["config", "user.email", "test@example.com"],
            &["config", "commit.gpgsign", "false"],
            &["config", "core.autocrlf", "false"],
        ] {
            run(dir, args).unwrap();
        }
    }

    pub fn commit_file(repo: &Path, file: &str, text: &str, message: &str) {
        fs::write(repo.join(file), text).unwrap();
        stage(repo, &[file.to_string()]).unwrap();
        commit(repo, message, false).unwrap();
    }

    /// A repository named `name` in `ws` with one commit on `main`.
    pub fn seeded_repo(ws: &Path, name: &str) -> PathBuf {
        let repo = ws.join(name);
        init_repo(&repo);
        commit_file(&repo, "a.txt", "one\n", "first");
        repo
    }

    /// Gives `repo` a new bare remote called `origin` beside it, and returns its path.
    pub fn add_remote(repo: &Path) -> PathBuf {
        let bare = repo.with_extension("git");
        run(repo, &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()]).unwrap();
        run(repo, &["remote", "add", "origin", &bare.to_string_lossy()]).unwrap();
        bare
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use std::fs;

    fn scratch_repo(name: &str) -> PathBuf {
        let dir = temp_dir(name);
        init_repo(&dir);
        dir
    }

    #[test]
    fn end_to_end_operations() {
        let repo = scratch_repo("e2e");
        assert!(log(&repo, true, 50).unwrap().is_empty(), "unborn repo has empty log");

        fs::write(repo.join("a.txt"), "one\n").unwrap();
        fs::write(repo.join("b file.txt"), "two\n").unwrap();
        let st = status(&repo).unwrap();
        assert_eq!(st.branch, "main");
        assert_eq!(st.files.len(), 2);
        assert!(st.files.iter().all(|f| f.is_untracked()));

        stage(&repo, &["a.txt".into(), "b file.txt".into()]).unwrap();
        unstage(&repo, &["b file.txt".into()]).unwrap(); // unborn-branch fallback path
        stage(&repo, &["b file.txt".into()]).unwrap();
        assert_eq!(status(&repo).unwrap().staged_count(), 2);
        commit(&repo, "first commit", false).unwrap();

        create_branch(&repo, "feature/x").unwrap();
        fs::write(repo.join("a.txt"), "one\nchanged\n").unwrap();
        stage(&repo, &["a.txt".into()]).unwrap();
        commit(&repo, "feature work", false).unwrap();
        checkout(&repo, "main").unwrap();
        merge(&repo, "feature/x").unwrap();

        // Rename + unstaged modification + untracked file.
        run(&repo, &["mv", "b file.txt", "c file.txt"]).unwrap();
        fs::write(repo.join("a.txt"), "dirty\n").unwrap();
        fs::write(repo.join("new.txt"), "new\n").unwrap();
        let st = status(&repo).unwrap();
        let renamed = st.files.iter().find(|f| f.path == "c file.txt").expect("rename listed");
        assert_eq!(renamed.index, 'R');
        assert_eq!(renamed.orig_path.as_deref(), Some("b file.txt"));
        let a = st.files.iter().find(|f| f.path == "a.txt").unwrap();
        assert!(a.has_unstaged() && !a.has_staged());
        assert!(file_diff(&repo, "a.txt", false, false).iter().any(|l| l == "+dirty"));
        assert!(file_diff(&repo, "new.txt", false, true).iter().any(|l| l == "+new"));

        discard(&repo, a).unwrap();
        let untracked = st.files.iter().find(|f| f.path == "new.txt").unwrap();
        discard(&repo, untracked).unwrap();
        assert!(!repo.join("new.txt").exists());

        stash_push(&repo).unwrap();
        let stashes = stashes(&repo).unwrap();
        assert_eq!(stashes.len(), 1);
        stash_apply(&repo, &stashes[0].name, true).unwrap();
        assert!(stashes_is_empty(&repo));

        let lines = log(&repo, true, 50).unwrap();
        let commits: Vec<_> = lines.iter().filter_map(|l| l.commit.as_ref()).collect();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "feature work");
        assert!(commits[0].refs.contains("HEAD -> main"));
        assert!(lines.iter().all(|l| !l.graph.is_empty()));
        assert!(show(&repo, &commits[0].hash).unwrap().iter().any(|l| l.starts_with("commit ")));

        let br = branches(&repo).unwrap();
        assert!(br.iter().any(|b| b.name == "main" && b.is_head && !b.is_remote));
        assert!(br.iter().any(|b| b.name == "feature/x" && !b.is_head));
        assert!(merged_branches(&repo).unwrap().contains(&"feature/x".to_string()));
        delete_branch(&repo, "feature/x", false).unwrap();

        // Worktrees: a new branch per working tree, from HEAD or a named start point.
        let trees = std::env::temp_dir().join(format!("agency-desktop-test-e2e-trees-{}", std::process::id()));
        let _ = fs::remove_dir_all(&trees);
        let one = trees.join("one").join("e2e");
        fs::create_dir_all(one.parent().unwrap()).unwrap();
        worktree_add(&repo, &one, "wt/one", None).unwrap();
        assert!(one.join("a.txt").exists(), "worktree is checked out");
        assert!(branches(&repo).unwrap().iter().any(|b| b.name == "wt/one" && !b.is_remote));
        assert!(
            worktree_add(&repo, &trees.join("dup").join("e2e"), "wt/one", None).is_err(),
            "an existing branch is refused"
        );
        let two = trees.join("two").join("e2e");
        fs::create_dir_all(two.parent().unwrap()).unwrap();
        worktree_add(&repo, &two, "wt/two", Some("main")).unwrap();
        let st = status(&two).unwrap();
        assert_eq!(st.branch, "wt/two");
        assert!(st.upstream.is_none(), "a new worktree branch tracks nothing");
        assert_eq!(repo_root(&two).unwrap().file_name(), two.file_name());
        fs::write(two.join("a.txt"), "on two\n").unwrap();
        stage(&two, &["a.txt".into()]).unwrap();
        commit(&two, "work on two", false).unwrap();
        assert_eq!(ahead_behind(&repo, "main", "wt/two").unwrap(), (1, 0));
        assert_eq!(ahead_behind(&repo, "wt/two", "main").unwrap(), (0, 1));
        let listed = worktrees(&repo).unwrap();
        assert_eq!(listed.len(), 3);
        assert!(listed[0].is_main && listed[0].branch.as_deref() == Some("main"));
        assert_eq!(listed[0].path.file_name(), repo.file_name());
        assert!(listed.iter().any(|t| !t.is_main && t.branch.as_deref() == Some("wt/one")));
        assert!(listed.iter().any(|t| t.branch.as_deref() == Some("wt/two") && t.path.ends_with(two.strip_prefix(&trees).unwrap())));
        let _ = fs::remove_dir_all(&trees);

        assert_eq!(repo_root(&repo).unwrap().file_name(), repo.file_name());
        assert_eq!(find_repos(repo.parent().unwrap(), 1).iter().filter(|p| **p == repo).count(), 1);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn worktree_list_is_parsed() {
        let out = "worktree D:/ws/shop\nHEAD 1111\nbranch refs/heads/main\n\n\
                   worktree D:/ws/z-work-trees/login/shop\nHEAD 2222\nbranch refs/heads/feature/login\nlocked\n\n\
                   worktree D:/ws/z-work-trees/old/shop\nHEAD 3333\ndetached\nprunable gitdir file points to non-existent location\n";
        let trees = parse_worktrees(out);
        assert_eq!(trees.len(), 3);
        assert!(trees[0].is_main && !trees[1].is_main && !trees[2].is_main);
        assert_eq!(trees[0].branch.as_deref(), Some("main"));
        assert_eq!(trees[1].branch.as_deref(), Some("feature/login"));
        assert!(trees[1].locked && !trees[1].prunable);
        assert_eq!((trees[2].branch.as_deref(), trees[2].head.as_str()), (None, "3333"));
        assert!(trees[2].prunable && !trees[2].locked);
        assert!(trees[1].path.ends_with(Path::new("login").join("shop")));
        assert!(parse_worktrees("").is_empty());
    }

    #[test]
    fn unfinished_operations_are_found_continued_and_aborted() {
        let ws = temp_dir("unfinished");
        let repo = seeded_repo(&ws, "shop");
        let tree = ws.join("trees").join("shop");
        fs::create_dir_all(tree.parent().unwrap()).unwrap();
        worktree_add(&repo, &tree, "feat/x", None).unwrap();
        commit_file(&tree, "a.txt", "theirs\n", "on x");
        commit_file(&repo, "a.txt", "ours\n", "on main");

        assert_eq!(status(&repo).unwrap().main_checkout, None);
        let st = status(&tree).unwrap();
        assert_eq!(st.main_checkout.as_deref(), Some(repo.as_path()));
        assert!(st.unfinished.is_none());

        // Rebase: HEAD is detached, but the branch is still known.
        assert_eq!(predict_conflicts(&repo, "main", "feat/x").unwrap(), ["a.txt"]);
        rebase(&tree, "main").unwrap_err();
        let st = status(&tree).unwrap();
        assert_eq!(st.unfinished, Some(Unfinished { kind: OpKind::Rebase, branch: Some("feat/x".into()) }));
        assert_eq!((st.working_on(), st.conflict_count()), ("feat/x", 1));
        assert!(status(&repo).unwrap().unfinished.is_none(), "the main checkout is not affected");
        abort_op(&tree, OpKind::Rebase).unwrap();
        assert_eq!(status(&tree).unwrap().branch, "feat/x");

        // Continue keeps the prepared message even if an editor that never returns is configured.
        run(&repo, &["config", "core.editor", "false"]).unwrap();
        rebase(&tree, "main").unwrap_err();
        assert!(continue_op(&tree, OpKind::Rebase).is_err(), "conflicts are still there");
        fs::write(tree.join("a.txt"), "both\n").unwrap();
        stage(&tree, &["a.txt".into()]).unwrap();
        continue_op(&tree, OpKind::Rebase).unwrap();
        let st = status(&tree).unwrap();
        assert!(st.unfinished.is_none() && st.branch == "feat/x");
        assert!(is_ancestor(&tree, "main", "feat/x").unwrap());
        assert_eq!(predict_conflicts(&repo, "main", "feat/x").unwrap(), Vec::<String>::new());

        // Merge, in the main checkout.
        commit_file(&repo, "a.txt", "ours again\n", "more on main");
        merge(&repo, "feat/x").unwrap_err();
        assert_eq!(status(&repo).unwrap().unfinished, Some(Unfinished { kind: OpKind::Merge, branch: None }));
        fs::write(repo.join("a.txt"), "merged\n").unwrap();
        stage(&repo, &["a.txt".into()]).unwrap();
        continue_op(&repo, OpKind::Merge).unwrap();
        assert!(status(&repo).unwrap().unfinished.is_none());
        assert!(is_ancestor(&repo, "feat/x", "main").unwrap());
        assert!(continue_op(&repo, OpKind::Other).is_err());
        let _ = fs::remove_dir_all(&ws);
    }

    /// Resolving a conflict to what the base already has leaves the commit empty.
    #[test]
    fn a_rebase_continues_past_a_commit_that_became_empty() {
        let ws = temp_dir("empty-commit");
        let repo = seeded_repo(&ws, "shop");
        create_branch(&repo, "x").unwrap();
        commit_file(&repo, "a.txt", "x\n", "on x");
        checkout(&repo, "main").unwrap();
        commit_file(&repo, "a.txt", "main\n", "on main");
        checkout(&repo, "x").unwrap();
        rebase(&repo, "main").unwrap_err();
        fs::write(repo.join("a.txt"), "main\n").unwrap();
        stage(&repo, &["a.txt".into()]).unwrap();
        continue_op(&repo, OpKind::Rebase).unwrap();
        assert_eq!(commit_of(&repo, "x"), commit_of(&repo, "main"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn a_rebased_branch_replaces_only_its_own_upstream() {
        let ws = temp_dir("lease");
        let repo = seeded_repo(&ws, "shop");
        let bare = add_remote(&repo);
        push(&repo).unwrap();
        create_branch(&repo, "x").unwrap();
        commit_file(&repo, "x.txt", "x\n", "on x");
        assert!(replaceable_upstream(&repo, "x").is_none(), "never pushed");
        push(&repo).unwrap();
        assert!(replaceable_upstream(&repo, "x").is_none(), "nothing to replace");
        checkout(&repo, "main").unwrap();
        commit_file(&repo, "m.txt", "m\n", "on main");
        checkout(&repo, "x").unwrap();
        rebase(&repo, "main").unwrap();
        let up = replaceable_upstream(&repo, "x").expect("rewritten since the push");
        assert_eq!((up.label.as_str(), up.remote_ref.as_str()), ("origin/x", "refs/heads/x"));
        push(&repo).unwrap_err();
        push_with_lease(&repo, "x", &up).unwrap();
        assert_eq!(commit_of(&bare, "x"), commit_of(&repo, "x"));
        assert!(replaceable_upstream(&repo, "x").is_none());

        // Someone else pushes to x; we rewrite it without having their commit.
        let other = ws.join("other");
        run(&ws, &["clone", "-q", "-b", "x", &bare.to_string_lossy(), &other.to_string_lossy()]).unwrap();
        for (k, v) in [("user.name", "Other"), ("user.email", "other@example.com"), ("commit.gpgsign", "false")] {
            run(&other, &["config", k, v]).unwrap();
        }
        run(&repo, &["commit", "-q", "--amend", "-m", "on x, reworded"]).unwrap();
        let stale = replaceable_upstream(&repo, "x").expect("their commit is not known here yet");
        commit_file(&other, "o.txt", "o\n", "theirs");
        push(&other).unwrap();
        push_with_lease(&repo, "x", &stale).unwrap_err();
        fetch(&repo).unwrap();
        assert!(replaceable_upstream(&repo, "x").is_none(), "it would lose their commit");
        push_with_lease(&repo, "x", &stale).expect_err("fetching does not refresh an old lease");

        // An upstream with another name, such as the branch it was cut from, is never replaced.
        run(&repo, &["branch", "-q", "--set-upstream-to=origin/main", "x"]).unwrap();
        assert!(replaceable_upstream(&repo, "x").is_none());
        let _ = fs::remove_dir_all(&ws);
    }

    fn stashes_is_empty(repo: &Path) -> bool {
        stashes(repo).unwrap().is_empty()
    }
}
