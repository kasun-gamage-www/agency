//! Persistent workspace: the repository library and the projects that group them.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Project {
    /// Stable identifier that survives renames and reordering; data outside this file
    /// (such as the project's board) is keyed by it. Empty only in files written before
    /// ids existed, and filled in by `Store::load`.
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub repos: Vec<PathBuf>,
    /// Where this project's worktrees go, overriding `Store::worktree_root`. A relative
    /// location is resolved against each repository's parent folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_root: Option<String>,
    /// The branch this project's work is based on: worktrees are synced onto it and merged
    /// into it. `None` follows `source_project`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_branch: Option<String>,
    /// For a project made by New worktree, the id of the project it was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_project: Option<String>,
    /// Repositories that belong in every new worktree of this project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always_repos: Vec<PathBuf>,
}

impl Project {
    pub fn new(name: String) -> Self {
        Self {
            id: new_id(),
            name,
            repos: Vec::new(),
            worktree_root: None,
            working_branch: None,
            source_project: None,
            always_repos: Vec::new(),
        }
    }
}

/// Where the app keeps its files. `AGENCY_DESKTOP_DATA` overrides it, to try the app out
/// without touching the real workspace.
pub fn data_dir() -> Option<PathBuf> {
    match data_dir_override() {
        Some(dir) => Some(dir),
        None => dirs::config_dir().map(|d| d.join("agency-desktop")),
    }
}

pub fn data_dir_override() -> Option<PathBuf> {
    std::env::var_os("AGENCY_DESKTOP_DATA").filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Store {
    /// Every repository known to the app, whether or not it belongs to a project.
    #[serde(default)]
    pub repos: Vec<PathBuf>,
    #[serde(default)]
    pub projects: Vec<Project>,
    /// Default worktree location for every project; `None` means `worktree::DEFAULT_LOCATION`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_root: Option<String>,
}

impl Store {
    /// The worktree location in effect for `project` (or for a repository outside any
    /// project when `None`): the project's override, then the workspace default.
    pub fn worktree_root_for(&self, project: Option<usize>) -> String {
        project
            .and_then(|i| self.projects.get(i))
            .and_then(|p| p.worktree_root.clone())
            .or_else(|| self.worktree_root.clone())
            .unwrap_or_else(|| crate::worktree::DEFAULT_LOCATION.to_string())
    }

    /// The working branch of a project: its own, or that of the project it was made from, so
    /// existing worktrees follow when the source project moves to a new branch.
    pub fn working_branch_for(&self, project: Option<usize>) -> Option<String> {
        self.projects[self.working_branch_owner(project?)?].working_branch.clone()
    }

    /// The project whose setting `working_branch_for` reads: the source project, unless this
    /// one has its own.
    pub fn working_branch_owner(&self, project: usize) -> Option<usize> {
        let p = self.projects.get(project)?;
        let source = p.source_project.as_ref().filter(|_| p.working_branch.is_none());
        source.and_then(|id| self.projects.iter().position(|s| s.id == *id)).or(Some(project))
    }

    /// The project a repository belongs to; for a linked worktree in no project, the one
    /// that has the repository's own checkout.
    pub fn project_of(&self, repo: &Path, main_checkout: Option<&Path>) -> Option<usize> {
        let having = |path: &Path| self.projects.iter().position(|p| p.repos.iter().any(|r| r == path));
        having(repo).or_else(|| having(main_checkout?))
    }

    /// Removes a project. Projects made from it keep the working branch they followed.
    pub fn remove_project(&mut self, i: usize) -> Project {
        let gone = self.projects.remove(i);
        for p in self.projects.iter_mut().filter(|p| p.source_project.as_ref() == Some(&gone.id)) {
            p.source_project = None;
            if p.working_branch.is_none() {
                p.working_branch = gone.working_branch.clone();
            }
        }
        gone
    }

    pub fn file() -> Option<PathBuf> {
        data_dir().map(|d| d.join("workspace.json"))
    }

    /// Loads the workspace, returning a message for the user when the file existed but
    /// could not be used. An unreadable file is copied aside before falling back to an
    /// empty workspace, so the next save cannot destroy it.
    pub fn load() -> (Self, Option<String>) {
        let Some(file) = Self::file() else { return (Self::default(), None) };
        let mut store = match Self::load_from(&file) {
            Ok(store) => store,
            Err(e) => {
                let backup = file.with_extension(format!("json.corrupt-{}", unix_now()));
                let kept = match fs::copy(&file, &backup) {
                    Ok(_) => format!("A copy was kept at {}.", backup.display()),
                    Err(c) => format!("It could not be backed up ({c}); it will be overwritten on the next change."),
                };
                return (
                    Self::default(),
                    Some(format!("Could not read the workspace file {}:\n{e}\n\n{kept}", file.display())),
                );
            }
        };
        if store.assign_missing_ids() {
            if let Err(e) = store.save() {
                return (store, Some(format!("Could not save workspace: {e}")));
            }
        }
        (store, None)
    }

    /// A missing file is an empty workspace, not an error.
    fn load_from(file: &Path) -> Result<Self, String> {
        match fs::read_to_string(file) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Gives every project an id. Returns true if any were missing.
    fn assign_missing_ids(&mut self) -> bool {
        let mut changed = false;
        for p in self.projects.iter_mut().filter(|p| p.id.is_empty()) {
            p.id = new_id();
            changed = true;
        }
        changed
    }

    pub fn save(&self) -> Result<(), String> {
        let file = Self::file().ok_or_else(|| "no config directory available".to_string())?;
        self.save_to(&file)
    }

    /// Writes to a temporary file and renames it over the target, so a crash mid-write
    /// leaves the previous workspace intact.
    fn save_to(&self, file: &Path) -> Result<(), String> {
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = file.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|e| e.to_string())?;
        fs::rename(&tmp, file).map_err(|e| e.to_string())
    }

    /// Returns true if the repo was not already in the library.
    pub fn add_repo(&mut self, path: PathBuf) -> bool {
        if self.repos.contains(&path) {
            false
        } else {
            self.repos.push(path);
            true
        }
    }

    pub fn remove_repo(&mut self, path: &Path) {
        self.repos.retain(|r| r != path);
        for p in &mut self.projects {
            p.repos.retain(|r| r != path);
            p.always_repos.retain(|r| r != path);
        }
    }

    pub fn set_repo_in_project(&mut self, project: usize, path: &Path, member: bool) {
        let Some(p) = self.projects.get_mut(project) else { return };
        let present = p.repos.iter().any(|r| r == path);
        if member && !present {
            p.repos.push(path.to_path_buf());
        } else if !member && present {
            p.repos.retain(|r| r != path);
            p.always_repos.retain(|r| r != path);
        }
    }

    /// Marks whether `path` belongs in every new worktree of the project.
    pub fn set_always(&mut self, project: usize, path: &Path, always: bool) {
        let Some(p) = self.projects.get_mut(project) else { return };
        p.always_repos.retain(|r| r != path);
        if always {
            p.always_repos.push(path.to_path_buf());
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agency-store-test-{}", new_id()));
        fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn legacy_projects_get_ids() {
        let file = temp_file("workspace.json");
        fs::write(&file, r#"{"repos":[],"projects":[{"name":"A"},{"name":"B","repos":[]}]}"#).unwrap();
        let mut store = Store::load_from(&file).unwrap();
        assert!(store.assign_missing_ids());
        assert!(store.projects.iter().all(|p| !p.id.is_empty()));
        assert_ne!(store.projects[0].id, store.projects[1].id);
        assert!(!store.assign_missing_ids());
    }

    #[test]
    fn save_round_trips_and_leaves_no_temp_file() {
        let file = temp_file("workspace.json");
        let mut store = Store::default();
        store.projects.push(Project::new("Demo".into()));
        store.save_to(&file).unwrap();
        store.save_to(&file).unwrap();
        let loaded = Store::load_from(&file).unwrap();
        assert_eq!(loaded.projects[0].id, store.projects[0].id);
        assert!(!file.with_extension("json.tmp").exists());
    }

    #[test]
    fn worktree_root_round_trips_and_falls_back() {
        let file = temp_file("workspace.json");
        let mut store = Store::default();
        store.projects.push(Project::new("Plain".into()));
        store.projects.push(Project::new("Custom".into()));
        assert_eq!(store.worktree_root_for(Some(0)), crate::worktree::DEFAULT_LOCATION);
        assert_eq!(store.worktree_root_for(None), crate::worktree::DEFAULT_LOCATION);

        store.worktree_root = Some("trees".into());
        store.projects[1].worktree_root = Some(r"D:\wt".into());
        store.save_to(&file).unwrap();
        let loaded = Store::load_from(&file).unwrap();
        assert_eq!(loaded.worktree_root_for(None), "trees");
        assert_eq!(loaded.worktree_root_for(Some(0)), "trees");
        assert_eq!(loaded.worktree_root_for(Some(1)), r"D:\wt");
        assert_eq!(loaded.worktree_root_for(Some(7)), "trees", "unknown project uses the default");

        // Files written before the fields existed still load, and `None` is not written out.
        let json = fs::read_to_string(&file).unwrap();
        assert!(!json.contains(r#""worktree_root": null"#));
        fs::write(&file, r#"{"repos":[],"projects":[{"id":"a","name":"A","repos":[]}]}"#).unwrap();
        let legacy = Store::load_from(&file).unwrap();
        assert!(legacy.worktree_root.is_none() && legacy.projects[0].worktree_root.is_none());
        assert!(legacy.projects[0].working_branch.is_none() && legacy.projects[0].always_repos.is_empty());
    }

    #[test]
    fn working_branch_follows_the_source_project() {
        let mut store = Store::default();
        for name in ["Shop", "Shop – login", "Shop – other", "Unrelated"] {
            store.projects.push(Project::new(name.into()));
        }
        let shop = store.projects[0].id.clone();
        store.projects[1].source_project = Some(shop.clone());
        store.projects[2].source_project = Some(shop);
        assert_eq!(store.working_branch_for(Some(1)), None);
        store.projects[0].working_branch = Some("v1".into());
        store.projects[2].working_branch = Some("own".into());
        let branch = |s: &Store, i| s.working_branch_for(Some(i));
        assert_eq!(branch(&store, 1).as_deref(), Some("v1"));
        assert_eq!(branch(&store, 2).as_deref(), Some("own"));
        assert_eq!((branch(&store, 3), store.working_branch_for(None)), (None, None));
        assert_eq!([0, 1, 2, 3, 9].map(|i| store.working_branch_owner(i)), [Some(0), Some(0), Some(2), Some(3), None]);
        store.projects[0].working_branch = Some("v2".into());
        assert_eq!(branch(&store, 1).as_deref(), Some("v2"), "followed, not copied");

        let file = temp_file("workspace.json");
        store.save_to(&file).unwrap();
        assert_eq!(branch(&Store::load_from(&file).unwrap(), 1).as_deref(), Some("v2"));

        assert_eq!(store.remove_project(0).name, "Shop");
        assert_eq!(branch(&store, 0).as_deref(), Some("v2"), "kept once the source is gone");
        assert_eq!(branch(&store, 1).as_deref(), Some("own"));
        assert_eq!(branch(&store, 2), None);
    }

    #[test]
    fn always_repos_leave_with_the_repository() {
        let (a, b) = (PathBuf::from("ws/a"), PathBuf::from("ws/b"));
        let mut store = Store::default();
        store.projects.push(Project::new("Shop".into()));
        for r in [&a, &b] {
            store.add_repo(r.clone());
            store.set_repo_in_project(0, r, true);
            store.set_always(0, r, true);
            store.set_always(0, r, true);
        }
        assert_eq!(store.projects[0].always_repos, [a.clone(), b.clone()]);
        store.set_always(0, &a, false);
        store.set_repo_in_project(0, &b, false);
        assert!(store.projects[0].always_repos.is_empty());

        let tree = PathBuf::from("ws/trees/x/a");
        assert_eq!(store.project_of(&a, None), Some(0));
        assert_eq!(store.project_of(&tree, Some(&a)), Some(0));
        assert_eq!(store.project_of(&tree, None), None);
    }

    #[test]
    fn missing_file_is_empty_and_corrupt_file_is_an_error() {
        let file = temp_file("workspace.json");
        assert!(Store::load_from(&file).unwrap().projects.is_empty());
        fs::write(&file, "{ not json").unwrap();
        assert!(Store::load_from(&file).is_err());
    }
}
