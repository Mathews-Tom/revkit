//! Private worktree-local append-only record storage.
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Serialize, de::DeserializeOwned};

use crate::{Result, snapshot::Git};

const MAX_RECORD: usize = 64 * 1024;
const MAX_RECORDS: usize = 1000;

pub(crate) fn valid_record_id(prefix: &str, id: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Read an atomically published append-only record without creating a lock or directory.
pub(crate) fn load_append_only<T: DeserializeOwned>(
    git: &Git,
    name: &str,
    prefix: &str,
    id: &str,
    limit: usize,
) -> Result<T> {
    if !valid_record_id(prefix, id) {
        return Err("Invalid local record ID".into());
    }
    let root = git.git_dir()?.join("revkit");
    let dir = root.join(name);
    if !directory(&root, false)? || !directory(&dir, false)? {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
    }
    let bytes = read_regular(&dir.join(format!("{id}.json")), limit)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn directory(path: &Path, create: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err("Private state path is not a directory".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(false);
            }
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(path) {
                Ok(()) => Ok(true),
                Err(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists
                        && fs::symlink_metadata(path)?.is_dir() =>
                {
                    Ok(true)
                }
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) struct Store {
    dir: PathBuf,
    prefix: &'static str,
    record_limit: usize,
    _lock: fs::File,
}

impl Store {
    pub(crate) fn open(
        git: &Git,
        name: &'static str,
        prefix: &'static str,
        create: bool,
    ) -> Result<Option<Self>> {
        let root = git.git_dir()?.join("revkit");
        if !directory(&root, create)? {
            return Ok(None);
        }
        let dir = root.join(name);
        if !directory(&dir, create)? {
            return Ok(None);
        }
        // Hold a per-store lock across count checks, reads, pruning, and publication.
        // Do not remove the lock file: waiters must always lock the same inode.
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let lock = options.open(dir.join("lock"))?;
        if !lock.metadata()?.is_file() {
            return Err("Local record lock must be a regular file".into());
        }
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
        Ok(Some(Self {
            dir,
            prefix,
            record_limit: MAX_RECORD,
            _lock: lock,
        }))
    }

    fn valid_id(&self, id: &str) -> bool {
        valid_record_id(self.prefix, id)
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        if !self.valid_id(id) {
            return Err("Invalid local record ID".into());
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    pub(crate) fn ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| self.valid_id(id))
            {
                if !entry.file_type()?.is_file() {
                    return Err("Local record is not regular".into());
                }
                if ids.len() >= MAX_RECORDS {
                    return Err("Local record count exceeds its bound".into());
                }
                ids.push(id.to_owned());
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    pub(crate) fn with_record_limit(mut self, bytes: usize) -> Self {
        self.record_limit = bytes;
        self
    }

    pub(crate) fn ensure_capacity(&self) -> Result<()> {
        if self.ids()?.len() >= MAX_RECORDS {
            return Err("Local record store is full".into());
        }
        Ok(())
    }

    pub(crate) fn append<T: Serialize>(&self, value: &T) -> Result<String> {
        self.append_with_id(|_| value).map(|(id, _)| id)
    }

    pub(crate) fn append_with_id<T: Serialize>(
        &self,
        build: impl FnOnce(&str) -> T,
    ) -> Result<(String, T)> {
        self.ensure_capacity()?;
        let mut file = tempfile::Builder::new()
            .prefix(self.prefix)
            .rand_bytes(16)
            .tempfile_in(&self.dir)?;
        let id = file
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Invalid local record ID")?
            .to_owned();
        let value = build(&id);
        let encoded = serde_json::to_vec(&value)?;
        if encoded.len() > self.record_limit {
            return Err("Local record exceeds its byte limit".into());
        }
        file.write_all(&encoded)?;
        file.persist_noclobber(self.path(&id)?)?;
        Ok((id, value))
    }

    pub(crate) fn load<T: DeserializeOwned>(&self, id: &str) -> Result<T> {
        Ok(serde_json::from_slice(&read_regular(
            &self.path(id)?,
            self.record_limit,
        )?)?)
    }

    pub(crate) fn remove(&self, id: &str) -> Result<()> {
        fs::remove_file(self.path(id)?)?;
        Ok(())
    }
}

pub(crate) fn open_regular(path: &Path) -> Result<fs::File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err("Expected a regular file".into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err("Expected a regular file".into());
    }
    Ok(file)
}

pub(crate) fn read_regular(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = open_regular(path)?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err("Local file exceeds its byte limit".into());
    }
    Ok(bytes)
}

pub(crate) fn now() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}
