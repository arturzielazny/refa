//! Runs `cargo check` (or clippy) and reads its diagnostics.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    pub clippy: bool,
    pub all_features: bool,
    pub features: Vec<String>,
    pub exclude: Vec<String>,
}

impl CheckOptions {
    fn args(&self, root: &Path) -> Vec<String> {
        let command = if self.clippy { "clippy" } else { "check" };
        let mut args = vec![
            command.to_owned(),
            "--workspace".to_owned(),
            "--all-targets".to_owned(),
            // One failing crate must not hide what is wrong in the others.
            "--keep-going".to_owned(),
        ];
        if self.all_features {
            args.push("--all-features".to_owned());
        }
        if !self.features.is_empty() {
            args.push(format!("--features={}", self.features.join(",")));
        }
        args.extend(self.exclude.iter().map(|p| format!("--exclude={p}")));
        // Checking must not update dependencies as a side effect.
        if root.join("Cargo.lock").exists() {
            args.push("--locked".to_owned());
        }
        args
    }

    /// The command as a user would type it.
    pub fn describe(&self, root: &Path) -> String {
        format!("cargo {}", self.args(root).join(" "))
    }
}

/// A place in a file, 1-based, with columns counted in characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Span {
    pub file: PathBuf,
    pub line: usize,
    pub column: usize,
    pub primary: bool,
    pub replacement: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    pub is_error: bool,
    pub code: String,
    pub message: String,
    /// Root file of the crate being compiled.
    pub krate: PathBuf,
    pub spans: Vec<Span>,
    /// Spans of attached notes and suggestions.
    pub notes: Vec<Span>,
}

impl Diagnostic {
    pub fn primary(&self) -> Option<&Span> {
        self.spans.iter().find(|s| s.primary)
    }

    /// Whether this is a lint such as `unused_imports`, which `deny(warnings)` may have turned
    /// into an error, rather than code that cannot compile.
    pub fn is_lint(&self) -> bool {
        let is_error_code = self
            .code
            .strip_prefix('E')
            .is_some_and(|n| n.parse::<u32>().is_ok());
        !self.code.is_empty() && !is_error_code
    }

    /// Identifies "the same" diagnostic before and after code moved around.
    pub fn key(&self) -> (String, String) {
        (self.code.clone(), self.message.clone())
    }

    pub fn show(&self, root: &Path) -> String {
        let place = self.primary().map_or_else(String::new, |s| {
            let file = s.file.strip_prefix(root).unwrap_or(&s.file);
            format!("{}:{}:{} ", file.display(), s.line, s.column)
        });
        let code = if self.code.is_empty() {
            String::new()
        } else {
            format!("[{}] ", self.code)
        };
        let message = self.message.lines().next().unwrap_or_default();
        format!("{place}{code}{message}")
    }
}

/// A library is usually compiled twice: as it is, and with its unit tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct Builds {
    pub all: usize,
    pub test: usize,
}

#[derive(Debug, Default)]
pub struct Run {
    pub success: bool,
    pub diagnostics: Vec<Diagnostic>,
    /// How often each crate root was compiled.
    pub builds: HashMap<PathBuf, Builds>,
    /// The end of cargo's own output, for failures without a diagnostic.
    pub stderr: String,
}

impl Run {
    /// Everything that made the check fail, lints included.
    pub fn failures(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error)
    }

    /// Errors in the code itself.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.failures().filter(|d| !d.is_lint())
    }

    /// Lints, whether they are warnings here or denied.
    pub fn lints(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_lint())
    }

    /// Whether the code compiles, even if denied lints made the check fail.
    pub fn compiles(&self) -> bool {
        self.success || self.errors().next().is_none() && self.lints().next().is_some()
    }
}

#[derive(Deserialize)]
#[serde(tag = "reason")]
enum Message {
    #[serde(rename = "compiler-message")]
    Diagnosed {
        target: RawTarget,
        message: RawDiagnostic,
    },
    #[serde(rename = "compiler-artifact")]
    Built {
        target: RawTarget,
        profile: RawProfile,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct RawProfile {
    test: bool,
}

#[derive(Deserialize)]
struct RawTarget {
    src_path: PathBuf,
}

#[derive(Deserialize)]
struct RawDiagnostic {
    message: String,
    code: Option<RawCode>,
    level: String,
    spans: Vec<RawSpan>,
    children: Vec<RawDiagnostic>,
}

#[derive(Deserialize)]
struct RawCode {
    code: String,
}

#[derive(Deserialize)]
struct RawSpan {
    file_name: PathBuf,
    line_start: usize,
    column_start: usize,
    is_primary: bool,
    suggested_replacement: Option<String>,
    expansion: Option<Box<RawExpansion>>,
}

#[derive(Deserialize)]
struct RawExpansion {
    span: RawSpan,
}

impl RawSpan {
    /// Follows macro expansions out to the code the user wrote.
    fn outermost(&self, root: &Path) -> &RawSpan {
        match &self.expansion {
            Some(e) if !root.join(&self.file_name).starts_with(root) => e.span.outermost(root),
            _ => self,
        }
    }

    fn read(&self, root: &Path) -> Span {
        let span = self.outermost(root);
        Span {
            file: root.join(&span.file_name),
            line: span.line_start,
            column: span.column_start,
            primary: self.is_primary,
            replacement: self.suggested_replacement.clone(),
        }
    }
}

/// Checks the whole workspace with all targets.
pub fn run(root: &Path, options: &CheckOptions) -> Result<Run> {
    let output = Command::new("cargo")
        .args(options.args(root))
        .arg("--message-format=json")
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .context("running cargo")?;
    let mut run = Run {
        success: output.status.success(),
        ..Run::default()
    };
    for line in output
        .stdout
        .split(|&b| b == b'\n')
        .filter(|l| l.starts_with(b"{"))
    {
        match serde_json::from_slice(line) {
            Ok(Message::Built { target, profile }) => {
                let builds = run.builds.entry(target.src_path).or_default();
                builds.all += 1;
                builds.test += usize::from(profile.test);
            }
            Ok(Message::Diagnosed { target, message }) => {
                let is_error = message.level.starts_with("error");
                if !is_error && message.level != "warning" {
                    continue;
                }
                // "aborting due to 3 previous errors", "2 warnings emitted"
                if message.spans.is_empty() && message.code.is_none() && !is_error {
                    continue;
                }
                if message.message.starts_with("aborting due to") {
                    continue;
                }
                run.diagnostics.push(Diagnostic {
                    is_error,
                    code: message.code.map(|c| c.code).unwrap_or_default(),
                    message: message.message,
                    krate: target.src_path,
                    spans: message.spans.iter().map(|s| s.read(root)).collect(),
                    notes: message
                        .children
                        .iter()
                        .flat_map(|c| &c.spans)
                        .map(|s| s.read(root))
                        .collect(),
                });
            }
            Ok(Message::Other) | Err(_) => {}
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<&str> = stderr.lines().rev().take(15).collect();
    run.stderr = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    Ok(run)
}
