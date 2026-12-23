//! A throwaway copy of the fixture workspace, with its own backup directory.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

pub struct Repo {
    _temp: TempDir,
    pub root: PathBuf,
    pub state: PathBuf,
}

pub type Snapshot = BTreeMap<PathBuf, Vec<u8>>;

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

impl Repo {
    pub fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("repo");
        copy(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture"),
            &root,
        );
        let repo = Self {
            root,
            state: base.join("state"),
            _temp: temp,
        };
        let lock = repo.cargo(&["generate-lockfile", "--offline"]);
        assert!(lock.status.success(), "{}", show(&lock));
        repo
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_refa"));
        command
            .args(args)
            .current_dir(self.root.join("app"))
            .env("REFA_STATE_DIR", &self.state)
            .env_remove("CARGO_TARGET_DIR");
        command
    }

    pub fn refa(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    pub fn cargo(&self, args: &[&str]) -> Output {
        Command::new("cargo")
            .args(args)
            .current_dir(&self.root)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .unwrap()
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    pub fn write(&self, path: &str, text: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub fn rename(&self, from: &str, to: &str) {
        fs::rename(self.root.join(from), self.root.join(to)).unwrap();
    }

    /// Adds a public module to the application crate.
    pub fn add_module(&self, name: &str, text: &str) {
        let lib = self.read("app/src/lib.rs");
        let lib = lib.replace(
            "mod history;\n",
            &format!("mod history;\npub mod {name};\n"),
        );
        self.write("app/src/lib.rs", &lib);
        self.write(&format!("app/src/{name}.rs"), text);
        assert!(self.cargo(&["fmt"]).status.success());
    }

    pub fn deny_warnings(&self) {
        let text = self.read("app/Cargo.toml");
        let text = format!("{text}\n[lints.rust]\nwarnings = \"deny\"\n");
        self.write("app/Cargo.toml", &text);
    }

    pub fn exists(&self, path: &str) -> bool {
        self.root.join(path).exists()
    }

    /// Every file except build output, byte for byte.
    pub fn snapshot(&self) -> Snapshot {
        fn visit(dir: &Path, out: &mut Snapshot) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.ends_with("target") {
                    continue;
                }
                if path.is_dir() {
                    // Empty directories count too: nothing may be left behind.
                    out.insert(path.clone(), Vec::new());
                    visit(&path, out);
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = Snapshot::new();
        visit(&self.root, &mut out);
        out
    }

    /// Applies a change and checks everything that must hold for any refactoring: it compiles
    /// without warnings, the tests pass, it stays formatted, and `undo` restores every byte.
    pub fn check_apply(&self, args: &[&str]) -> String {
        let before = self.snapshot();
        let dry = self.refa(args);
        assert!(dry.status.success(), "{}", show(&dry));
        assert!(self.snapshot() == before, "the dry run wrote something");

        let output = self.refa(&[args, &["--apply"]].concat());
        assert!(output.status.success(), "{}", show(&output));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("new warnings"), "{text}");
        let after = self.snapshot();
        assert!(after != before, "nothing changed:\n{text}");

        let tests = self.cargo(&["test", "--workspace", "--locked"]);
        assert!(tests.status.success(), "{}", show(&tests));
        assert!(!show(&tests).contains("warning:"), "{}", show(&tests));
        let format = self.cargo(&["fmt", "--check"]);
        assert!(format.status.success(), "{}", show(&format));

        let undo = self.refa(&["undo"]);
        assert!(undo.status.success(), "{}", show(&undo));
        assert!(self.snapshot() == before, "undo did not restore everything");

        let again = self.refa(&[args, &["--apply"]].concat());
        assert!(again.status.success(), "{}", show(&again));
        assert!(
            self.snapshot() == after,
            "a second run gave a different result"
        );
        text
    }

    /// Runs something that must be refused without touching any file.
    pub fn check_refused(&self, args: &[&str]) -> String {
        let before = self.snapshot();
        let output = self.refa(args);
        assert_eq!(output.status.code(), Some(1), "{}", show(&output));
        assert!(self.snapshot() == before, "a refused run changed files");
        String::from_utf8(output.stderr).unwrap()
    }
}

pub fn show(output: &Output) -> String {
    format!(
        "{}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
