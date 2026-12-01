use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoRecord {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub common_dir: PathBuf,
    pub object_format: String,
    pub base: String,
    pub added_at: u64,
    #[serde(default)]
    pub manages_maintenance: bool,
    #[serde(default)]
    pub gc_auto_before: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoConfig {
    pub content: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ConfigSource {
    Local,
    Committed,
    None,
}

impl ConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Committed => "committed",
            Self::None => "none",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::Local, Self::Committed, Self::None].into_iter().find(|source| source.as_str() == text)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FixupKind {
    Symlink,
    Text,
    Binary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fixup {
    pub kind: FixupKind,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fingerprint {
    pub definition: String,
    pub inputs: String,
    pub tools: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TemplateStepStatus {
    Ran,
    Reused,
    Skipped,
}

impl TemplateStepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ran => "ran",
            Self::Reused => "reused",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::Ran, Self::Reused, Self::Skipped].into_iter().find(|status| status.as_str() == text)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TemplateStep {
    pub name: String,
    pub status: TemplateStepStatus,
    pub ms: u64,
    #[serde(skip)]
    pub fingerprint: Fingerprint,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TemplateRecord {
    pub id: String,
    pub repo_id: String,
    pub base: String,
    pub base_ref: String,
    pub commit: String,
    pub directory: PathBuf,
    pub tree: PathBuf,
    pub index: PathBuf,
    pub config_source: ConfigSource,
    pub setup: Vec<TemplateStep>,
    pub outputs: Vec<String>,
    pub fixups: Vec<Fixup>,
    pub binary_fixups: usize,
    pub entries: usize,
    pub built_at: u64,
    pub build_ms: u64,
    pub current: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Reused,
    Rerun,
    Stale,
    Skipped,
}

impl fmt::Display for StepStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Reused => "reused",
            Self::Rerun => "rerun",
            Self::Stale => "stale",
            Self::Skipped => "skipped",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceStep {
    pub name: String,
    pub status: StepStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub repo_id: String,
    pub template_id: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub from: String,
    pub commit: String,
    pub created_at: u64,
    pub setup: Vec<WorkspaceStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Operation {
    pub id: i64,
    pub kind: String,
    pub subject_id: String,
    pub step: Option<String>,
    pub status: String,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub repos: Vec<RepoRecord>,
    pub templates: Vec<TemplateRecord>,
    pub workspaces: Vec<WorkspaceRecord>,
}

impl State {
    pub fn current_template(&self, repo_id: &str, base: &str) -> Option<&TemplateRecord> {
        self.templates.iter().filter(|t| t.repo_id == repo_id && t.base == base && t.current).max_by_key(|t| t.built_at)
    }
}
