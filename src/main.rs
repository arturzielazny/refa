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
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use crate::check::CheckOptions;
use crate::ops::{Op, Target};
use crate::session::{OnError, Verdict, Verify};
use crate::sources::Sources;
use crate::workspace::Workspace;

const LONG_ABOUT: &str = "\
Moves Rust items and modules without retyping them, and fixes every path, import, `mod`
declaration and visibility in the workspace, including integration tests and macros.

Without --apply it only shows what would happen. With --apply it backs up the files, writes
them, runs `cargo check --workspace --all-targets`, repairs imports and visibility, and puts
everything back if the result does not compile. It never runs git and only edits .rs files
of this workspace.";

/// The instructions that `--agentsmd` prints, so they always match the installed version.
const AGENT_GUIDE: &str = include_str!("agents.md");

const EXAMPLES: &str = "\
AI AGENTS: run `refa --agentsmd` once and follow it.

EXAMPLES
  refa items crate::library                                  what is in there, with line counts
  refa move crate::library::Playlist --to crate::model       move an item with its impls
  refa move 'crate::library::*' --to crate::model            merge a module into another
  refa mod crate::library --to crate::media::shelf           move or rename a module file
  refa plan steps.txt --apply                                run many steps as one change
  refa undo                                                  revert the last applied run

PLAN FILE, one step per line, applied in order, all or nothing
  # comment
  mod  crate::library -> crate::media::library
  move crate::util::{round, Seconds} crate::text::show -> crate::media::time

PATHS start with `crate` (the package of the current directory, or -p) or with the name of a
library in the workspace. Missing destination modules are created.

EXIT CODES
  0 done    1 refused, nothing changed    2 bad arguments
  3 rolled back, nothing changed          4 kept with errors (--keep-on-error)";

#[derive(Debug, Parser)]
#[command(name = "refa", version, about = LONG_ABOUT, after_help = EXAMPLES)]
#[command(arg_required_else_help = true, args_conflicts_with_subcommands = true)]
struct Cli {
    /// Print instructions for AI agents, in Markdown
    #[arg(long)]
    agentsmd: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Move items (with their impls) into another module
    Move {
        /// Items like crate::a::Foo, crate::a::{Foo, bar} or 'crate::a::*'
        #[arg(required = true)]
        items: Vec<String>,
        /// Destination module, created if missing
        #[arg(long)]
        to: String,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Move or rename a module file with all its submodules
    Mod {
        module: String,
        /// New path of the module; it must not exist yet
        #[arg(long)]
        to: String,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Run many steps from a file as one change (`-` reads stdin)
    Plan {
        file: PathBuf,
        #[command(flatten)]
        run: RunArgs,
    },
    /// List the items of a module with their size
    Items {
        module: String,
        #[command(flatten)]
        place: PlaceArgs,
    },
    /// Put back the files as they were before the last applied run
    Undo {
        #[arg(long)]
        manifest_path: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
struct PlaceArgs {
    /// Package that `crate` refers to
    #[arg(short, long)]
    package: Option<String>,
    /// Use this binary of the package instead of its library
    #[arg(long)]
    bin: Option<String>,
    /// Path to a Cargo.toml, instead of the current directory
    #[arg(long)]
    manifest_path: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Write the change; without it nothing is written
    #[arg(long)]
    apply: bool,
    /// Also print the diff, with moved lines folded. It can be long: the dry run says how long
    #[arg(long)]
    diff: bool,
    /// Skip cargo check, for a workspace that does not compile right now
    #[arg(long, conflicts_with_all = ["keep_on_error", "clippy"])]
    no_verify: bool,
    /// Keep the result even if it does not compile, and list what is left to fix
    #[arg(long)]
    keep_on_error: bool,
    /// Verify with cargo clippy, to also see new lints
    #[arg(long)]
    clippy: bool,
    /// Verify with these features enabled
    #[arg(long, value_delimiter = ',')]
    features: Vec<String>,
    /// Verify with all features enabled
    #[arg(long)]
    all_features: bool,
    /// Leave a package out of the verification
    #[arg(long)]
    exclude: Vec<String>,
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
        Command::Move { items, to, run } => {
            let mut paths = Vec::new();
            for item in &items {
                paths.extend(expand(item)?);
            }
            execute(&[Op::Items { items: paths, to }], &run)
        }
        Command::Mod { module, to, run } => execute(&[Op::Module { from: module, to }], &run),
        Command::Plan { file, run } => {
            let text = if file.as_os_str() == "-" {
                let mut text = String::new();
                std::io::stdin()
                    .read_to_string(&mut text)
                    .context("reading the plan")?;
                text
            } else {
                std::fs::read_to_string(&file)
                    .with_context(|| format!("reading {}", file.display()))?
            };
            execute(&parse_plan(&text)?, &run)
        }
        Command::Items { module, place } => {
            let (ws, target) = locate(&place)?;
            let addr = ops::parse_path(&ws, target, &module)?;
            for line in ops::list_items(&ws, &mut Sources::default(), &addr)? {
                println!("{line}");
            }
            Ok(0)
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

/// Turns `a::{B, C}` into `a::B` and `a::C`.
fn expand(path: &str) -> Result<Vec<String>> {
    let Some((prefix, rest)) = path.split_once('{') else {
        return Ok(vec![path.to_owned()]);
    };
    let Some(names) = rest.strip_suffix('}').filter(|n| !n.contains(['{', '}'])) else {
        bail!("cannot read `{path}`; write it as crate::module::{{A, B}}");
    };
    Ok(names
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| format!("{prefix}{n}"))
        .collect())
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
        let parsed = line.split_once("->").and_then(|(left, to)| {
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
                let mut items = Vec::new();
                for item in split_items(from) {
                    items.extend(expand(&item)?);
                }
                ops.push(Op::Items { items, to });
            }
            "mod" => ops.push(Op::Module {
                from: from.to_owned(),
                to,
            }),
            other => bail!("plan line {number}: unknown step `{other}`; use `move` or `mod`"),
        }
    }
    if ops.is_empty() {
        bail!("the plan has no steps");
    }
    Ok(ops)
}

/// Splits on spaces and commas, but not inside braces.
fn split_items(text: &str) -> Vec<String> {
    let mut items = vec![String::new()];
    let mut depth = 0;
    for c in text.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 && (c.is_whitespace() || c == ',') {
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
            let words = line.split(" #").next().unwrap_or(line).replace('\'', "");
            let parsed = Cli::try_parse_from(words.split_whitespace());
            assert!(parsed.is_ok(), "{line}: {parsed:?}");
        }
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
        let plan = cli.find_subcommand_mut("plan").unwrap();
        let mut help = plan.render_long_help().to_string();
        help += &cli.render_long_help().to_string();
        for word in AGENT_GUIDE.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
            // `--to` belongs to `move` and `mod`, which the commands above cover.
            if word.len() > 2 && word.starts_with("--") && word != "--to" {
                assert!(help.contains(word), "{word} does not exist");
            }
        }
    }

    #[test]
    fn reads_a_plan() {
        let ops = parse_plan(
            "# first\nmod crate::a -> crate::b::a\n\nmove crate::x::{A, b} crate::y::C -> crate::z # why\n",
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
    fn rejects_unclear_plans() {
        for text in [
            "",
            "move crate::a",
            "copy crate::a -> crate::b",
            "move -> crate::b",
        ] {
            assert!(parse_plan(text).is_err(), "{text:?} should be refused");
        }
    }
}
