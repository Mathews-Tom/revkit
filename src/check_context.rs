//! Bounded, explicitly disclosed observations from the existing trusted checks.
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::plan::digest;
use crate::review::Check;

const PREFIX: &str = "revkit-check-evidence-";
const SUFFIX: &str = ".json";
const RANDOM_BYTES: usize = 12;
const MAX_STREAM_BYTES: usize = 4 * 1024;
pub(crate) const MAX_PREVIEW_BYTES: usize = 16 * 1024;
pub(crate) const MAX_CHECKS: usize = 64;
const MAX_ATTACHMENT_BYTES: usize = 512 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Diagnostics {
    stdout: Preview,
    stderr: Preview,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    captured_bytes: usize,
    omitted_prefix_bytes: usize,
    lossy_utf8: bool,
    tail: String,
}

impl Preview {
    fn capture(bytes: &[u8], remaining: &mut usize) -> Self {
        let retained = bytes.len().min(MAX_STREAM_BYTES).min(*remaining);
        let mut omitted = bytes.len() - retained;
        if omitted != 0 {
            // A byte cap can land inside a valid multi-byte character. Do not
            // report lossiness introduced solely by truncating that character.
            let limit = omitted.saturating_add(3).min(bytes.len());
            while omitted < limit && bytes[omitted] & 0xc0 == 0x80 {
                omitted += 1;
            }
        }
        *remaining -= bytes.len() - omitted;
        let tail = String::from_utf8_lossy(&bytes[omitted..]);
        Self {
            captured_bytes: bytes.len(),
            omitted_prefix_bytes: omitted,
            lossy_utf8: matches!(tail, std::borrow::Cow::Owned(_)),
            tail: tail.into_owned(),
        }
    }
}

impl Diagnostics {
    pub(crate) fn capture(stdout: &[u8], stderr: &[u8], remaining: &mut usize) -> Self {
        // Give diagnostic error output priority over informational output.
        let stderr = Preview::capture(stderr, remaining);
        let stdout = Preview::capture(stdout, remaining);
        Self { stdout, stderr }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub(crate) file: String,
    pub(crate) head: String,
    pub(crate) sha256: String,
    pub(crate) bytes: usize,
    pub(crate) check_count: usize,
}

impl Binding {
    pub(crate) fn valid(&self, head: &str, check_count: usize) -> bool {
        self.head == head
            && self.check_count == check_count
            && (1..=MAX_CHECKS).contains(&check_count)
            && (1..=MAX_ATTACHMENT_BYTES).contains(&self.bytes)
            && crate::runtime::valid_sha256(&self.sha256)
            && self
                .file
                .strip_prefix(PREFIX)
                .and_then(|suffix| suffix.strip_suffix(SUFFIX))
                .is_some_and(|random| {
                    random.len() == RANDOM_BYTES
                        && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
    }

    pub(crate) fn matches(&self, head: &str, checks: &[Check]) -> Result<bool> {
        if !self.valid(head, checks.len()) {
            return Ok(false);
        }
        let bytes = attachment_bytes(head, checks)?;
        Ok(self.bytes == bytes.len() && self.sha256 == digest(&bytes))
    }
}

#[derive(Serialize)]
struct Attachment<'a> {
    kind: &'static str,
    schema_version: u8,
    head: &'a str,
    checks: &'a [Check],
}

fn attachment_bytes(head: &str, checks: &[Check]) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Attachment {
        kind: "runtime_check_evidence",
        schema_version: 1,
        head,
        checks,
    })?)
}

pub(crate) fn attach(root: &Path, head: &str, checks: &[Check]) -> Result<Binding> {
    let bytes = attachment_bytes(head, checks)?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("Check evidence attachment exceeds the byte limit".into());
    }
    // Create a new file in the already-private export, never overwrite a head
    // file, and retain it only for the workspace's lifetime.
    let mut file = tempfile::Builder::new()
        .prefix(PREFIX)
        .suffix(SUFFIX)
        .rand_bytes(RANDOM_BYTES)
        .tempfile_in(root)?;
    file.write_all(&bytes)?;
    let name = file
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("Generated check evidence filename is not UTF-8")?
        .to_owned();
    let binding = Binding {
        file: name,
        head: head.to_owned(),
        sha256: digest(&bytes),
        bytes: bytes.len(),
        check_count: checks.len(),
    };
    if !binding.valid(head, checks.len()) {
        return Err("Invalid check evidence attachment identity".into());
    }
    file.keep()?;
    Ok(binding)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_budget_is_shared_and_reports_every_omission() {
        let mut remaining = MAX_PREVIEW_BYTES;
        let long = vec![b'x'; MAX_STREAM_BYTES + 17];
        for _ in 0..2 {
            let result = Diagnostics::capture(&long, &long, &mut remaining);
            for preview in [result.stdout, result.stderr] {
                assert_eq!(preview.captured_bytes, MAX_STREAM_BYTES + 17);
                assert_eq!(preview.omitted_prefix_bytes, 17);
                assert_eq!(preview.tail.len(), MAX_STREAM_BYTES);
                assert!(!preview.lossy_utf8);
            }
        }
        let exhausted = Diagnostics::capture(b"stdout", b"stderr", &mut remaining);
        assert_eq!(remaining, 0);
        for preview in [exhausted.stdout, exhausted.stderr] {
            assert_eq!(preview.captured_bytes, 6);
            assert_eq!(preview.omitted_prefix_bytes, 6);
            assert!(preview.tail.is_empty());
        }
    }

    #[test]
    fn truncating_valid_utf8_does_not_introduce_a_replacement_character() {
        let input = format!("é{}", "x".repeat(MAX_STREAM_BYTES - 1));
        let mut remaining = MAX_STREAM_BYTES;
        let preview = Preview::capture(input.as_bytes(), &mut remaining);
        assert_eq!(preview.captured_bytes, MAX_STREAM_BYTES + 1);
        assert_eq!(preview.omitted_prefix_bytes, 2);
        assert_eq!(remaining, 1);
        assert_eq!(preview.tail, "x".repeat(MAX_STREAM_BYTES - 1));
        assert!(!preview.lossy_utf8);
    }
}
