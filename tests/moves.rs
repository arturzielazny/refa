//! Moves that must leave a workspace that compiles, passes its tests and has no warnings.

#[allow(
    dead_code,
    reason = "each test binary uses its own part of the helpers"
)]
mod support;

use support::{Repo, show};

#[test]
fn type_moves_with_impls_comments_and_users() {
    let repo = Repo::new();
    repo.check_apply(&[
        "move",
        "crate::library::Playlist",
        "--to",
        "crate::media::playlist",
    ]);
    let new = repo.read("app/src/media/playlist.rs");
    assert!(
        new.contains("// @note: keep this comment\n/// One playlist"),
        "{new}"
    );
    assert!(new.contains("impl fmt::Display for Playlist"), "{new}");
    assert!(repo.read("app/src/lib.rs").contains("pub mod media;"));
    assert!(
        repo.read("app/tests/common/mod.rs")
            .contains("my_app::media::playlist::Playlist")
    );
}

#[test]
fn helpers_can_move_along_and_stay_private() {
    let repo = Repo::new();
    let text = repo.check_apply(&[
        "move",
        "crate::library::{Playlist, Status, Reason, PREFIX}",
        "--to",
        "crate::media::playlist",
    ]);
    let new = repo.read("app/src/media/playlist.rs");
    assert!(new.contains("\nconst PREFIX"), "{new}");
    // The tests left behind use `Status`, so it and what it contains open up, but no further.
    assert!(new.contains("\npub(crate) struct Reason(String);"), "{new}");
    assert!(!text.contains("consider moving"), "{text}");
}

#[test]
fn function_brings_the_traits_its_methods_need() {
    let repo = Repo::new();
    repo.check_apply(&["move", "crate::library::label", "--to", "crate::history"]);
    let new = repo.read("app/src/history.rs");
    assert!(new.contains("use helpers::text::Shout;"), "{new}");
    assert!(new.contains("Write as _"), "{new}");
    assert!(!repo.read("app/src/library.rs").contains("Shout"));
}

#[test]
fn merging_modules_keeps_both_test_modules() {
    let repo = Repo::new();
    let text = repo.check_apply(&["move", "crate::library::*", "--to", "crate::model"]);
    let merged = repo.read("app/src/model.rs");
    assert!(merged.contains("mod tests {"), "{merged}");
    assert!(merged.contains("mod library_tests {"), "{merged}");
    assert!(
        merged.contains("\nstruct Reason(String);"),
        "nothing needs widening: {merged}"
    );
    assert!(text.contains("library_tests"), "{text}");
}

#[test]
fn module_moves_and_changes_its_name() {
    let repo = Repo::new();
    let text = repo.check_apply(&["mod", "crate::library", "--to", "crate::media::shelf"]);
    assert!(!repo.exists("app/src/library.rs"));
    let new = repo.read("app/src/media/shelf.rs");
    assert!(new.starts_with("//! Library.\n"), "{new}");
    assert!(
        new.contains("include_str!(\"../../data/header.txt\")"),
        "{new}"
    );
    assert!(new.contains("[`crate::media::shelf::label`]"), "{new}");
    assert!(
        repo.read("app/src/macros.rs")
            .contains("$crate::media::shelf::FACTOR")
    );
    assert!(
        repo.read("app/src/history.rs")
            .contains("shelf::label(playlist)")
    );
    assert!(
        repo.read("app/tests/flow.rs")
            .contains("shelf::label(&playlist)")
    );
    assert!(
        text.contains("docs/notes.md:1"),
        "stale docs are reported: {text}"
    );
}

#[test]
fn module_with_children_moves_as_a_tree() {
    let repo = Repo::new();
    repo.check_apply(&["mod", "crate::store", "--to", "crate::infra::storage"]);
    assert!(!repo.exists("app/src/store"));
    assert!(repo.exists("app/src/infra/storage/mod.rs"));
    assert!(repo.exists("app/src/infra/storage/memory.rs"));
    let memory = repo.read("app/src/infra/storage/memory.rs");
    assert!(
        memory.contains("use super::*;"),
        "inner paths stay as they are: {memory}"
    );
}

#[test]
fn module_is_renamed_in_place() {
    let repo = Repo::new();
    repo.check_apply(&["mod", "crate::history", "--to", "crate::journal"]);
    assert!(
        repo.read("app/src/lib.rs")
            .contains("journal::record(&playlist)")
    );
}

#[test]
fn child_merges_into_its_parent() {
    let repo = Repo::new();
    repo.check_apply(&["move", "crate::store::memory::*", "--to", "crate::store"]);
    assert!(!repo.exists("app/src/store/memory.rs"));
    assert!(
        repo.read("app/src/facade.rs")
            .contains("pub use crate::store::Memory;")
    );
}

#[test]
fn item_moves_down_into_a_child_module() {
    let repo = Repo::new();
    repo.check_apply(&[
        "move",
        "crate::store::limit",
        "--to",
        "crate::store::shared",
    ]);
    assert!(repo.read("app/src/store/shared.rs").contains("fn limit()"));
}

#[test]
fn library_items_are_followed_through_a_renamed_dependency() {
    let repo = Repo::new();
    repo.check_apply(&["move", "util::text::Shout", "--to", "util::traits"]);
    assert!(
        repo.read("app/src/library.rs")
            .contains("use helpers::traits::Shout;")
    );
}

#[test]
fn plan_applies_steps_in_order_as_one_change() {
    let repo = Repo::new();
    let plan = repo.root.parent().unwrap().join("steps.txt");
    std::fs::write(
        &plan,
        "# reorganize\n\
         mod  crate::library -> crate::media::library\n\
         move crate::media::library::{Playlist, Status, Reason, PREFIX} -> crate::media::playlist\n\
         move crate::model::Seconds -> crate::media::time\n\
         mod  crate::history -> crate::media::history\n\
         move util::shapes::Square -> util::text\n",
    )
    .unwrap();
    repo.check_apply(&["plan", plan.to_str().unwrap()]);
    assert!(repo.exists("app/src/media/history.rs"));
    assert!(!repo.exists("app/src/history.rs"));
}

#[test]
fn moves_work_with_windows_line_endings() {
    let repo = Repo::new();
    for file in ["app/src/library.rs", "app/src/model.rs"] {
        let text = repo.read(file).replace('\n', "\r\n");
        repo.write(file, &text);
    }
    let output = repo.refa(&[
        "move",
        "crate::model::zero",
        "--to",
        "crate::library",
        "--apply",
    ]);
    assert!(output.status.success(), "{}", support::show(&output));
    let text = repo.read("app/src/library.rs");
    assert_eq!(text.matches('\n').count(), text.matches("\r\n").count());
}

#[test]
fn denied_warnings_do_not_get_in_the_way() {
    let repo = Repo::new();
    repo.deny_warnings();
    repo.check_apply(&[
        "move",
        "crate::library::{index, label}",
        "--to",
        "crate::media::lists",
    ]);
    // Only the tests still use this import, so it moved into them.
    let old = repo.read("app/src/library.rs");
    let tests = old.split("mod tests").nth(1).unwrap();
    assert!(tests.contains("use std::collections::HashMap;"), "{old}");
}

#[test]
fn constants_in_raw_format_strings_are_followed() {
    let repo = Repo::new();
    let text = repo.read("app/src/model.rs");
    repo.write(
        "app/src/model.rs",
        &format!(
            "pub const UNIT: &str = \"kg\";\n\npub fn tag() -> String {{\n    format!(r#\"<a u=\"{{UNIT}}\"/>\"#)\n}}\n\n{text}"
        ),
    );
    repo.check_apply(&["move", "crate::model::UNIT", "--to", "crate::units"]);
}

#[test]
fn an_emptied_test_module_loses_its_glob() {
    let repo = Repo::new();
    repo.deny_warnings();
    repo.add_module(
        "cell",
        "pub struct Cell(pub u8);\n\npub fn other() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    \
         use super::*;\n\n    #[test]\n    fn holds() {\n        assert_eq!(Cell(3).0, 3);\n    }\n}\n",
    );
    repo.check_apply(&["move", "crate::cell::Cell", "--to", "crate::units"]);
    let old = repo.read("app/src/cell.rs");
    assert!(!old.contains("use super::*"), "{old}");
    assert!(old.contains("use crate::units::Cell;"), "{old}");
}

#[test]
fn code_with_its_own_formatting_is_not_reformatted() {
    let repo = Repo::new();
    repo.add_module("plain", "pub fn one() -> u8 {\n    1\n}\n");
    let odd = "pub fn one()->u8{ 1 }\n\n// table\npub const T: [u8; 4] = [\n  1, 2,\n  3, 4,\n];\n";
    repo.write("app/src/plain.rs", odd);
    let plan = repo.root.parent().unwrap().join("steps.txt");
    std::fs::write(
        &plan,
        "mod crate::plain -> crate::a::plain\nmod crate::a::plain -> crate::b::plain\n",
    )
    .unwrap();
    let output = repo.refa(&["plan", plan.to_str().unwrap(), "--apply"]);
    assert!(output.status.success(), "{}", support::show(&output));
    assert_eq!(repo.read("app/src/b/plain.rs"), odd);

    let output = repo.refa(&[
        "move",
        "crate::b::plain::T",
        "--to",
        "crate::table",
        "--apply",
    ]);
    assert!(output.status.success(), "{}", support::show(&output));
    let table = repo.read("app/src/table.rs");
    assert!(table.ends_with("= [\n  1, 2,\n  3, 4,\n];\n"), "{table}");
}

/// Moves a playlist into a new module, and returns the files that were created for it.
fn new_folder(repo: &Repo) -> Vec<&'static str> {
    repo.check_apply(&["mod", "crate::library", "--to", "crate::media::library"]);
    let candidates = [
        "app/src/media.rs",
        "app/src/media/mod.rs",
        "app/src/media/library.rs",
        "app/src/media/library/mod.rs",
    ];
    candidates.into_iter().filter(|f| repo.exists(f)).collect()
}

#[test]
fn new_folders_use_mod_rs_where_the_crate_does() {
    // The fixture has `store/mod.rs`.
    let repo = Repo::new();
    assert_eq!(
        new_folder(&repo),
        ["app/src/media/mod.rs", "app/src/media/library.rs"]
    );
}

#[test]
fn new_folders_sit_beside_their_directory_where_the_crate_does_that() {
    let repo = Repo::new();
    repo.rename("app/src/store/mod.rs", "app/src/store.rs");
    assert_eq!(
        new_folder(&repo),
        ["app/src/media.rs", "app/src/media/library.rs"]
    );
}

#[test]
fn new_folders_sit_beside_their_directory_without_a_clear_style() {
    let repo = Repo::new();
    repo.check_apply(&["mod", "util::text", "--to", "util::words::text"]);
    assert!(repo.exists("util/src/words.rs"));

    // One folder of each kind is a tie.
    repo.write("app/src/model/unit.rs", "pub const UNIT: u8 = 1;\n");
    let text = repo.read("app/src/model.rs");
    repo.write("app/src/model.rs", &format!("pub mod unit;\n\n{text}"));
    assert_eq!(
        new_folder(&repo),
        ["app/src/media.rs", "app/src/media/library.rs"]
    );
}

#[test]
fn a_module_that_a_later_step_fills_is_a_folder_from_the_start() {
    let repo = Repo::new();
    let text = repo.read("app/src/model.rs");
    let text = format!(
        "{text}\npub fn note() -> &'static str {{\n    include_str!(\"../data/header.txt\")\n}}\n"
    );
    repo.write("app/src/model.rs", &text);
    let plan = repo.root.parent().unwrap().join("steps.txt");
    std::fs::write(
        &plan,
        "move crate::model::note -> crate::media\nmod crate::library -> crate::media::library\n",
    )
    .unwrap();
    repo.check_apply(&["plan", plan.to_str().unwrap()]);
    assert!(!repo.exists("app/src/media.rs"));
    let folder = repo.read("app/src/media/mod.rs");
    assert!(folder.contains("pub mod library;"), "{folder}");
    assert!(folder.contains("\"../../data/header.txt\""), "{folder}");
}

#[test]
fn existing_files_are_not_renamed_to_match() {
    let repo = Repo::new();
    repo.check_apply(&["mod", "crate::library", "--to", "crate::model::library"]);
    assert!(repo.exists("app/src/model.rs"));
    assert!(repo.exists("app/src/model/library.rs"));
}

#[test]
fn the_dry_run_says_how_long_the_diff_would_be() {
    let repo = Repo::new();
    let run = |extra: &[&str]| {
        let args = ["mod", "crate::library", "--to", "crate::media::library"];
        let output = repo.refa(&[&args, extra].concat());
        assert!(output.status.success(), "{}", show(&output));
        String::from_utf8(output.stdout).unwrap()
    };
    let short = run(&[]);
    let full = run(&["--diff"]);
    let announced = short
        .lines()
        .find(|l| l.starts_with("diff not shown: "))
        .unwrap_or_else(|| panic!("no size in {short}"));
    assert!(!full.contains("diff not shown"), "{full}");
    // The full output has the diff in place of the line that announces it.
    let lines = full.lines().count() - (short.lines().count() - 1);
    assert!(lines > 10, "{full}");
    let expected = format!("diff not shown: {lines} line(s), ");
    assert!(announced.starts_with(&expected), "{announced}, not {lines}");
    assert!(!run(&["--apply"]).contains("diff not shown"));
}

#[test]
fn prints_instructions_for_agents_anywhere() {
    let repo = Repo::new();
    let mut command = repo.command(&["--agentsmd"]);
    let output = command.current_dir(repo.root.parent().unwrap()).output();
    let output = output.unwrap();
    assert!(output.status.success(), "{}", show(&output));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("# refa: instructions for AI agents\n"));
    assert!(text.contains("## When to use --diff"));

    for args in [&["--agentsmd", "undo"][..], &[]] {
        let output = repo.refa(args);
        assert_eq!(output.status.code(), Some(2), "{}", show(&output));
    }
}
