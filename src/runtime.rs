//! Operator-owned routing for the existing trusted-local, single-review runtime.
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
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

#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
struct Global {
    runtime: Option<GlobalRuntime>,
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
    metrics: Option<Metrics>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    trusted_repositories: BTreeMap<PathBuf, String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Repository {
    runtime: Option<RepositoryRuntime>,
    metrics: Option<Metrics>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Metrics {
    enabled: Option<bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GlobalRuntime {
    default: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<crate::review::Context>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryRuntime {
    profile: String,
}
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Profile {
    adapter: Adapter,
    executable: PathBuf,
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex_worker_policy_sha256: Option<String>,
    #[serde(default)]
    use_default_model: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Adapter {
    Omp,
    ClaudeCode,
    Codex,
    Antigravity,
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
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    pub(crate) fn from_protocol(protocol: &str) -> Option<Self> {
        [Self::Omp, Self::ClaudeCode, Self::Codex, Self::Antigravity]
            .into_iter()
            .find(|adapter| adapter.name() == protocol)
    }

    pub(crate) fn harness_name(self) -> &'static str {
        match self {
            Self::Omp => "omp",
            Self::ClaudeCode => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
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
            Self::Codex | Self::Antigravity => {
                !matches!(selector, "auto" | "default" | "latest")
                    && selector
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && selector
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            }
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
            // These streams need not report a provider-observed model. The caller
            // pins --model on every invocation; reject contradictions without
            // inventing observed evidence when the stream omits it.
            Self::Codex | Self::Antigravity => {
                self.exact_selector(selector) && model.is_none_or(|model| model == selector)
            }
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
    pub(crate) codex_worker_policy_sha256: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) review_context: Option<crate::review::Context>,
    pub(crate) trusted: bool,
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

fn settings_home() -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    if !home.is_absolute() {
        return Err("HOME must be absolute for runtime settings".into());
    }
    Ok(home)
}

fn settings_outside_checkout(home: &Path, root: &Path) -> Result<bool> {
    let dir = home.join(".revkit");
    // If the directory exists, resolve its actual spelling on case-insensitive
    // filesystems as well as aliases. A missing directory cannot contain a worktree.
    let dir = match dir.canonicalize() {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => dir,
        Err(error) => return Err(error.into()),
    };
    Ok(!dir.starts_with(root))
}

fn setup_location(git: &Git) -> Result<(PathBuf, PathBuf)> {
    let home = settings_home()?.canonicalize()?;
    let root = git.root().canonicalize()?;
    if !settings_outside_checkout(&home, &root)? {
        return Err("Persistent trust settings must be outside the checkout; use --trusted-local for an explicit review".into());
    }
    Ok((home, root))
}

pub(crate) fn setup(git: &Git, profile: Option<String>) -> Result<String> {
    save_setup(git, profile, None)
}

struct GuidedProfile {
    profile: Profile,
    create: bool,
    executable: PathBuf,
    context: crate::review::Context,
}

fn save_setup(git: &Git, profile: Option<String>, guided: Option<GuidedProfile>) -> Result<String> {
    let (home, root) = setup_location(git)?;
    let path = home.join(".revkit/settings.toml");
    let dir = path.parent().expect("settings parent");
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.is_dir() {
        return Err("Runtime settings parent must be a directory".into());
    }
    check_owner(&metadata)?;
    // Keep the lock inode stable across read-modify-write transactions.
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = options.open(dir.join("settings.lock"))?;
    let metadata = lock.metadata()?;
    if !metadata.is_file() {
        return Err("Runtime settings lock must be a regular file".into());
    }
    check_owner(&metadata)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(err) => return Err(err.into()),
        }
    }
    let mut global: Global = load(&path, true)?;
    let name = match profile
        .or_else(|| global.trusted_repositories.get(&root).cloned())
        .or_else(|| global.runtime.as_ref().map(|r| r.default.clone()))
    {
        Some(name) => name,
        None if global.profiles.is_empty() => {
            global.profiles = toml::from_str::<Global>(STARTER)?.profiles;
            "local".to_owned()
        }
        None => return Err("Select an existing runtime with revkit setup --profile NAME".into()),
    };
    if let Some(choice) = guided.as_ref() {
        match global.profiles.get(&name) {
            None if choice.create => {
                global.profiles.insert(name.clone(), choice.profile.clone());
            }
            Some(existing) if !choice.create && existing == &choice.profile => {}
            _ => {
                return Err(
                    "Selected profile changed; rerun revkit setup --guided to preview it again"
                        .into(),
                );
            }
        }
    }
    validate_profiles(&global)?;
    valid_name(&name)?;
    if !global.profiles.contains_key(&name) {
        return Err(format!("Unknown globally registered runtime profile: {name}").into());
    }
    if guided.is_none() {
        global.runtime.get_or_insert_with(|| GlobalRuntime {
            default: name.clone(),
            context: None,
        });
    }
    global.trusted_repositories.insert(root, name.clone());
    if let Some(choice) = guided {
        let resolution = resolve_loaded(git, Selection::default(), &home, &global)?;
        if !resolution.trusted
            || resolution.default_context() != Some(choice.context)
            || crate::harness::available_executable(&choice.profile.executable).as_ref()
                != Some(&choice.executable)
        {
            return Err("Executable or review context changed; rerun revkit setup --guided to preview it again".into());
        }
    }
    let contents = toml::to_string(&global)?;
    if contents.len() > MAX_SETTINGS_BYTES {
        return Err("Global settings exceed the local input limit".into());
    }
    let mut draft = tempfile::NamedTempFile::new_in(dir)?;
    draft.write_all(contents.as_bytes())?;
    draft.persist(path)?;
    Ok(name)
}

const GUIDED_ADAPTERS: [Adapter; 4] = [
    Adapter::Omp,
    Adapter::ClaudeCode,
    Adapter::Codex,
    Adapter::Antigravity,
];

impl Adapter {
    fn display_name(self) -> &'static str {
        match self {
            Self::Omp => "OMP",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Standalone Codex",
            Self::Antigravity => "Antigravity",
        }
    }

    fn model_prompt(self) -> &'static str {
        match self {
            Self::Omp => "OMP provider/model (Enter uses OMP's configured model)",
            Self::ClaudeCode => "Full Claude model ID, not an alias (e.g. claude-sonnet-5-5)",
            Self::Codex | Self::Antigravity => {
                "Exact model slug from your CLI (not auto, default or latest)"
            }
        }
    }

    pub(crate) fn local_limits(self) -> &'static str {
        match self {
            Self::Omp => "OMP repository reads are checked after execution, not confined.",
            Self::ClaudeCode => {
                "Use an independent terminal: native Claude Code refuses nested sessions and detected machine-managed settings."
            }
            Self::Codex => {
                "Use an independent terminal: nested Codex sessions are refused. Repository review checks Revkit's snapshot reader, not other configured MCP servers."
            }
            Self::Antigravity => {
                "Repository reads require --context repository on each review and are audited after execution, not confined."
            }
        }
    }
}

fn ask(input: &mut impl BufRead, out: &mut impl Write, prompt: &str) -> Result<Option<String>> {
    write!(out, "{prompt}: ")?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

pub(crate) fn setup_guided(
    git: &Git,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<Option<String>> {
    let (home, root) = setup_location(git)?;
    let mut global: Global = load(&home.join(".revkit/settings.toml"), true)?;
    validate_profiles(&global)?;
    if !global.profiles.is_empty() {
        writeln!(out, "Existing profiles (choose by name to reuse):")?;
        for (name, profile) in &global.profiles {
            writeln!(out, "  {name}: {}", profile.adapter.name())?;
        }
    }
    let Some(name) = ask(
        input,
        out,
        "Profile name (existing to reuse, or a new name such as work)",
    )?
    else {
        return Ok(None);
    };
    valid_name(&name)?;
    let create = !global.profiles.contains_key(&name);
    let (profile, executable) = if let Some(existing) = global.profiles.get(&name) {
        (existing.clone(), require_executable(&existing.executable)?)
    } else {
        for (index, adapter) in GUIDED_ADAPTERS.iter().enumerate() {
            let command = adapter.harness_name();
            let path = if crate::harness::available_executable(Path::new(command)).is_some() {
                "on PATH"
            } else {
                "not found on PATH"
            };
            writeln!(
                out,
                "  {}. {} ({command}: {path})",
                index + 1,
                adapter.display_name()
            )?;
        }
        let Some(route) = ask(input, out, "Choose a reviewer (1–4)")? else {
            return Ok(None);
        };
        let adapter = match route.as_str() {
            "1" => Adapter::Omp,
            "2" => Adapter::ClaudeCode,
            "3" => Adapter::Codex,
            "4" => Adapter::Antigravity,
            _ => return Err("Choose reviewer 1, 2, 3 or 4; rerun revkit setup --guided".into()),
        };
        let command = adapter.harness_name();
        let Some(executable) = ask(
            input,
            out,
            &format!("Executable (Enter for {command} on PATH, or give an absolute path)"),
        )?
        else {
            return Ok(None);
        };
        let executable = if executable.is_empty() {
            Path::new(command)
        } else {
            Path::new(&executable)
        };
        validate_profile_executable(executable)?;
        let executable = require_executable(executable)?;
        let Some(model) = ask(input, out, adapter.model_prompt())? else {
            return Ok(None);
        };
        let model = (!model.is_empty()).then_some(model);
        if model.as_ref().is_some_and(|model| {
            valid_model(model).is_err()
                || model.chars().any(char::is_whitespace)
                || !adapter.exact_selector(model)
        }) || (model.is_none() && adapter != Adapter::Omp)
        {
            return Err(format!(
                "Invalid model selector. Use {} and rerun revkit setup --guided.",
                adapter.model_prompt()
            )
            .into());
        }
        let profile = Profile {
            adapter,
            executable: executable.clone(),
            use_default_model: model.is_none(),
            model,
            codex_worker_policy_sha256: None,
        };
        (profile, executable)
    };
    if create {
        global.profiles.insert(name.clone(), profile.clone());
    }
    global
        .trusted_repositories
        .insert(root.clone(), name.clone());
    let preview = resolve_loaded(git, Selection::default(), &home, &global)?;
    let context = preview.default_context().expect("selected trusted profile");
    writeln!(out, "Checkout: {root:?}")?;
    writeln!(
        out,
        "Profile: {name}; route: {}; executable: {executable:?}",
        profile.adapter.name()
    )?;
    if let Some(model) = &profile.model {
        writeln!(out, "Model selector: {model:?}")?;
    } else {
        writeln!(out, "Model: OMP's configured default (not inspected)")?;
    }
    writeln!(
        out,
        "Default review context: {}",
        context_description(context)
    )?;
    writeln!(out, "{}", profile.adapter.local_limits())?;
    if profile.codex_worker_policy_sha256.is_some() {
        writeln!(
            out,
            "This profile also requires the managed Codex worker policy. Run revkit doctor to check local policy readiness."
        )?;
    }
    writeln!(
        out,
        "Revkit is not a sandbox. Executable presence only; account, model access and billing are unverified."
    )?;
    writeln!(
        out,
        "Discovery has not launched the reviewer or sent source. Trust only if this checkout's committed source may be sent using this route and account."
    )?;
    writeln!(
        out,
        "This saves the profile for this checkout without setting a global default."
    )?;
    if ask(
        input,
        out,
        "Type yes to register trust (anything else cancels)",
    )?
    .as_deref()
        != Some("yes")
    {
        return Ok(None);
    }
    save_setup(
        git,
        Some(name),
        Some(GuidedProfile {
            profile,
            create,
            executable,
            context,
        }),
    )
    .map(Some)
}

fn require_executable(executable: &Path) -> Result<PathBuf> {
    if !cfg!(unix) {
        return Err(
            "Review requires Unix process supervision; use a supported macOS or Linux installation"
                .into(),
        );
    }
    crate::harness::available_executable(executable).ok_or_else(|| {
        format!("Reviewer executable {executable:?} was not found or is not executable. Put your supported CLI on PATH or create a new profile in revkit setup --guided with its absolute path.").into()
    })
}

pub(crate) fn context_description(context: crate::review::Context) -> &'static str {
    match context {
        crate::review::Context::Diff => "diff (filtered committed patch, rules and requirements)",
        crate::review::Context::Repository => {
            "repository (also permits reads of eligible unchanged files in the committed export)"
        }
    }
}

impl Resolution {
    pub(crate) fn default_context(&self) -> Option<crate::review::Context> {
        use crate::review::Context;
        self.selected.as_ref().map(|runtime| match runtime.adapter {
            Adapter::Antigravity => Context::Diff,
            Adapter::ClaudeCode | Adapter::Codex => {
                self.review_context.unwrap_or(Context::Repository)
            }
            Adapter::Omp => self.review_context.unwrap_or(Context::Diff),
        })
    }
}

pub(crate) fn resolve(git: &Git, cli: Selection) -> Result<Resolution> {
    let home = settings_home()?;
    let global = load(&home.join(".revkit/settings.toml"), true)?;
    resolve_loaded(git, cli, &home, &global)
}

fn resolve_loaded(git: &Git, cli: Selection, home: &Path, global: &Global) -> Result<Resolution> {
    let global_settings = home.join(".revkit/settings.toml");
    let repository_settings = git.root().join(".revkit/settings.toml");
    // A home-directory dotfiles worktree shares the global settings location.
    // Resolve directory aliases as well as identical path spellings.
    let root = git.root().canonicalize()?;
    let canonical_home = match home.canonicalize() {
        Ok(path) => Some(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let same_directory = canonical_home.as_ref() == Some(&root);
    let outside_checkout = canonical_home
        .as_ref()
        .map(|home| settings_outside_checkout(home, &root))
        .transpose()?
        .unwrap_or(false);
    let trusted_profile = outside_checkout
        .then(|| global.trusted_repositories.get(&root))
        .flatten()
        .map(String::as_str);
    let repo: Repository = if same_directory {
        Repository::default()
    } else {
        load(&repository_settings, false)?
    };
    validate_profiles(global)?;
    let global_default = global.runtime.as_ref().map(|r| r.default.as_str());
    let repo_default = repo.runtime.as_ref().map(|r| r.profile.as_str());
    for name in [
        global_default,
        trusted_profile,
        repo_default,
        cli.profile.as_deref(),
    ]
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
            codex_worker_policy_sha256: None,
            runtime_context: None,
            profile: None,
            source: "cli",
        })
    } else {
        cli.profile
            .as_deref()
            .map(|name| (name, "cli_profile"))
            .or_else(|| trusted_profile.map(|name| (name, "trusted_repository_profile")))
            .or_else(|| repo_default.map(|name| (name, "repository_profile")))
            .or_else(|| global_default.map(|name| (name, "global_profile")))
            .map(|(name, source)| {
                let profile = &global.profiles[name];
                Resolved {
                    adapter: profile.adapter,
                    executable: profile.executable.clone(),
                    model: profile.model.clone(),
                    codex_worker_policy_sha256: profile.codex_worker_policy_sha256.clone(),
                    runtime_context: (profile.adapter != Adapter::Omp)
                        .then_some(RuntimeContext::Configured),
                    profile: Some(name.to_owned()),
                    source,
                }
            })
    };
    let metrics_enabled = global.metrics.as_ref().and_then(|m| m.enabled) != Some(false)
        && repo.metrics.and_then(|m| m.enabled) != Some(false);
    Ok(Resolution {
        starter: selected.is_none().then_some(STARTER),
        selected,
        global_settings,
        repository_settings,
        metrics_enabled,
        review_context: outside_checkout
            .then(|| global.runtime.as_ref().and_then(|runtime| runtime.context))
            .flatten(),
        trusted: trusted_profile.is_some(),
    })
}

fn validate_profile_executable(executable: &Path) -> Result<()> {
    valid_executable(executable)?;
    if executable.is_relative() && executable.as_os_str().as_encoded_bytes().contains(&b'/') {
        return Err("Profile executables must be absolute paths or single names on PATH".into());
    }
    Ok(())
}

fn validate_profiles(global: &Global) -> Result<()> {
    for (name, profile) in &global.profiles {
        valid_name(name)?;
        validate_profile_executable(&profile.executable)?;
        if let Some(digest) = &profile.codex_worker_policy_sha256
            && (profile.adapter != Adapter::Codex || !valid_sha256(digest))
        {
            return Err("codex_worker_policy_sha256 requires a Codex profile and a lowercase SHA-256 digest".into());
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
            return Err("Native Claude Code profiles require a full model ID such as claude-sonnet-5-5, not an alias".into());
        }
        if matches!(profile.adapter, Adapter::Codex | Adapter::Antigravity)
            && !profile
                .model
                .as_deref()
                .is_some_and(|model| profile.adapter.exact_selector(model))
        {
            return Err("Codex and Antigravity profiles require an explicit CLI model slug".into());
        }
        if let Some(model) = &profile.model {
            valid_model(model)?;
        }
    }
    Ok(())
}

pub(crate) fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::{Adapter, settings_outside_checkout};
    use std::path::Path;

    #[test]
    fn persistent_trust_requires_settings_outside_checkout() {
        let home = Path::new("/home/operator");
        for inside in ["/", "/home/operator", "/home/operator/.revkit"] {
            assert!(!settings_outside_checkout(home, Path::new(inside)).unwrap());
        }
        for outside in [
            "/work/project",
            "/home/operator/project",
            "/home/operator/.revkit/other",
        ] {
            assert!(settings_outside_checkout(home, Path::new(outside)).unwrap());
        }
    }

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
