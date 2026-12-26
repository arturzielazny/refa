//! What must never happen: lost work, half-written repositories, writes in the wrong place.

#[allow(
    dead_code,
    reason = "each test binary uses its own part of the helpers"
)]
mod support;

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use support::{Repo, show};

const MOVE: [&str; 4] = [
    "move",
    "crate::library::Playlist",
    "--to",
    "crate::media::playlist",
];

fn applied(args: &[&'static str]) -> Vec<&'static str> {
    [args, &["--apply"]].concat()
}

#[test]
fn rolls_back_when_the_result_does_not_compile() {
    let repo = Repo::new();
    // A local macro cannot follow the function that uses it.
    let text = repo.read("app/src/model.rs");
    repo.write(
        "app/src/model.rs",
        &format!("macro_rules! one {{ () => {{ 1 }}; }}\n\npub fn uno() -> u32 {{\n    one!()\n}}\n\n{text}"),
    );
    let before = repo.snapshot();
    let output = repo.refa(&applied(&[
        "move",
        "crate::model::uno",
        "--to",
        "crate::fresh::place",
    ]));
    assert_eq!(output.status.code(), Some(3), "{}", show(&output));
    assert!(show(&output).contains("ROLLED BACK"), "{}", show(&output));
    assert!(repo.snapshot() == before, "rollback left something behind");

    let kept = repo.refa(&[
        "move",
        "crate::model::uno",
        "--to",
        "crate::fresh::place",
        "--apply",
        "--keep-on-error",
    ]);
    assert_eq!(kept.status.code(), Some(4), "{}", show(&kept));
    assert!(
        show(&kept).contains("app/src/fresh/place.rs:"),
        "{}",
        show(&kept)
    );
    assert!(repo.refa(&["undo"]).status.success());
    assert!(repo.snapshot() == before, "undo left something behind");
}

#[test]
fn refuses_when_the_workspace_is_already_broken() {
    let repo = Repo::new();
    let text = repo.read("app/src/model.rs");
    repo.write(
        "app/src/model.rs",
        &format!("{text}\npub fn bad() -> u32 {{ \"no\" }}\n"),
    );
    let error = repo.check_refused(&applied(&MOVE));
    assert!(
        error.contains("does not compile before the change"),
        "{error}"
    );
    let output = repo.refa(&[&MOVE[..], &["--apply", "--no-verify"]].concat());
    assert!(output.status.success(), "{}", show(&output));
    assert!(show(&output).contains("NOT VERIFIED"), "{}", show(&output));
}

#[test]
fn refuses_files_with_syntax_errors() {
    let repo = Repo::new();
    let text = repo.read("app/src/history.rs");
    repo.write("app/src/history.rs", &format!("{text}\nfn broken( {{\n"));
    let error = repo.check_refused(&[&MOVE[..], &["--apply", "--no-verify"]].concat());
    assert!(
        error.contains("app/src/history.rs") && error.contains("syntax errors"),
        "{error}"
    );
}

#[test]
fn explains_impossible_requests() {
    let repo = Repo::new();
    for (args, expected) in [
        (
            vec!["move", "crate::library::Nope", "--to", "crate::x"],
            "there is no item `Nope`",
        ),
        (
            vec!["move", "crate::nope::A", "--to", "crate::x"],
            "there is no module",
        ),
        (
            vec!["move", "crate::facade::Memory", "--to", "crate::x"],
            "move it from there",
        ),
        (
            vec!["move", "crate::store::memory", "--to", "crate::x"],
            "refa mod",
        ),
        (
            vec!["move", "crate::library::label", "--to", "util::text"],
            "between crates",
        ),
        (
            vec!["mod", "crate::library", "--to", "crate::model"],
            "already exists",
        ),
        (
            vec!["mod", "crate::store", "--to", "crate::store::inner"],
            "into itself",
        ),
        (
            vec!["mod", "crate::store", "--to", "crate::fn"],
            "not a usable module name",
        ),
    ] {
        let error = repo.check_refused(&args);
        assert!(error.contains(expected), "{args:?}: {error}");
    }
}

#[test]
fn refuses_name_conflicts() {
    let repo = Repo::new();
    let text = repo.read("app/src/model.rs");
    repo.write(
        "app/src/model.rs",
        &format!("pub fn label() {{}}\n\n{text}"),
    );
    let error = repo.check_refused(&["move", "crate::library::label", "--to", "crate::model"]);
    assert!(error.contains("already defines `label`"), "{error}");
}

#[test]
fn uncommitted_work_survives_apply_and_undo() {
    let repo = Repo::new();
    let text = repo.read("app/src/library.rs");
    repo.write(
        "app/src/library.rs",
        &format!("{text}\n// work in progress\n"),
    );
    let before = repo.snapshot();
    let output = repo.refa(&applied(&MOVE));
    assert!(output.status.success(), "{}", show(&output));
    assert!(
        repo.read("app/src/library.rs")
            .contains("// work in progress")
    );
    assert!(repo.refa(&["undo"]).status.success());
    assert!(repo.snapshot() == before);
}

#[test]
fn undo_refuses_to_destroy_later_edits() {
    let repo = Repo::new();
    assert!(repo.refa(&applied(&MOVE)).status.success());
    let text = repo.read("app/src/history.rs");
    repo.write("app/src/history.rs", &format!("{text}\n// precious\n"));
    let error = repo.check_refused(&["undo"]);
    assert!(error.contains("app/src/history.rs"), "{error}");
    assert!(repo.read("app/src/history.rs").contains("// precious"));
}

#[test]
fn undo_keeps_files_it_did_not_create() {
    let repo = Repo::new();
    assert!(repo.refa(&applied(&MOVE)).status.success());
    repo.write("app/src/media/notes.txt", "mine");
    assert!(repo.refa(&["undo"]).status.success());
    assert_eq!(repo.read("app/src/media/notes.txt"), "mine");
    assert!(!repo.exists("app/src/media/playlist.rs"));
}

#[test]
fn never_writes_through_symlinks() {
    let repo = Repo::new();
    let outside = repo.root.parent().unwrap().join("outside.rs");
    fs::rename(repo.root.join("app/src/library.rs"), &outside).unwrap();
    symlink(&outside, repo.root.join("app/src/library.rs")).unwrap();
    let original = fs::read(&outside).unwrap();
    let error = repo.check_refused(&[
        "move",
        "crate::library::label",
        "--to",
        "crate::history",
        "--no-verify",
        "--apply",
    ]);
    assert!(error.contains("symlink"), "{error}");
    assert_eq!(fs::read(&outside).unwrap(), original);
}

#[test]
fn never_writes_into_a_nested_repository() {
    let repo = Repo::new();
    fs::create_dir(repo.root.join("util/.git")).unwrap();
    let error = repo.check_refused(&[
        "move",
        "util::text::Shout",
        "--to",
        "util::traits",
        "--apply",
    ]);
    assert!(error.contains("nested repository"), "{error}");
}

#[test]
fn respects_read_only_files_and_keeps_modes() {
    let repo = Repo::new();
    let path = repo.root.join("app/src/history.rs");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let error = repo.check_refused(&applied(&MOVE));
    assert!(error.contains("read-only"), "{error}");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(repo.refa(&applied(&MOVE)).status.success());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn leaves_git_and_the_lockfile_alone() {
    let repo = Repo::new();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&repo.root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", show(&output));
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    repo.write(".gitignore", "target\n");
    git(&["add", "-A"]);
    git(&["commit", "-qm", "base"]);
    let index = fs::read(repo.root.join(".git/index")).unwrap();
    let lock = repo.read("Cargo.lock");
    assert!(repo.refa(&applied(&MOVE)).status.success());
    assert!(
        fs::read(repo.root.join(".git/index")).unwrap() == index,
        "the git index changed"
    );
    assert_eq!(repo.read("Cargo.lock"), lock);
    assert!(repo.refa(&["undo"]).status.success());
    assert_eq!(git(&["status", "--porcelain"]), "");
}

/// Puts a `cargo` in front of the real one that hangs in the check after the write.
fn hanging_cargo(repo: &Repo) -> (PathBuf, String) {
    let bin = repo.root.parent().unwrap().join("bin");
    fs::create_dir(&bin).unwrap();
    let marker = bin.join("hanging");
    let real = env!("CARGO");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = check ]; then\n  if [ -e '{0}/first' ]; then\n    touch '{1}'\n    exec sleep 30\n  fi\n  touch '{0}/first'\nfi\nexec '{real}' \"$@\"\n",
        bin.display(),
        marker.display()
    );
    fs::write(bin.join("cargo"), script).unwrap();
    fs::set_permissions(bin.join("cargo"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    (marker, path)
}

fn wait_for(marker: &Path, child: &mut Child) {
    let start = Instant::now();
    while !marker.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "refa never got to the second check"
        );
        assert!(child.try_wait().unwrap().is_none(), "refa ended early");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn recovers_from_being_killed_half_way() {
    let repo = Repo::new();
    let before = repo.snapshot();
    let (marker, path) = hanging_cargo(&repo);
    let mut child = repo
        .command(&applied(&MOVE))
        .env("PATH", path)
        .spawn()
        .unwrap();
    wait_for(&marker, &mut child);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(
        repo.snapshot() != before,
        "the change was on disk when it was killed"
    );

    let blocked = repo.refa(&applied(&MOVE));
    assert_eq!(blocked.status.code(), Some(1));
    assert!(show(&blocked).contains("refa undo"), "{}", show(&blocked));
    assert!(repo.refa(&["undo"]).status.success());
    assert!(repo.snapshot() == before, "recovery was incomplete");
}

#[test]
fn does_not_overwrite_edits_made_during_the_check() {
    let repo = Repo::new();
    let (marker, path) = hanging_cargo(&repo);
    let mut child = repo
        .command(&applied(&MOVE))
        .env("PATH", path)
        .spawn()
        .unwrap();
    wait_for(&marker, &mut child);

    let locked = repo.refa(&applied(&MOVE));
    assert!(show(&locked).contains("another refa"), "{}", show(&locked));

    let edited = repo.read("app/src/history.rs") + "\n// typed meanwhile\n";
    repo.write("app/src/history.rs", &edited);
    // Ctrl-C reaches both processes; here only refa gets it, and the fake cargo is ended.
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    Command::new("pkill")
        .args(["-P", &child.id().to_string()])
        .status()
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(3));
    assert_eq!(
        repo.read("app/src/history.rs"),
        edited,
        "a concurrent edit was lost"
    );
    assert!(
        repo.read("app/src/library.rs")
            .contains("pub struct Playlist"),
        "the rest is restored"
    );
    assert!(!repo.exists("app/src/media"));
}

#[test]
fn ambiguous_binaries_require_bin_flag() {
    let repo = Repo::new();
    std::fs::remove_file(repo.root.join("util/src/lib.rs")).unwrap();
    repo.write("util/src/bin/first.rs", "fn main() {}\n");
    repo.write("util/src/bin/second.rs", "fn main() {}\n");
    let error = repo.check_refused(&["items", "-p", "util"]);
    assert!(
        error.contains("multiple binaries") && error.contains("--bin"),
        "{error}"
    );
}
