//! Explicitly supplied local observations, not independently authenticated evidence.
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::evidence_format::Object;
use crate::plan::digest;
use crate::snapshot::Comparison;

const PREFIX: &str = "revkit-operator-observations-";
const SUFFIX: &str = ".json";
const RANDOM_BYTES: usize = 12;
const MAX_BYTES: usize = 64 * 1024;
const MAX_OBSERVATIONS: usize = 64;
const MAX_FIELD_BYTES: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    kind: String,
    schema_version: u8,
    #[serde(deserialize_with = "Option::deserialize")]
    base: Option<String>,
    head: String,
    observations: Vec<Object<Observation>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Side {
    Base,
    Head,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ClaimKind {
    Measured,
    Inferred,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    side: Side,
    #[serde(rename = "kind")]
    _kind: ClaimKind,
    environment: String,
    fixture: String,
    scenario: String,
    claim: String,
    limitations: String,
}

fn valid_field(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_FIELD_BYTES
}

pub(crate) struct Input {
    bytes: Vec<u8>,
    count: usize,
}

impl Input {
    pub(crate) fn read(path: &Path, comparison: &Comparison) -> Result<Self> {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err("Observations must be a regular local file".into());
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err("Observations must be a regular local file".into());
        }
        let mut bytes = Vec::new();
        file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err("Observation file exceeds 64 KiB".into());
        }
        // Do not echo arbitrary operator data in parse errors.
        let Object(document): Object<Document> = serde_json::from_slice(&bytes)
            .map_err(|_| "Invalid operator observation JSON schema")?;
        if document.kind != "operator_observations" || document.schema_version != 1 {
            return Err("Unsupported operator observation kind or version".into());
        }
        if document.head != comparison.head || document.base != comparison.base {
            return Err("Observation comparison does not match the reviewed base and head".into());
        }
        let count = document.observations.len();
        if !(1..=MAX_OBSERVATIONS).contains(&count) {
            return Err("Observation file requires between 1 and 64 observations".into());
        }
        for Object(observation) in document.observations {
            if matches!(observation.side, Side::Base) && comparison.base.is_none() {
                return Err("Base observations require a comparison base".into());
            }
            if ![
                &observation.environment,
                &observation.fixture,
                &observation.scenario,
                &observation.claim,
                &observation.limitations,
            ]
            .into_iter()
            .all(|value| valid_field(value))
            {
                return Err("Observation fields must contain 1–4096 bytes of nonblank text".into());
            }
        }
        Ok(Self { bytes, count })
    }

    pub(crate) fn attach(&self, root: &Path, comparison: &Comparison) -> Result<Binding> {
        let mut file = tempfile::Builder::new()
            .prefix(PREFIX)
            .suffix(SUFFIX)
            .rand_bytes(RANDOM_BYTES)
            .tempfile_in(root)?;
        file.write_all(&self.bytes)?;
        let name = file
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Generated observation filename is not UTF-8")?
            .to_owned();
        let binding = Binding {
            file: name,
            base: comparison.base.clone(),
            head: comparison.head.clone(),
            sha256: digest(&self.bytes),
            bytes: self.bytes.len(),
            observation_count: self.count,
        };
        if !binding.valid(comparison) {
            return Err("Invalid operator observation attachment identity".into());
        }
        file.keep()?;
        Ok(binding)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub(crate) file: String,
    pub(crate) base: Option<String>,
    pub(crate) head: String,
    pub(crate) sha256: String,
    pub(crate) bytes: usize,
    pub(crate) observation_count: usize,
}

impl Binding {
    pub(crate) fn valid(&self, comparison: &Comparison) -> bool {
        self.head == comparison.head
            && self.base == comparison.base
            && (1..=MAX_BYTES).contains(&self.bytes)
            && (1..=MAX_OBSERVATIONS).contains(&self.observation_count)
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

    pub(crate) fn matches(&self, input: &Input) -> bool {
        self.bytes == input.bytes.len()
            && self.observation_count == input.count
            && self.sha256 == digest(&input.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_tree_requires_explicit_null_base_and_head_only_observations() {
        let comparison = Comparison {
            requested_base: None,
            base: None,
            head: "a".repeat(40),
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observations.json");
        let mut document = json!({
            "kind": "operator_observations",
            "schema_version": 1,
            "base": null,
            "head": comparison.head,
            "observations": [{
                "side": "head", "kind": "inferred",
                "environment": "browser", "fixture": "new item",
                "scenario": "open item", "claim": "Expected title",
                "limitations": "Not measured"
            }]
        });
        fs::write(&path, document.to_string()).unwrap();
        assert!(Input::read(&path, &comparison).is_ok());
        document["observations"][0]["side"] = json!("base");
        fs::write(&path, document.to_string()).unwrap();
        assert_eq!(
            Input::read(&path, &comparison).err().unwrap().to_string(),
            "Base observations require a comparison base"
        );
        document["observations"][0]["side"] = json!("head");
        document.as_object_mut().unwrap().remove("base");
        fs::write(&path, document.to_string()).unwrap();
        assert_eq!(
            Input::read(&path, &comparison).err().unwrap().to_string(),
            "Invalid operator observation JSON schema"
        );
    }
}
