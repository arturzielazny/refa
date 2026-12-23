//! The only code that writes to a repository. Every write is backed up first.
//!
//! Backups live outside the repository, in `$XDG_STATE_HOME/refa`, so cleaning or resetting
//! the repository cannot lose them. A run records what it is about to do before doing it,
//! which means even a killed process leaves enough behind for `refa undo`.

use std::env;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::sources::Change;

const MANIFEST: &str = "manifest.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Writing or verifying. Seen from outside, it means the run was interrupted.
    Pending,
    Applied,
    RolledBack,
    Undone,
}

#[derive(Debug, Serialize, Deserialize)]
struct Backup {
    blob: String,
    hash: String,
    mode: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    /// Path relative to the workspace root.
    path: PathBuf,
    /// The file as it was before this run; `None` if it did not exist.
    before: Option<Backup>,
    /// Hashes of every version this run wrote; `None` stands for "deleted".
    written: Vec<Option<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    root: PathBuf,
    command: String,
    status: Status,
    records: Vec<Record>,
    created_dirs: Vec<PathBuf>,
}

/// Where files may be written.
#[derive(Debug, Clone)]
pub struct Fence {
    pub root: PathBuf,
    pub target_dir: PathBuf,
}

impl Fence {
    /// Checks that `path` is an ordinary Rust source file of this workspace.
    ///
    /// # Errors
    ///
    /// Fails for anything outside the workspace root, inside `target` or a hidden directory,
    /// behind a symlink, in a nested repository, read-only, or not ending in `.rs`.
    pub fn check(&self, path: &Path) -> Result<()> {
        let shown = path.display();
        let Ok(relative) = path.strip_prefix(&self.root) else {
            bail!("refusing to write outside the workspace: {shown}");
        };
        ensure!(
            relative
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
            "refusing to write to an unusual path: {shown}"
        );
        ensure!(
            path.extension().is_some_and(|e| e == "rs"),
            "refusing to write to something that is not a Rust file: {shown}"
        );
        ensure!(
            !path.starts_with(&self.target_dir),
            "refusing to write to build output: {shown}"
        );
        let mut current = self.root.clone();
        for part in relative.components() {
            ensure!(
                !part.as_os_str().to_string_lossy().starts_with('.'),
                "refusing to write to a hidden path: {shown}"
            );
            current.push(part);
            let Ok(meta) = fs::symlink_metadata(&current) else {
                break;
            };
            ensure!(
                !meta.is_symlink(),
                "refusing to write through a symlink: {shown}"
            );
            if meta.is_dir() {
                ensure!(
                    fs::symlink_metadata(current.join(".git")).is_err(),
                    "refusing to write into a nested repository or submodule: {shown}"
                );
            } else {
                ensure!(
                    meta.is_file(),
                    "refusing to replace a special file: {shown}"
                );
                ensure!(
                    !meta.permissions().readonly(),
                    "the file is read-only: {shown}"
                );
            }
        }
        Ok(())
    }
}

/// The state directory of one workspace, locked for as long as this value lives.
#[derive(Debug)]
pub struct State {
    dir: PathBuf,
    fence: Fence,
    _lock: File,
}

impl State {
    /// Like [`State::open`], but creates nothing if this workspace has no backups yet.
    pub fn open_existing(fence: Fence) -> Result<Option<Self>> {
        if state_dir(&fence)?.is_dir() {
            Self::open(fence).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Opens and locks the state directory.
    ///
    /// # Errors
    ///
    /// Fails if it cannot be created or if another `refa` is working on this workspace.
    pub fn open(fence: Fence) -> Result<Self> {
        let dir = state_dir(&fence)?;
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating the backup directory {}", dir.display()))?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        let lock = File::create(dir.join("lock")).context("creating the lock file")?;
        if lock.try_lock().is_err() {
            bail!("another refa is already working on this workspace; try again when it is done");
        }
        Ok(Self {
            dir,
            fence,
            _lock: lock,
        })
    }

    fn runs(&self) -> Result<Vec<PathBuf>> {
        let mut runs: Vec<PathBuf> = fs::read_dir(&self.dir)?
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.join(MANIFEST).is_file())
            .collect();
        runs.sort();
        Ok(runs)
    }

    /// The newest run that `undo` would revert.
    pub fn latest(&self) -> Result<Option<Journal>> {
        for dir in self.runs()?.into_iter().rev() {
            let text = fs::read_to_string(dir.join(MANIFEST))?;
            let manifest: Manifest = serde_json::from_str(&text)
                .with_context(|| format!("reading {}", dir.join(MANIFEST).display()))?;
            ensure!(
                manifest.root == self.fence.root,
                "backup belongs to another workspace"
            );
            if matches!(manifest.status, Status::Pending | Status::Applied) {
                return Ok(Some(Journal {
                    dir,
                    manifest,
                    fence: self.fence.clone(),
                }));
            }
        }
        Ok(None)
    }

    /// Checks that the previous run ended properly.
    ///
    /// # Errors
    ///
    /// Fails if it was killed half way, because its backup must be restored first.
    pub fn check_ready(&self) -> Result<()> {
        if let Some(last) = self.latest()?
            && last.manifest.status == Status::Pending
        {
            bail!(
                "a previous run was interrupted before it finished ({}); run `refa undo` first",
                last.manifest.command
            );
        }
        Ok(())
    }

    /// Starts a new run. Nothing in the repository changes yet.
    pub fn begin(&self, command: String) -> Result<Journal> {
        self.check_ready()?;
        let next = self
            .runs()?
            .last()
            .and_then(|p| p.file_name()?.to_str()?.parse::<u32>().ok())
            .map_or(1, |n| n + 1);
        let dir = self.dir.join(format!("{next:06}"));
        fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let manifest = Manifest {
            root: self.fence.root.clone(),
            command,
            status: Status::Pending,
            records: Vec::new(),
            created_dirs: Vec::new(),
        };
        let journal = Journal {
            dir,
            manifest,
            fence: self.fence.clone(),
        };
        journal.save()?;
        Ok(journal)
    }
}

/// The record of one run: what was there before, and what was written.
#[derive(Debug)]
pub struct Journal {
    dir: PathBuf,
    manifest: Manifest,
    fence: Fence,
}

/// The result of putting files back.
#[derive(Debug, Default)]
pub struct Restored {
    pub files: usize,
    /// Files that somebody else changed after this run wrote them. They are left alone.
    pub conflicts: Vec<PathBuf>,
}

impl Journal {
    pub fn command(&self) -> &str {
        &self.manifest.command
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn save(&self) -> Result<()> {
        let text = serde_json::to_vec_pretty(&self.manifest)?;
        write_atomically(&self.dir.join(MANIFEST), &text, 0o600)
    }

    pub fn finish(&mut self, status: Status) -> Result<()> {
        self.manifest.status = status;
        self.save()
    }

    /// Backs up and then writes `changes`.
    ///
    /// All checks and backups happen before the first write.
    ///
    /// # Errors
    ///
    /// Fails without writing anything if a path is off limits, or if a file is no longer what
    /// it was when the change was planned.
    pub fn write(&mut self, changes: &[Change]) -> Result<()> {
        for change in changes {
            self.fence.check(&change.path)?;
            ensure!(
                read_if_exists(&change.path)? == change.before,
                "{} was changed by something else in the meantime; nothing was written to it",
                change.path.display()
            );
        }
        for change in changes {
            let relative = change.path.strip_prefix(&self.fence.root)?.to_owned();
            let written = change.after.as_deref().map(hash);
            if let Some(record) = self
                .manifest
                .records
                .iter_mut()
                .find(|r| r.path == relative)
            {
                record.written.push(written);
                continue;
            }
            let before = match &change.before {
                None => None,
                Some(bytes) => {
                    let blob = format!("{:05}.rs", self.manifest.records.len());
                    let mode = fs::metadata(&change.path)?.permissions().mode();
                    write_atomically(&self.dir.join(&blob), bytes, 0o600)?;
                    Some(Backup {
                        blob,
                        hash: hash(bytes),
                        mode,
                    })
                }
            };
            self.manifest.records.push(Record {
                path: relative,
                before,
                written: vec![written],
            });
        }
        for change in changes.iter().filter(|c| c.after.is_some()) {
            for dir in missing_dirs(&change.path) {
                let relative = dir.strip_prefix(&self.fence.root)?.to_owned();
                if !self.manifest.created_dirs.contains(&relative) {
                    self.manifest.created_dirs.push(relative);
                }
            }
        }
        // From here on the backup is complete, so any failure can be undone.
        self.save()?;
        for change in changes {
            match &change.after {
                Some(bytes) => {
                    let parent = change.path.parent().context("file without a directory")?;
                    fs::create_dir_all(parent)?;
                    let mode = fs::metadata(&change.path).map_or(0o644, |m| m.permissions().mode());
                    write_atomically(&change.path, bytes, mode)?;
                }
                None => {
                    fs::remove_file(&change.path)
                        .with_context(|| format!("removing {}", change.path.display()))?;
                    // `remove_dir` only ever succeeds on an empty directory.
                    if let Some(parent) = change.path.parent() {
                        let _ = fs::remove_dir(parent);
                    }
                }
            }
        }
        Ok(())
    }

    /// Files that no longer have content this run knows about.
    pub fn conflicts(&self) -> Result<Vec<PathBuf>> {
        let mut conflicts = Vec::new();
        for record in &self.manifest.records {
            let current = read_if_exists(&self.fence.root.join(&record.path))?;
            let current = current.as_deref().map(hash);
            let original = record.before.as_ref().map(|b| b.hash.clone());
            if current != original && !record.written.contains(&current) {
                conflicts.push(record.path.clone());
            }
        }
        Ok(conflicts)
    }

    /// Puts every file back to its exact previous bytes, except files changed by others.
    pub fn restore(&mut self, status: Status) -> Result<Restored> {
        let mut result = Restored {
            files: 0,
            conflicts: self.conflicts()?,
        };
        for record in &self.manifest.records {
            if result.conflicts.contains(&record.path) {
                continue;
            }
            let path = self.fence.root.join(&record.path);
            self.fence.check(&path)?;
            match &record.before {
                Some(backup) => {
                    let bytes = fs::read(self.dir.join(&backup.blob))
                        .with_context(|| format!("reading the backup of {}", path.display()))?;
                    ensure!(
                        hash(&bytes) == backup.hash,
                        "the backup of {} is damaged",
                        path.display()
                    );
                    if read_if_exists(&path)?.as_deref() != Some(&bytes) {
                        fs::create_dir_all(path.parent().context("file without a directory")?)?;
                        write_atomically(&path, &bytes, backup.mode)?;
                        result.files += 1;
                    }
                }
                None if path.exists() => {
                    fs::remove_file(&path)?;
                    result.files += 1;
                }
                None => {}
            }
        }
        for dir in self.manifest.created_dirs.iter().rev() {
            // Fails, as intended, if anything else has been put there.
            let _ = fs::remove_dir(self.fence.root.join(dir));
        }
        self.finish(status)?;
        Ok(result)
    }
}

fn base_dir() -> Result<PathBuf> {
    let absolute = |name: &str| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if let Some(dir) = absolute("REFA_STATE_DIR") {
        return Ok(dir);
    }
    if let Some(dir) = absolute("XDG_STATE_HOME") {
        return Ok(dir.join("refa"));
    }
    let home = absolute("HOME").context("HOME is not set, so there is no place for backups")?;
    Ok(home.join(".local/state/refa"))
}

/// The backup directory of one workspace.
fn state_dir(fence: &Fence) -> Result<PathBuf> {
    let base = base_dir()?;
    ensure!(
        !base.starts_with(&fence.root),
        "the backup directory {} must not be inside the workspace",
        base.display()
    );
    let name = fence.root.file_name().unwrap_or_default().to_string_lossy();
    let hash = hash(fence.root.as_os_str().as_encoded_bytes());
    Ok(base.join(format!("{name}-{}", &hash[..12])))
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The directories that must be created for `path`, outermost first.
fn missing_dirs(path: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path
        .ancestors()
        .skip(1)
        .take_while(|d| !d.exists())
        .map(Path::to_owned)
        .collect();
    dirs.reverse();
    dirs
}

/// Writes through a temporary file, so readers see the old or the new content, never half.
fn write_atomically(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let name = path
        .file_name()
        .context("file without a name")?
        .to_string_lossy();
    let temp = path.with_file_name(format!(".{name}.refa-{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&temp, path)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&temp);
        anyhow::Error::new(e).context(format!("writing {}", path.display()))
    })
}
