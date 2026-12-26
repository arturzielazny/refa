# refa

[![A port crane moves a container labelled struct Playlist from the library stack to the model stack](docs/card.png)](https://arturzielazny.github.io/refa/)

**Website with a guide and examples: <https://arturzielazny.github.io/refa/>**

Moves Rust items and modules across a workspace without retyping them, and fixes every path,
import, `mod` declaration and visibility that refers to them. Made for AI agents: symbol paths
instead of cursor positions, batch plans, and short output.

```bash
refa items                                              # what is in the crate root, with line counts
refa items crate::{library,model}                       # inspect one or more modules at once
refa move crate::library::Playlist --to crate::model    # an item, with its impls
refa move 'crate::library::*' --to crate::model         # merge a module into another
refa mod crate::library --to crate::media::shelf        # move or rename a module file
refa plan 'mod crate::library -> crate::media::library; move crate::util::Seconds -> crate::media::time' --apply
refa plan steps.txt --apply                             # or run a plan from a file (`-` for stdin)
refa undo                                               # revert the last applied run
```

Install it with Rust 1.98 or newer, on Linux or macOS (tested on Linux):

```bash
cargo install --git https://github.com/arturzielazny/refa --locked
```

New modules that contain other modules follow the style of the crate, `name/mod.rs` or `name.rs`.

Nothing is written without `--apply`. A plan has one step per line:

```text
# media
mod  crate::library -> crate::media::library
move crate::util::{round, Seconds} -> crate::media::time
```

## For AGENTS.md or CLAUDE.md

```text
Use `refa` to move, merge or rename Rust modules and move items within a crate—never retype
code to move it. Before your first move, run `refa --agentsmd` and follow what it prints.
```

`refa --agentsmd` prints the full instructions: the workflow, when `--diff` is worth its length,
and what refa cannot do. They come with the program, so they always match the installed version,
and an agent reads them only when it needs them.

## What keeps a repository safe

- Files are backed up before the first write, in `~/.local/state/refa` (outside the repository).
  `refa undo` restores them byte for byte. Backups are never deleted automatically.
- After writing it runs `cargo check --workspace --all-targets`. If the result does not compile
  and cannot be repaired, everything is put back.
- If it is killed half way, the next run refuses to start until `refa undo` has cleaned up.
- It writes only `.rs` files of the workspace: nothing through symlinks, in nested repositories,
  in `target`, or in hidden directories. It never runs git and does not change `Cargo.lock`.
- It never overwrites a file that something else changed in the meantime, and `undo` refuses to
  if you edited a file after the move.
- Repairs are limited to imports and visibility. It refuses moves that would compile but change
  what a name means, for example code using the standard `Result` moving next to another `Result`.

## Limits

- Items and modules move within one crate, and there are no item renames or signature changes.
  To move code to another crate, extract it into a module with `refa move` first, then move the
  file and update `Cargo.toml` and imports.
- Code behind a `cfg` or feature that is not enabled is updated, but not compiled. Use
  `--features` or `--all-features` to include it.
- `macro_rules!` macros move only together with all their users.
- Names in documentation and scripts are reported, not changed.
- Public paths change. Users outside the workspace are not visible to it.

## Development

`cargo test` runs the suites in `tests/`: `moves` (results compile, pass their tests, and undo
exactly), `safety` (kills, concurrent edits, symlinks, broken workspaces) and `meaning` (moves
that would compile and still change behavior).

## License

MIT, see [LICENSE](LICENSE). The fonts in `docs/fonts` have their own license, the SIL Open Font
License, included next to them.
