use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use vws_git::Git;
use vws_store::ConfigSource;

use crate::{Error, Result};

pub const CONFIG_FILE: &str = ".vws.toml";
pub const CONFIG_VERSION: u32 = 1;
const DEFAULT_TIMEOUT_SECS: u64 = 30 * 60;
pub const DEFAULT_MAX_TEXT_BYTES: u64 = 512 * 1024;

fn default_max_text_bytes() -> u64 {
    DEFAULT_MAX_TEXT_BYTES
}

fn current_version() -> u32 {
    CONFIG_VERSION
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "current_version")]
    pub version: u32,
    #[serde(default)]
    pub setup: Vec<Step>,
    #[serde(default)]
    pub outputs: Outputs,
    #[serde(default)]
    pub copy_from_checkout: CopyFromCheckout,
    #[serde(default)]
    pub fixups: Fixups,
    #[serde(default)]
    pub caches: Caches,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            setup: Vec::new(),
            outputs: Outputs::default(),
            copy_from_checkout: CopyFromCheckout::default(),
            fixups: Fixups::default(),
            caches: Caches::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixups {
    #[serde(default = "default_max_text_bytes")]
    pub max_text_bytes: u64,
}

impl Default for Fixups {
    fn default() -> Self {
        Self { max_text_bytes: DEFAULT_MAX_TEXT_BYTES }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: String,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<String>>,
    #[serde(default)]
    pub fingerprint: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub on_change: OnChange,
    #[serde(default)]
    pub rerun: Rerun,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rerun {
    #[default]
    OnChange,
    Always,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnChange {
    #[default]
    Rerun,
    Stale,
    Fail,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outputs {
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyFromCheckout {
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caches {
    #[serde(default)]
    pub paths: Vec<String>,
}

impl Config {
    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        let config: Config = toml::from_str(text).map_err(|error| Error::Invalid(format!("{origin} is not a valid vws config: {}", error.to_string().trim_end())))?;
        config.validate().map_err(|problem| Error::Invalid(format!("{origin}: {problem}")))?;
        Ok(config)
    }

    fn validate(&self) -> std::result::Result<(), String> {
        if self.version != CONFIG_VERSION {
            return Err(format!("config version {} is not supported; this vws reads version {CONFIG_VERSION}", self.version));
        }
        let mut names = HashSet::new();
        for step in &self.setup {
            let name = &step.name;
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
                return Err(format!("setup step name {name:?} must be letters, digits, '.', '_' or '-'"));
            }
            if !names.insert(name) {
                return Err(format!("setup step {name} is defined twice"));
            }
            if step.run.trim().is_empty() {
                return Err(format!("setup step {name} has an empty run command"));
            }
            for pattern in step.inputs.iter().flatten() {
                relative(pattern).map_err(|why| format!("setup step {name} input {pattern:?} {why}"))?;
            }
            if step.fingerprint.iter().any(|command| command.trim().is_empty()) {
                return Err(format!("setup step {name} has an empty fingerprint command"));
            }
            for (key, value) in &step.env {
                if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
                    return Err(format!("setup step {name} has an invalid environment variable {key:?}"));
                }
                if key.starts_with("VWS_") {
                    return Err(format!("setup step {name} sets {key}; variables starting with VWS_ are set by vws"));
                }
            }
            if step.timeout_secs == 0 {
                return Err(format!("setup step {name} has a zero timeout"));
            }
            if step.rerun == Rerun::Always && step.on_change != OnChange::Rerun {
                return Err(format!("setup step {name} sets rerun = \"always\", so on_change never applies; remove on_change"));
            }
        }
        for pattern in self.outputs.include.iter().chain(&self.outputs.exclude) {
            if pattern.trim().is_empty() || pattern.contains(['\0', '\n']) {
                return Err(format!("output pattern {pattern:?} is empty or has a control character"));
            }
        }
        if self.fixups.max_text_bytes == 0 {
            return Err("fixups.max_text_bytes must be greater than zero".into());
        }
        for path in &self.copy_from_checkout.paths {
            relative(path).map_err(|why| format!("copy_from_checkout path {path:?} {why}"))?;
            if Path::new(path).components().next().is_some_and(|first| first.as_os_str() == ".git") {
                return Err(format!("copy_from_checkout path {path:?} is inside .git"));
            }
        }
        for (position, path) in self.caches.paths.iter().enumerate() {
            relative(path).map_err(|why| format!("cache path {path:?} {why}"))?;
            if Path::new(path).components().next().is_some_and(|first| first.as_os_str() == ".git") {
                return Err(format!("cache path {path:?} is inside .git"));
            }
            if path.contains(['*', '?', '[']) {
                return Err(format!("cache path {path:?} must be a plain path, not a glob"));
            }
            let nested = self.caches.paths[..position].iter().find(|other| Path::new(path).starts_with(other.as_str()) || Path::new(other.as_str()).starts_with(path));
            if let Some(other) = nested {
                return Err(format!("cache paths {other:?} and {path:?} overlap; list only one of them"));
            }
        }
        Ok(())
    }
}

fn relative(path: &str) -> std::result::Result<(), &'static str> {
    if path.is_empty() || path.contains(['\0', '\n']) {
        return Err("is empty or has a control character");
    }
    if path.starts_with(':') {
        return Err("starts with ':'; write a plain path or glob");
    }
    let parsed = Path::new(path);
    if parsed.is_absolute() {
        return Err("must be relative to the repository root");
    }
    if parsed.components().any(|component| matches!(component, Component::ParentDir | Component::CurDir)) {
        return Err("must not contain '.' or '..' segments");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct Effective {
    pub source: ConfigSource,
    pub config: Config,
    pub text: String,
}

pub(crate) fn effective(git: &Git, commit: &str, local: Option<&str>) -> Result<Effective> {
    if let Some(text) = local {
        return Ok(Effective { source: ConfigSource::Local, config: Config::parse(text, "the local config")?, text: text.to_string() });
    }
    let spec = format!("{commit}:{CONFIG_FILE}");
    let (captured, _) = git.capture(["cat-file", "blob", &spec], None)?;
    if !captured.success() {
        if git.succeeds(["rev-parse", "--verify", "--quiet", &spec])? {
            return Err(Error::Invalid(format!("{CONFIG_FILE} at {} is not a regular file", short(commit))));
        }
        return Ok(Effective { source: ConfigSource::None, config: Config::default(), text: String::new() });
    }
    let text = String::from_utf8(captured.stdout).map_err(|_| Error::Invalid(format!("{CONFIG_FILE} at {} is not UTF-8", short(commit))))?;
    let config = Config::parse(&text, &format!("{CONFIG_FILE} at {}", short(commit)))?;
    Ok(Effective { source: ConfigSource::Committed, config, text })
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(10)]
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
version = 1

[[setup]]
name = "alpha"
run = "make deps"
inputs = ["alpha.lock", "patches"]
fingerprint = ["tool --version"]
env = { MODE = "1" }
on_change = "stale"
timeout_secs = 60

[[setup]]
name = "beta"
run = '''
set -e
make more
'''

[outputs]
exclude = [".cache/"]

[copy_from_checkout]
paths = [".env.local"]

[fixups]
max_text_bytes = 2048

[caches]
paths = [".cache/build", "tool/cache"]
"#;

    fn problem(text: &str) -> String {
        match Config::parse(text, "test") {
            Err(Error::Invalid(message)) => message,
            other => panic!("expected an invalid config, got {other:?}"),
        }
    }

    #[test]
    fn a_full_config_parses_with_defaults_filled_in() {
        let config = Config::parse(SAMPLE, "test").unwrap();
        assert_eq!(config.setup.len(), 2);
        let alpha = &config.setup[0];
        assert_eq!(alpha.inputs.as_deref(), Some(&["alpha.lock".to_string(), "patches".to_string()][..]));
        assert_eq!((alpha.on_change, alpha.timeout_secs, alpha.env["MODE"].as_str()), (OnChange::Stale, 60, "1"));
        let beta = &config.setup[1];
        assert_eq!((beta.inputs.as_ref(), beta.on_change, beta.timeout_secs), (None, OnChange::Rerun, DEFAULT_TIMEOUT_SECS));
        assert_eq!(beta.run, "set -e\nmake more\n");
        assert_eq!(config.outputs.exclude, [".cache/"]);
        assert_eq!(config.copy_from_checkout.paths, [".env.local"]);
        assert_eq!((config.fixups.max_text_bytes, alpha.rerun), (2048, Rerun::OnChange));
        assert_eq!(config.caches.paths, [".cache/build", "tool/cache"]);
        let always = Config::parse("[[setup]]\nname = \"a\"\nrun = \"x\"\nrerun = \"always\"\n", "test").unwrap();
        assert_eq!((always.setup[0].rerun, always.fixups.max_text_bytes), (Rerun::Always, DEFAULT_MAX_TEXT_BYTES));
        assert_eq!(Config::parse("", "test").unwrap(), Config::default());
    }

    #[test]
    fn mistakes_are_reported_with_their_origin() {
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\nimputs = []\n").contains("imputs"));
        assert!(problem("version = 2\n").contains("version 2"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\n[[setup]]\nname = \"a\"\nrun = \"y\"\n").contains("defined twice"));
        assert!(problem("[[setup]]\nname = \"a b\"\nrun = \"x\"\n").contains("letters"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \" \"\n").contains("empty run"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\non_change = \"later\"\n").contains("later"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\nenv = { VWS_STEP = \"no\" }\n").contains("VWS_STEP"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\ninputs = [\"../up\"]\n").contains("'..'"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\ninputs = [\":(exclude)x\"]\n").contains("':'"));
        assert!(problem("[copy_from_checkout]\npaths = [\"/etc/passwd\"]\n").contains("relative"));
        assert!(problem("[copy_from_checkout]\npaths = [\".git/config\"]\n").contains(".git"));
        assert!(problem("[outputs]\nexclude = [\"\"]\n").contains("empty"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\ntimeout_secs = 0\n").contains("zero timeout"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\nrerun = \"always\"\non_change = \"fail\"\n").contains("on_change never applies"));
        assert!(problem("[[setup]]\nname = \"a\"\nrun = \"x\"\nrerun = \"sometimes\"\n").contains("sometimes"));
        assert!(problem("[fixups]\nmax_text_bytes = 0\n").contains("greater than zero"));
        assert!(problem("[caches]\npaths = [\"/var/cache\"]\n").contains("relative"));
        assert!(problem("[caches]\npaths = [\".git/objects\"]\n").contains(".git"));
        assert!(problem("[caches]\npaths = [\"cache/*\"]\n").contains("not a glob"));
        assert!(problem("[caches]\npaths = [\".nx\", \".nx/cache\"]\n").contains("overlap"));
        assert!(problem("[caches]\ndirs = []\n").contains("dirs"));
        assert!(problem("version = 2\n").starts_with("test: "));
        assert!(problem("setup = 3\n").starts_with("test is not a valid vws config"));
    }
}
