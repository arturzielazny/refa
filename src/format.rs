//! Runs rustfmt on planned text, for code that was already formatted.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::model::Model;
use crate::sources::Sources;
use crate::workspace::Workspace;

/// Formats every changed file that followed rustfmt before.
///
/// Files with their own formatting are left as they are, so the diff shows only the move. A new
/// file follows the file its code came from, which `origins` records.
pub fn changed_files(
    ws: &Workspace,
    sources: &mut Sources,
    origins: &BTreeMap<PathBuf, PathBuf>,
) -> Result<()> {
    let model = Model::build(ws, sources)?;
    for change in sources.changes() {
        let Some(module) = model.modules.iter().find(|m| m.file == change.path) else {
            continue;
        };
        let edition = ws.krates[module.krate].edition.to_string();
        let mut reference = change.path.clone();
        let mut original = sources.first_seen(&reference)?;
        // Several steps may have moved the code, through files that never existed on disk.
        while let Some(origin) = origins.get(&reference) {
            reference.clone_from(origin);
            original = sources.first_seen(&reference)?;
            if original.is_some() {
                break;
            }
        }
        if let Some(original) = original
            && rustfmt(&original, &reference, &edition).as_deref() != Some(&original)
        {
            continue;
        }
        let Some(text) = sources.text(&change.path)? else {
            continue;
        };
        if let Some(formatted) = rustfmt(&text, &change.path, &edition) {
            sources.set(&change.path, formatted)?;
        }
    }
    Ok(())
}

/// Formats through stdin, so rustfmt never writes a file itself.
fn rustfmt(text: &str, path: &Path, edition: &str) -> Option<String> {
    // rustfmt looks for its configuration from the working directory upwards.
    let dir = path.ancestors().skip(1).find(|d| d.is_dir())?;
    let mut child = Command::new("rustfmt")
        .args(["--edition", edition, "--emit", "stdout", "--quiet"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let input = text.to_owned();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output().ok()?;
    writer.join().ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .filter(|t| !t.is_empty() || text.trim().is_empty())
}
