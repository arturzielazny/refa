//! An in-memory view of the source files. Nothing here ever writes to disk.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use ra_ap_syntax::{Edition, SourceFile};

const BOM: &str = "\u{feff}";

/// How a file is encoded on disk, so that it can be written back the same way.
#[derive(Debug, Clone, Copy, Default)]
struct Encoding {
    bom: bool,
    crlf: bool,
}

#[derive(Debug, Clone, Default)]
struct Entry {
    disk: Option<Vec<u8>>,
    /// What was on disk before this run wrote anything.
    first: Option<Vec<u8>>,
    encoding: Encoding,
    text: Option<Arc<str>>,
    tree: Option<(Edition, SourceFile, usize)>,
}

/// One file whose planned content differs from what is on disk.
#[derive(Debug, Clone)]
pub struct Change {
    pub path: PathBuf,
    /// Exact bytes on disk when the file was read; `None` if it did not exist.
    pub before: Option<Vec<u8>>,
    /// Exact bytes to write; `None` to delete the file.
    pub after: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct Sources {
    files: BTreeMap<PathBuf, Entry>,
}

impl Sources {
    fn entry(&mut self, path: &Path) -> Result<&mut Entry> {
        if !self.files.contains_key(path) {
            let entry = match fs::read(path) {
                Ok(bytes) => {
                    decode(bytes).with_context(|| format!("reading {}", path.display()))?
                }
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    Entry::default()
                }
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            };
            self.files.insert(path.to_owned(), entry);
        }
        Ok(self.files.get_mut(path).expect("entry was just inserted"))
    }

    /// The planned text of a file with `\n` line endings, or `None` if it does not exist.
    pub fn text(&mut self, path: &Path) -> Result<Option<Arc<str>>> {
        Ok(self.entry(path)?.text.clone())
    }

    /// The text the file had on disk, in the same normalized form as [`Sources::text`].
    pub fn original(&mut self, path: &Path) -> Result<Option<String>> {
        let entry = self.entry(path)?;
        entry
            .disk
            .clone()
            .map(|d| Ok(decode(d)?.text.unwrap_or_default().to_string()))
            .transpose()
    }

    /// The text the file had before this run, even if the run has replaced or deleted it since.
    pub fn first_seen(&mut self, path: &Path) -> Result<Option<String>> {
        let first = self.entry(path)?.first.clone();
        let text = first.map(|bytes| Ok(decode(bytes)?.text.unwrap_or_default().to_string()));
        text.transpose()
    }

    pub fn exists(&mut self, path: &Path) -> Result<bool> {
        Ok(self.entry(path)?.text.is_some())
    }

    /// Parses a file and returns the tree with its number of syntax errors.
    pub fn tree(&mut self, path: &Path, edition: Edition) -> Result<Option<(SourceFile, usize)>> {
        let entry = self.entry(path)?;
        let Some(text) = &entry.text else {
            return Ok(None);
        };
        if let Some((cached, tree, errors)) = &entry.tree
            && *cached == edition
        {
            return Ok(Some((tree.clone(), *errors)));
        }
        let parse = SourceFile::parse(text, edition);
        let (tree, errors) = (parse.tree(), parse.errors().len());
        entry.tree = Some((edition, tree.clone(), errors));
        Ok(Some((tree, errors)))
    }

    pub fn set(&mut self, path: &Path, text: String) -> Result<()> {
        let entry = self.entry(path)?;
        if entry.text.as_deref() != Some(&text) {
            entry.text = Some(text.into());
            entry.tree = None;
        }
        Ok(())
    }

    pub fn remove(&mut self, path: &Path) -> Result<()> {
        let entry = self.entry(path)?;
        entry.text = None;
        entry.tree = None;
        Ok(())
    }

    /// Every file whose planned bytes differ from the bytes on disk.
    pub fn changes(&self) -> Vec<Change> {
        let changed = |(path, entry): (&PathBuf, &Entry)| {
            let after = entry.text.as_deref().map(|t| encode(t, entry.encoding));
            (after != entry.disk).then(|| Change {
                path: path.clone(),
                before: entry.disk.clone(),
                after,
            })
        };
        self.files.iter().filter_map(changed).collect()
    }

    /// Drops the planned text of a file in favor of what is on disk.
    pub fn reset(&mut self, path: &Path) -> Result<()> {
        match self.original(path)? {
            Some(text) => self.set(path, text),
            None => self.remove(path),
        }
    }

    /// Goes back to the texts of an earlier copy, keeping track of what is on disk now.
    pub fn revert_to(&mut self, earlier: &Sources) -> Result<()> {
        let paths: Vec<PathBuf> = self.files.keys().cloned().collect();
        for path in paths {
            match earlier.files.get(&path).and_then(|e| e.text.clone()) {
                Some(text) => self.set(&path, text.to_string())?,
                None => self.remove(&path)?,
            }
        }
        Ok(())
    }

    /// Records that `changes` are now on disk, so the next round diffs against them.
    pub fn mark_written(&mut self, changes: &[Change]) {
        for change in changes {
            if let Some(entry) = self.files.get_mut(&change.path) {
                entry.disk.clone_from(&change.after);
            }
        }
    }
}

fn decode(bytes: Vec<u8>) -> Result<Entry> {
    let Ok(text) = std::str::from_utf8(&bytes) else {
        bail!("the file is not valid UTF-8")
    };
    let body = text.strip_prefix(BOM).unwrap_or(text);
    let (all, windows) = (body.matches('\n').count(), body.matches("\r\n").count());
    if windows != 0 && windows != all {
        bail!("the file mixes Windows and Unix line endings; normalize it first");
    }
    let encoding = Encoding {
        bom: body.len() != text.len(),
        crlf: windows != 0,
    };
    let normalized: Arc<str> = if encoding.crlf {
        body.replace("\r\n", "\n").into()
    } else {
        body.into()
    };
    Ok(Entry {
        first: Some(bytes.clone()),
        disk: Some(bytes),
        encoding,
        text: Some(normalized),
        tree: None,
    })
}

fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
    let mut out = String::with_capacity(text.len() + 3);
    if encoding.bom {
        out.push_str(BOM);
    }
    if encoding.crlf {
        out.push_str(&text.replace('\n', "\r\n"))
    } else {
        out.push_str(text)
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_endings_and_bom_survive_a_round_trip() {
        let bytes = "\u{feff}fn a() {}\r\nfn b() {}\r\n".as_bytes().to_vec();
        let entry = decode(bytes.clone()).unwrap();
        assert_eq!(entry.text.as_deref(), Some("fn a() {}\nfn b() {}\n"));
        assert_eq!(
            encode(entry.text.as_deref().unwrap(), entry.encoding),
            bytes
        );
    }

    #[test]
    fn mixed_line_endings_are_refused() {
        assert!(decode(b"a\r\nb\n".to_vec()).is_err());
    }
}
