//! Admission for a dedicated Linux worker using Codex's system requirements.
use crate::Result;

pub(crate) const SERVER: &str = "revkit_review_snapshot";
pub(crate) const READER_ENTRY: &str = "__codex-review-read";
#[cfg(target_os = "linux")]
const REQUIREMENTS: &str = "/etc/codex/requirements.toml";
const SCRATCH: &str = "/run/revkit-codex";
const SNAPSHOT_SUFFIX: &str = r"/\.tmp[A-Za-z0-9]+/tree\z";
const PREPARE_WORKER: &str = "Managed Codex requires an unprivileged Linux worker with TMPDIR=/run/revkit-codex (owned by the worker, mode 0700).";
#[cfg(target_os = "linux")]
const INSTALL_POLICY: &str = "Managed Codex requires root-owned, non-writable-by-others /etc/codex/requirements.toml and parent directories. See the managed Codex worker setup.";
#[cfg(any(target_os = "linux", test))]
const POLICY_DRIFT: &str = "Managed Codex policy digest differs from codex_worker_policy_sha256. Reapprove the installed worker policy before reviewing.";
#[cfg(any(target_os = "linux", test))]
const POLICY_SHAPE: &str = "Managed Codex policy does not match this Revkit installation. Merge the requirements from revkit codex-worker-policy and reapprove the policy digest.";

fn template(executable: &str) -> String {
    format!(
        "allow_managed_hooks_only = true\n\n[features]\nhooks = true\nplugins = false\napps = false\n\n[mcp_servers.{SERVER}.identity]\ncommand = {{ executable = {}, args = [{{ match = \"exact\", value = \"{READER_ENTRY}\" }}, {{ match = \"regex\", expression = '\\A{SCRATCH}{SNAPSHOT_SUFFIX}' }}] }}\n",
        toml::Value::String(executable.to_owned()),
    )
}

fn executable() -> Result<String> {
    std::env::current_exe()?
        .canonicalize()?
        .into_os_string()
        .into_string()
        .map_err(|_| "Managed Codex requires a UTF-8 Revkit installation path".into())
}

pub(crate) fn policy_template() -> Result<String> {
    if !cfg!(target_os = "linux") {
        return Err(PREPARE_WORKER.into());
    }
    Ok(template(&executable()?))
}

#[cfg(any(target_os = "linux", test))]
fn check_bytes(
    bytes: &[u8],
    expected_sha256: &str,
    executable: &str,
) -> std::result::Result<(), &'static str> {
    if crate::plan::digest(bytes) != expected_sha256 {
        return Err(POLICY_DRIFT);
    }
    let policy: toml::Table = std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .ok_or(POLICY_SHAPE)?;
    let required: toml::Table =
        toml::from_str(&template(executable)).expect("built-in worker policy");
    if policy.get("allow_managed_hooks_only") != required.get("allow_managed_hooks_only")
        || policy.get("mcp_servers") != required.get("mcp_servers")
        || !required["features"]
            .as_table()
            .expect("built-in worker features")
            .iter()
            .all(|(key, value)| {
                policy
                    .get("features")
                    .and_then(|features| features.get(key))
                    == Some(value)
            })
    {
        return Err(POLICY_SHAPE);
    }
    Ok(())
}

pub(crate) fn admit(expected_sha256: &str) -> std::result::Result<(), &'static str> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        use std::path::Path;

        fn secured_directory(path: &Path, uid: u32, mode: impl FnOnce(u32) -> bool) -> bool {
            path.symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && meta.uid() == uid && mode(meta.mode() & 0o7777))
        }

        let uid = unsafe { libc::geteuid() };
        let scratch = Path::new(SCRATCH);
        if uid == 0
            || std::env::temp_dir() != scratch
            || !secured_directory(Path::new("/run"), 0, |mode| mode & 0o022 == 0)
            || !secured_directory(scratch, uid, |mode| mode == 0o700)
        {
            return Err(PREPARE_WORKER);
        }
        let requirements = Path::new(REQUIREMENTS);
        if !requirements
            .ancestors()
            .skip(1)
            .all(|path| secured_directory(path, 0, |mode| mode & 0o022 == 0))
            || !requirements
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0)
        {
            return Err(INSTALL_POLICY);
        }
        let bytes = crate::local_records::read_regular(requirements, 64 * 1024)
            .map_err(|_| INSTALL_POLICY)?;
        check_bytes(
            &bytes,
            expected_sha256,
            &executable().map_err(|_| POLICY_SHAPE)?,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = expected_sha256;
        Err(PREPARE_WORKER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_codex_policy_accepts_only_the_snapshot_allowlist_and_preserves_hooks() {
        let path = "/opt/managed worker/revkit";
        let valid = format!(
            "{}\n[hooks]\nmanaged_dir = '/etc/codex/hooks'\n\n[[hooks.SessionStart]]\n[[hooks.SessionStart.hooks]]\ntype = 'command'\ncommand = '/etc/codex/hooks/start'\ntimeout = 4\n",
            template(path),
        );
        let digest = crate::plan::digest(valid.as_bytes());
        assert_eq!(check_bytes(valid.as_bytes(), &digest, path), Ok(()));
        assert_eq!(
            check_bytes(valid.as_bytes(), &digest, "/another/revkit"),
            Err(POLICY_SHAPE)
        );
        let modified = valid.replace("timeout = 4", "timeout = 5");
        assert_eq!(
            check_bytes(modified.as_bytes(), &digest, path),
            Err(POLICY_DRIFT)
        );
        for invalid in [
            valid.replace("plugins = false", "plugins = true"),
            valid.replace("apps = false", ""),
            valid.replace("hooks = true", "hooks = false"),
            valid.replace("allow_managed_hooks_only = true", ""),
            valid.replace(SNAPSHOT_SUFFIX, ".*"),
            valid.replace(READER_ENTRY, "other-subcommand"),
            format!("{valid}\n[mcp_servers.other.identity]\nurl = 'https://example.invalid'\n"),
            "[mcp_servers]\n".to_owned(),
        ] {
            assert_eq!(
                check_bytes(
                    invalid.as_bytes(),
                    &crate::plan::digest(invalid.as_bytes()),
                    path
                ),
                Err(POLICY_SHAPE),
            );
        }
    }
}
