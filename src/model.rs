//! The module tree of every crate, and syntactic name resolution over it.
//!
//! Resolution covers what moving code needs: modules, items, `use`, re-exports and globs.
//! It does not expand macros or infer types; `cargo check` covers the rest.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use ra_ap_syntax::ast::{self, HasAttrs as _, HasName as _, HasVisibility as _};
use ra_ap_syntax::{AstNode as _, SyntaxKind, SyntaxNode};

use crate::refs::{Leaf, leaves};
use crate::sources::Sources;
use crate::workspace::{KrateId, Workspace};

pub type ModuleId = usize;

/// A module by position rather than by id, so it stays valid while the tree changes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Addr {
    pub krate: KrateId,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vis {
    Private,
    Super,
    Crate,
    In(Vec<String>),
    Pub,
}

impl Vis {
    pub fn of(node: &SyntaxNode) -> Vis {
        let Some(vis) = node.children().find_map(ast::Visibility::cast) else {
            return Vis::Private;
        };
        match vis.kind() {
            ast::VisibilityKind::Pub => Vis::Pub,
            ast::VisibilityKind::PubCrate => Vis::Crate,
            ast::VisibilityKind::PubSuper => Vis::Super,
            ast::VisibilityKind::PubSelf => Vis::Private,
            ast::VisibilityKind::In(path) => Vis::In(
                path.syntax()
                    .text()
                    .to_string()
                    .split("::")
                    .map(|s| s.trim().to_owned())
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Def {
    pub node: SyntaxNode,
    pub kind: SyntaxKind,
    pub module: Option<ModuleId>,
}

/// One name (or glob) brought into a module by `use`.
#[derive(Debug, Clone)]
pub struct Import {
    pub leaf: Leaf,
    pub vis: Vis,
    pub vis_text: String,
    /// `#[cfg(..)]` attributes on the `use` item.
    pub cfgs: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Scope {
    pub defs: HashMap<String, Vec<Def>>,
    pub imports: Vec<Import>,
    pub globs: Vec<Import>,
}

impl Scope {
    pub fn binds(&self, name: &str) -> bool {
        self.defs.contains_key(name) || self.imports.iter().any(|i| i.leaf.binding() == Some(name))
    }
}

#[derive(Debug)]
pub struct Module {
    pub krate: KrateId,
    pub path: Vec<String>,
    pub file: PathBuf,
    pub parent: Option<ModuleId>,
    /// `SOURCE_FILE` for file modules, `ITEM_LIST` for inline ones.
    pub container: SyntaxNode,
    /// The `mod` item that declares this module, in the parent's file.
    pub decl: Option<SyntaxNode>,
    /// Where files of child modules live.
    pub child_dir: PathBuf,
    pub has_path_attr: bool,
    pub scope: Scope,
}

impl Module {
    pub fn is_inline(&self) -> bool {
        self.container.kind() == SyntaxKind::ITEM_LIST
    }

    pub fn addr(&self) -> Addr {
        Addr {
            krate: self.krate,
            path: self.path.clone(),
        }
    }

    /// Names of the inline modules between the file and this module.
    pub fn inline_path(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .container
            .ancestors()
            .filter_map(ast::Module::cast)
            .filter_map(|m| Some(m.name()?.text().to_string()))
            .collect();
        names.reverse();
        names
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Module(ModuleId),
    Def(ModuleId, String),
}

#[derive(Debug)]
pub struct Model {
    pub modules: Vec<Module>,
    /// Root module of each crate, indexed by [`KrateId`].
    pub roots: Vec<Option<ModuleId>>,
    pub externs: Vec<HashMap<String, KrateId>>,
    by_addr: HashMap<Addr, ModuleId>,
    /// Files with syntax errors, which must not be edited.
    pub broken: HashSet<PathBuf>,
}

type Seen = HashSet<(ModuleId, usize)>;

impl Model {
    pub fn build(ws: &Workspace, sources: &mut Sources) -> Result<Self> {
        let mut model = Model {
            modules: Vec::new(),
            roots: Vec::new(),
            externs: ws.krates.iter().map(|k| k.externs.clone()).collect(),
            by_addr: HashMap::new(),
            broken: HashSet::new(),
        };
        for (id, krate) in ws.krates.iter().enumerate() {
            let dir = krate.root_file.parent().unwrap_or(&ws.root).to_owned();
            let root = model.add_file(ws, sources, id, None, &krate.root_file, dir, None)?;
            model.roots.push(root);
        }
        Ok(model)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "private recursion state of the tree walk"
    )]
    fn add_file(
        &mut self,
        ws: &Workspace,
        sources: &mut Sources,
        krate: KrateId,
        parent: Option<ModuleId>,
        file: &Path,
        child_dir: PathBuf,
        decl: Option<(String, SyntaxNode, bool)>,
    ) -> Result<Option<ModuleId>> {
        // A `#[path]` cycle would otherwise recurse forever.
        let mut above = parent;
        while let Some(id) = above {
            if self.modules[id].file == file && !self.modules[id].is_inline() {
                bail!("{} includes itself as a module", file.display());
            }
            above = self.modules[id].parent;
        }
        let Some((tree, errors)) = sources.tree(file, ws.krates[krate].edition)? else {
            return Ok(None);
        };
        if errors > 0 {
            self.broken.insert(file.to_owned());
        }
        let container = tree.syntax().clone();
        self.add_module(ws, sources, krate, parent, file, container, child_dir, decl)
            .map(Some)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "private recursion state of the tree walk"
    )]
    fn add_module(
        &mut self,
        ws: &Workspace,
        sources: &mut Sources,
        krate: KrateId,
        parent: Option<ModuleId>,
        file: &Path,
        container: SyntaxNode,
        child_dir: PathBuf,
        decl: Option<(String, SyntaxNode, bool)>,
    ) -> Result<ModuleId> {
        let id = self.modules.len();
        let mut path = parent
            .map(|p| self.modules[p].path.clone())
            .unwrap_or_default();
        let (decl, has_path_attr) = match decl {
            Some((name, node, has_path)) => {
                path.push(name);
                (Some(node), has_path)
            }
            None => (None, false),
        };
        self.by_addr
            .entry(Addr {
                krate,
                path: path.clone(),
            })
            .or_insert(id);
        self.modules.push(Module {
            krate,
            path,
            file: file.to_owned(),
            parent,
            container: container.clone(),
            decl,
            child_dir: child_dir.clone(),
            has_path_attr,
            scope: Scope::default(),
        });
        let mut scope = Scope::default();
        for item in container.children() {
            if let Some(stmt) = ast::Use::cast(item.clone()) {
                let vis_text = item
                    .children()
                    .find_map(ast::Visibility::cast)
                    .map(|v| v.syntax().text().to_string())
                    .unwrap_or_default();
                let cfgs = cfg_attrs(&item);
                for leaf in leaves(&stmt) {
                    let glob = leaf.glob;
                    let import = Import {
                        leaf,
                        vis: Vis::of(&item),
                        vis_text: vis_text.clone(),
                        cfgs: cfgs.clone(),
                    };
                    if glob {
                        scope.globs.push(import)
                    } else {
                        scope.imports.push(import)
                    }
                }
                continue;
            }
            let Some(name) = item_name(&item) else {
                continue;
            };
            let mut module = None;
            if let Some(decl) = ast::Module::cast(item.clone()) {
                module = self.add_child(ws, sources, id, &name, &decl)?;
            }
            scope.defs.entry(name).or_default().push(Def {
                kind: item.kind(),
                node: item,
                module,
            });
        }
        self.modules[id].scope = scope;
        Ok(id)
    }

    fn add_child(
        &mut self,
        ws: &Workspace,
        sources: &mut Sources,
        parent: ModuleId,
        name: &str,
        decl: &ast::Module,
    ) -> Result<Option<ModuleId>> {
        let krate = self.modules[parent].krate;
        let file = self.modules[parent].file.clone();
        let dir = self.modules[parent].child_dir.clone();
        let plain = name.trim_start_matches("r#");
        let path_attr = decl.attrs().find_map(|a| path_attribute(&a));
        let described = Some((name.to_owned(), decl.syntax().clone(), path_attr.is_some()));
        if let Some(list) = decl.item_list() {
            let container = list.syntax().clone();
            let dir = dir.join(plain);
            return self
                .add_module(
                    ws,
                    sources,
                    krate,
                    Some(parent),
                    &file,
                    container,
                    dir,
                    described,
                )
                .map(Some);
        }
        if let Some(path) = path_attr {
            let base = if self.modules[parent].is_inline() {
                dir
            } else {
                file.parent().unwrap_or(&ws.root).to_owned()
            };
            let target = base.join(path);
            let target = target.canonicalize().unwrap_or(target);
            let child_dir = target.parent().unwrap_or(&ws.root).to_owned();
            return self.add_file(
                ws,
                sources,
                krate,
                Some(parent),
                &target,
                child_dir,
                described,
            );
        }
        for candidate in [
            dir.join(format!("{plain}.rs")),
            dir.join(plain).join("mod.rs"),
        ] {
            if sources.exists(&candidate)? {
                let child_dir = dir.join(plain);
                return self.add_file(
                    ws,
                    sources,
                    krate,
                    Some(parent),
                    &candidate,
                    child_dir,
                    described,
                );
            }
        }
        Ok(None)
    }

    pub fn find(&self, addr: &Addr) -> Option<ModuleId> {
        self.by_addr.get(addr).copied()
    }

    /// Whether `inner` is `outer` or one of its descendants.
    pub fn is_within(&self, inner: ModuleId, outer: ModuleId) -> bool {
        std::iter::successors(Some(inner), |&m| self.modules[m].parent).any(|m| m == outer)
    }

    pub fn defines(&self, module: ModuleId, name: &str) -> bool {
        self.modules[module].scope.defs.contains_key(name)
    }

    /// Finds what `name` means inside `module`, following imports and globs.
    ///
    /// `None` means it is not something this workspace defines.
    pub fn lookup(&self, module: ModuleId, name: &str, want_module: bool) -> Option<Found> {
        self.lookup_in(module, name, want_module, &mut Seen::new())
    }

    fn lookup_in(
        &self,
        module: ModuleId,
        name: &str,
        want_module: bool,
        seen: &mut Seen,
    ) -> Option<Found> {
        let scope = &self.modules[module].scope;
        if let Some(defs) = scope.defs.get(name) {
            let child = defs.iter().find_map(|d| d.module);
            let other = defs.iter().any(|d| d.kind != SyntaxKind::MODULE);
            return match child {
                Some(child) if want_module || !other => Some(Found::Module(child)),
                _ => Some(Found::Def(module, name.to_owned())),
            };
        }
        let key = |leaf: &Leaf| (module, leaf.offset);
        for import in &scope.imports {
            if import.leaf.binding() == Some(name) && seen.insert(key(&import.leaf)) {
                return self.resolve_in(module, &import.leaf.segs, import.leaf.absolute, seen);
            }
        }
        for glob in &scope.globs {
            if !seen.insert(key(&glob.leaf)) {
                continue;
            }
            let target = self.resolve_in(module, &glob.leaf.segs, glob.leaf.absolute, seen);
            if let Some(Found::Module(target)) = target
                && target != module
                && let Some(found) = self.lookup_in(target, name, want_module, seen)
            {
                return Some(found);
            }
        }
        let krate = self.externs[self.modules[module].krate].get(name)?;
        self.roots[*krate].map(Found::Module)
    }

    pub fn resolve(&self, module: ModuleId, segs: &[String], absolute: bool) -> Option<Found> {
        self.resolve_in(module, segs, absolute, &mut Seen::new())
    }

    fn resolve_in(
        &self,
        module: ModuleId,
        segs: &[String],
        absolute: bool,
        seen: &mut Seen,
    ) -> Option<Found> {
        let mut current: Option<Found> = None;
        for (i, seg) in segs.iter().enumerate() {
            let more = i + 1 < segs.len();
            current = Some(match (&current, seg.as_str()) {
                (None, "crate" | "$crate") => {
                    Found::Module(self.roots[self.modules[module].krate]?)
                }
                (None, "self") => Found::Module(module),
                (None, "super") => Found::Module(self.modules[module].parent?),
                (None, name) if absolute => {
                    let krate = self.externs[self.modules[module].krate].get(name)?;
                    Found::Module(self.roots[*krate]?)
                }
                (None, name) => self.lookup_in(module, name, more, seen)?,
                (Some(Found::Module(at)), "super") => Found::Module(self.modules[*at].parent?),
                (Some(Found::Module(at)), "self") => Found::Module(*at),
                (Some(Found::Module(at)), name) => match self.lookup_in(*at, name, more, seen)? {
                    // `a::name` never reaches the extern prelude.
                    Found::Module(root)
                        if self.modules[root].parent.is_none()
                            && !self.modules[*at].scope.binds(name) =>
                    {
                        return None;
                    }
                    found => found,
                },
                // An associated item or enum variant: the item itself is what matters.
                (Some(Found::Def(..)), _) => return current,
            });
        }
        current
    }

    /// The module that a glob in `module` takes `name` from, if no explicit binding exists.
    pub fn glob_origin(&self, module: ModuleId, name: &str) -> Option<ModuleId> {
        if self.modules[module].scope.binds(name) {
            return None;
        }
        self.modules[module].scope.globs.iter().find_map(|glob| {
            match self.resolve(module, &glob.leaf.segs, glob.leaf.absolute)? {
                Found::Module(target) if target != module => {
                    if self.modules[target].scope.binds(name) {
                        Some(target)
                    } else {
                        self.lookup(target, name, false)?;
                        self.glob_origin(target, name)
                    }
                }
                _ => None,
            }
        })
    }

    /// Rewrites a path so that it no longer depends on the module it is written in.
    ///
    /// Paths into other crates come back unchanged.
    pub fn absolutize(&self, module: ModuleId, segs: &[String], absolute: bool) -> Vec<String> {
        self.absolutize_in(module, segs, absolute, &mut Seen::new())
    }

    fn absolutize_in(
        &self,
        module: ModuleId,
        segs: &[String],
        absolute: bool,
        seen: &mut Seen,
    ) -> Vec<String> {
        let relative = leading_relative(segs);
        if relative > 0 {
            let base = segs[..relative]
                .iter()
                .try_fold(module, |at, seg| match seg.as_str() {
                    "super" => self.modules[at].parent,
                    _ => Some(at),
                });
            let Some(base) = base else {
                return segs.to_vec();
            };
            return [self.path_of(base), segs[relative..].to_vec()].concat();
        }
        let Some(first) = segs.first() else {
            return Vec::new();
        };
        if absolute || first == "crate" || first == "$crate" {
            return segs.to_vec();
        }
        let scope = &self.modules[module].scope;
        if scope.defs.contains_key(first) {
            return [self.path_of(module), segs.to_vec()].concat();
        }
        for import in &scope.imports {
            if import.leaf.binding() == Some(first) && seen.insert((module, import.leaf.offset)) {
                let base =
                    self.absolutize_in(module, &import.leaf.segs, import.leaf.absolute, seen);
                return [base, segs[1..].to_vec()].concat();
            }
        }
        if let Some(origin) = self.glob_origin(module, first) {
            return self.absolutize_in(origin, segs, false, seen);
        }
        segs.to_vec()
    }

    /// `crate::a::b` for a module.
    pub fn path_of(&self, module: ModuleId) -> Vec<String> {
        crate_path(&self.modules[module].path)
    }

    /// Whether something declared in `at` with visibility `vis` can be used from `from`.
    pub fn is_visible(&self, vis: &Vis, at: ModuleId, from: ModuleId) -> bool {
        let same_krate = self.modules[at].krate == self.modules[from].krate;
        match vis {
            Vis::Pub => true,
            Vis::Crate => same_krate,
            Vis::Private => self.is_within(from, at),
            Vis::Super => self.is_within(from, self.modules[at].parent.unwrap_or(at)),
            Vis::In(path) => match self.resolve(at, path, false) {
                Some(Found::Module(scope)) => self.is_within(from, scope),
                _ => false,
            },
        }
    }
}

pub fn crate_path(path: &[String]) -> Vec<String> {
    std::iter::once("crate".to_owned())
        .chain(path.iter().cloned())
        .collect()
}

/// Number of leading `self` and `super` segments.
pub fn leading_relative(segs: &[String]) -> usize {
    segs.iter()
        .take_while(|s| matches!(s.as_str(), "self" | "super"))
        .count()
}

/// The name an item adds to its module, or `None` for impls, macro calls and the like.
pub fn item_name(node: &SyntaxNode) -> Option<String> {
    use SyntaxKind::{
        CONST, ENUM, FN, MACRO_DEF, MACRO_RULES, MODULE, STATIC, STRUCT, TRAIT, TYPE_ALIAS, UNION,
    };
    let named = matches!(
        node.kind(),
        CONST
            | ENUM
            | FN
            | MACRO_DEF
            | MACRO_RULES
            | MODULE
            | STATIC
            | STRUCT
            | TRAIT
            | TYPE_ALIAS
            | UNION
    );
    if !named {
        return None;
    }
    node.children()
        .find_map(ast::Name::cast)
        .map(|n| n.text().to_string())
}

pub fn cfg_attrs(node: &SyntaxNode) -> Vec<String> {
    node.children()
        .filter_map(ast::Attr::cast)
        .map(|a| a.syntax().text().to_string())
        .filter(|t| t.trim_start_matches(['#', '[', ' ']).starts_with("cfg"))
        .collect()
}

/// Whether the item only exists in test builds.
pub fn is_cfg_test(node: &SyntaxNode) -> bool {
    cfg_attrs(node)
        .iter()
        .any(|a| a.replace(' ', "") == "#[cfg(test)]")
}

fn path_attribute(attr: &ast::Attr) -> Option<String> {
    let text = attr.syntax().text().to_string();
    let rest = text
        .strip_prefix("#[")?
        .trim_start()
        .strip_prefix("path")?
        .trim_start();
    let value = rest.strip_prefix('=')?.trim().strip_suffix(']')?.trim();
    Some(value.strip_prefix('"')?.strip_suffix('"')?.to_owned())
}

pub fn span(node: &SyntaxNode) -> Range<usize> {
    node.text_range().into()
}

/// The visibility an item is declared with.
pub fn vis_text(node: &SyntaxNode) -> String {
    ast::AnyHasVisibility::cast(node.clone())
        .and_then(|n| n.visibility())
        .map(|v| v.syntax().text().to_string())
        .unwrap_or_default()
}
