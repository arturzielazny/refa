# refa

Moves Rust items (with impls/docs/attrs) and module files within a crate, rewriting paths, `use`, `mod`, `include_str!` and visibility workspace-wide. Never retype code to move it.

## Commands

```bash
refa items crate::{a,b} # line, size, signature (default: crate)
refa move crate::a::Foo --to crate::b # move items + impls; creates module
refa move 'crate::a::*' --to crate::b # merge module into another
refa mod crate::a --to crate::sub::b # move/rename module file + children
refa plan 'mod crate::a -> crate::b::a; move crate::u::X -> crate::b' --apply
refa undo # restore last applied run byte-for-byte
```

`refa plan` takes inline steps (`;`/newline), a file, or `-` (stdin), in order, all or nothing:

```text
mod crate::a -> crate::b::a # comment
move crate::u::{X, y} crate::t::Z -> crate::b
```

Paths start with `crate` (cwd package, `-p PKG`, `--bin NAME`) or a workspace lib name.

## Workflow

1. Clean git tree; commit moves separately from logic edits.
2. Inspect via `refa items`—don't open moved files or callers.
3. Batch steps in one `refa plan` (inline `'...'`, `-`, or file outside repo).
4. Dry-run first (no `--apply`, no `--diff`). Add `--diff` only if reported size is small, `please check` is unclear, or user asked (one file: `--apply`, `git diff -- FILE`, `refa undo`).
5. Re-run with `--apply` (backs up, runs `cargo check --workspace --all-targets`, repairs imports/visibility, rolls back on error), then run tests.

## Output & exit codes

- `visibility raised`: widened to `pub(crate)`/`pub` (long list = poor split).
- `please check`: `cfg` diff, `module_path!`/`file!`, or private helpers left behind.
- `old names still mentioned`: non-Rust files to fix manually.
- Exit: `0` ok, `1` refused, `2` bad args, `3` `ROLLED BACK`, `4` kept errors (`--keep-on-error`).

## Limits & flags

- Same-crate only; no item renames/signature edits; `macro_rules!` move with all callers. Cross-crate: extract module with `refa move` first, then move file and update `Cargo.toml`/imports.
- Disabled `cfg`/features aren't checked: add `--features LIST` or `--all-features`. Also: `--exclude PKG`, `--clippy`, `--no-verify`, `--manifest-path PATH`.
- Report refused moves you needed to the user, with the command.
