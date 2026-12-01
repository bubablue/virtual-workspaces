use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct Home {
    root: PathBuf,
}

pub fn default_home(explicit: Option<PathBuf>) -> Result<PathBuf> {
    Ok(match explicit {
        Some(path) => path,
        None => match env::var_os("VWS_HOME").filter(|value| !value.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => PathBuf::from(env::var_os("HOME").ok_or_else(|| Error::Invalid("HOME is not set; pass --home".into()))?).join(".vws"),
        },
    })
}

pub const SOCKET_NAME: &str = "vws.sock";
pub(crate) const TEMPLATES: &str = "templates.noindex";
const BACKUP_EXCLUSION_TIMEOUT: Duration = Duration::from_secs(2);

impl Home {
    pub fn resolve(explicit: Option<PathBuf>) -> Result<Self> {
        let root = default_home(explicit)?;
        fs::create_dir_all(&root).map_err(Error::io(format!("creating {}", root.display())))?;
        let root = root.canonicalize().map_err(Error::io(format!("resolving {}", root.display())))?;
        let home = Self { root };
        let mut fresh = Vec::new();
        for directory in [home.locks(), home.templates(), home.trash()] {
            if !directory.exists() && directory != home.locks() {
                fresh.push(directory.clone());
            }
            fs::create_dir_all(&directory).map_err(Error::io(format!("creating {}", directory.display())))?;
        }
        exclude_from_backups(&fresh);
        Ok(home)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state_db(&self) -> PathBuf {
        self.root.join("state.db")
    }

    pub fn locks(&self) -> PathBuf {
        self.root.join("locks")
    }

    pub fn repo_lock(&self, repo_id: &str) -> PathBuf {
        self.locks().join(format!("{repo_id}.git.lock"))
    }

    pub fn template_lock(&self, repo_id: &str) -> PathBuf {
        self.locks().join(format!("{repo_id}.template.lock"))
    }

    pub fn templates(&self) -> PathBuf {
        self.root.join(TEMPLATES)
    }

    pub fn trash(&self) -> PathBuf {
        self.root.join("trash.noindex")
    }
}

fn exclude_from_backups(directories: &[PathBuf]) {
    if directories.is_empty() || !cfg!(target_os = "macos") || !Path::new("/usr/bin/tmutil").exists() {
        return;
    }
    let mut command = Command::new("/usr/bin/tmutil");
    command.arg("addexclusion").args(directories);
    let _ = vws_git::process::run(command, None, BACKUP_EXCLUSION_TIMEOUT);
}
