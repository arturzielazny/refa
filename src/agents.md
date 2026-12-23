# refa: instructions for AI agents

refa moves Rust items and modules, and fixes every path, import, `mod` line and visibility that
refers to them in the whole workspace, tests included. The code does not pass through your
context, so never retype code to move it.

## Commands

```bash
refa items crate::library                               # what is in a module: line, size, signature
refa mod crate::library --to crate::media::shelf        # move or rename a module file
refa move crate::library::Playlist --to crate::model    # move an item with its impls
refa move 'crate::library::*' --to crate::model         # merge a module into another
refa plan steps.txt                                     # run many steps as one change
refa undo                                               # revert the last applied run
```

A plan file has one step per line. Later steps see the result of earlier ones, and if one step
cannot work, none of them happen:

```text
mod  crate::library -> crate::media::library
move crate::util::{round, Seconds} crate::text::show -> crate::media::time
```

`crate` is the package of the current directory; choose another with `-p NAME`, and a binary
with `--bin NAME`. Missing destination modules are created.

## Workflow

1. Start with a clean git tree.
2. Use `refa items` to see what a module contains instead of reading the file. Do not open the
   files that use the moved code; refa rewrites them and the compiler checks them.
3. Write all moves into one plan file outside the repository, or pipe them to `refa plan -`.
4. Run it without `--apply`. Nothing is written, and you get a short summary.
5. Run the same command with `--apply`. It runs `cargo check` on the workspace, repairs imports
   and visibility, and puts every file back if the result does not compile.
6. Run the tests, and keep the move in a commit of its own, apart from changes in logic.

## When to use --diff

Leave it out by default. The summary already lists what needs a decision, and a diff of a large
move costs thousands of tokens for import lines that the compiler checks anyway. The dry run
tells you how long the diff would be. Ask for it when:

- it is short, or
- a line under `please check` is not clear without the code, or
- the user wants to see the change before it is applied.

To look at one file, apply first and use `git diff -- FILE`. `refa undo` takes it all back.

## Reading the output

- `visibility raised`: had to become more visible. A long list can mean an awkward split.
- `please check`: noticed by refa but left to you.
- `old names still mentioned`: documentation and scripts, which refa does not edit. Fix them.
- `ROLLED BACK`: the result did not compile, and the files are as they were.
- An error before any of this is a refusal. Nothing changed, and the message says what to do.

Exit codes: 0 done, 1 refused, 2 bad arguments, 3 rolled back, 4 kept with errors
(`--keep-on-error`).

## What it cannot do

It does not move items between crates, rename items or change signatures. Code behind a feature
that is off is rewritten but not compiled; add `--features LIST` or `--all-features`. If one
package cannot be built here, add `--exclude NAME`. The rest is in `refa --help` and
`refa plan --help`.

If refa could not do something you needed, tell the user, with the example.
