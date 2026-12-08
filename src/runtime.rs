//! Operator-owned routing for the existing trusted-local, single-review runtime.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Args;
use serde::{Deserialize, Serialize};

use crate::{Result, local_records::read_regular, snapshot::Git};

const MAX_SETTINGS_BYTES: usize = 16 * 1024;
const STARTER: &str = "[runtime]\ndefault = 'local'\n\n[profiles.local]\nadapter = 'omp'\nexecutable = 'omp'\nuse_default_model = true\n";

#[derive(Args, Default)]
pub(crate) struct Selection {
    /// Select a globally registered runtime profile.
    #[arg(long, conflicts_with_all = ["harness", "model"])]
    pub(crate) profile: Option<String>,
    /// Explicit OMP executable (uses its configured model unless --model is supplied).
    #[arg(long, value_name = "OMP")]
    pub(crate) harness: Option<PathBuf>,
    /// Explicit model selector for OMP.
    #[arg(long)]
    pub(crate) model: Option<String>,
}

impl Selection {
    pub(crate) fn normalize(&mut self) -> Result<()> {
        if let Some(path) = &mut self.harness
            && path.is_relative()
            && path.as_os_str().as_encoded_bytes().contains(&b'/')
        {
            *path = std::env::current_dir()?.join(&*path);
        }
        if let Some(model) = &self.model {
            valid_model(model)?;
        }
        if let Some(path) = &self.harness {
            valid_executable(path)?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Global {
    runtime: Option<GlobalRuntime>,
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
    metrics: Option<Metrics>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Repository {
    runtime: Option<RepositoryRuntime>,
    metrics: Option<Metrics>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metrics {
    enabled: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalRuntime {
    default: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryRuntime {
    profile: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    adapter: Adapter,
    executable: PathBuf,
    model: Option<String>,
    #[serde(default)]
    use_default_model: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Adapter {
    Omp,
    ClaudeCode,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccountPolicy {
    Organization,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RuntimeContext {
    Configured,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeInventory {
    pub(crate) agents: usize,
    pub(crate) plugins: usize,
    pub(crate) skills: usize,
    pub(crate) slash_commands: usize,
}

impl Adapter {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Omp => "omp",
            Self::ClaudeCode => "claude_code",
        }
    }

    pub(crate) fn harness_name(self) -> &'static str {
        match self {
            Self::Omp => "omp",
            Self::ClaudeCode => "claude",
        }
    }

    pub(crate) fn exact_selector(self, selector: &str) -> bool {
        match self {
            Self::Omp => selector
                .split_once('/')
                .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty()),
            // A full Claude model ID ends in a version or a date, as in
            // `claude-sonnet-5-5` or `claude-haiku-4-5-20251001`. Family names
            // (`sonnet`) and `-latest` names are aliases and fail here. A
            // versioned alias (`claude-haiku-4-5`) is spelled like a full ID:
            // the review is refused when the model the harness reports is not
            // the one selected.
            Self::ClaudeCode => selector.strip_prefix("claude-").is_some_and(|id| {
                let numeric = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
                id.contains('-')
                    && id.split('-').all(|part| {
                        !part.is_empty()
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                    })
                    && id.rsplit('-').next().is_some_and(numeric)
                    && !id.split('-').all(numeric)
            }),
        }
    }

    pub(crate) fn route_matches(
        self,
        selector: &str,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> bool {
        match self {
            Self::Omp => selector.split_once('/').is_some_and(|(p, m)| {
                !p.is_empty() && !m.is_empty() && provider == Some(p) && model == Some(m)
            }),
            Self::ClaudeCode => self.exact_selector(selector) && model == Some(selector),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Provenance {
    adapter: Adapter,
    profile: Option<String>,
    requested_model: Option<String>,
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) runtime_context: Option<RuntimeContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_inventory: Option<NativeInventory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) account_policy: Option<AccountPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) executable_sha256: Option<String>,
}

impl Provenance {
    pub(crate) fn requested_model(&self) -> Option<&str> {
        self.requested_model.as_deref()
    }

    pub(crate) fn adapter(&self) -> Adapter {
        self.adapter
    }
}

impl Resolved {
    pub(crate) fn provenance(&self) -> Provenance {
        Provenance {
            adapter: self.adapter,
            profile: self.profile.clone(),
            requested_model: self.model.clone(),
            source: self.source.to_owned(),
            harness_version: None,
            runtime_context: self.runtime_context,
            native_inventory: None,
            // Historical experimental evidence remains readable, but new
            // profiles do not declare an account category or require a pin.
            account_policy: None,
            executable_sha256: None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Resolved {
    pub(crate) adapter: Adapter,
    pub(crate) executable: PathBuf,
    pub(crate) model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_context: Option<RuntimeContext>,
    profile: Option<String>,
    source: &'static str,
}

#[derive(Serialize)]
pub(crate) struct Resolution {
    pub(crate) selected: Option<Resolved>,
    pub(crate) global_settings: PathBuf,
    pub(crate) repository_settings: PathBuf,
    pub(crate) starter: Option<&'static str>,
    #[serde(skip)]
    pub(crate) metrics_enabled: bool,
}

fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(
            "Runtime profile names must use 1–64 ASCII letters, digits, hyphens or underscores"
                .into(),
        );
    }
    Ok(())
}

fn valid_model(model: &str) -> Result<()> {
    if model.trim().is_empty()
        || model.starts_with('-')
        || model.len() > 256
        || model.chars().any(char::is_control)
    {
        return Err("Use a nonempty model selector that does not start with '-'".into());
    }
    Ok(())
}

fn valid_executable(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().starts_with(b"-") {
        return Err("Runtime executable must be a nonempty executable name or path".into());
    }
    Ok(())
}

fn load<T: Default + serde::de::DeserializeOwned>(path: &Path, operator_owned: bool) -> Result<T> {
    let parent = path.parent().ok_or("Missing settings directory")?;
    match std::fs::symlink_metadata(parent) {
        Ok(meta) if meta.is_dir() => {
            if operator_owned {
                check_owner(&meta)?;
            }
        }
        Ok(_) => return Err("Runtime settings parent must be a directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(error.into()),
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
        Ok(meta) if meta.is_file() => {
            if operator_owned {
                check_owner(&meta)?;
            }
            let bytes = read_regular(path, MAX_SETTINGS_BYTES)?;
            toml::from_str(std::str::from_utf8(&bytes)?)
                .map_err(|_| format!("Malformed runtime settings at {}", path.display()).into())
        }
        Ok(_) => Err("Runtime settings must be a regular file".into()),
    }
}

fn check_owner(meta: &std::fs::Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory requirements.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            return Err(
                "Global runtime settings must be operator-owned and not group/world writable"
                    .into(),
            );
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    Ok(())
}

pub(crate) fn resolve(git: &Git, cli: Selection) -> Result<Resolution> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    if !home.is_absolute() {
        return Err("HOME must be absolute for runtime settings".into());
    }
    let global_settings = home.join(".revkit/settings.toml");
    let repository_settings = git.root().join(".revkit/settings.toml");
    let global: Global = load(&global_settings, true)?;
    // A home-directory dotfiles worktree shares the global settings location.
    // Resolve directory aliases as well as identical path spellings.
    let same_directory = match home.canonicalize() {
        Ok(canonical_home) => canonical_home == git.root().canonicalize()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let repo: Repository = if same_directory {
        Repository::default()
    } else {
        load(&repository_settings, false)?
    };
    for (name, profile) in &global.profiles {
        valid_name(name)?;
        valid_executable(&profile.executable)?;
        if profile.executable.is_relative()
            && profile
                .executable
                .as_os_str()
                .as_encoded_bytes()
                .contains(&b'/')
        {
            return Err(
                "Profile executables must be absolute paths or single names on PATH".into(),
            );
        }
        if profile.model.is_some() == profile.use_default_model {
            return Err(
                "Runtime profile requires exactly one of model or use_default_model = true".into(),
            );
        }
        if profile.adapter == Adapter::ClaudeCode
            && !profile
                .model
                .as_deref()
                .is_some_and(|model| profile.adapter.exact_selector(model))
        {
            return Err(
                "Native Claude Code profiles require a full model ID such as claude-sonnet-5-5, not an alias"
                    .into(),
            );
        }
        if let Some(model) = &profile.model {
            valid_model(model)?;
        }
    }
    let global_default = global.runtime.as_ref().map(|r| r.default.as_str());
    let repo_default = repo.runtime.as_ref().map(|r| r.profile.as_str());
    for name in [global_default, repo_default, cli.profile.as_deref()]
        .into_iter()
        .flatten()
    {
        valid_name(name)?;
        if !global.profiles.contains_key(name) {
            return Err(format!("Unknown globally registered runtime profile: {name}").into());
        }
    }
    let selected = if cli.harness.is_some() || cli.model.is_some() {
        Some(Resolved {
            adapter: Adapter::Omp,
            executable: cli.harness.unwrap_or_else(|| "omp".into()),
            model: cli.model,
            runtime_context: None,
            profile: None,
            source: "cli",
        })
    } else {
        cli.profile
            .as_deref()
            .map(|name| (name, "cli_profile"))
            .or_else(|| repo_default.map(|name| (name, "repository_profile")))
            .or_else(|| global_default.map(|name| (name, "global_profile")))
            .map(|(name, source)| {
                let profile = &global.profiles[name];
                Resolved {
                    adapter: profile.adapter,
                    executable: profile.executable.clone(),
                    model: profile.model.clone(),
                    runtime_context: (profile.adapter == Adapter::ClaudeCode)
                        .then_some(RuntimeContext::Configured),
                    profile: Some(name.to_owned()),
                    source,
                }
            })
    };
    let metrics_enabled = global.metrics.and_then(|m| m.enabled) != Some(false)
        && repo.metrics.and_then(|m| m.enabled) != Some(false);
    Ok(Resolution {
        starter: selected.is_none().then_some(STARTER),
        selected,
        global_settings,
        repository_settings,
        metrics_enabled,
    })
}

pub(crate) fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::Adapter;

    #[test]
    fn native_selector_is_a_full_model_id() {
        let adapter = Adapter::ClaudeCode;
        for full in [
            "claude-haiku-4-5-20251001",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "claude-3-5-sonnet-20241022",
        ] {
            assert!(adapter.exact_selector(full), "{full}");
            assert!(adapter.route_matches(full, None, Some(full)), "{full}");
        }
        for alias in [
            "",
            "sonnet",
            "claude-sonnet",
            "claude-sonnet-latest",
            "claude-haiku-4-5-latest",
            "claude-5-5",
            "claude-opus-5-5[1m]",
            "anthropic/claude-opus-5-5",
        ] {
            assert!(!adapter.exact_selector(alias), "{alias}");
            assert!(!adapter.route_matches(alias, None, Some(alias)), "{alias}");
        }
        // A versioned alias is spelled like a full ID, but the harness reports
        // the model it resolved to.
        assert!(!adapter.route_matches(
            "claude-haiku-4-5",
            None,
            Some("claude-haiku-4-5-20251001")
        ));
    }
}
