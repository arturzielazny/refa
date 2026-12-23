//! Works out how every reference must change when items or a module move.
//!
//! The same rules serve both operations: something with a name leaves one module (`source`)
//! and appears in another (`dest`). Text that stays behind must find it in the new place, and
//! text that moves along must still find everything it used in the old one.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::PathBuf;

use ra_ap_syntax::ast::{self, HasName as _};
use ra_ap_syntax::{AstNode as _, SyntaxKind};

use crate::edits::Edits;
use crate::imports::{ImportSpec, indent_at, line_range, without_leaves};
use crate::layout::{normalize, relative};
use crate::model::{
    Addr, Found, Import, Model, ModuleId, Vis, crate_path, leading_relative, span, vis_text,
};
use crate::refs::{Kind, Leaf, Mention, Refs, UseStmt};
use crate::workspace::KrateId;

/// Something that must be usable from a module after the move.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Demand {
    pub from: Addr,
    pub krate: KrateId,
    /// Path from the crate root, without `crate`.
    pub path: Vec<String>,
}

/// Everything that has to happen besides moving the text itself.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Edits against the current text of each file.
    pub edits: BTreeMap<PathBuf, Edits>,
    /// Imports to add, by the module's address after the move.
    pub imports: BTreeMap<Addr, Vec<ImportSpec>>,
    /// Imports that may be needed for trait methods or glob names; tried only on errors.
    pub fallbacks: BTreeMap<Addr, Vec<ImportSpec>>,
    /// What each name meant before the move, for names the search missed (in macro output, for
    /// example); looked up only when the compiler asks for that name.
    pub meanings: BTreeMap<Addr, Vec<ImportSpec>>,
    pub demands: BTreeSet<Demand>,
    /// Re-exports that became unnecessary: the item itself needs at least this visibility.
    pub raises: Vec<(Addr, String, String)>,
    pub references: usize,
    /// Reasons why the move would change what some code means.
    pub conflicts: BTreeSet<String>,
}

#[derive(Debug)]
pub enum Moved {
    /// Byte ranges of the moved items in the source module's file.
    Items(Vec<Range<usize>>),
    /// A file module with everything below it.
    Module(ModuleId),
}

#[derive(Debug)]
pub struct Relocation<'m> {
    pub model: &'m Model,
    /// The module that loses the names.
    pub source: ModuleId,
    pub names: BTreeSet<String>,
    /// Path of the module that gains them.
    pub dest: Vec<String>,
    /// The module's new name, if a moved module changes it.
    pub rename: Option<String>,
    pub moved: Moved,
    /// Where the moved text ends up, for each moved module that is a file.
    pub new_files: BTreeMap<ModuleId, PathBuf>,
}

/// Where a piece of text lives relative to the move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Home {
    Stays,
    /// Directly in the source module, among the moved items.
    MovedItem,
    /// In a module that moves as a whole.
    MovedModule,
}

#[derive(Debug)]
enum Decision {
    Keep,
    /// Replace segments `0..=upto` by `with`.
    Replace {
        upto: usize,
        with: Vec<String>,
    },
    /// Leave the text alone but import these names.
    Import(Vec<ImportSpec>),
    /// Change the first segment, and import the new name if needed.
    Rename {
        to: String,
        imports: Vec<ImportSpec>,
    },
}

impl Relocation<'_> {
    fn krate(&self) -> KrateId {
        self.model.modules[self.source].krate
    }

    fn dest_addr(&self) -> Addr {
        Addr {
            krate: self.krate(),
            path: self.dest.clone(),
        }
    }

    fn new_name(&self, name: &str) -> String {
        self.rename.clone().unwrap_or_else(|| name.to_owned())
    }

    fn is_moved_name(&self, at: ModuleId, name: &str) -> bool {
        at == self.source && self.names.contains(name) && self.model.defines(at, name)
    }

    fn moves_along(&self, module: ModuleId) -> bool {
        match &self.moved {
            Moved::Module(root) => self.model.is_within(module, *root),
            Moved::Items(ranges) => {
                if module == self.source || !self.model.is_within(module, self.source) {
                    return false;
                }
                // Only inline modules can be inside a moved range.
                let info = &self.model.modules[module];
                let start = span(&info.container).start;
                info.file == self.model.modules[self.source].file
                    && ranges.iter().any(|r| r.contains(&start))
            }
        }
    }

    fn home(&self, module: ModuleId, offset: usize) -> Home {
        if self.moves_along(module) {
            return Home::MovedModule;
        }
        match &self.moved {
            Moved::Items(ranges)
                if module == self.source && ranges.iter().any(|r| r.contains(&offset)) =>
            {
                Home::MovedItem
            }
            _ => Home::Stays,
        }
    }

    /// The address of a module's text after the move.
    fn new_addr(&self, module: ModuleId, home: Home) -> Addr {
        let old = self.model.modules[module].addr();
        match (home, &self.moved) {
            (Home::Stays, _) => old,
            (Home::MovedItem, _) => self.dest_addr(),
            (Home::MovedModule, Moved::Items(_)) => {
                let below = &old.path[self.model.modules[self.source].path.len()..];
                Addr {
                    krate: old.krate,
                    path: [&self.dest, below].concat(),
                }
            }
            (Home::MovedModule, Moved::Module(root)) => {
                let root = &self.model.modules[*root].path;
                let name = self.new_name(root.last().map_or("", String::as_str));
                let below = &old.path[root.len()..];
                Addr {
                    krate: old.krate,
                    path: [&self.dest, &[name][..], below].concat(),
                }
            }
        }
    }

    /// The full new path of a moved name, as written in `viewer`.
    fn new_path(&self, viewer: ModuleId, first: &str, name: &str) -> Vec<String> {
        let krate = self.model.modules[viewer].krate;
        let head = if krate == self.krate() {
            "crate".to_owned()
        } else {
            let externs = &self.model.externs[krate];
            if externs.get(first) == Some(&self.krate()) {
                first.to_owned()
            } else {
                let mut names: Vec<&String> = externs
                    .iter()
                    .filter(|(_, k)| **k == self.krate())
                    .map(|(n, _)| n)
                    .collect();
                names.sort();
                names
                    .first()
                    .map_or_else(|| "crate".to_owned(), |n| (*n).clone())
            }
        };
        [&[head][..], &self.dest, &[self.new_name(name)]].concat()
    }

    /// Index of the segment that names something that moves, reached directly.
    ///
    /// Paths through a re-export do not count: they stay valid once the re-export is updated.
    fn crossing(&self, module: ModuleId, segs: &[String], absolute: bool) -> Option<usize> {
        let mut at: Option<ModuleId> = None;
        for (i, seg) in segs.iter().enumerate() {
            let found = match (at, seg.as_str()) {
                (None, "crate" | "$crate") => {
                    Found::Module(self.model.roots[self.model.modules[module].krate]?)
                }
                (None, "self") => Found::Module(module),
                (None, "super") => Found::Module(self.model.modules[module].parent?),
                (None, name) => {
                    if !absolute && self.is_moved_name(module, name) {
                        return Some(i);
                    }
                    self.model.resolve(module, &segs[..1], absolute)?
                }
                (Some(current), "super") => Found::Module(self.model.modules[current].parent?),
                (Some(current), "self") => Found::Module(current),
                (Some(current), name) => {
                    if self.is_moved_name(current, name) || self.leaks_by_glob(current, name) {
                        return Some(i);
                    }
                    self.model.lookup(current, name, true)?
                }
            };
            match found {
                Found::Module(next) => at = Some(next),
                Found::Def(..) => return None,
            }
        }
        None
    }

    /// Whether `module::name` only works through a private glob import of the source.
    fn leaks_by_glob(&self, module: ModuleId, name: &str) -> bool {
        if module == self.source || !self.names.contains(name) {
            return false;
        }
        let public_glob = self.model.modules[module].scope.globs.iter().any(|g| {
            g.vis != Vis::Private
                && self.model.resolve(module, &g.leaf.segs, g.leaf.absolute)
                    == Some(Found::Module(self.source))
        });
        !public_glob && self.model.glob_origin(module, name) == Some(self.source)
    }

    /// Replaces the start of an absolute path if it names something that moves.
    fn relocated(&self, viewer: ModuleId, abs: Vec<String>) -> Vec<String> {
        if abs.first().is_some_and(|s| {
            s == "crate" || self.model.externs[self.model.modules[viewer].krate].contains_key(s)
        }) && let Some(k) = self.crossing(viewer, &abs, abs[0] != "crate")
        {
            return [
                self.new_path(viewer, &abs[0], &abs[k]),
                abs[k + 1..].to_vec(),
            ]
            .concat();
        }
        abs
    }

    /// Replaces segments `0..count`, which mean `base`, taking the move into account.
    fn rebase(
        &self,
        viewer: ModuleId,
        segs: &[String],
        count: usize,
        base: Vec<String>,
    ) -> Decision {
        let abs = [&base[..], &segs[count..]].concat();
        match self.crossing(viewer, &abs, false) {
            Some(k) if k >= base.len() => Decision::Replace {
                upto: count + (k - base.len()),
                with: self.new_path(viewer, &abs[0], &abs[k]),
            },
            Some(k) => Decision::Replace {
                upto: count - 1,
                with: [
                    self.new_path(viewer, &abs[0], &abs[k]),
                    base[k + 1..].to_vec(),
                ]
                .concat(),
            },
            None => Decision::Replace {
                upto: count - 1,
                with: base,
            },
        }
    }

    /// Where `super::X` really leads if `X` is only a private import of that module.
    fn behind_private_import(
        &self,
        module: ModuleId,
        path: &[String],
        count: usize,
    ) -> Option<Vec<String>> {
        let next = path.get(count)?;
        let Found::Module(reached) = self.model.resolve(module, &path[..count], false)? else {
            return None;
        };
        let scope = &self.model.modules[reached].scope;
        let private = scope
            .imports
            .iter()
            .any(|i| i.leaf.binding() == Some(next) && i.vis == Vis::Private);
        (private && !scope.defs.contains_key(next)).then(|| {
            self.model
                .absolutize(reached, std::slice::from_ref(next), false)
        })
    }

    /// The imports that give another module the same meaning of `name` as it has in `module`.
    fn imports_for(&self, module: ModuleId, name: &str) -> Vec<ImportSpec> {
        let scope = &self.model.modules[module].scope;
        if scope.defs.contains_key(name) {
            let path = [self.model.path_of(module), vec![name.to_owned()]].concat();
            return vec![ImportSpec::private(self.relocated(module, path))];
        }
        let explicit: Vec<ImportSpec> = scope
            .imports
            .iter()
            .filter(|i| i.leaf.binding() == Some(name))
            .map(|i| self.import_like(module, i))
            .collect();
        if !explicit.is_empty() {
            return explicit;
        }
        if let Some(origin) = self.model.glob_origin(module, name)
            && origin != module
        {
            return self.imports_for(origin, name);
        }
        // `use Enum::*` provides variants, which are not items of any module.
        let provides = |i: &&Import| {
            let target = self.model.resolve(module, &i.leaf.segs, i.leaf.absolute);
            matches!(target, Some(Found::Def(at, owner)) if self.has_variant(at, &owner, name))
        };
        let globs = scope.globs.iter().filter(provides);
        globs.map(|i| self.import_like(module, i)).collect()
    }

    fn has_variant(&self, module: ModuleId, owner: &str, name: &str) -> bool {
        let defs = self.model.modules[module].scope.defs.get(owner);
        defs.into_iter().flatten().any(|def| {
            let variants = def.node.descendants().filter_map(ast::Variant::cast);
            variants.filter_map(|v| v.name()).any(|n| n.text() == name)
        })
    }

    /// The same import, written so that it works in any module.
    fn import_like(&self, module: ModuleId, import: &Import) -> ImportSpec {
        ImportSpec {
            segs: self.absolute_leaf(module, &import.leaf),
            absolute: import.leaf.absolute,
            alias: import.leaf.alias.clone(),
            glob: import.leaf.glob,
            vis: String::new(),
            attrs: import.cfgs.clone(),
        }
    }

    /// Globs over modules this workspace does not define, such as `rand::prelude::*`.
    fn opaque_globs(&self, module: ModuleId) -> Vec<ImportSpec> {
        let globs = self.model.modules[module].scope.globs.iter();
        globs
            .filter(|g| {
                let target = self.model.resolve(module, &g.leaf.segs, g.leaf.absolute);
                target.is_none()
            })
            .map(|g| self.import_like(module, g))
            .collect()
    }

    /// Whether `name` comes from outside the module: the prelude, or an external crate.
    fn is_foreign(&self, module: ModuleId, name: &str) -> bool {
        !self.model.modules[module].scope.binds(name)
            && self.model.glob_origin(module, name).is_none()
            && self.imports_for(module, name).is_empty()
    }

    fn absolute_leaf(&self, module: ModuleId, leaf: &Leaf) -> Vec<String> {
        self.relocated(
            module,
            self.model.absolutize(module, &leaf.segs, leaf.absolute),
        )
    }

    fn decide(
        &self,
        module: ModuleId,
        home: Home,
        path: &[String],
        absolute: bool,
        in_use: bool,
    ) -> Decision {
        match home {
            Home::Stays => self.decide_staying(module, path, absolute, in_use),
            Home::MovedItem => self.decide_moved_item(path, absolute, in_use),
            Home::MovedModule => self.decide_moved_module(module, path, absolute, in_use),
        }
    }

    fn decide_staying(
        &self,
        module: ModuleId,
        path: &[String],
        absolute: bool,
        in_use: bool,
    ) -> Decision {
        let first = &path[0];
        match self.crossing(module, path, absolute) {
            Some(k) if k > 0 || in_use => {
                return Decision::Replace {
                    upto: k,
                    with: self.new_path(module, first, &path[k]),
                };
            }
            Some(_) => return self.bare(module, path),
            None => {}
        }
        if absolute {
            return Decision::Keep;
        }
        if self.names.contains(first)
            && self.model.glob_origin(module, first) == Some(self.source)
            && self.model.defines(self.source, first)
        {
            if in_use {
                return Decision::Replace {
                    upto: 0,
                    with: self.new_path(module, first, first),
                };
            }
            return self.bare(module, path);
        }
        self.renamed_import(module, path, in_use)
    }

    /// A moved name used without a path, which now has to be imported.
    fn bare(&self, module: ModuleId, path: &[String]) -> Decision {
        let name = &path[0];
        let spec = ImportSpec::private(self.new_path(module, "", name));
        let is_module = matches!(self.moved, Moved::Module(_));
        if is_module && path.len() == 1 {
            // A lone lowercase word is a variable far more often than a module.
            return Decision::Keep;
        }
        let is_dest = self.model.modules[module].addr() == self.dest_addr();
        let imports = if is_dest {
            Vec::new()
        } else {
            vec![spec.clone()]
        };
        match &self.rename {
            Some(new) if self.model.modules[module].scope.binds(new) => {
                Decision::Import(vec![ImportSpec {
                    alias: Some(name.clone()),
                    ..spec
                }])
            }
            Some(new) => Decision::Rename {
                to: new.clone(),
                imports,
            },
            None => Decision::Import(imports),
        }
    }

    /// `use crate::old; old::f()`: the import changes its name, so its uses must too.
    fn renamed_import(&self, module: ModuleId, path: &[String], in_use: bool) -> Decision {
        let Some(new) = &self.rename else {
            return Decision::Keep;
        };
        if path.len() < 2 && !in_use {
            return Decision::Keep;
        }
        let renamed = self.model.modules[module]
            .scope
            .imports
            .iter()
            .any(|import| {
                import.leaf.binding() == Some(&path[0])
                    && self.alias_for(module, &import.leaf, &import.vis).is_none()
                    && import.leaf.alias.is_none()
                    && self.crossing(module, &import.leaf.segs, import.leaf.absolute)
                        == Some(import.leaf.segs.len() - 1)
            });
        if renamed {
            Decision::Rename {
                to: new.clone(),
                imports: Vec::new(),
            }
        } else {
            Decision::Keep
        }
    }

    /// The alias that keeps an import of the renamed module working, if it needs one.
    fn alias_for(&self, module: ModuleId, leaf: &Leaf, vis: &Vis) -> Option<String> {
        let new = self.rename.as_ref()?;
        let old = leaf.binding()?;
        let must_keep = *vis != Vis::Private || self.model.modules[module].scope.binds(new);
        (leaf.alias.is_none() && must_keep).then(|| old.to_owned())
    }

    fn decide_moved_item(&self, path: &[String], absolute: bool, in_use: bool) -> Decision {
        let first = &path[0];
        let count = leading_relative(path);
        if count > 0 {
            if first == "super" && self.keeps_parent() {
                return self.replace_crossing(self.source, path);
            }
            let base = self.model.absolutize(self.source, &path[..count], false);
            if base[0] != "crate" {
                return Decision::Keep;
            }
            if let Some(real) = self.behind_private_import(self.source, path, count) {
                return self.rebase(self.source, path, count + 1, real);
            }
            return self.rebase(self.source, path, count, base);
        }
        if let Some(k) = self.crossing(self.source, path, absolute)
            && k > 0
        {
            return Decision::Replace {
                upto: k,
                with: self.new_path(self.source, first, &path[k]),
            };
        }
        if absolute || first == "crate" || self.is_moved_name(self.source, first) {
            return Decision::Keep;
        }
        if in_use {
            let base = self.model.absolutize(self.source, &path[..1], false);
            let expands = base.len() > 1 || base.first() != Some(first);
            return if expands {
                self.rebase(self.source, path, 1, base)
            } else {
                Decision::Keep
            };
        }
        Decision::Import(self.imports_for(self.source, first))
    }

    /// Whether `super` means the same module before and after the move.
    fn keeps_parent(&self) -> bool {
        let source = &self.model.modules[self.source].path;
        match self.moved {
            Moved::Module(_) => self.dest == *source,
            Moved::Items(_) => {
                let parent = |path: &[String]| path.split_last().map(|(_, rest)| rest.to_vec());
                parent(&self.dest).is_some() && parent(&self.dest) == parent(source)
            }
        }
    }

    fn replace_crossing(&self, module: ModuleId, path: &[String]) -> Decision {
        match self.crossing(module, path, false) {
            Some(k) => Decision::Replace {
                upto: k,
                with: self.new_path(module, &path[0], &path[k]),
            },
            None => Decision::Keep,
        }
    }

    fn decide_moved_module(
        &self,
        module: ModuleId,
        path: &[String],
        absolute: bool,
        in_use: bool,
    ) -> Decision {
        let first = &path[0];
        let count = leading_relative(path);
        if count > 0 {
            let reached = self.model.resolve(module, &path[..count], false);
            let Some(Found::Module(reached)) = reached else {
                return Decision::Keep;
            };
            if self.moves_along(reached) {
                return Decision::Keep;
            }
            if matches!(self.moved, Moved::Module(_)) && self.keeps_parent() {
                return self.replace_crossing(module, path);
            }
            if let (Moved::Items(_), true) = (&self.moved, reached == self.source) {
                // `super` still points at the module the items live in.
                let Some(next) = path.get(count) else {
                    return Decision::Keep;
                };
                if self.is_moved_name(reached, next) {
                    return Decision::Keep;
                }
            }
            if let Some(real) = self.behind_private_import(module, path, count) {
                return self.rebase(module, path, count + 1, real);
            }
            return self.rebase(module, path, count, self.model.path_of(reached));
        }
        if let Some(k) = self.crossing(module, path, absolute)
            && k > 0
        {
            return Decision::Replace {
                upto: k,
                with: self.new_path(module, first, &path[k]),
            };
        }
        if absolute || first == "crate" || in_use {
            return Decision::Keep;
        }
        let Some(origin) = self.model.glob_origin(module, first) else {
            return self.renamed_import(module, path, in_use);
        };
        if self.moves_along(origin) || self.is_moved_name(origin, first) {
            return Decision::Keep;
        }
        // The name came from a glob over a module that stays behind. Private imports of that
        // module are out of reach now, and in an item move `super::*` means another module.
        let by_import = !self.model.defines(origin, first);
        if by_import || matches!(self.moved, Moved::Items(_)) {
            return Decision::Import(self.imports_for(origin, first));
        }
        Decision::Keep
    }

    /// Visits the whole workspace and collects what has to change.
    pub fn run(&self, texts: &BTreeMap<PathBuf, std::sync::Arc<str>>) -> Outcome {
        let mut out = Outcome::default();
        for module in 0..self.model.modules.len() {
            let info = &self.model.modules[module];
            let Some(text) = texts.get(&info.file) else {
                continue;
            };
            let involved = module == self.source || self.moves_along(module);
            if !involved
                && !self.names.iter().any(|n| text.contains(n.as_str()))
                && !self.reexports_source(module)
            {
                continue;
            }
            let refs = Refs::collect(&info.container);
            for stmt in &refs.uses {
                self.visit_use(module, stmt, text, &mut out);
            }
            for mention in &refs.mentions {
                self.visit_mention(module, mention, &refs, &mut out);
            }
            self.visit_includes(module, &refs, &mut out);
            self.visit_restricted(module, &refs, &mut out);
            self.extend_globs(module, &mut out);
        }
        self.find_conflicts(&mut out);
        out
    }

    /// Finds names that would quietly mean something else after the move.
    ///
    /// The compiler accepts code whose `Result` is suddenly a different `Result`, so these
    /// cases have to be refused up front.
    fn find_conflicts(&self, out: &mut Outcome) {
        let dest = self.dest_addr();
        let Some(dest_id) = self.model.find(&dest) else {
            return;
        };
        let info = &self.model.modules[dest_id];
        let place = self.model.path_of(dest_id).join("::");
        // In macro input a lowercase word is rarely a name from the module.
        let is_name = |m: &Mention| match m.kind {
            Kind::Comment | Kind::Bang => false,
            Kind::Macro | Kind::Text => m.segs[0].starts_with(char::is_uppercase),
            Kind::Code | Kind::Call | Kind::Pattern => true,
        };
        let foreign_names = |module: ModuleId, home: Home| -> BTreeSet<String> {
            let refs = Refs::collect(&self.model.modules[module].container);
            refs.mentions
                .iter()
                .filter(|m| is_name(m) && !m.absolute && self.home(module, m.start()) == home)
                .filter(|m| !refs.is_local(m) && !is_keyword(&m.segs[0]))
                .filter(|m| self.is_foreign(module, &m.segs[0]))
                .map(|m| m.segs[0].clone())
                .collect()
        };
        if matches!(self.moved, Moved::Items(_)) {
            for name in foreign_names(self.source, Home::MovedItem) {
                let here = std::slice::from_ref(&name);
                if info.scope.binds(&name) && self.model.absolutize(dest_id, here, false) != *here {
                    out.conflicts.insert(format!(
                        "the moved code uses `{name}` from the standard library or another crate, \
                         but {place} has its own `{name}`"
                    ));
                }
            }
        }
        // With an external glob in scope there is no telling where a name comes from.
        if !self.opaque_globs(dest_id).is_empty() {
            return;
        }
        let imported = out.imports.get(&dest).into_iter().flatten();
        let mut arriving: BTreeSet<String> = imported
            .filter_map(|s| s.binding())
            .map(str::to_owned)
            .collect();
        arriving.extend(self.names.iter().map(|n| self.new_name(n)));
        for name in foreign_names(dest_id, Home::Stays) {
            if arriving.contains(&name) {
                out.conflicts.insert(format!(
                    "{place} uses `{name}` from the standard library or another crate, and the \
                     move would bring in a different `{name}`"
                ));
            }
        }
    }

    fn reexports_source(&self, module: ModuleId) -> bool {
        self.model.modules[module].scope.globs.iter().any(|g| {
            self.model.resolve(module, &g.leaf.segs, g.leaf.absolute)
                == Some(Found::Module(self.source))
        })
    }

    fn demand(&self, module: ModuleId, home: Home, abs: &[String], out: &mut Outcome) {
        let from = self.new_addr(module, home);
        let krate = match abs.first().map(String::as_str) {
            Some("crate") => from.krate,
            Some(first) => match self.model.externs[from.krate].get(first) {
                Some(&krate) => krate,
                None => return,
            },
            None => return,
        };
        out.demands.insert(Demand {
            from,
            krate,
            path: abs[1..].to_vec(),
        });
    }

    fn import(&self, module: ModuleId, home: Home, specs: Vec<ImportSpec>, out: &mut Outcome) {
        for spec in specs {
            self.demand(module, home, &spec.segs, out);
            let list = out.imports.entry(self.new_addr(module, home)).or_default();
            if !list.contains(&spec) {
                list.push(spec);
            }
        }
    }

    fn visit_mention(&self, module: ModuleId, mention: &Mention, refs: &Refs, out: &mut Outcome) {
        let home = self.home(module, mention.start());
        let comment = mention.kind == Kind::Comment;
        let path = &mention.segs;
        let edits = out
            .edits
            .entry(self.model.modules[module].file.clone())
            .or_default();
        let decision = self.decide(module, home, path, mention.absolute, false);
        match decision {
            Decision::Keep => {
                if home != Home::Stays && !comment {
                    let abs = self.model.absolutize(module, path, mention.absolute);
                    if path[0] == "crate" || self.model.glob_origin(module, &path[0]).is_some() {
                        self.demand(module, home, &self.relocated(module, abs), out);
                    }
                }
            }
            Decision::Replace { upto, with } => {
                // A name in prose, or a variable, does not become a path.
                if upto == 0 && (comment || refs.is_local(mention)) {
                    return;
                }
                let range = mention.ranges[0].start..mention.ranges[upto].end;
                // `$crate::a` and `::krate::a` keep what stands in front of them.
                edits.replace(range, with.join("::"));
                out.references += 1;
                if !comment {
                    let abs = [with, path[upto + 1..].to_vec()].concat();
                    self.demand(module, home, &abs, out);
                }
            }
            Decision::Import(mut specs) => {
                // An unresolved name in a pattern would become a variable without any error, so
                // whatever might provide it has to come along.
                if specs.is_empty() && mention.kind == Kind::Pattern && home == Home::MovedItem {
                    specs = self.opaque_globs(module);
                }
                if !comment && !refs.is_local(mention) {
                    self.import(module, home, specs, out);
                }
            }
            Decision::Rename { to, imports } => {
                if comment || refs.is_local(mention) {
                    return;
                }
                edits.replace(mention.ranges[0].clone(), to);
                out.references += 1;
                self.import(module, home, imports, out);
            }
        }
    }

    fn visit_use(&self, module: ModuleId, stmt: &UseStmt, text: &str, out: &mut Outcome) {
        let node = stmt.node.syntax();
        let home = self.home(module, span(node).start);
        let vis = Vis::of(node);
        let mut replaced: Vec<(&Leaf, usize, Vec<String>)> = Vec::new();
        for leaf in &stmt.leaves {
            if leaf.segs.is_empty() {
                continue;
            }
            match self.decide(module, home, &leaf.segs, leaf.absolute, true) {
                Decision::Replace { upto, with } => replaced.push((leaf, upto, with)),
                Decision::Rename { to, .. } => replaced.push((leaf, 0, vec![to])),
                Decision::Keep | Decision::Import(_) => {}
            }
            if home != Home::Stays && !leaf.glob {
                let abs = self.absolute_leaf(module, leaf);
                self.demand(module, home, &abs, out);
            }
        }
        if replaced.is_empty() {
            return;
        }
        out.references += replaced.len();
        let file = &self.model.modules[module].file;

        // One edit is enough when all names share the part of the path that changes.
        let top = stmt.node.use_tree().and_then(|t| t.path());
        let top_segs: Vec<_> = top
            .iter()
            .flat_map(|p| p.segments())
            .map(|s| span(s.syntax()))
            .collect();
        let (first_leaf, upto, with) = &replaced[0];
        let shared = replaced.len() == stmt.leaves.len()
            && *upto < top_segs.len()
            && replaced.iter().all(|(_, u, w)| u == upto && w == with);
        let dropped = |leaf: &Leaf, upto: usize| {
            home == Home::Stays
                && stmt.module_level
                && !leaf.glob
                && leaf.alias.is_none()
                && upto + 1 == leaf.segs.len()
                && self.model.modules[module].addr() == self.dest_addr()
        };
        if shared && !dropped(first_leaf, *upto) {
            let mut new = with.join("::");
            if *upto + 1 == first_leaf.segs.len()
                && let Some(alias) = self.alias_for(module, first_leaf, &vis)
            {
                new = format!("{new} as {alias}");
            }
            let edits = out.edits.entry(file.clone()).or_default();
            edits.replace(top_segs[0].start..top_segs[*upto].end, new);
            for (leaf, upto, with) in &replaced {
                let abs = [&with[..], &leaf.segs[upto + 1..]].concat();
                self.demand(module, home, &abs, out);
            }
            return;
        }

        let mut detached = Vec::new();
        for (leaf, upto, with) in &replaced {
            let segs = [&with[..], &leaf.segs[upto + 1..]].concat();
            if dropped(leaf, *upto) {
                if vis != Vis::Private {
                    let name = self.new_name(&leaf.segs[*upto]);
                    out.raises.push((self.dest_addr(), name, vis_text(node)));
                }
                continue;
            }
            self.demand(module, home, &segs, out);
            let alias = leaf.alias.clone().or_else(|| {
                (upto + 1 == leaf.segs.len())
                    .then(|| self.alias_for(module, leaf, &vis))
                    .flatten()
            });
            detached.push(ImportSpec {
                segs,
                absolute: leaf.absolute,
                alias,
                glob: leaf.glob,
                vis: vis_text(node),
                attrs: node
                    .children()
                    .filter(|c| c.kind() == SyntaxKind::ATTR)
                    .map(|a| a.text().to_string())
                    .collect(),
            });
        }
        let offsets: Vec<usize> = replaced.iter().map(|(l, ..)| l.offset).collect();
        let kept = without_leaves(&stmt.node, &offsets);
        let mut inline = String::new();
        if stmt.module_level && home != Home::MovedItem {
            let addr = self.new_addr(module, home);
            out.imports.entry(addr).or_default().extend(detached);
        } else {
            // Imports inside a function body stay in that body.
            let indent = indent_at(text, span(node).start);
            let lines: Vec<String> = detached
                .iter()
                .map(|s| s.render().replace('\n', &format!("\n{indent}")))
                .collect();
            inline = lines.join(&format!("\n{indent}"));
        }
        let edits = out.edits.entry(file.clone()).or_default();
        match kept {
            Some(tree) => {
                if let Some(old) = stmt.node.use_tree() {
                    edits.replace(span(old.syntax()), tree);
                }
                if !inline.is_empty() {
                    let end = span(node).end;
                    let indent = indent_at(text, span(node).start);
                    edits.replace(end..end, format!("\n{indent}{inline}"));
                }
            }
            None if inline.is_empty() => edits.replace(line_range(text, span(node)), ""),
            None => edits.replace(span(node), inline),
        }
    }

    /// Relative `include_str!` paths depend on the directory of the file.
    fn visit_includes(&self, module: ModuleId, refs: &Refs, out: &mut Outcome) {
        let old = &self.model.modules[module].file;
        for (range, path) in &refs.includes {
            let home = self.home(module, range.start);
            let holder = std::iter::successors(Some(module), |&m| self.model.modules[m].parent)
                .find(|&m| !self.model.modules[m].is_inline());
            let new = match home {
                Home::Stays => continue,
                _ => holder
                    .and_then(|h| self.new_files.get(&h))
                    .or_else(|| self.new_files.get(&self.source)),
            };
            let (Some(old_dir), Some(new_dir)) = (old.parent(), new.and_then(|n| n.parent()))
            else {
                continue;
            };
            if old_dir != new_dir && !path.starts_with('/') {
                let target = normalize(&old_dir.join(path));
                let edits = out.edits.entry(old.clone()).or_default();
                edits.replace(range.clone(), relative(new_dir, &target));
            }
        }
    }

    /// `pub(in path)` must name an ancestor, which a move can break.
    fn visit_restricted(&self, module: ModuleId, refs: &Refs, out: &mut Outcome) {
        for vis in &refs.restricted {
            let node = vis.syntax();
            let home = self.home(module, span(node).start);
            if home == Home::Stays {
                continue;
            }
            let Vis::In(path) = node.parent().map_or(Vis::Private, |p| Vis::of(&p)) else {
                continue;
            };
            let abs = self.relocated(module, self.model.absolutize(module, &path, false));
            let here = crate_path(&self.new_addr(module, home).path);
            let text = if here.starts_with(&abs) {
                format!("pub(in {})", abs.join("::"))
            } else {
                "pub(crate)".to_owned()
            };
            let edits = out
                .edits
                .entry(self.model.modules[module].file.clone())
                .or_default();
            edits.replace(span(node), text);
        }
    }

    /// Globs over the source module lose the moved names.
    ///
    /// Re-exporting globs get an explicit re-export, so the public paths they offer survive.
    /// Private ones get a fallback for traits, whose use leaves no trace in the text.
    fn extend_globs(&self, module: ModuleId, out: &mut Outcome) {
        let home = if self.moves_along(module) {
            Home::MovedModule
        } else {
            Home::Stays
        };
        let info = &self.model.modules[module];
        let scope = &info.scope;
        let is_dest = home == Home::Stays && info.addr() == self.dest_addr();
        for glob in &scope.globs {
            let target = self
                .model
                .resolve(module, &glob.leaf.segs, glob.leaf.absolute);
            if target != Some(Found::Module(self.source)) || is_dest || home != Home::Stays {
                continue;
            }
            for name in self
                .names
                .iter()
                .filter(|n| self.model.defines(self.source, n))
            {
                let first = &glob.leaf.segs[0];
                let mut spec = ImportSpec::private(self.new_path(module, first, name));
                spec.alias = self.rename.as_ref().map(|_| name.clone());
                spec.attrs.clone_from(&glob.cfgs);
                if glob.vis == Vis::Private {
                    out.fallbacks.entry(info.addr()).or_default().push(spec);
                } else {
                    // A glob re-exports each item only as far as the item itself is visible.
                    let defs = &self.model.modules[self.source].scope.defs[name];
                    let widest = defs.iter().map(|d| Vis::of(&d.node)).find(|vis| {
                        *vis != Vis::Private && self.model.is_visible(vis, self.source, module)
                    });
                    spec.vis = match widest {
                        Some(Vis::Pub) => glob.vis_text.clone(),
                        Some(_) if glob.vis == Vis::Pub => "pub(crate)".to_owned(),
                        Some(_) => glob.vis_text.clone(),
                        None => continue,
                    };
                    self.demand(module, home, &spec.segs, out);
                    out.imports.entry(info.addr()).or_default().push(spec);
                }
            }
        }
        if module != self.source || !matches!(self.moved, Moved::Items(_)) {
            return;
        }
        let bound: BTreeSet<&str> = scope
            .defs
            .keys()
            .map(String::as_str)
            .chain(scope.imports.iter().filter_map(|i| i.leaf.binding()))
            .collect();
        for name in bound {
            let place = if self.names.contains(name) {
                info.addr()
            } else {
                self.dest_addr()
            };
            let specs = self.imports_for(module, name);
            out.meanings.entry(place).or_default().extend(specs);
        }
        // Traits used only through their methods are not mentioned by name, so everything the
        // source could see is a candidate for the destination, and moved traits for the source.
        let mut candidates = Vec::new();
        for import in scope.imports.iter().chain(&scope.globs) {
            let known = self
                .model
                .resolve(module, &import.leaf.segs, import.leaf.absolute);
            let may_be_trait = match &known {
                Some(Found::Def(at, name)) => self.model.modules[*at].scope.defs[name]
                    .iter()
                    .any(|d| d.kind == SyntaxKind::TRAIT),
                Some(Found::Module(_)) => import.leaf.glob,
                None => {
                    import.leaf.glob
                        || import.leaf.alias.as_deref() == Some("_")
                        || import
                            .leaf
                            .segs
                            .last()
                            .is_some_and(|s| s.starts_with(char::is_uppercase))
                }
            };
            if may_be_trait {
                candidates.push(ImportSpec {
                    segs: self.absolute_leaf(module, &import.leaf),
                    absolute: import.leaf.absolute,
                    alias: import.leaf.alias.clone(),
                    glob: import.leaf.glob,
                    vis: String::new(),
                    attrs: import.cfgs.clone(),
                });
            }
        }
        for (name, defs) in &scope.defs {
            if !defs.iter().any(|d| d.kind == SyntaxKind::TRAIT) {
                continue;
            }
            if self.names.contains(name) {
                let spec = ImportSpec::private(self.new_path(module, "crate", name));
                out.fallbacks.entry(info.addr()).or_default().push(spec);
            } else {
                let path = [self.model.path_of(module), vec![name.clone()]].concat();
                candidates.push(ImportSpec::private(path));
            }
        }
        out.fallbacks
            .entry(self.dest_addr())
            .or_default()
            .extend(candidates);
    }
}

/// Words that are part of the language even though they look like names.
fn is_keyword(name: &str) -> bool {
    matches!(name, "self" | "super" | "crate" | "$crate" | "Self")
}
