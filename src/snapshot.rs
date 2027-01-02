use std::error::Error;
use std::fmt::Write;
use std::io::Read;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::str;
use std::time::Instant;

use serde::{Deserialize, Serialize};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

// Local preview ceiling. It also bounds the amount read to classify a blob.
const MAX_BLOB_BYTES: u64 = 1_048_576;
const MAX_GIT_READ_BYTES: u64 = 4 * MAX_BLOB_BYTES;
const MAX_CLASSIFICATION_BYTES: u64 = 64 * MAX_BLOB_BYTES;
pub(crate) const MAX_REVIEW_TREE_LIST_BYTES: u64 = 8 * MAX_BLOB_BYTES;

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Comparison {
    pub(crate) requested_base: Option<String>,
    pub(crate) base: Option<String>,
    pub(crate) head: String,
}

#[derive(Clone, Serialize)]
pub(crate) struct File {
    pub(crate) path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) old_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_bytes_hex: Option<String>,
    pub(crate) change: &'static str,
    pub(crate) scope: Selection,
    pub(crate) old_mode: String,
    pub(crate) new_mode: String,
    pub(crate) old_blob: Option<String>,
    pub(crate) new_blob: Option<String>,
}

impl File {
    /// The classified raw diff binds both paths, modes and blob IDs to the
    /// committed comparison.
    pub(crate) fn is_unchanged_rename(&self) -> bool {
        matches!(self.scope, Selection::Selected)
            && self.change == "renamed"
            && self.old_mode == self.new_mode
            && matches!(self.old_mode.as_str(), "100644" | "100755")
            && self.old_blob.is_some()
            && self.old_blob == self.new_blob
            && self
                .old_path
                .as_deref()
                .zip(self.path.as_deref())
                .is_some_and(|(old, new)| old != new && safe_path(old) && safe_path(new))
    }

    pub(crate) fn is_empty_regular_addition(&self) -> bool {
        matches!(self.scope, Selection::Selected)
            && self.change == "added"
            && self.old_mode == "000000"
            && matches!(self.new_mode.as_str(), "100644" | "100755")
            // SHA-1 and SHA-256 of Git's empty blob object, b"blob 0\0".
            && matches!(
                self.new_blob.as_deref(),
                Some(
                    "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
                        | "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"
                )
            )
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Selection {
    Selected,
    Excluded { reason: &'static str },
    ContextOnly { reason: &'static str },
}

pub(crate) struct Git {
    cwd: PathBuf,
    prefix: String,
}

impl Git {
    pub(crate) fn current() -> Result<Self> {
        let mut git = Self {
            cwd: std::env::current_dir()?,
            prefix: String::new(),
        };
        if git.text(&["rev-parse", "--is-inside-work-tree"])? != "true\n" {
            return Err("Run revkit in a Git worktree".into());
        }
        git.prefix = git.text(&["rev-parse", "--show-prefix"])?;
        let root = git.text(&["rev-parse", "--show-toplevel"])?;
        git.cwd = PathBuf::from(root.strip_suffix('\n').ok_or("Missing Git root")?);
        Ok(git)
    }

    fn bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.limited(args, MAX_GIT_READ_BYTES)
    }

    fn limited(&self, args: &[&str], limit: u64) -> Result<Vec<u8>> {
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .expect("piped stdout")
            .take(limit + 1)
            .read_to_end(&mut bytes);
        if read.is_err() || bytes.len() as u64 > limit {
            let _ = child.kill();
        }
        let status = child.wait()?;
        read?;
        if bytes.len() as u64 > limit {
            return Err(format!("git {} output exceeds the local input limit", args[0]).into());
        }
        if !status.success() {
            return Err(format!("git {} failed ({status})", args[0]).into());
        }
        Ok(bytes)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        // Do not let the caller redirect repository discovery, object lookup,
        // configuration, or pathspec interpretation.
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(inherited_git_override) {
                command.env_remove(name);
            }
        }
        command
            .args([
                "--no-replace-objects",
                "--no-optional-locks",
                "--literal-pathspecs",
            ])
            .args(args)
            .current_dir(&self.cwd)
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            // Older Git ignores GIT_NO_LAZY_FETCH. Deny every transport as
            // well, so a missing promisor object cannot trigger a fetch.
            .env("GIT_ALLOW_PROTOCOL", "");
        command
    }

    #[cfg(unix)]
    fn limited_until(&self, args: &[&str], limit: u64, deadline: Instant) -> Result<Vec<u8>> {
        let output = crate::harness::bounded_stdout_until(
            &mut self.command(args),
            deadline,
            usize::try_from(limit)?,
        );
        if Instant::now() >= deadline || crate::harness::interrupted() {
            return Err("Git read interrupted or exceeded its deadline".into());
        }
        let output = output?;
        if !output.status.success() {
            return Err(format!("git {} failed ({})", args[0], output.status).into());
        }
        Ok(output.stdout)
    }

    fn text(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8(self.bytes(args)?)?)
    }

    pub(crate) fn numstat(&self, comparison: &Comparison) -> Result<Vec<u8>> {
        let attribute_source = format!("--attr-source={}", comparison.head);
        let mut args = vec![
            attribute_source.as_str(),
            "diff-tree",
            "-r",
            "--root",
            "--numstat",
            "-z",
            "--no-commit-id",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--diff-algorithm=myers",
            "--no-indent-heuristic",
            "--ignore-submodules=none",
        ];
        if let Some(base) = &comparison.base {
            args.push(base);
        }
        args.extend([&comparison.head, "--"]);
        self.bytes(&args)
    }

    fn commit(&self, rev: &str) -> Result<String> {
        if rev.is_empty() {
            return Err("An empty revision is not a commit selector".into());
        }
        let object = format!("{rev}^{{commit}}");
        let oid = self.text(&["rev-parse", "--verify", "--end-of-options", &object])?;
        let oid = oid.trim_end();
        if !valid_oid(oid) {
            return Err("Git returned an invalid commit ID".into());
        }
        Ok(oid.to_owned())
    }

    pub(crate) fn resolve_commit(&self, rev: &str) -> Result<String> {
        self.commit(rev)
    }

    pub(crate) fn default_range(&self, head: &str) -> Result<Comparison> {
        let remotes = self.text(&["remote"])?;
        let names: Vec<_> = remotes.lines().collect();
        let remote = if names.contains(&"origin") {
            "origin"
        } else if let [remote] = names.as_slice() {
            remote
        } else {
            return Err(
                "Cannot identify the remote default branch; specify --base explicitly".into(),
            );
        };
        let prefix = format!("refs/remotes/{remote}/");
        let reference = format!("{prefix}HEAD");
        let branch = self.text(&["symbolic-ref", "-q", &reference]).map_err(
            |_| "Remote default branch not available locally; specify --base explicitly",
        )?;
        let branch = branch
            .strip_suffix('\n')
            .ok_or("Invalid remote default branch; specify --base explicitly")?;
        if !branch.starts_with(&prefix) || branch == reference {
            return Err(
                "Remote default branch not available locally; specify --base explicitly".into(),
            );
        }
        self.range(branch, head)
            .map_err(|error| format!("{error}; specify --base explicitly").into())
    }

    pub(crate) fn range(&self, base: &str, head: &str) -> Result<Comparison> {
        let requested_base = self.commit(base)?;
        let head = self.commit(head)?;
        if requested_base != head
            && self.text(&["rev-parse", "--is-shallow-repository"])? == "true\n"
        {
            return Err(
                "Cannot resolve a range reliably in a shallow checkout; fetch full history".into(),
            );
        }
        let bases = self.text(&["merge-base", "--all", &requested_base, &head])?;
        let mut bases = bases.lines();
        let merge_base = bases
            .next()
            .filter(|s| valid_oid(s))
            .ok_or("No valid merge base")?;
        if bases.next().is_some() {
            return Err("Multiple merge bases; use --commit for an unambiguous comparison".into());
        }
        Ok(Comparison {
            base: Some(merge_base.to_owned()),
            requested_base: Some(requested_base),
            head,
        })
    }

    pub(crate) fn single(&self, head: &str) -> Result<Comparison> {
        let head = self.commit(head)?;
        // rev-list hides parents at a shallow boundary; the commit header does not.
        let raw = self.bytes(&["cat-file", "commit", &head])?;
        let parent = raw
            .split(|&byte| byte == b'\n')
            .take_while(|line| !line.is_empty())
            .find_map(|line| line.strip_prefix(b"parent "));
        let base = if let Some(parent) = parent {
            let parent = str::from_utf8(parent)?;
            if !valid_oid(parent) {
                return Err("The first parent ID is invalid".into());
            }
            Some(self.commit(parent).map_err(|err| {
                format!("First parent unavailable; fetch required Git history: {err}")
            })?)
        } else {
            None
        };
        Ok(Comparison {
            requested_base: None,
            base,
            head,
        })
    }

    /// Replay a historical comparison using only full, locally available object IDs.
    pub(crate) fn replay(&self, comparison: &Comparison) -> Result<Comparison> {
        if !valid_oid(&comparison.head)
            || comparison
                .requested_base
                .as_deref()
                .is_some_and(|oid| !valid_oid(oid))
            || comparison
                .base
                .as_deref()
                .is_some_and(|oid| !valid_oid(oid))
        {
            return Err("Historical comparison must use full Git object IDs".into());
        }
        let resolved = match &comparison.requested_base {
            Some(base) => self.range(base, &comparison.head)?,
            None => self.single(&comparison.head)?,
        };
        if &resolved != comparison {
            return Err("Historical comparison cannot be reproduced".into());
        }
        Ok(resolved)
    }

    pub(crate) fn tree_oid(&self, commit: &str) -> Result<String> {
        Self::tree_oid_with(commit, |args| self.text(args))
    }

    fn tree_oid_with(commit: &str, text: impl FnOnce(&[&str]) -> Result<String>) -> Result<String> {
        if !valid_oid(commit) {
            return Err("Expected a full commit object ID".into());
        }
        let object = format!("{commit}^{{tree}}");
        let oid = text(&["rev-parse", "--verify", "--end-of-options", &object])?;
        let oid = oid.trim_end();
        if !valid_oid(oid) {
            return Err("Git returned an invalid tree ID".into());
        }
        Ok(oid.to_owned())
    }

    fn validate_notes_ref(&self, reference: &str, head: &str) -> Result<()> {
        if !reference
            .strip_prefix("refs/notes/")
            .is_some_and(|name| !name.is_empty())
            || !valid_oid(head)
        {
            return Err("Use a full refs/notes/… name and a pinned head".into());
        }
        self.bytes(&["check-ref-format", reference])?;
        Ok(())
    }

    /// Resolve only the literal ref, without Git revision-name fallback or indirection.
    fn notes_tip(&self, reference: &str) -> Result<Option<String>> {
        let refs = self.text(&[
            "for-each-ref",
            "--format=%(refname)%09%(objectname)%09%(symref)%09%(objecttype)",
            reference,
        ])?;
        for row in refs.lines() {
            let fields: Vec<_> = row.split('\t').collect();
            let [name, oid, symbolic, kind] = fields.as_slice() else {
                return Err("Invalid Git notes ref metadata".into());
            };
            if *name != reference {
                continue;
            }
            if !symbolic.is_empty() || *kind != "commit" || !valid_oid(oid) {
                return Err("Notes ref must directly point to a commit".into());
            }
            return Ok(Some((*oid).to_owned()));
        }
        Ok(None)
    }

    fn note_oid(&self, tip: &str, head: &str) -> Result<Option<String>> {
        let entries = self.bytes(&["ls-tree", "-r", "-z", "--full-tree", tip])?;
        let mut result = None;
        for record in entries.split(|&byte| byte == 0).filter(|r| !r.is_empty()) {
            let entry = TreeEntry::parse(record)?;
            // Git notes may store an object ID at the root or under hex fanout directories.
            if entry
                .path
                .iter()
                .copied()
                .filter(|&b| b != b'/')
                .eq(head.bytes())
                && entry
                    .path
                    .rsplitn(2, |&b| b == b'/')
                    .nth(1)
                    .is_none_or(|dirs| dirs.split(|&b| b == b'/').all(|part| part.len() == 2))
            {
                if !entry.regular() || result.is_some() {
                    return Err("Ambiguous or non-regular Git note".into());
                }
                result = Some(entry.oid);
            }
        }
        Ok(result)
    }

    /// Read exactly one note from the pinned commit of an explicitly selected notes ref.
    pub(crate) fn receipt_note(
        &self,
        reference: &str,
        head: &str,
        limit: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.validate_notes_ref(reference, head)?;
        let Some(tip) = self.notes_tip(reference)? else {
            return Ok(None);
        };
        self.note_oid(&tip, head)?
            .map(|oid| self.limited(&["cat-file", "blob", &oid], limit))
            .transpose()
    }

    fn write_object(&self, args: &[&str], bytes: &[u8]) -> Result<String> {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let write = child.stdin.take().expect("piped stdin").write_all(bytes);
        let output = child.wait_with_output()?;
        write?;
        if !output.status.success() {
            return Err("Could not create Git notes object".into());
        }
        let oid = str::from_utf8(&output.stdout)?.trim_end();
        if !valid_oid(oid) {
            return Err("Git returned an invalid notes object ID".into());
        }
        Ok(oid.to_owned())
    }

    /// Append one note with exact bytes, then publish by compare-and-swap.
    pub(crate) fn attach_receipt(&self, reference: &str, head: &str, bytes: &[u8]) -> Result<()> {
        self.validate_notes_ref(reference, head)?;
        let tip = self.notes_tip(reference)?;
        let mut entries = if let Some(tip) = &tip {
            if self.note_oid(tip, head)?.is_some() {
                return Err("A receipt note already exists for this head".into());
            }
            self.bytes(&["ls-tree", "-z", "--full-tree", tip])?
        } else {
            Vec::new()
        };
        let blob = self.write_object(&["hash-object", "-w", "--stdin"], bytes)?;
        write!(&mut entries, "100644 blob {blob}\t{head}\0")?;
        let tree = self.write_object(&["mktree", "-z"], &entries)?;
        let mut args = vec![
            "commit-tree",
            &tree,
            "-m",
            "Attach revkit review receipt",
            "--no-gpg-sign",
        ];
        if let Some(tip) = &tip {
            args.extend(["-p", tip.as_str()]);
        }
        let commit = self.write_object(&args, b"")?;
        let zero = "0".repeat(head.len());
        self.bytes(&[
            "update-ref",
            "--no-deref",
            reference,
            &commit,
            tip.as_deref().unwrap_or(&zero),
        ])
        .map_err(|_| "Notes ref changed or could not be updated; receipt was not attached")?;
        Ok(())
    }

    pub(crate) fn files(
        &self,
        comparison: &Comparison,
        policy: &crate::policy::Policy,
    ) -> Result<Vec<File>> {
        Ok(
            Self::classified(comparison, policy, &|args, limit| self.limited(args, limit))?
                .into_iter()
                .map(|(file, _)| file)
                .collect(),
        )
    }

    /// Head blobs of changed entries whose path the plan hides: a secret or
    /// denied file, also under the new name of a rename, and any addition
    /// beside a withheld deletion. A reviewer tree export leaves them out.
    #[cfg(unix)]
    pub(crate) fn withheld_head_blobs(
        &self,
        comparison: &Comparison,
        policy: &crate::policy::Policy,
    ) -> Result<std::collections::BTreeSet<String>> {
        Self::withheld_blobs_with(comparison, policy, &|args, limit| self.limited(args, limit))
    }

    fn withheld_blobs_with(
        comparison: &Comparison,
        policy: &crate::policy::Policy,
        read: &impl Fn(&[&str], u64) -> Result<Vec<u8>>,
    ) -> Result<std::collections::BTreeSet<String>> {
        Ok(Self::classified(comparison, policy, read)?
            .into_iter()
            .filter(|(file, _)| file.path.is_none())
            .filter_map(|(_, head_blob)| head_blob)
            .collect())
    }

    /// Every changed entry with its head blob, which a hidden entry's own
    /// record does not disclose.
    fn classified(
        comparison: &Comparison,
        policy: &crate::policy::Policy,
        read: &impl Fn(&[&str], u64) -> Result<Vec<u8>>,
    ) -> Result<Vec<(File, Option<String>)>> {
        let mut args = vec![
            "diff-tree",
            "-r",
            "--root",
            "--raw",
            "-z",
            "--no-commit-id",
            "--find-renames",
            "-l256",
            "--no-abbrev",
            "--ignore-submodules=none",
        ];
        if let Some(base) = &comparison.base {
            args.push(base);
        }
        args.extend([&comparison.head, "--"]);
        let raw = read(&args, MAX_GIT_READ_BYTES)?;
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let raw = raw.strip_suffix(b"\0").ok_or("Unterminated Git diff")?;
        if raw.split(|&b| b == 0).count() > 512 {
            return Err("Comparison exceeds the path inventory limit".into());
        }
        let mut records = raw.split(|&b| b == 0);
        let mut deltas = Vec::new();
        let mut remaining = MAX_CLASSIFICATION_BYTES;
        while let Some(header) = records.next() {
            let delta = Delta::parse(str::from_utf8(header)?)?;
            let first = next_path(&mut records)?;
            let (old, path) = if delta.change == "renamed" {
                (Some(first), next_path(&mut records)?)
            } else {
                (None, first)
            };
            deltas.push((delta, old, path, None));
        }
        // Classify deletions before any unmatched addition. Rename detection
        // is heuristic: a protected source may otherwise reappear as an add.
        let mut ambiguous = false;
        for (delta, old, path, file) in &mut deltas {
            if delta.change == "deleted" {
                let deleted = Self::file(read, delta, *old, path, policy, &mut remaining, false)?;
                ambiguous |= matches!(
                    deleted.scope,
                    Selection::Excluded {
                        reason: "secret_path"
                            | "denied_path"
                            | "unsupported_path_encoding"
                            | "unsupported_path"
                    }
                );
                *file = Some(deleted);
            }
        }
        deltas
            .into_iter()
            .map(|(delta, old, path, file)| {
                let file = match file {
                    Some(file) => file,
                    None => Self::file(read, &delta, old, path, policy, &mut remaining, ambiguous)?,
                };
                Ok((file, delta.blob(1)))
            })
            .collect()
    }

    fn file(
        read: &impl Fn(&[&str], u64) -> Result<Vec<u8>>,
        delta: &Delta<'_>,
        old: Option<&[u8]>,
        path: &[u8],
        policy: &crate::policy::Policy,
        remaining: &mut u64,
        ambiguous: bool,
    ) -> Result<File> {
        let old_path = old.map(str::from_utf8).transpose();
        let (path, path_bytes_hex, scope) = match (str::from_utf8(path), old_path) {
            (Ok(path), Ok(old)) => {
                let sides = [Some(path), old];
                if sides.iter().flatten().any(|path| secret_path(path)) {
                    (None, None, excluded("secret_path"))
                } else if sides.iter().flatten().any(|path| policy.protected(path)) {
                    (None, None, excluded("denied_path"))
                } else if ambiguous && delta.change == "added" {
                    (None, None, excluded("ambiguous_protected_rename"))
                } else if let Some(reason) = old.and_then(|old| policy.scope(old)) {
                    (Some(path.to_owned()), None, excluded(reason))
                } else {
                    (
                        Some(path.to_owned()),
                        None,
                        Self::scope(read, delta, path, policy, remaining)?,
                    )
                }
            }
            _ if old.is_some() => (None, None, excluded("unsupported_path_encoding")),
            _ => {
                let display = String::from_utf8_lossy(path);
                if secret_path(&display) || policy.protected(&display) {
                    (None, None, excluded("denied_path"))
                } else if ambiguous && delta.change == "added" {
                    (None, None, excluded("ambiguous_protected_rename"))
                } else {
                    let mut hex = String::with_capacity(path.len() * 2);
                    for byte in path {
                        write!(hex, "{byte:02x}")?;
                    }
                    (None, Some(hex), excluded("unsupported_path_encoding"))
                }
            }
        };
        let disclosable = !matches!(scope, Selection::Excluded { .. });
        Ok(File {
            path,
            old_path: if disclosable {
                old_path?.map(str::to_owned)
            } else {
                None
            },
            path_bytes_hex,
            change: delta.change,
            scope,
            old_mode: delta.sides[0].0.to_owned(),
            new_mode: delta.sides[1].0.to_owned(),
            old_blob: if disclosable { delta.blob(0) } else { None },
            new_blob: if disclosable { delta.blob(1) } else { None },
        })
    }

    fn scope(
        read: &impl Fn(&[&str], u64) -> Result<Vec<u8>>,
        delta: &Delta<'_>,
        path: &str,
        policy: &crate::policy::Policy,
        remaining: &mut u64,
    ) -> Result<Selection> {
        if !safe_path(path) {
            return Ok(excluded("unsupported_path"));
        }
        if let Some(reason) = policy.scope(path) {
            return Ok(excluded(reason));
        }
        // Check both modes before reading either object. A type change must not
        // disclose the old symlink target or enter a gitlink's repository.
        if delta
            .sides
            .iter()
            .any(|(mode, _)| !matches!(*mode, "000000" | "100644" | "100755"))
        {
            return Ok(excluded("unsupported_object"));
        }
        let mut previous = None;
        for (mode, oid) in delta.sides {
            if mode == "000000" || previous == Some(oid) {
                continue;
            }
            previous = Some(oid);
            let size: u64 = str::from_utf8(&read(&["cat-file", "-s", oid], MAX_GIT_READ_BYTES)?)?
                .trim_end()
                .parse()?;
            if size > MAX_BLOB_BYTES {
                return Ok(excluded("too_large"));
            }
            if size > *remaining {
                return Ok(excluded("classification_limit"));
            }
            *remaining -= size;
            let bytes = read(&["cat-file", "blob", oid], size)?;
            if bytes.contains(&0) {
                return Ok(excluded("binary"));
            }
            if str::from_utf8(&bytes).is_err() {
                return Ok(excluded("unsupported_encoding"));
            }
        }
        if delta.change == "deleted" {
            return Ok(Selection::ContextOnly { reason: "deleted" });
        }
        Ok(Selection::Selected)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.cwd
    }

    pub(crate) fn require_ignored_untracked(&self, path: &str) -> Result<()> {
        if !self.bytes(&["ls-files", "--", path])?.is_empty() {
            return Err("Repository metrics store contains tracked files".into());
        }
        let directory = format!("{path}/");
        // check-ignore rejects Git's literal pathspec magic; this path is a fixed
        // internal store name, not a user-controlled pathspec.
        let output = self
            .command(&[
                "--no-literal-pathspecs",
                "check-ignore",
                "-q",
                "--",
                &directory,
            ])
            .output()?;
        if !output.status.success() {
            return Err("Repository metrics store must be explicitly Git-ignored".into());
        }
        Ok(())
    }

    pub(crate) fn git_dir(&self) -> Result<PathBuf> {
        let path = self.text(&["rev-parse", "--absolute-git-dir"])?;
        Ok(PathBuf::from(
            path.strip_suffix('\n').ok_or("Missing Git directory")?,
        ))
    }

    pub(crate) fn relative_path(&self, path: &str) -> Result<String> {
        let prefix = self.prefix.strip_suffix('\n').ok_or("Missing Git prefix")?;
        if !safe_path(path) {
            return Err("Use a repository-relative file path without '..'".into());
        }
        Ok(format!("{prefix}{path}"))
    }

    pub(crate) fn patch(&self, file: &File) -> Result<String> {
        // Diff the pinned blobs, never pathspecs: even a literal pathspec
        // matches descendants when a file turns into a directory.
        match (&file.old_blob, &file.new_blob) {
            (Some(old), Some(new)) if old != new => {
                let patch = self.bytes(&[
                    "-c",
                    "diff.algorithm=myers",
                    "-c",
                    "diff.suppressBlankEmpty=false",
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-indent-heuristic",
                    "--text",
                    "--unified=3",
                    "--inter-hunk-context=0",
                    old,
                    new,
                    "--",
                ])?;
                Ok(String::from_utf8(patch)?)
            }
            (Some(oid), None) => self.whole_file_patch(oid, false),
            (None, Some(oid)) => self.whole_file_patch(oid, true),
            _ => Ok(String::new()),
        }
    }

    fn whole_file_patch(&self, oid: &str, added: bool) -> Result<String> {
        let source = self.blob_text(oid)?;
        let lines = source.split_inclusive('\n');
        let count = lines.clone().count();
        if count == 0 {
            return Ok(String::new());
        }
        let mut patch = String::with_capacity(source.len() + count + 64);
        let prefix = if added {
            writeln!(patch, "@@ -0,0 +1,{count} @@")?;
            '+'
        } else {
            writeln!(patch, "@@ -1,{count} +0,0 @@")?;
            '-'
        };
        for line in lines {
            patch.push(prefix);
            patch.push_str(line);
        }
        if !source.ends_with('\n') {
            patch.push_str("\n\\ No newline at end of file\n");
        }
        Ok(patch)
    }

    pub(crate) fn blob_text(&self, oid: &str) -> Result<String> {
        if !valid_oid(oid) {
            return Err("Invalid blob ID".into());
        }
        Ok(String::from_utf8(
            self.limited(&["cat-file", "blob", oid], MAX_BLOB_BYTES)?,
        )?)
    }

    fn tree(&self, commit: &str, path: Option<&str>) -> Result<Vec<TreeEntry>> {
        if !valid_oid(commit) {
            return Err("Invalid tree commit".into());
        }
        let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", commit, "--"];
        args.extend(path);
        let bytes = self.bytes(&args)?;
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        bytes
            .strip_suffix(b"\0")
            .ok_or("Unterminated Git tree")?
            .split(|b| *b == 0)
            .map(TreeEntry::parse)
            .collect()
    }

    pub(crate) fn policy_text(&self, commit: &str, path: &str) -> Result<Option<String>> {
        let entries = self.tree(commit, Some(path))?;
        let Some(entry) = entries.iter().find(|entry| entry.path == path.as_bytes()) else {
            if !entries.is_empty() {
                return Err(format!("Trusted policy path {path} must be a regular file").into());
            }
            return Ok(None);
        };
        Ok(Some(self.small_policy_blob(entry)?))
    }

    pub(crate) fn policy_rules(&self, commit: &str) -> Result<Vec<(String, String)>> {
        let files = self.tree(commit, Some(".revkit/rules"))?;
        if files.len() > 64 {
            return Err("Trusted rule tree exceeds the file limit".into());
        }
        let mut total = 0;
        let mut rules = Vec::new();
        for entry in files {
            let path = str::from_utf8(&entry.path)?;
            if path == ".revkit/rules" {
                return Err(".revkit/rules must be a tree, not a file or link".into());
            }
            if !path.ends_with(".md") {
                continue;
            }
            let body = self.small_policy_blob(&entry)?;
            total += body.len();
            if total > 32 * 1024 {
                return Err("Trusted rule tree exceeds the byte limit".into());
            }
            rules.push((path.to_owned(), body));
        }
        Ok(rules)
    }

    fn small_policy_blob(&self, entry: &TreeEntry) -> Result<String> {
        if !entry.regular() {
            return Err("Trusted rule or policy source is not a regular blob".into());
        }
        let text = String::from_utf8(self.limited(&["cat-file", "blob", &entry.oid], 32 * 1024)?)?;
        if text.contains('\0') {
            return Err("Trusted policy source is not text".into());
        }
        Ok(text)
    }

    #[cfg(unix)]
    pub(crate) fn materialize_checks(
        &self,
        head: &str,
        root: &Path,
        policy: &crate::policy::Policy,
        deadline: Instant,
    ) -> Result<()> {
        use std::fs::OpenOptions;
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;

        const MAX_TREE: u64 = 32 * 1024 * 1024;
        if !valid_oid(head) {
            return Err("Invalid tree commit".into());
        }
        let bytes = self.limited_until(
            &["ls-tree", "-r", "-z", "--full-tree", head, "--"],
            4 * MAX_BLOB_BYTES,
            deadline,
        )?;
        if bytes.is_empty() {
            return Ok(());
        }
        let records = bytes
            .strip_suffix(b"\0")
            .ok_or("Unterminated Git tree")?
            .split(|byte| *byte == 0);
        if records.clone().count() > 2_000 {
            return Err("Exact check snapshot exceeds the file limit".into());
        }
        let entries = records.map(TreeEntry::parse).collect::<Result<Vec<_>>>()?;
        let mut directories = std::collections::BTreeSet::new();
        let mut remaining = MAX_TREE;
        for entry in entries {
            let path = str::from_utf8(&entry.path)?;
            if !entry.regular() || !safe_path(path) || secret_path(path) || policy.protected(path) {
                return Err(
                    "Exact check snapshot contains a protected or unsupported entry".into(),
                );
            }
            let bytes =
                self.limited_until(&["cat-file", "blob", &entry.oid], remaining, deadline)?;
            remaining -= bytes.len() as u64;
            if !create_snapshot_parents(root, Path::new(path), &mut directories)? {
                return Err("Exact check snapshot contains an aliased directory".into());
            }
            let path = root.join(path);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if entry.mode == "100755" { 0o755 } else { 0o644 })
                .open(path)?
                .write_all(&bytes)?;
            if Instant::now() >= deadline || crate::harness::interrupted() {
                return Err("Exact check snapshot interrupted or exceeded its deadline".into());
            }
        }
        Ok(())
    }

    /// Write the committed head for a reviewer to read. Unlike a check
    /// snapshot, entries the reviewer must not or need not see are omitted and
    /// counted: withheld, secret-looking and unsafe paths, links, blobs over the
    /// preview ceiling, and names this filesystem cannot hold apart. A withheld
    /// file's content is omitted under every name: `withheld` blobs and copies
    /// of a withheld head path. A tree over the file or byte ceiling is an
    /// error, never a partial export.
    #[cfg(unix)]
    pub(crate) fn materialize_review_tree(
        &self,
        head: &str,
        root: &Path,
        policy: &crate::policy::Policy,
        withheld: &std::collections::BTreeSet<String>,
        deadline: Instant,
    ) -> Result<TreeExport> {
        self.export_review_tree(head, root, policy, withheld, deadline, |_| {})
    }

    pub(crate) fn preview_review_tree(
        &self,
        comparison: &Comparison,
        policy: &crate::policy::Policy,
    ) -> Result<TreePreview> {
        #[cfg(unix)]
        {
            // Keep cooperative cancellation active through scratch cleanup, but
            // restore the previous handlers before the caller writes output.
            let preview = crate::harness::with_interrupts(|| {
                let scratch = tempfile::tempdir()?;
                let preview: Result<_> = (|| {
                    let root = scratch.path().join("tree");
                    std::fs::create_dir(&root)?;
                    let deadline = Instant::now() + std::time::Duration::from_secs(60);
                    let read = |args: &[&str], limit| self.limited_until(args, limit, deadline);
                    let withheld = Self::withheld_blobs_with(comparison, policy, &read)?;
                    let mut paths = Vec::new();
                    let export = self.export_review_tree(
                        &comparison.head,
                        &root,
                        policy,
                        &withheld,
                        deadline,
                        |path| paths.push(path.to_owned()),
                    )?;
                    Ok(TreePreview {
                        tree: Self::tree_oid_with(&comparison.head, |args| {
                            Ok(String::from_utf8(read(args, MAX_GIT_READ_BYTES)?)?)
                        })?,
                        paths,
                        omitted_files: export.omitted,
                    })
                })();
                if let Err(error) = scratch.close() {
                    let cleanup =
                        format!("could not remove repository context preview scratch: {error}");
                    return Err(match preview {
                        Ok(_) => cleanup,
                        Err(error) => format!("{error}; {cleanup}"),
                    }
                    .into());
                }
                preview
            })?;
            if crate::harness::interrupted() {
                return Err("Repository context preview interrupted".into());
            }
            Ok(preview)
        }
        #[cfg(not(unix))]
        {
            let _ = (comparison, policy);
            Err("Repository context is unsupported on this platform".into())
        }
    }

    #[cfg(unix)]
    fn export_review_tree(
        &self,
        head: &str,
        root: &Path,
        policy: &crate::policy::Policy,
        withheld: &std::collections::BTreeSet<String>,
        deadline: Instant,
        mut exported: impl FnMut(&str),
    ) -> Result<TreeExport> {
        use std::fs::OpenOptions;
        use std::io::BufRead as _;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt as _;

        const MAX_FILES: usize = 20_000;
        const MAX_TREE: u64 = 64 * MAX_BLOB_BYTES;
        if !valid_oid(head) {
            return Err("Invalid tree commit".into());
        }
        let listing = self.limited_until(
            &["ls-tree", "-r", "-z", "-l", "--full-tree", head, "--"],
            MAX_REVIEW_TREE_LIST_BYTES,
            deadline,
        )?;
        let mut export = TreeExport::default();
        let mut selected = Vec::new();
        let mut guarded = std::collections::BTreeSet::new();
        for record in listing
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
        {
            let offset = record
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or("Invalid Git tree record")?;
            let mut fields = str::from_utf8(&record[..offset])?.split_ascii_whitespace();
            let (Some(mode), Some(kind), Some(oid), Some(size), None) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                return Err("Invalid Git tree record header".into());
            };
            if !valid_oid(oid) {
                return Err("Invalid Git tree record header".into());
            }
            let name = String::from_utf8_lossy(&record[offset + 1..]);
            if secret_path(&name) || policy.protected(&name) {
                guarded.insert(oid);
            }
            let regular = kind == "blob" && matches!(mode, "100644" | "100755");
            let Some(path) = str::from_utf8(&record[offset + 1..]).ok().filter(|path| {
                regular && safe_path(path) && !secret_path(path) && !policy.protected(path)
            }) else {
                export.omitted += 1;
                continue;
            };
            // Git lists no size for a blob it cannot read. That is a broken
            // repository, not a file to leave out.
            let size = size
                .parse::<u64>()
                .map_err(|_| "Git could not read a file for the repository context")?;
            if size > MAX_BLOB_BYTES {
                export.omitted += 1;
                continue;
            }
            selected.push((mode == "100755", oid, size, path));
        }
        // An empty blob has no content to keep back.
        let listed = selected.len();
        selected.retain(|(_, oid, size, _)| {
            *size == 0 || !(guarded.contains(oid) || withheld.contains(*oid))
        });
        export.omitted += listed - selected.len();
        if selected.len() > MAX_FILES
            || selected.iter().map(|(_, _, size, _)| size).sum::<u64>() > MAX_TREE
        {
            return Err(
                "Repository context exceeds its export ceiling (20,000 files or 64 MiB); use --context diff"
                    .into(),
            );
        }
        // One object reader for the whole tree, answered in request order.
        let mut child = self
            .command(&["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let mut requests = child.stdin.take().expect("piped stdin");
        let mut blobs = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
        let reader = libc::pid_t::try_from(child.id())?;
        let kill_reader = move || {
            // Kill inherited pipe holders as well as Git. The owner reaps the
            // group leader only after joining the watchdog and signaling it.
            unsafe { libc::kill(-reader, libc::SIGKILL) };
        };
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let done = std::sync::Arc::clone(&done);
            std::thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    if Instant::now() >= deadline || crate::harness::interrupted() {
                        kill_reader();
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            })
        };
        let mut directories = std::collections::BTreeSet::new();
        let written = (|| -> Result<()> {
            let mut header = String::new();
            let mut bytes = Vec::new();
            for (executable, oid, size, path) in selected {
                if Instant::now() >= deadline || crate::harness::interrupted() {
                    return Err(
                        "Repository context export interrupted or exceeded its deadline".into(),
                    );
                }
                writeln!(requests, "{oid}")?;
                requests.flush()?;
                header.clear();
                blobs.read_line(&mut header)?;
                if header.trim_end() != format!("{oid} blob {size}") {
                    return Err(
                        "Git returned an unexpected object for the repository context".into(),
                    );
                }
                // The record is the blob followed by one newline.
                bytes.resize(usize::try_from(size)? + 1, 0);
                blobs.read_exact(&mut bytes)?;
                if !create_snapshot_parents(root, Path::new(path), &mut directories)? {
                    export.omitted += 1;
                    continue;
                }
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(if executable { 0o755 } else { 0o644 })
                    .open(root.join(path))
                {
                    Ok(mut file) => file.write_all(&bytes[..bytes.len() - 1])?,
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        export.omitted += 1;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                export.files += 1;
                exported(path);
            }
            Ok(())
        })();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = watchdog.join();
        drop(requests);
        kill_reader();
        let _ = child.wait();
        if Instant::now() >= deadline || crate::harness::interrupted() {
            return Err("Repository context export interrupted or exceeded its deadline".into());
        }
        written?;
        Ok(export)
    }
}

fn inherited_git_override(name: &str) -> bool {
    name.starts_with("GIT_CONFIG")
        || matches!(
            name,
            "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                | "GIT_OBJECT_DIRECTORY"
                | "GIT_DIR"
                | "GIT_WORK_TREE"
                | "GIT_IMPLICIT_WORK_TREE"
                | "GIT_GRAFT_FILE"
                | "GIT_INDEX_FILE"
                | "GIT_NO_REPLACE_OBJECTS"
                | "GIT_REPLACE_REF_BASE"
                | "GIT_PREFIX"
                | "GIT_SHALLOW_FILE"
                | "GIT_COMMON_DIR"
                | "GIT_CEILING_DIRECTORIES"
                | "GIT_DISCOVERY_ACROSS_FILESYSTEM"
                | "GIT_INTERNAL_SUPER_PREFIX"
                | "GIT_LITERAL_PATHSPECS"
                | "GIT_GLOB_PATHSPECS"
                | "GIT_NOGLOB_PATHSPECS"
                | "GIT_ICASE_PATHSPECS"
                | "GIT_DIFF_OPTS"
        )
}

/// What a reviewer tree export wrote and left out.
#[derive(Default)]
pub(crate) struct TreeExport {
    pub(crate) files: usize,
    pub(crate) omitted: usize,
}

#[derive(Serialize)]
pub(crate) struct TreePreview {
    pub(crate) tree: String,
    pub(crate) paths: Vec<String>,
    pub(crate) omitted_files: usize,
}

/// Create the parent directories of one snapshot path. `Ok(false)` means a
/// parent already exists under another spelling on this filesystem.
#[cfg(unix)]
fn create_snapshot_parents(
    root: &Path,
    path: &Path,
    directories: &mut std::collections::BTreeSet<PathBuf>,
) -> Result<bool> {
    let mut relative = PathBuf::new();
    for component in path
        .parent()
        .ok_or("Missing check snapshot parent")?
        .components()
    {
        relative.push(component);
        if directories.contains(&relative) {
            continue;
        }
        match std::fs::create_dir(root.join(&relative)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        directories.insert(relative.clone());
    }
    Ok(true)
}

struct Delta<'a> {
    sides: [(&'a str, &'a str); 2],
    change: &'static str,
}

impl<'a> Delta<'a> {
    fn parse(header: &'a str) -> Result<Self> {
        let header = header
            .strip_prefix(':')
            .ok_or("Invalid raw Git diff header")?;
        let mut fields = header.split_ascii_whitespace();
        let (Some(old_mode), Some(new_mode), Some(old), Some(new), Some(status), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err("Incomplete raw Git diff header".into());
        };
        if !valid_oid(old) || !valid_oid(new) {
            return Err("Invalid Git diff object ID".into());
        }
        let change = match status {
            "A" => "added",
            "M" => "modified",
            "D" => "deleted",
            "T" => "type_changed",
            rename
                if rename
                    .strip_prefix('R')
                    .is_some_and(|score| score.parse::<u8>().is_ok_and(|score| score <= 100)) =>
            {
                "renamed"
            }
            _ => return Err(format!("Unsupported Git diff status {status:?}").into()),
        };
        Ok(Self {
            sides: [(old_mode, old), (new_mode, new)],
            change,
        })
    }
}

fn next_path<'a>(records: &mut impl Iterator<Item = &'a [u8]>) -> Result<&'a [u8]> {
    records
        .next()
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "Missing Git diff path".into())
}

impl Delta<'_> {
    fn blob(&self, side: usize) -> Option<String> {
        let (mode, oid) = self.sides[side];
        (mode != "000000").then(|| oid.to_owned())
    }
}

struct TreeEntry {
    mode: String,
    kind: String,
    oid: String,
    path: Vec<u8>,
}

impl TreeEntry {
    fn parse(record: &[u8]) -> Result<Self> {
        let offset = record
            .iter()
            .position(|b| *b == b'\t')
            .ok_or("Invalid Git tree record")?;
        let (header, path) = record.split_at(offset);
        let mut fields = str::from_utf8(header)?.split_ascii_whitespace();
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some(mode), Some(kind), Some(oid), None) if valid_oid(oid) => Ok(Self {
                mode: mode.to_owned(),
                kind: kind.to_owned(),
                oid: oid.to_owned(),
                path: path[1..].to_vec(),
            }),
            _ => Err("Invalid Git tree record header".into()),
        }
    }

    fn regular(&self) -> bool {
        self.kind == "blob" && matches!(self.mode.as_str(), "100644" | "100755")
    }
}

fn safe_path(path: &str) -> bool {
    path.split('/').all(|part| {
        !part.eq_ignore_ascii_case(".git")
            && matches!(
                Path::new(part).components().next(),
                Some(Component::Normal(_))
            )
            && !part.contains(['\\', ':'])
    })
}

fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn excluded(reason: &'static str) -> Selection {
    Selection::Excluded { reason }
}

fn secret_path(path: &str) -> bool {
    path.split('/').any(|component| {
        let name = component.as_bytes();
        [
            ".env",
            ".netrc",
            ".npmrc",
            ".pypirc",
            "credentials.json",
            "id_rsa",
            "id_ed25519",
        ]
        .iter()
        .any(|entry| name.eq_ignore_ascii_case(entry.as_bytes()))
            || name
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b".env."))
            || name.last_chunk::<4>().is_some_and(|suffix| {
                [b".pem", b".key", b".pfx", b".p12"]
                    .iter()
                    .any(|entry| suffix.eq_ignore_ascii_case(*entry))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_and_diff_overrides_are_removed() {
        for name in [
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_IMPLICIT_WORK_TREE",
            "GIT_PREFIX",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_GRAFT_FILE",
            "GIT_INDEX_FILE",
            "GIT_SHALLOW_FILE",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_REPLACE_REF_BASE",
            "GIT_CONFIG",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_GLOBAL",
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
            "GIT_DIFF_OPTS",
        ] {
            assert!(inherited_git_override(name), "{name}");
        }
        assert!(!inherited_git_override("PATH"));
        let git = Git {
            cwd: PathBuf::from("."),
            prefix: String::new(),
        };
        let command = git.command(&["rev-parse", "HEAD"]);
        let variables: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            variables.get(std::ffi::OsStr::new("GIT_NO_LAZY_FETCH")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            variables.get(std::ffi::OsStr::new("GIT_ALLOW_PROTOCOL")),
            Some(&Some(std::ffi::OsStr::new("")))
        );
        assert!(!command.get_args().any(|arg| arg == "--no-lazy-fetch"));
    }

    #[test]
    fn ambiguous_additions_never_read_or_expose_blobs() {
        let read = |_: &[&str], _| panic!("withheld entries must not read a blob");
        let policy = crate::policy::Policy::load(None, None, Vec::new(), None).unwrap();
        let zero = "0000000000000000000000000000000000000000";
        let missing = "1111111111111111111111111111111111111111";
        let delta = Delta {
            sides: [("000000", zero), ("100644", missing)],
            change: "added",
        };
        let mut remaining = MAX_CLASSIFICATION_BYTES;
        let protected =
            Git::file(&read, &delta, None, b".env", &policy, &mut remaining, true).unwrap();
        assert!(matches!(
            protected.scope,
            Selection::Excluded {
                reason: "secret_path"
            }
        ));
        for path in [b"public.txt".as_slice(), b"non-utf8-\xff"] {
            let file = Git::file(&read, &delta, None, path, &policy, &mut remaining, true).unwrap();
            assert!(matches!(
                file.scope,
                Selection::Excluded {
                    reason: "ambiguous_protected_rename"
                }
            ));
            assert!(file.path.is_none() && file.path_bytes_hex.is_none());
            assert!(file.old_blob.is_none() && file.new_blob.is_none());
        }
        assert_eq!(remaining, MAX_CLASSIFICATION_BYTES);

        let renamed = Delta {
            sides: [("100644", missing), ("100644", missing)],
            change: "renamed",
        };
        let file = Git::file(
            &read,
            &renamed,
            Some(b".env"),
            b"public.txt",
            &policy,
            &mut remaining,
            true,
        )
        .unwrap();
        assert!(matches!(
            file.scope,
            Selection::Excluded {
                reason: "secret_path"
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_directories_follow_filesystem_alias_semantics() {
        for (first, second) in [("src", "SRC"), ("caf\u{e9}", "cafe\u{301}")] {
            let root = tempfile::tempdir().unwrap();
            let mut directories = std::collections::BTreeSet::new();
            create_snapshot_parents(root.path(), &Path::new(first).join("one"), &mut directories)
                .unwrap();
            create_snapshot_parents(root.path(), &Path::new(first).join("two"), &mut directories)
                .unwrap();
            let aliases = root.path().join(second).exists();
            let result = create_snapshot_parents(
                root.path(),
                &Path::new(second).join("three"),
                &mut directories,
            );
            // An alias is reported, not created; the caller decides what it means.
            assert_eq!(result.unwrap(), !aliases, "{first:?} and {second:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn expired_snapshot_deadline_refuses_git_execution() {
        let root = tempfile::tempdir().unwrap();
        let git = Git {
            cwd: root.path().to_owned(),
            prefix: String::new(),
        };
        let policy = crate::policy::Policy::load(None, None, Vec::new(), None).unwrap();
        let error = git
            .materialize_checks(
                "1111111111111111111111111111111111111111",
                root.path(),
                &policy,
                Instant::now(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("deadline"));
    }
}
