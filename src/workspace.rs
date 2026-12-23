//! The packages and crates of a Cargo workspace, read from `cargo metadata`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use ra_ap_syntax::Edition;
use serde::Deserialize;

pub type KrateId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KrateKind {
    Lib,
    Bin,
    /// Integration tests, examples and benches.
    Other,
}

/// One compiled crate: a library, binary, integration test, example or bench.
#[derive(Debug)]
pub struct Krate {
    pub name: String,
    pub package: usize,
    pub kind: KrateKind,
    pub root_file: PathBuf,
    pub edition: Edition,
    /// Workspace libraries this crate can name, by the name it uses for them.
    pub externs: HashMap<String, KrateId>,
}

#[derive(Debug)]
pub struct Package {
    pub name: String,
    pub dir: PathBuf,
}

#[derive(Debug)]
pub struct Workspace {
    pub root: PathBuf,
    pub target_dir: PathBuf,
    pub packages: Vec<Package>,
    pub krates: Vec<Krate>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<MetaPackage>,
    workspace_root: PathBuf,
    target_directory: PathBuf,
}

#[derive(Deserialize)]
struct MetaPackage {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<MetaTarget>,
    dependencies: Vec<MetaDependency>,
}

#[derive(Deserialize)]
struct MetaTarget {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
    edition: String,
}

#[derive(Deserialize)]
struct MetaDependency {
    name: String,
    rename: Option<String>,
    path: Option<PathBuf>,
}

impl Workspace {
    /// Reads the workspace that contains `dir`, or the one of `manifest` if given.
    pub fn load(dir: &Path, manifest: Option<&Path>) -> Result<Self> {
        let mut command = Command::new("cargo");
        // `--no-deps` keeps cargo from resolving, so it neither uses the network nor
        // writes Cargo.lock.
        command
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(dir);
        if let Some(manifest) = manifest {
            command.arg("--manifest-path").arg(manifest);
        }
        let output = command.output().context("running cargo metadata")?;
        if !output.status.success() {
            bail!(
                "cargo metadata failed:\n{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let meta: Metadata =
            serde_json::from_slice(&output.stdout).context("reading cargo metadata")?;
        Self::from_metadata(meta)
    }

    fn from_metadata(meta: Metadata) -> Result<Self> {
        let root = meta
            .workspace_root
            .canonicalize()
            .context("locating the workspace root")?;
        let mut packages = Vec::new();
        let mut krates = Vec::new();
        let mut libs: HashMap<String, KrateId> = HashMap::new();
        for package in &meta.packages {
            let dir = package
                .manifest_path
                .parent()
                .context("package without a directory")?;
            let index = packages.len();
            packages.push(Package {
                name: package.name.clone(),
                dir: dir.canonicalize()?,
            });
            for target in &package.targets {
                let kind = match target.kind.first().map(String::as_str) {
                    Some("custom-build") | None => continue,
                    Some("bin") => KrateKind::Bin,
                    Some("test" | "example" | "bench") => KrateKind::Other,
                    Some(_) => KrateKind::Lib,
                };
                if kind == KrateKind::Lib {
                    libs.insert(package.name.clone(), krates.len());
                }
                let Ok(edition) = target.edition.parse::<Edition>() else {
                    bail!(
                        "package {} uses an unknown edition {}",
                        package.name,
                        target.edition
                    );
                };
                krates.push(Krate {
                    name: target.name.replace('-', "_"),
                    package: index,
                    kind,
                    root_file: target
                        .src_path
                        .canonicalize()
                        .unwrap_or_else(|_| target.src_path.clone()),
                    edition,
                    externs: HashMap::new(),
                });
            }
        }
        for (index, package) in meta.packages.iter().enumerate() {
            let mut externs = HashMap::new();
            for dep in package.dependencies.iter().filter(|d| d.path.is_some()) {
                if let Some(&lib) = libs.get(&dep.name) {
                    let name = dep
                        .rename
                        .clone()
                        .unwrap_or_else(|| krates[lib].name.clone());
                    externs.insert(name.replace('-', "_"), lib);
                }
            }
            let own_lib = libs.get(&package.name).copied();
            for krate in krates.iter_mut().filter(|k| k.package == index) {
                krate.externs.clone_from(&externs);
            }
            if let Some(lib) = own_lib {
                let name = krates[lib].name.clone();
                for krate in krates.iter_mut().filter(|k| k.package == index) {
                    if krate.kind != KrateKind::Lib {
                        krate.externs.insert(name.clone(), lib);
                    }
                }
            }
        }
        Ok(Self {
            root,
            target_dir: meta.target_directory,
            packages,
            krates,
        })
    }

    /// A path as shown to the user: relative to the workspace root.
    pub fn display(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }
}
