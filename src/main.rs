//! `refa` moves Rust items and modules, and fixes everything that refers to them.

mod check;
mod edits;
mod format;
mod imports;
mod journal;
mod layout;
mod model;
mod ops;
mod refs;
mod relocate;
mod repair;
mod report;
mod session;
mod sources;
mod workspace;

use std::env;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};

use crate::check::CheckOptions;
use crate::ops::{Op, Target};
use crate::session::{OnError, Verdict, Verify};
use crate::sources::Sources;
use crate::workspace::Workspace;

const ABOUT: &str = "\
Moves Rust items and module files within a crate without retyping them, and updates every path,
`use`, `mod`, `include_str!` and visibility across the workspace (all targets, tests and macros).

Without --apply it previews what would change. With --apply it backs up affected files, writes
them, runs `cargo check --workspace --all-targets`, repairs imports and visibility, and rolls
everything back if the result does not compile. Never runs git and only writes workspace .rs files.";

/// The instructions that `--agentsmd` prints, so they always match the installed version.
const AGENT_GUIDE: &str = include_str!("agents.md");

const EXAMPLES: &str = "\
AI AGENTS: run `refa --agentsmd` once before your first move.

EXAMPLES
  refa items crate::library                                  list items (line, size, signature)
  refa move crate::library::Playlist --to crate::model       move item (with impls) into module
  refa move 'crate::library::*' --to crate::model            merge module into another
  refa mod crate::library --to crate::media::shelf           move or rename a module file
  refa plan steps.txt --apply                                run a batch plan atomically
  refa plan 'mod crate::a -> crate::b::a; move crate::u::X -> crate::b' --apply
  refa undo                                                  restore the last applied run

PATHS start with `crate` (package of current dir, -p, or --bin) or a workspace library name.
Missing destination modules and their `mod` declarations are created automatically.

EXIT CODES
  0 ok    1 refused (nothing written)    2 bad arguments
  3 rolled back (files restored)         4 kept with errors (--keep-on-error)";

const PLAN_AFTER_HELP: &str = "\
PLAN SYNTAX (steps run in order as one atomic change; '#' starts a comment, ';' or newline separates steps)
  mod  crate::library -> crate::media::library
  move crate::util::{round, Seconds} crate::text::show -> crate::media::time

EXAMPLES
  refa plan steps.txt
  refa plan steps.txt --apply
  refa plan 'mod crate::a -> crate::b::a; move crate::c::Foo -> crate::b' --apply
  refa plan - --apply < steps.txt";

#[derive(Debug, Parser)]
#[command(name = "refa", version, about = ABOUT, after_help = EXAMPLES)]
#[command(arg_required_else_help = true, args_conflicts_with_subcommands = true)]
struct Cli {
    /// Print compact Markdown instructions for AI coding agents
    #[arg(long, alias = "agents-md")]
    agentsmd: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List items in module(s) with line number, size and signature
    #[command(override_usage = "refa items [MODULE]... [OPTIONS]")]
    Items {
        /// Module path(s), e.g. crate::library or crate::{library,model} [default: crate]
        #[arg(value_name = "MODULE")]
        modules: Vec<String>,
        #[command(flatten)]
        place: PlaceArgs,
    },
    /// Move items (with their impls) into a destination module, or merge with 'mod::*'
    #[command(override_usage = "refa move <ITEMS>... --to <MODULE> [OPTIONS]")]
    Move {
        /// Item paths: crate::a::Foo, crate::a::{Foo, bar}, or 'crate::a::*' to merge all items
        #[arg(required = true, value_name = "ITEMS")]
        items: Vec<String>,
        /// Destination module that will contain the items (created if missing)
        #[arg(long, value_name = "MODULE")]
        to: String,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Move or rename a module file together with its submodules
    #[command(override_usage = "refa mod <MODULE> --to <NEW_PATH> [OPTIONS]")]
    Mod {
        /// Module file to move or rename (e.g. crate::library)
        #[arg(value_name = "MODULE")]
        module: String,
        /// Full new module path (must not exist yet; to merge, use `refa move 'OLD::*' --to DEST`)
        #[arg(long, value_name = "NEW_PATH")]
        to: String,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Run multiple move/mod steps as one atomic change (from file, '-' stdin, or inline)
    #[command(override_usage = "refa plan <PLAN> [OPTIONS]", after_help = PLAN_AFTER_HELP)]
    Plan {
        /// Plan file path, '-' for stdin, or inline steps ('mod a -> b; move c::D -> b')
        #[arg(value_name = "PLAN")]
        plan: String,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Restore files from the last applied run byte for byte
    Undo {
        /// Path to Cargo.toml instead of discovering from current directory
        #[arg(long, value_name = "PATH")]
        manifest_path: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
struct PlaceArgs {
    /// Package that `crate::` refers to [default: package of current directory]
    #[arg(short, long, value_name = "PACKAGE", help_heading = "Target")]
    package: Option<String>,
    /// Binary target that `crate::` refers to instead of the library
    #[arg(long, value_name = "NAME", help_heading = "Target")]
    bin: Option<String>,
    /// Path to Cargo.toml instead of discovering from current directory
    #[arg(long, value_name = "PATH", help_heading = "Target")]
    manifest_path: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Write changes to disk and verify (default is a dry-run preview)
    #[arg(long)]
    apply: bool,
    /// Print unified diff with moved lines folded (dry run reports its size)
    #[arg(long)]
    diff: bool,
    /// Enable these Cargo features during verification (comma-separated)
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "FEATURES",
        help_heading = "Verification"
    )]
    features: Vec<String>,
    /// Enable all Cargo features during verification
    #[arg(long, help_heading = "Verification")]
    all_features: bool,
    /// Exclude package(s) from verification (comma-separated)
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "PACKAGE",
        help_heading = "Verification"
    )]
    exclude: Vec<String>,
    /// Verify with cargo clippy instead of cargo check
    #[arg(long, help_heading = "Verification")]
    clippy: bool,
    /// Skip cargo check verification (for workspaces that do not compile yet)
    #[arg(
        long,
        conflicts_with_all = ["keep_on_error", "clippy"],
        help_heading = "Verification"
    )]
    no_verify: bool,
    /// Keep written files even if verification fails (exits with code 4)
    #[arg(long, help_heading = "Verification")]
    keep_on_error: bool,
    #[command(flatten)]
    place: PlaceArgs,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(1)
        }
    }
}

fn run(cli: Cli) -> Result<u8> {
    if cli.agentsmd {
        print!("{AGENT_GUIDE}");
        return Ok(0);
    }
    let Some(command) = cli.command else {
        bail!("no command given; see refa --help");
    };
    match command {
        Command::Items { modules, place } => {
            let (ws, target) = locate(&place)?;
            let paths = if modules.is_empty() {
                vec!["crate".to_owned()]
            } else {
                expand_items(&modules.join(" "))?
            };
            let mut sources = Sources::default();
            let many = paths.len() > 1;
            for (index, module) in paths.iter().enumerate() {
                let addr = ops::parse_path(&ws, target, module)?;
                if many {
                    if index > 0 {
                        println!();
                    }
                    println!("{}:", ops::shown(&ws, &addr));
                }
                for line in ops::list_items(&ws, &mut sources, &addr)? {
                    println!("{line}");
                }
            }
            Ok(0)
        }
        Command::Move { items, to, run } => {
            let paths = expand_items(&items.join(" "))?;
            execute(&[Op::Items { items: paths, to }], &run)
        }
        Command::Mod { module, to, run } => execute(&[Op::Module { from: module, to }], &run),
        Command::Plan { plan, run } => {
            let text = read_plan(&plan)?;
            execute(&parse_plan(&text)?, &run)
        }
        Command::Undo { manifest_path } => {
            let cwd = env::current_dir().context("reading the current directory")?;
            let ws = Workspace::load(&cwd, manifest_path.as_deref())?;
            let (command, restored) = session::undo(&ws)?;
            println!("undone: {command}\n{} file(s) restored", restored.files);
            Ok(0)
        }
    }
}

fn read_plan(plan: &str) -> Result<String> {
    if plan == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("reading the plan from stdin")?;
        return Ok(text);
    }
    let path = Path::new(plan);
    if !path.is_file() && (plan.contains("->") || plan.contains('\n')) {
        return Ok(plan.to_owned());
    }
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

fn locate(place: &PlaceArgs) -> Result<(Workspace, Option<Target>)> {
    let cwd = env::current_dir().context("reading the current directory")?;
    let ws = Workspace::load(&cwd, place.manifest_path.as_deref())?;
    let base = match &place.manifest_path {
        Some(path) => cwd.join(path).parent().map_or(cwd.clone(), PathBuf::from),
        None => cwd,
    };
    let base = base.canonicalize().unwrap_or(base);
    let target = Target::choose(&ws, &base, place.package.as_deref(), place.bin.as_deref())?;
    Ok((ws, target))
}

fn execute(ops: &[Op], args: &RunArgs) -> Result<u8> {
    let (ws, target) = locate(&args.place)?;
    let state = if args.apply {
        Some(session::lock(&ws)?)
    } else {
        session::check_ready(&ws)?;
        None
    };
    let mut plan = session::plan(&ws, target, ops)?;
    if plan.changes.is_empty() {
        println!("nothing to change");
        return Ok(0);
    }
    if args.diff {
        print!("{}", report::diff(&ws, &plan));
    }
    print!("{}", report::summary(&ws, &plan));
    let Some(state) = state else {
        print!("{}", report::details(&ws, &plan));
        if !args.diff {
            println!("{}", report::diff_size(&report::diff(&ws, &plan)));
        }
        println!("DRY RUN, nothing was written; add --apply to do it");
        return Ok(0);
    };
    let options = CheckOptions {
        clippy: args.clippy,
        all_features: args.all_features,
        features: args.features.clone(),
        exclude: args.exclude.clone(),
    };
    let check = options.describe(&ws.root);
    let on_error = if args.keep_on_error {
        OnError::Keep
    } else {
        OnError::RollBack
    };
    let verify = if args.no_verify {
        Verify::Skip
    } else {
        Verify::Check(options, on_error)
    };
    let command = ops
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    let verdict = session::apply(&ws, &state, &mut plan, command, &verify)?;
    let code = match &verdict {
        Verdict::RolledBack { .. } => 3,
        Verdict::Broken { .. } => 4,
        Verdict::Verified { .. } | Verdict::Unverified => 0,
    };
    if code != 3 {
        print!("{}", report::details(&ws, &plan));
    }
    print!("{}", report::verdict(&ws, &verdict, &check));
    Ok(code)
}

/// Splits whitespace/comma-separated paths and expands `a::{B, C}` groups.
fn expand_items(text: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for item in split_items(text) {
        out.extend(expand(&item)?);
    }
    Ok(out)
}

/// Turns `a::{B, C}` into `a::B` and `a::C`.
fn expand(path: &str) -> Result<Vec<String>> {
    let Some((prefix, rest)) = path.split_once('{') else {
        ensure!(
            !path.contains('}'),
            "cannot read `{path}`; write it as crate::module::{{A, B}}"
        );
        return Ok(vec![path.to_owned()]);
    };
    let Some(names) = rest.strip_suffix('}').filter(|n| !n.contains(['{', '}'])) else {
        bail!("cannot read `{path}`; write it as crate::module::{{A, B}}");
    };
    let out: Vec<String> = names
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| format!("{prefix}{n}"))
        .collect();
    ensure!(
        !out.is_empty(),
        "cannot read `{path}`; write it as crate::module::{{A, B}}"
    );
    Ok(out)
}

fn parse_plan(text: &str) -> Result<Vec<Op>> {
    let mut ops = Vec::new();
    for (index, line) in text.lines().enumerate() {
        // `#` starts a comment, except in raw names like `r#type`.
        let end = line
            .match_indices('#')
            .map(|(at, _)| at)
            .find(|&at| at == 0 || line[..at].ends_with(char::is_whitespace));
        let line = line[..end.unwrap_or(line.len())].trim();
        if line.is_empty() {
            continue;
        }
        let number = index + 1;
        for step in split_steps(line) {
            let step = step.trim();
            if step.is_empty() {
                continue;
            }
            let parsed = step.split_once("->").and_then(|(left, to)| {
                let (verb, from) = left.trim().split_once(char::is_whitespace)?;
                Some((verb, from.trim(), to.trim().to_owned()))
            });
            let Some((verb, from, to)) =
                parsed.filter(|(_, from, to)| !from.is_empty() && !to.is_empty())
            else {
                bail!("plan line {number}: expected `move ITEMS -> MODULE` or `mod OLD -> NEW`");
            };
            match verb {
                "move" => {
                    let items = expand_items(from)?;
                    ops.push(Op::Items { items, to });
                }
                "mod" => ops.push(Op::Module {
                    from: from.to_owned(),
                    to,
                }),
                other => bail!("plan line {number}: unknown step `{other}`; use `move` or `mod`"),
            }
        }
    }
    if ops.is_empty() {
        bail!("the plan has no steps");
    }
    Ok(ops)
}

/// Splits a line on `;`, ignoring semicolons inside braces so `expand` can report them.
fn split_steps(line: &str) -> Vec<&str> {
    let mut steps = Vec::new();
    let mut start = 0;
    let mut depth: i32 = 0;
    for (at, c) in line.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            ';' if depth == 0 => {
                steps.push(&line[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    steps.push(&line[start..]);
    steps
}

/// Splits on spaces and commas, but not inside braces.
fn split_items(text: &str) -> Vec<String> {
    let mut items = vec![String::new()];
    let mut depth: i32 = 0;
    for c in text.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth <= 0 && (c.is_whitespace() || c == ',') {
            depth = 0;
            items.push(String::new());
        } else if let Some(last) = items.last_mut() {
            last.push(c);
        }
    }
    items.retain(|i| !i.is_empty());
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code blocks of the agent guide in the given language.
    fn guide_blocks(language: &str) -> Vec<&'static str> {
        AGENT_GUIDE
            .split("```")
            .skip(1)
            .step_by(2)
            .filter_map(|block| block.strip_prefix(language))
            .collect()
    }

    #[test]
    fn commands_in_the_agent_guide_are_valid() {
        let commands: Vec<&str> = guide_blocks("bash")
            .into_iter()
            .flat_map(str::lines)
            .filter(|line| !line.is_empty())
            .collect();
        assert!(commands.len() >= 6, "{commands:?}");
        for line in commands {
            let cmd = line.split(" #").next().unwrap_or(line).trim();
            let parsed = Cli::try_parse_from(shell_words(cmd));
            assert!(parsed.is_ok(), "{line}: {parsed:?}");
        }
    }

    /// Minimal shell word splitter supporting single quotes for command examples.
    fn shell_words(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        for c in line.chars() {
            match c {
                '\'' => in_quotes = !in_quotes,
                c if c.is_whitespace() && !in_quotes => {
                    if !current.is_empty() {
                        out.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(c),
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
        out
    }

    #[test]
    fn plans_in_the_agent_guide_are_valid() {
        let plans = guide_blocks("text");
        assert_eq!(plans.len(), 1);
        assert_eq!(parse_plan(plans[0]).unwrap().len(), 2);
    }

    #[test]
    fn options_in_the_agent_guide_exist() {
        let mut cli = <Cli as clap::CommandFactory>::command();
        let mut help = cli.render_long_help().to_string();
        for sub in ["items", "move", "mod", "plan", "undo"] {
            help += &cli
                .find_subcommand_mut(sub)
                .unwrap()
                .render_long_help()
                .to_string();
        }
        for word in AGENT_GUIDE.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
            if word.len() > 2 && word.starts_with("--") {
                assert!(help.contains(word), "{word} does not exist");
            }
        }
    }

    #[test]
    fn reads_a_plan_from_lines_or_semicolons() {
        let ops = parse_plan(
            "# first\nmod crate::a -> crate::b::a; move crate::x::{A, b} crate::y::C -> crate::z # why\n",
        )
        .unwrap();
        assert_eq!(
            ops,
            [
                Op::Module {
                    from: "crate::a".into(),
                    to: "crate::b::a".into()
                },
                Op::Items {
                    items: vec![
                        "crate::x::A".into(),
                        "crate::x::b".into(),
                        "crate::y::C".into()
                    ],
                    to: "crate::z".into()
                },
            ]
        );
    }

    #[test]
    fn expands_unquoted_brace_groups_split_by_shell_spaces() {
        let args = ["crate::x::{A,".to_owned(), "b}".to_owned()];
        assert_eq!(
            expand_items(&args.join(" ")).unwrap(),
            ["crate::x::A", "crate::x::b"]
        );
    }

    #[test]
    fn rejects_unclear_plans() {
        for text in [
            "",
            ";",
            "move crate::a",
            "copy crate::a -> crate::b",
            "move -> crate::b",
            "move crate::a::{} -> crate::b",
            "move crate::a::Foo} -> crate::b",
        ] {
            assert!(parse_plan(text).is_err(), "{text:?} should be refused");
        }
    }
}
