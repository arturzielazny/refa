//! Short text output, written to be cheap to read for an agent.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use similar::{ChangeTag, TextDiff};

use crate::session::{Plan, Verdict, stale_mentions};
use crate::workspace::Workspace;

const MAX_LINES: usize = 15;

fn list(out: &mut String, lines: &[String]) {
    for line in lines.iter().take(MAX_LINES) {
        let _ = writeln!(out, "    {line}");
    }
    if lines.len() > MAX_LINES {
        let _ = writeln!(out, "    ... and {} more", lines.len() - MAX_LINES);
    }
}

fn text(bytes: Option<&Vec<u8>>) -> String {
    bytes
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

/// What will change (or has changed), in a few lines.
pub fn summary(ws: &Workspace, plan: &Plan) -> String {
    let effects = &plan.effects;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "moved: {} item(s), {} lines; {} reference(s) rewritten",
        effects.moved_items, effects.moved_lines, effects.references
    );
    let _ = writeln!(out, "files: {}", plan.changes.len());
    let files: Vec<String> = plan
        .changes
        .iter()
        .map(|c| {
            let mark = match (&c.before, &c.after) {
                (None, _) => "A",
                (_, None) => "D",
                _ => "M",
            };
            format!("{mark} {}", ws.display(&c.path))
        })
        .collect();
    list(&mut out, &files);
    out
}

/// Everything the caller should look at after the operation.
pub fn details(ws: &Workspace, plan: &Plan) -> String {
    let effects = &plan.effects;
    let mut out = String::new();
    let mut seen = BTreeSet::new();
    let widened: Vec<String> = effects
        .widened
        .iter()
        .map(|w| format!("{} {}", w.to, w.what))
        .filter(|l| seen.insert(l.clone()))
        .collect();
    if !widened.is_empty() {
        let _ = writeln!(out, "visibility raised:");
        list(&mut out, &widened);
    }
    if !effects.notes.is_empty() {
        let _ = writeln!(out, "please check:");
        list(&mut out, &effects.notes);
    }
    let stale: Vec<String> = stale_mentions(ws, plan, &effects.stale_names)
        .into_iter()
        .map(|(name, places)| {
            let shown = places
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let more = if places.len() > 2 {
                format!(" (+{})", places.len() - 2)
            } else {
                String::new()
            };
            format!("{name}: {shown}{more}")
        })
        .collect();
    if !stale.is_empty() {
        let _ = writeln!(out, "old names still mentioned, not changed:");
        list(&mut out, &stale);
    }
    out
}

pub fn verdict(ws: &Workspace, verdict: &Verdict, check: &str) -> String {
    let mut out = String::new();
    match verdict {
        Verdict::Verified {
            rounds,
            new_warnings,
        } => {
            let _ = writeln!(
                out,
                "APPLIED and verified: {check} passes ({rounds} round(s))"
            );
            if !new_warnings.is_empty() {
                let _ = writeln!(out, "new warnings:");
                let lines: Vec<String> = new_warnings.iter().map(|w| w.show(&ws.root)).collect();
                list(&mut out, &lines);
            }
            let _ = writeln!(out, "revert with: refa undo");
        }
        Verdict::Unverified => {
            let _ = writeln!(
                out,
                "APPLIED, NOT VERIFIED. Unused imports are left in place, and private fields or \
                 trait imports may be missing: run {check}\nrevert with: refa undo"
            );
        }
        Verdict::Broken { errors } => {
            let _ = writeln!(
                out,
                "APPLIED WITH ERRORS, {} left to fix by hand:",
                errors.len()
            );
            list(&mut out, errors);
            let _ = writeln!(out, "revert with: refa undo");
        }
        Verdict::RolledBack {
            reason,
            errors,
            restored,
        } => {
            let _ = writeln!(out, "ROLLED BACK, no changes were kept: {reason}");
            list(&mut out, errors);
            if !errors.is_empty() {
                let _ = writeln!(
                    out,
                    "use --keep-on-error to keep the result and fix these by hand"
                );
            }
            if !restored.conflicts.is_empty() {
                let _ = writeln!(
                    out,
                    "WARNING: these files were edited by something else during the run and were \
                     left as they are:"
                );
                let lines: Vec<String> = restored
                    .conflicts
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                list(&mut out, &lines);
            }
        }
    }
    out
}

/// Tells an agent what `--diff` would cost, so that it can decide before paying.
pub fn diff_size(diff: &str) -> String {
    format!(
        "diff not shown: {} line(s), {:.1} KB; print it with --diff",
        diff.lines().count(),
        diff.len() as f64 / 1000.0
    )
}

/// A unified diff that folds lines which only moved from one place to another.
pub fn diff(ws: &Workspace, plan: &Plan) -> String {
    let mut removed: HashMap<String, usize> = HashMap::new();
    let mut added: HashMap<String, usize> = HashMap::new();
    let texts: Vec<(String, String, String)> = plan
        .changes
        .iter()
        .map(|c| {
            (
                ws.display(&c.path),
                text(c.before.as_ref()),
                text(c.after.as_ref()),
            )
        })
        .collect();
    for (_, old, new) in &texts {
        for change in TextDiff::from_lines(old, new).iter_all_changes() {
            let line = change.value().trim().to_owned();
            match change.tag() {
                ChangeTag::Delete => *removed.entry(line).or_default() += 1,
                ChangeTag::Insert => *added.entry(line).or_default() += 1,
                ChangeTag::Equal => {}
            }
        }
    }
    let mut out = String::new();
    for (name, old, new) in &texts {
        let _ = writeln!(out, "--- {name}");
        for group in TextDiff::from_lines(old, new).grouped_ops(1) {
            let _ = writeln!(
                out,
                "@@ line {}",
                group.first().map_or(0, |o| o.new_range().start) + 1
            );
            let mut folded = 0;
            let diff = TextDiff::from_lines(old, new);
            for change in group
                .iter()
                .flat_map(|op| diff.iter_changes(op).collect::<Vec<_>>())
            {
                let line = change.value().trim_end();
                let other = match change.tag() {
                    ChangeTag::Delete => Some(&added),
                    ChangeTag::Insert => Some(&removed),
                    ChangeTag::Equal => None,
                };
                if other.is_some_and(|o| line.trim().is_empty() || o.contains_key(line.trim())) {
                    folded += 1;
                    continue;
                }
                if folded > 0 {
                    let _ = writeln!(out, "    [{folded} moved lines]");
                    folded = 0;
                }
                let sign = match change.tag() {
                    ChangeTag::Delete => '-',
                    ChangeTag::Insert => '+',
                    ChangeTag::Equal => ' ',
                };
                let _ = writeln!(out, "{sign}{line}");
            }
            if folded > 0 {
                let _ = writeln!(out, "    [{folded} moved lines]");
            }
        }
    }
    out
}
