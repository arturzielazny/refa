//! One run from plan to result: simulate, back up, write, verify, repair, keep or roll back.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

use crate::check::{self, CheckOptions, Diagnostic, Run};
use crate::journal::{Fence, Journal, Restored, State, Status};
use crate::model::Model;
use crate::ops::{self, Effects, Op, Target};
use crate::sources::{Change, Sources};
use crate::workspace::Workspace;
use crate::{format, repair};

/// Enough for long chains of private items; a real fix needs two or three.
const MAX_ROUNDS: usize = 12;

/// New warnings that mean a name in a pattern no longer refers to what it did.
const CHANGED_MEANING: [&str; 3] = [
    "bindings_with_variant_name",
    "non_snake_case",
    "unreachable_patterns",
];

/// What to do when the workspace does not compile after the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnError {
    RollBack,
    Keep,
}

#[derive(Debug, Clone)]
pub enum Verify {
    Skip,
    Check(CheckOptions, OnError),
}

/// The planned change, computed without writing anything.
#[derive(Debug)]
pub struct Plan {
    pub sources: Sources,
    pub effects: Effects,
    pub changes: Vec<Change>,
}

#[derive(Debug)]
pub enum Verdict {
    /// Everything compiles.
    Verified {
        rounds: usize,
        new_warnings: Vec<Diagnostic>,
    },
    /// Written without checking, as requested.
    Unverified,
    /// Written, but these errors remain.
    Broken { errors: Vec<String> },
    /// The errors could not be repaired, so the files are back to what they were.
    RolledBack {
        reason: String,
        errors: Vec<String>,
        restored: Restored,
    },
}

pub fn fence(ws: &Workspace) -> Fence {
    Fence {
        root: ws.root.clone(),
        target_dir: ws.target_dir.clone(),
    }
}

/// Locks the workspace before a run that will write to it.
///
/// # Errors
///
/// Fails if another run is in progress, or if one was killed and must be undone first. Without
/// this check the half-written files would be taken for the real state.
pub fn lock(ws: &Workspace) -> Result<State> {
    let state = State::open(fence(ws))?;
    state.check_ready()?;
    Ok(state)
}

/// The same check for a dry run, which leaves no trace of its own.
pub fn check_ready(ws: &Workspace) -> Result<()> {
    State::open_existing(fence(ws))?.map_or(Ok(()), |state| state.check_ready())
}

/// Simulates all operations in memory.
pub fn plan(ws: &Workspace, target: Option<Target>, ops: &[Op]) -> Result<Plan> {
    let mut sources = Sources::default();
    let mut effects = Effects::default();
    let folders = ops::folders(ws, target, ops);
    for op in ops {
        let done = ops::run(ws, &mut sources, target, &folders, op)
            .with_context(|| format!("cannot do `{op}`; nothing was changed"))?;
        effects.absorb(done);
    }
    format::changed_files(ws, &mut sources, &effects.origins)?;
    let changes = sources.changes();
    let fence = fence(ws);
    for change in &changes {
        fence.check(&change.path)?;
    }
    Ok(Plan {
        sources,
        effects,
        changes,
    })
}

/// Turns Ctrl-C and `kill` into a flag, so a run can roll back instead of dying half way.
fn watch_signals() -> Result<Arc<AtomicBool>> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let flag = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&flag))
            .context("installing signal handlers")?;
    }
    Ok(flag)
}

/// Writes a plan to disk and verifies it.
pub fn apply(
    ws: &Workspace,
    state: &State,
    plan: &mut Plan,
    command: String,
    verify: &Verify,
) -> Result<Verdict> {
    let stop = watch_signals()?;

    let baseline = match verify {
        Verify::Skip => Run::default(),
        Verify::Check(options, _) => {
            let run = check::run(&ws.root, options)?;
            if stop.load(Ordering::Relaxed) {
                bail!("interrupted; nothing was changed");
            }
            if !run.success {
                bail!(
                    "the workspace does not compile before the change, so the result could not \
                     be verified. Nothing was changed. Fix it first, or use --no-verify.\n{}",
                    failure(ws, &run).join("\n")
                );
            }
            run
        }
    };

    let mut journal = state.begin(command)?;
    let written = write(&mut journal, plan);
    if let Err(error) = written {
        let restored = roll_back(&mut journal)?;
        return Ok(Verdict::RolledBack {
            reason: format!("{error:#}"),
            errors: Vec::new(),
            restored,
        });
    }
    let Verify::Check(options, on_error) = verify else {
        journal.finish(Status::Applied)?;
        return Ok(Verdict::Unverified);
    };

    let result = settle(ws, plan, &mut journal, options, &baseline, &stop);
    let (reason, errors) = match result {
        Ok(Settled::Clean {
            rounds,
            new_warnings,
        }) => {
            journal.finish(Status::Applied)?;
            return Ok(Verdict::Verified {
                rounds,
                new_warnings,
            });
        }
        Ok(Settled::Errors(errors)) if *on_error == OnError::Keep => {
            journal.finish(Status::Applied)?;
            return Ok(Verdict::Broken { errors });
        }
        Ok(Settled::Errors(errors)) => ("the result does not compile".to_owned(), errors),
        Ok(Settled::Suspicious(errors)) => (
            "the result compiles, but patterns in it changed their meaning".to_owned(),
            errors,
        ),
        Ok(Settled::Interrupted) => ("interrupted".to_owned(), Vec::new()),
        Err(error) => (format!("{error:#}"), Vec::new()),
    };
    let restored = roll_back(&mut journal)?;
    Ok(Verdict::RolledBack {
        reason,
        errors,
        restored,
    })
}

/// Restores the files. If even that fails, the backup stays available for `refa undo`.
fn roll_back(journal: &mut Journal) -> Result<Restored> {
    let backup = journal.dir().display().to_string();
    journal.restore(Status::RolledBack).with_context(|| {
        format!(
            "the change failed and could not be rolled back completely. Remove the cause below \
             (a full disk, for example) and run `refa undo`. The originals are in {backup}"
        )
    })
}

enum Settled {
    Clean {
        rounds: usize,
        new_warnings: Vec<Diagnostic>,
    },
    Errors(Vec<String>),
    /// It compiles, but these warnings say that it may behave differently.
    Suspicious(Vec<String>),
    Interrupted,
}

fn write(journal: &mut Journal, plan: &mut Plan) -> Result<usize> {
    let changes = plan.sources.changes();
    journal.write(&changes)?;
    plan.sources.mark_written(&changes);
    Ok(changes.len())
}

/// Checks and repairs until the workspace compiles without leftovers.
fn settle(
    ws: &Workspace,
    plan: &mut Plan,
    journal: &mut Journal,
    options: &CheckOptions,
    baseline: &Run,
    stop: &AtomicBool,
) -> Result<Settled> {
    let mut last_good: Option<(Sources, Run)> = None;
    let mut last_failure = Vec::new();
    for round in 1..=MAX_ROUNDS {
        let run = check::run(&ws.root, options)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(Settled::Interrupted);
        }
        let clean = run.success;
        let touched = touched_files(plan);
        if run.compiles() {
            let widened = &mut plan.effects.widened;
            repair::unused_imports(ws, &mut plan.sources, &run, baseline, &touched)?;
            repair::private_interfaces(ws, &mut plan.sources, &run, baseline, widened)?;
        } else {
            let effects = &mut plan.effects;
            repair::errors(ws, &mut plan.sources, &run, effects)?;
        }
        format::changed_files(ws, &mut plan.sources, &plan.effects.origins)?;
        // Keep the state that was just checked, before the repairs above are written.
        let checked = checked_sources(plan)?;
        let repaired = write(journal, plan)? > 0;
        if clean && !repaired {
            // The code compiles, but a constant in a pattern may have turned into a variable.
            let suspicious: Vec<String> = new_warnings(&run, baseline)
                .iter()
                .filter(|w| CHANGED_MEANING.contains(&w.code.as_str()))
                .map(|w| w.show(&ws.root))
                .collect();
            if !suspicious.is_empty() {
                return Ok(Settled::Suspicious(suspicious));
            }
            let new_warnings = new_warnings(&run, baseline);
            return Ok(Settled::Clean {
                rounds: round,
                new_warnings,
            });
        }
        if clean {
            last_good = Some((checked, run));
        } else {
            last_failure = failure(ws, &run);
            if !repaired {
                break;
            }
        }
    }
    // Tidying up can go wrong, for example under a feature nobody enabled. The state before
    // it compiled, so that is the result.
    if let Some((good, run)) = last_good {
        plan.sources.revert_to(&good)?;
        write(journal, plan)?;
        return Ok(Settled::Clean {
            rounds: MAX_ROUNDS,
            new_warnings: new_warnings(&run, baseline),
        });
    }
    Ok(Settled::Errors(last_failure))
}

/// The planned sources as they are on disk right now, without pending repairs.
fn checked_sources(plan: &Plan) -> Result<Sources> {
    let mut sources = plan.sources.clone();
    for change in plan.sources.changes() {
        sources.reset(&change.path)?;
    }
    Ok(sources)
}

/// The files of this run, by their planned paths.
fn touched_files(plan: &Plan) -> BTreeSet<PathBuf> {
    plan.changes
        .iter()
        .filter(|c| c.after.is_some())
        .map(|c| c.path.clone())
        .collect()
}

fn new_warnings(run: &Run, baseline: &Run) -> Vec<Diagnostic> {
    let known: BTreeSet<_> = baseline.lints().map(Diagnostic::key).collect();
    let mut seen = BTreeSet::new();
    run.lints()
        .filter(|w| !known.contains(&w.key()) && w.primary().is_some())
        .filter(|w| seen.insert(w.key()))
        .cloned()
        .collect()
}

/// Error lines without duplicates; normal and test builds report the same ones.
fn failure(ws: &Workspace, run: &Run) -> Vec<String> {
    let mut seen = BTreeSet::new();
    // With real errors around, denied lints are only noise.
    let real = run.errors().next().is_some();
    let lines: Vec<String> = run
        .failures()
        .filter(|d| !real || !d.is_lint())
        .map(|e| e.show(&ws.root))
        .filter(|l| seen.insert(l.clone()))
        .collect();
    if lines.is_empty() {
        vec![run.stderr.clone()]
    } else {
        lines
    }
}

/// Reverts the newest run of this workspace.
pub fn undo(ws: &Workspace) -> Result<(String, Restored)> {
    let state = State::open(fence(ws))?;
    let mut journal = state
        .latest()?
        .context("there is nothing to undo in this workspace")?;
    let conflicts = journal.conflicts()?;
    if !conflicts.is_empty() {
        let list: Vec<String> = conflicts
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect();
        bail!(
            "these files were edited after refa wrote them, so undoing would lose those edits. \
             Nothing was changed.\n{}\nThe originals are in {}",
            list.join("\n"),
            journal.dir().display()
        );
    }
    let command = journal.command().to_owned();
    let restored = journal.restore(Status::Undone)?;
    Ok((command, restored))
}

/// Places outside the module tree that still use an old name, as `file:line`.
pub fn stale_mentions(
    ws: &Workspace,
    plan: &Plan,
    names: &[String],
) -> BTreeMap<String, Vec<String>> {
    // Files in the module tree have been fixed; a `model::` left there means another module.
    let handled: BTreeSet<PathBuf> = Model::build(ws, &mut plan.sources.clone())
        .map(|model| model.modules.into_iter().map(|m| m.file).collect())
        .unwrap_or_default();
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    for entry in ignore::WalkBuilder::new(&ws.root)
        .max_filesize(Some(1 << 20))
        .build()
        .flatten()
    {
        let path = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file())
            || handled.contains(path)
            || path.extension().is_some_and(|e| e == "lock")
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for name in names.iter().collect::<BTreeSet<_>>() {
            for (at, _) in text.match_indices(name.as_str()) {
                let left_ok = !text[..at].ends_with(is_word);
                let right_ok = name.ends_with(':') || !text[at + name.len()..].starts_with(is_word);
                if left_ok && right_ok {
                    let line = text[..at].matches('\n').count() + 1;
                    let place = format!("{}:{line}", ws.display(path));
                    let places = found.entry(name.clone()).or_default();
                    if places.last() != Some(&place) {
                        places.push(place);
                    }
                }
            }
        }
    }
    found
}
