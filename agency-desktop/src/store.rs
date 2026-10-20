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
}

impl Project {
    pub fn new(name: String) -> Self {
        Self { id: new_id(), name, repos: Vec::new(), worktree_root: None }
    }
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

    pub fn file() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("agency-desktop").join("workspace.json"))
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
        }
    }

    pub fn set_repo_in_project(&mut self, project: usize, path: &Path, member: bool) {
        let Some(p) = self.projects.get_mut(project) else { return };
        let present = p.repos.iter().any(|r| r == path);
        if member && !present {
            p.repos.push(path.to_path_buf());
        } else if !member && present {
            p.repos.retain(|r| r != path);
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
    }

    #[test]
    fn missing_file_is_empty_and_corrupt_file_is_an_error() {
        let file = temp_file("workspace.json");
        assert!(Store::load_from(&file).unwrap().projects.is_empty());
        fs::write(&file, "{ not json").unwrap();
        assert!(Store::load_from(&file).is_err());
    }
}
