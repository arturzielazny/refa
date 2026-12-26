//! The refactorings themselves. Each one takes the planned sources to their next state.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use ra_ap_syntax::ast::{self, HasName as _};
use ra_ap_syntax::{AstNode as _, SyntaxKind, SyntaxNode};

use crate::edits::Edits;
use crate::imports::{self, ImportSpec, container, line_range, only_private_uses};
use crate::layout::{check_name, declare, ensure_module};
use crate::model::{
    Addr, Found, Model, ModuleId, Vis, cfg_attrs, is_cfg_test, item_name, span, vis_text,
};
use crate::refs::{Refs, leaves};
use crate::relocate::{Demand, Moved, Outcome, Relocation};
use crate::sources::Sources;
use crate::workspace::{KrateId, KrateKind, Workspace};

/// One line of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Move items (`crate::a::Foo`, or `crate::a::*`) into another module.
    Items { items: Vec<String>, to: String },
    /// Move or rename a whole module file.
    Module { from: String, to: String },
}

impl std::fmt::Display for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Op::Items { items, to } => write!(f, "move {} -> {to}", items.join(" ")),
            Op::Module { from, to } => write!(f, "mod {from} -> {to}"),
        }
    }
}

/// An item whose visibility had to grow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Widened {
    pub what: String,
    pub to: &'static str,
}

/// What an operation did, for the report and for later repairs.
#[derive(Debug, Default)]
pub struct Effects {
    pub moved_lines: usize,
    pub moved_items: usize,
    pub references: usize,
    pub widened: Vec<Widened>,
    pub notes: Vec<String>,
    /// For each new file, the file its code came from.
    pub origins: BTreeMap<PathBuf, PathBuf>,
    /// Imports to try for trait methods; see [`Outcome::fallbacks`].
    pub fallbacks: BTreeMap<Addr, Vec<ImportSpec>>,
    /// Imports to add when the compiler misses a name; see [`Outcome::meanings`].
    pub meanings: BTreeMap<Addr, Vec<ImportSpec>>,
    /// Old names to look for in files that are not Rust code.
    pub stale_names: Vec<String>,
}

/// Which crate `crate::` means on the command line.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub krate: KrateId,
}

impl Target {
    /// Picks the crate from `-p` and `--bin`, or from the current directory.
    pub fn choose(
        ws: &Workspace,
        cwd: &std::path::Path,
        package: Option<&str>,
        bin: Option<&str>,
    ) -> Result<Option<Self>> {
        let bin_name = bin.map(|b| b.replace('-', "_"));
        let by_cwd = || {
            (0..ws.packages.len())
                .filter(|&i| cwd.starts_with(&ws.packages[i].dir) && ws.packages[i].dir != ws.root)
                .max_by_key(|&i| ws.packages[i].dir.components().count())
        };
        let explicit_pkg = package.is_some();
        let package = match package {
            Some(name) => Some(
                ws.packages
                    .iter()
                    .position(|p| p.name == name)
                    .with_context(|| format!("there is no package `{name}` in this workspace"))?,
            ),
            None if bin_name.is_some() => {
                let wanted = bin_name.as_deref().unwrap();
                let matches: Vec<usize> = (0..ws.krates.len())
                    .filter(|&k| ws.krates[k].kind == KrateKind::Bin && ws.krates[k].name == wanted)
                    .map(|k| ws.krates[k].package)
                    .collect();
                let here = by_cwd();
                match matches.as_slice() {
                    [only] => Some(*only),
                    [] => bail!(
                        "there is no binary `{}` in this workspace",
                        bin.unwrap_or_default()
                    ),
                    many if here.is_some_and(|p| many.contains(&p)) => here,
                    many => {
                        let pkgs: Vec<&str> =
                            many.iter().map(|&p| ws.packages[p].name.as_str()).collect();
                        bail!(
                            "several packages define a binary `{}` ({}); pass -p PACKAGE",
                            bin.unwrap_or_default(),
                            pkgs.join(", ")
                        );
                    }
                }
            }
            None if ws.packages.len() == 1 => Some(0),
            None => by_cwd(),
        };
        let Some(package) = package else {
            return Ok(None);
        };
        let mut krates = (0..ws.krates.len())
            .filter(|&k| ws.krates[k].package == package)
            .collect::<Vec<_>>();
        if let Some(wanted) = &bin_name {
            krates.retain(|&k| ws.krates[k].kind == KrateKind::Bin && ws.krates[k].name == *wanted);
            ensure!(
                !krates.is_empty(),
                "there is no binary `{}` in package `{}`",
                bin.unwrap_or_default(),
                ws.packages[package].name
            );
            return Ok(krates.first().map(|&krate| Target { krate }));
        }
        if let Some(&lib) = krates
            .iter()
            .find(|&&k| ws.krates[k].kind == KrateKind::Lib)
        {
            return Ok(Some(Target { krate: lib }));
        }
        let bins: Vec<KrateId> = krates
            .iter()
            .copied()
            .filter(|&k| ws.krates[k].kind == KrateKind::Bin)
            .collect();
        match bins.as_slice() {
            [only] => Ok(Some(Target { krate: *only })),
            [] => Ok(krates.first().map(|&krate| Target { krate })),
            many if explicit_pkg => {
                let names: Vec<&str> = many.iter().map(|&k| ws.krates[k].name.as_str()).collect();
                bail!(
                    "package `{}` has no library and multiple binaries ({}); pass --bin NAME",
                    ws.packages[package].name,
                    names.join(", ")
                );
            }
            _ => Ok(None),
        }
    }
}

/// Turns `crate::a::b` or `mylib::a::b` into a crate and a module path.
pub fn parse_path(ws: &Workspace, target: Option<Target>, text: &str) -> Result<Addr> {
    let segs: Vec<String> = text
        .trim()
        .trim_start_matches("::")
        .split("::")
        .map(|s| s.trim().to_owned())
        .collect();
    ensure!(
        segs.iter()
            .all(|s| crate::refs::is_ident(s.trim_start_matches("r#"))),
        "`{text}` is not a path like crate::module::Item"
    );
    let krate = if segs[0] == "crate" {
        target
            .with_context(|| {
                let libs: Vec<&str> = ws
                    .krates
                    .iter()
                    .filter(|k| k.kind == KrateKind::Lib)
                    .map(|k| k.name.as_str())
                    .collect();
                if libs.is_empty() {
                    let bins: Vec<&str> = ws
                        .krates
                        .iter()
                        .filter(|k| k.kind == KrateKind::Bin)
                        .map(|k| k.name.as_str())
                        .collect();
                    format!(
                        "`crate` is ambiguous here; pass --bin NAME ({})",
                        bins.join(", ")
                    )
                } else {
                    format!(
                        "`crate` is ambiguous here; pass -p PACKAGE, --bin NAME, or start the path \
                         with a library crate name ({})",
                        libs.join(", ")
                    )
                }
            })?
            .krate
    } else {
        ws.krates
            .iter()
            .position(|k| k.kind == KrateKind::Lib && k.name == segs[0])
            .with_context(|| {
                format!("`{text}` must start with `crate` or with a library of this workspace")
            })?
    };
    Ok(Addr {
        krate,
        path: segs[1..].to_vec(),
    })
}

/// Modules that will contain other modules once all steps are done.
///
/// A step may create a module that only a later step fills, so this looks at the whole plan.
pub fn folders(ws: &Workspace, target: Option<Target>, ops: &[Op]) -> BTreeSet<Addr> {
    let mut out = BTreeSet::new();
    for op in ops {
        let (Op::Items { to, .. } | Op::Module { to, .. }) = op;
        // The step itself reports a path that makes no sense.
        let Ok(mut addr) = parse_path(ws, target, to) else {
            continue;
        };
        while addr.path.pop().is_some() {
            out.insert(addr.clone());
        }
    }
    out
}

/// Plans one step on top of what `sources` already holds.
pub fn run(
    ws: &Workspace,
    sources: &mut Sources,
    target: Option<Target>,
    folders: &BTreeSet<Addr>,
    op: &Op,
) -> Result<Effects> {
    match op {
        Op::Items { items, to } => {
            let to = parse_path(ws, target, to)?;
            // Items of one module move together, so they can keep using each other.
            let mut groups: Vec<(Addr, Vec<String>)> = Vec::new();
            for item in items {
                let (addr, name) = match item.strip_suffix("::*") {
                    Some(module) => (parse_path(ws, target, module)?, "*".to_owned()),
                    None => {
                        let mut addr = parse_path(ws, target, item)?;
                        let name = addr.path.pop().with_context(|| {
                            format!("`{item}` names a whole crate, not an item")
                        })?;
                        (addr, name)
                    }
                };
                match groups.iter_mut().find(|(a, _)| *a == addr) {
                    Some((_, names)) => names.push(name),
                    None => groups.push((addr, vec![name])),
                }
            }
            let mut total = Effects::default();
            for (from, names) in groups {
                total.absorb(move_items(ws, sources, folders, &from, &names, &to)?);
            }
            Ok(total)
        }
        Op::Module { from, to } => {
            let from = parse_path(ws, target, from)?;
            let to = parse_path(ws, target, to)?;
            move_module(ws, sources, folders, &from, &to)
        }
    }
}

impl Effects {
    pub fn absorb(&mut self, other: Effects) {
        self.moved_lines += other.moved_lines;
        self.moved_items += other.moved_items;
        self.references += other.references;
        self.widened.extend(other.widened);
        self.notes.extend(other.notes);
        self.origins.extend(other.origins);
        for (addr, specs) in other.fallbacks {
            self.fallbacks.entry(addr).or_default().extend(specs);
        }
        for (addr, specs) in other.meanings {
            self.meanings.entry(addr).or_default().extend(specs);
        }
        self.stale_names.extend(other.stale_names);
    }
}

pub fn shown(ws: &Workspace, addr: &Addr) -> String {
    let mut path = vec![ws.krates[addr.krate].name.clone()];
    path.extend(addr.path.iter().cloned());
    path.join("::")
}

/// Refuses files this tool cannot edit with confidence.
fn check_editable(ws: &Workspace, model: &Model, module: ModuleId) -> Result<()> {
    let file = &model.modules[module].file;
    if model.broken.contains(file) {
        bail!("{} has syntax errors; fix them first", ws.display(file));
    }
    let users: BTreeSet<KrateId> = model
        .modules
        .iter()
        .filter(|m| m.file == *file)
        .map(|m| m.krate)
        .collect();
    if users.len() > 1 {
        let names: Vec<&str> = users.iter().map(|&k| ws.krates[k].name.as_str()).collect();
        bail!(
            "{} is compiled into several crates ({}); moving it would only fix one of them",
            ws.display(file),
            names.join(", ")
        );
    }
    Ok(())
}

fn texts(model: &Model, sources: &mut Sources) -> Result<BTreeMap<PathBuf, Arc<str>>> {
    let mut out = BTreeMap::new();
    for module in &model.modules {
        if let Some(text) = sources.text(&module.file)? {
            out.insert(module.file.clone(), text);
        }
    }
    Ok(out)
}

fn move_items(
    ws: &Workspace,
    sources: &mut Sources,
    folders: &BTreeSet<Addr>,
    from: &Addr,
    names: &[String],
    to: &Addr,
) -> Result<Effects> {
    ensure!(
        from.krate == to.krate,
        "moving items between crates is not supported ({} and {} are different crates); \
         extract into a module in {} first, then move the file and update Cargo.toml",
        ws.krates[from.krate].name,
        ws.krates[to.krate].name,
        ws.krates[from.krate].name
    );
    ensure!(
        from != to,
        "{} is both source and destination",
        shown(ws, from)
    );
    let all = names.iter().any(|n| n == "*");
    let mut notes = Vec::new();

    let model = Model::build(ws, sources)?;
    let source = model
        .find(from)
        .with_context(|| format!("there is no module `{}`", shown(ws, from)))?;
    check_editable(ws, &model, source)?;
    check_names(ws, &model, source, names)?;
    // New modules are as reachable as the module the code comes from.
    let vis = model.modules[source]
        .decl
        .as_ref()
        .map(vis_text)
        .unwrap_or_default();
    let vis = if vis == "pub" { "pub" } else { "" };
    let created = ensure_module(ws, sources, folders, to, vis)?;
    if all {
        separate_test_modules(ws, sources, from, to, &mut notes)?;
    }

    let model = Model::build(ws, sources)?;
    let source = model.find(from).context("the source module disappeared")?;
    let dest = model
        .find(to)
        .context("the destination module disappeared")?;
    if created.is_empty() {
        check_editable(ws, &model, dest)?;
    }
    let source_info = &model.modules[source];
    let dest_info = &model.modules[dest];
    let source_text = sources
        .text(&source_info.file)?
        .context("source file is gone")?;

    let nodes = select(&model, source, names, all)?;
    let moved_names: BTreeSet<String> = nodes.iter().filter_map(item_name).collect();
    for node in &nodes {
        let range = span(node);
        let inside = span(&dest_info.container);
        ensure!(
            dest_info.file != source_info.file
                || !(range.start <= inside.start && inside.end <= range.end),
            "cannot move a module into itself"
        );
    }
    check_conflicts(ws, &model, source, dest, &moved_names)?;
    check_macros(&model, source, &nodes, sources)?;
    if source_info.path.is_empty() && moved_names.contains("main") {
        bail!("`main` has to stay in the crate root");
    }

    let ranges = moved_ranges(&source_text, &nodes, all);
    let all_texts = texts(&model, sources)?;
    let relocation = Relocation {
        model: &model,
        source,
        names: moved_names.clone(),
        dest: to.path.clone(),
        rename: None,
        moved: Moved::Items(ranges.clone()),
        new_files: BTreeMap::from([(source, dest_info.file.clone())]),
    };
    let mut outcome = relocation.run(&all_texts);

    let mut effects = Effects {
        moved_items: nodes.len(),
        references: outcome.references,
        notes,
        fallbacks: std::mem::take(&mut outcome.fallbacks),
        meanings: std::mem::take(&mut outcome.meanings),
        ..Effects::default()
    };
    if let Some(last) = from.path.last() {
        effects
            .stale_names
            .extend(moved_names.iter().map(|n| format!("{last}::{n}")));
    }
    note_path_dependent_code(
        ws,
        &source_text,
        &ranges,
        &source_info.file,
        &mut effects.notes,
    );
    note_conditions(ws, &model, source, dest, &mut effects.notes);

    let helpers = helpers_left_behind(&model, source, to, &ranges, &outcome);
    if !helpers.is_empty() {
        effects.notes.push(format!(
            "only the moved code still uses {}::{{{}}}; consider moving them too",
            shown(ws, from),
            helpers.join(", ")
        ));
    }

    let source_file = source_info.file.clone();
    let dest_file = dest_info.file.clone();
    if created.contains(&dest_file) {
        effects
            .origins
            .insert(dest_file.clone(), source_file.clone());
    }
    let mut source_edits = outcome.edits.remove(&source_file).unwrap_or_default();
    let mut chunks = String::new();
    for (i, range) in ranges.iter().enumerate() {
        let inner = source_edits.extract(range);
        if i > 0 {
            let between = &source_text[ranges[i - 1].end..range.start];
            chunks.push_str(if between.trim().is_empty() {
                between
            } else {
                "\n\n"
            });
        }
        chunks.push_str(&inner.apply(&source_text[range.clone()])?);
        effects.moved_lines += source_text[range.clone()].lines().count();
        source_edits.replace(removal_range(&source_text, range), "");
    }
    let dest_text = sources.text(&dest_file)?.unwrap_or_default();
    let only_tests = nodes.iter().all(is_cfg_test);
    let (at, text) = insertion(&dest_text, &dest_info.container, &chunks, only_tests);
    if dest_file == source_file {
        source_edits.replace(at..at, text);
    } else {
        outcome
            .edits
            .entry(dest_file)
            .or_default()
            .replace(at..at, text);
    }
    outcome.edits.insert(source_file, source_edits);

    refuse_conflicts(&outcome)?;
    apply_edits(ws, sources, &model, &mut outcome)?;
    settle(ws, sources, &outcome, &mut effects)?;
    if all {
        remove_if_empty(ws, sources, from, &mut effects)?;
    }
    Ok(effects)
}

fn check_names(ws: &Workspace, model: &Model, source: ModuleId, names: &[String]) -> Result<()> {
    for name in names.iter().filter(|n| *n != "*") {
        let scope = &model.modules[source].scope;
        let place = shown(ws, &model.modules[source].addr());
        let Some(defs) = scope.defs.get(name) else {
            if scope.imports.iter().any(|i| i.leaf.binding() == Some(name))
                && let Some(Found::Def(at, name)) = model.lookup(source, name, false)
            {
                let real = shown(ws, &model.modules[at].addr());
                bail!(
                    "{place} only re-exports `{name}`; it is defined in {real}, move it from there"
                );
            }
            let mut known: Vec<&str> = scope.defs.keys().map(String::as_str).collect();
            known.sort_unstable();
            bail!(
                "there is no item `{name}` in {place}; it has: {}",
                known.join(", ")
            );
        };
        if defs
            .iter()
            .any(|d| ast::Module::cast(d.node.clone()).is_some_and(|m| m.item_list().is_none()))
        {
            bail!(
                "{place}::{name} is a module file; move or rename it with `refa mod {place}::{name} --to NEW_PATH`"
            );
        }
        let kinds: BTreeSet<_> = defs.iter().map(|d| d.kind as u16).collect();
        ensure!(
            kinds.len() == 1,
            "{place} has several different items called `{name}`; rename one first"
        );
    }
    Ok(())
}

/// Collects the items to move, plus the impls of moved types.
fn select(model: &Model, source: ModuleId, names: &[String], all: bool) -> Result<Vec<SyntaxNode>> {
    let container = &model.modules[source].container;
    let wanted = |name: &str| all || names.iter().any(|n| n == name);
    let mut nodes = Vec::new();
    for item in container
        .children()
        .filter(|c| ast::Item::can_cast(c.kind()))
    {
        let is_file_module =
            ast::Module::cast(item.clone()).is_some_and(|m| m.item_list().is_none());
        let stays = matches!(item.kind(), SyntaxKind::USE | SyntaxKind::EXTERN_CRATE);
        if stays || is_file_module {
            continue;
        }
        let moves = match item_name(&item) {
            Some(name) => wanted(&name),
            None if all => true,
            None => ast::Impl::cast(item.clone())
                .and_then(|i| self_type_name(model, source, &i))
                .is_some_and(|name| wanted(&name)),
        };
        if moves {
            nodes.push(item);
        }
    }
    ensure!(!nodes.is_empty(), "there is nothing to move");
    Ok(nodes)
}

/// The name of the type an `impl` is for, if this module defines it.
fn self_type_name(model: &Model, module: ModuleId, item: &ast::Impl) -> Option<String> {
    let mut ty = item.self_ty()?;
    loop {
        ty = match ty {
            ast::Type::RefType(inner) => inner.ty()?,
            ast::Type::ParenType(inner) => inner.ty()?,
            ast::Type::PathType(path) => {
                let segs: Vec<String> = path
                    .path()?
                    .segments()
                    .map_while(|s| Some(s.name_ref()?.text().to_string()))
                    .collect();
                return match model.resolve(module, &segs, false)? {
                    Found::Def(at, name) if at == module => Some(name),
                    _ => None,
                };
            }
            _ => return None,
        };
    }
}

fn check_conflicts(
    ws: &Workspace,
    model: &Model,
    source: ModuleId,
    dest: ModuleId,
    names: &BTreeSet<String>,
) -> Result<()> {
    let info = &model.modules[dest];
    let place = shown(ws, &info.addr());
    for name in names {
        ensure!(
            !info.scope.defs.contains_key(name),
            "{place} already defines `{name}`"
        );
        for import in info
            .scope
            .imports
            .iter()
            .filter(|i| i.leaf.binding() == Some(name))
        {
            let target = model.resolve(dest, &import.leaf.segs, import.leaf.absolute);
            ensure!(
                target == Some(Found::Def(source, name.clone()))
                    || matches!(target, Some(Found::Module(m)) if model.modules[m].parent == Some(source)),
                "{place} already imports a different `{name}` ({})",
                import.leaf.segs.join("::")
            );
        }
    }
    Ok(())
}

/// `macro_rules!` are found by position in the file, not by path.
fn check_macros(
    model: &Model,
    source: ModuleId,
    nodes: &[SyntaxNode],
    sources: &mut Sources,
) -> Result<()> {
    for node in nodes.iter().filter(|n| n.kind() == SyntaxKind::MACRO_RULES) {
        let name = item_name(node).unwrap_or_default();
        let exported = node
            .children()
            .filter_map(ast::Attr::cast)
            .any(|a| a.syntax().text().to_string().contains("macro_export"));
        ensure!(
            !exported,
            "`{name}!` is #[macro_export]ed; moving it is not supported"
        );
        let call = format!("{name}!");
        let inside: usize = nodes
            .iter()
            .map(|n| n.text().to_string().matches(&call).count())
            .sum();
        let mut everywhere = 0;
        let krate = model.modules[source].krate;
        for module in model
            .modules
            .iter()
            .filter(|m| m.krate == krate && !m.is_inline())
        {
            everywhere += sources
                .text(&module.file)?
                .map_or(0, |t| t.matches(&call).count());
        }
        ensure!(
            inside == everywhere,
            "`{name}!` is a macro_rules! macro used by code that stays behind; move its users too"
        );
    }
    Ok(())
}

/// Byte ranges to cut, including comments that belong to the items.
fn moved_ranges(text: &str, nodes: &[SyntaxNode], all: bool) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for node in nodes {
        let mut range = span(node);
        let line_end = text[range.end..]
            .find('\n')
            .map_or(text.len(), |n| range.end + n);
        if text[range.end..line_end].trim_start().starts_with("//") {
            range.end = line_end;
        }
        if all {
            // Everything moves, so free-standing comments go with the item below them.
            let mut sibling = node.prev_sibling_or_token();
            while let Some(part) = sibling {
                let start = usize::from(part.text_range().start());
                let taken = ranges.last().is_some_and(|r| start < r.end);
                match part.kind() {
                    SyntaxKind::COMMENT if !taken => range.start = start,
                    SyntaxKind::WHITESPACE => {}
                    _ => break,
                }
                sibling = part.prev_sibling_or_token();
            }
        }
        ranges.push(range);
    }
    ranges
}

/// Extends a cut so that it leaves exactly one blank line behind.
fn removal_range(text: &str, range: &Range<usize>) -> Range<usize> {
    let cut = line_range(text, range.clone());
    let before = &text[..cut.start];
    let blank_before = before.is_empty() || before.ends_with("\n\n") || before.ends_with("{\n");
    let blank_after = text[cut.end..]
        .find('\n')
        .is_some_and(|n| text[cut.end..cut.end + n].trim().is_empty());
    if blank_before && blank_after {
        let extra = text[cut.end..].find('\n').map_or(0, |n| n + 1);
        return cut.start..cut.end + extra;
    }
    cut
}

/// Where and how moved code goes into the destination: at the end, but above its tests.
fn insertion(text: &str, scope: &SyntaxNode, chunk: &str, only_tests: bool) -> (usize, String) {
    let last = scope
        .children()
        .filter(|c| ast::Item::can_cast(c.kind()))
        .last();
    if let Some(tests) = last
        .as_ref()
        .filter(|l| !only_tests && l.kind() == SyntaxKind::MODULE && is_cfg_test(l))
    {
        return (span(tests).start, format!("{chunk}\n\n"));
    }
    if scope.kind() == SyntaxKind::ITEM_LIST {
        let at = span(scope).end - 1;
        let lead = if last.is_some() { "\n" } else { "" };
        return (at, format!("{lead}{chunk}\n"));
    }
    let at = text.len();
    let lead = match text {
        "" => "",
        t if t.ends_with("\n\n") => "",
        t if t.ends_with('\n') => "\n",
        _ => "\n\n",
    };
    (at, format!("{lead}{chunk}\n"))
}

/// Two `mod tests` cannot live in one module, so the incoming one gets a new name.
fn separate_test_modules(
    ws: &Workspace,
    sources: &mut Sources,
    from: &Addr,
    to: &Addr,
    notes: &mut Vec<String>,
) -> Result<()> {
    let model = Model::build(ws, sources)?;
    let (Some(source), Some(dest)) = (model.find(from), model.find(to)) else {
        return Ok(());
    };
    for name in ["tests", "test"] {
        let Some([def]) = model.modules[source]
            .scope
            .defs
            .get(name)
            .map(Vec::as_slice)
        else {
            continue;
        };
        if !model.defines(dest, name) || !is_cfg_test(&def.node) {
            continue;
        }
        let Some(token) = ast::Module::cast(def.node.clone()).and_then(|m| m.name()) else {
            continue;
        };
        let last = from.path.last().map_or("moved", String::as_str);
        let new = format!("{last}_{name}");
        if model.defines(dest, &new) {
            continue;
        }
        let file = &model.modules[source].file;
        let text = sources.text(file)?.context("source file is gone")?;
        let mut edits = Edits::default();
        edits.replace(span(token.syntax()), new.clone());
        sources.set(file, edits.apply(&text)?)?;
        notes.push(format!(
            "`mod {name}` from {} became `mod {new}`, because the destination has one already",
            shown(ws, from)
        ));
    }
    Ok(())
}

/// Conditions on a module apply to its items, but do not move with them.
fn note_conditions(
    ws: &Workspace,
    model: &Model,
    source: ModuleId,
    dest: ModuleId,
    notes: &mut Vec<String>,
) {
    let conditions = |module: ModuleId| -> BTreeSet<String> {
        std::iter::successors(Some(module), |&m| model.modules[m].parent)
            .flat_map(|m| {
                let info = &model.modules[m];
                let decl = info.decl.iter().flat_map(cfg_attrs);
                let inner = info.container.children().filter_map(ast::Attr::cast);
                let inner = inner.filter(|a| a.excl_token().is_some());
                decl.chain(inner.map(|a| a.syntax().text().to_string()))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let (old, new) = (conditions(source), conditions(dest));
    for (from, to, lost) in [(&old, &new, true), (&new, &old, false)] {
        let only: Vec<&str> = from.difference(to).map(String::as_str).collect();
        if only.is_empty() {
            continue;
        }
        let (module, effect) = if lost {
            (source, "no longer applies to the moved items")
        } else {
            (dest, "now applies to the moved items")
        };
        notes.push(format!(
            "{} of {} {effect}",
            only.join(" "),
            shown(ws, &model.modules[module].addr())
        ));
    }
}

fn note_path_dependent_code(
    ws: &Workspace,
    text: &str,
    ranges: &[Range<usize>],
    file: &std::path::Path,
    notes: &mut Vec<String>,
) {
    for (needle, why) in [
        ("module_path!", "its value changes with the module"),
        ("file!(", "its value changes with the file"),
        ("insta::assert", "snapshot files are named after the module"),
        (
            "assert_snapshot!",
            "snapshot files are named after the module",
        ),
    ] {
        for range in ranges {
            if let Some(at) = text[range.clone()].find(needle) {
                let line = text[..range.start + at].matches('\n').count() + 1;
                notes.push(format!(
                    "moved code uses {needle} ({}:{line} before the move): {why}",
                    ws.display(file)
                ));
                break;
            }
        }
    }
}

fn move_module(
    ws: &Workspace,
    sources: &mut Sources,
    folders: &BTreeSet<Addr>,
    from: &Addr,
    to: &Addr,
) -> Result<Effects> {
    ensure!(
        from.krate == to.krate,
        "moving modules between crates is not supported ({} -> {}); \
         move the file manually and update Cargo.toml and imports",
        ws.krates[from.krate].name,
        ws.krates[to.krate].name
    );
    ensure!(
        from != to,
        "{} is both source and destination",
        shown(ws, from)
    );
    ensure!(
        !to.path.starts_with(&from.path),
        "cannot move a module into itself"
    );
    let model = Model::build(ws, sources)?;
    let root = model
        .find(from)
        .with_context(|| format!("there is no module `{}`", shown(ws, from)))?;
    let info = &model.modules[root];
    let decl = info.decl.clone().context("a crate root cannot be moved")?;
    ensure!(
        !info.is_inline(),
        "`{}` is an inline module; move its items with `refa move`, or move it like an item",
        shown(ws, from)
    );
    if model.find(to).is_some() {
        bail!(
            "`{}` already exists; to merge into it, use: refa move '{}::*' --to {}",
            shown(ws, to),
            shown(ws, from),
            shown(ws, to)
        );
    }
    let subtree: Vec<ModuleId> = (0..model.modules.len())
        .filter(|&m| model.is_within(m, root))
        .collect();
    for &module in &subtree {
        check_editable(ws, &model, module)?;
        ensure!(
            !model.modules[module].has_path_attr,
            "{} is loaded through #[path], which is not supported",
            ws.display(&model.modules[module].file)
        );
    }
    let decl_text = decl.text().to_string();
    ensure!(
        !decl_text.contains("macro_use"),
        "a #[macro_use] module cannot be moved"
    );

    let (new_name, parent_path) = to.path.split_last().context("the crate root is taken")?;
    check_name(new_name)?;
    let parent_addr = Addr {
        krate: to.krate,
        path: parent_path.to_vec(),
    };
    let vis = if vis_text(&decl) == "pub" { "pub" } else { "" };
    ensure_module(ws, sources, folders, &parent_addr, vis)?;

    let model = Model::build(ws, sources)?;
    let root = model.find(from).context("the module disappeared")?;
    let source = model.modules[root]
        .parent
        .context("a crate root cannot be moved")?;
    let dest = model
        .find(&parent_addr)
        .context("the destination disappeared")?;
    ensure!(
        !model.defines(dest, new_name),
        "`{}` already has something called `{new_name}`",
        shown(ws, &parent_addr)
    );
    check_editable(ws, &model, source)?;
    let old_name = from
        .path
        .last()
        .context("a crate root cannot be moved")?
        .clone();
    for import in &model.modules[dest].scope.imports {
        let clashes = import.leaf.binding() == Some(new_name);
        let same = model.resolve(dest, &import.leaf.segs, import.leaf.absolute)
            == Some(Found::Module(root));
        ensure!(
            !clashes || same,
            "`{}` already imports a different `{new_name}`",
            shown(ws, &parent_addr)
        );
    }

    let info = &model.modules[root];
    let old_file = info.file.clone();
    let old_dir = info.child_dir.clone();
    let plain = new_name.trim_start_matches("r#");
    let new_dir = model.modules[dest].child_dir.join(plain);
    let new_file = if old_file.file_name().is_some_and(|f| f == "mod.rs") {
        new_dir.join("mod.rs")
    } else {
        model.modules[dest].child_dir.join(format!("{plain}.rs"))
    };
    let mut new_files = BTreeMap::new();
    for module in 0..model.modules.len() {
        let info = &model.modules[module];
        if !model.is_within(module, root) || info.is_inline() {
            continue;
        }
        let path = if module == root {
            new_file.clone()
        } else {
            let below = info.file.strip_prefix(&old_dir).with_context(|| {
                format!(
                    "{} is not where its module path says",
                    ws.display(&info.file)
                )
            })?;
            new_dir.join(below)
        };
        ensure!(
            path == info.file || !sources.exists(&path)?,
            "{} already exists",
            ws.display(&path)
        );
        new_files.insert(module, path);
    }

    let all_texts = texts(&model, sources)?;
    let relocation = Relocation {
        model: &model,
        source,
        names: BTreeSet::from([old_name.clone()]),
        dest: parent_path.to_vec(),
        rename: (old_name != *new_name).then(|| new_name.clone()),
        moved: Moved::Module(root),
        new_files: new_files.clone(),
    };
    let mut outcome = relocation.run(&all_texts);
    let mut effects = Effects {
        moved_items: 1,
        references: outcome.references,
        fallbacks: std::mem::take(&mut outcome.fallbacks),
        meanings: std::mem::take(&mut outcome.meanings),
        ..Effects::default()
    };
    for (module, path) in &new_files {
        let file = &model.modules[*module].file;
        let text = &all_texts[file];
        effects.moved_lines += text.lines().count();
        note_path_dependent_code(
            ws,
            text,
            std::slice::from_ref(&(0..text.len())),
            file,
            &mut effects.notes,
        );
        if path != file {
            effects
                .stale_names
                .extend(stale_file_names(ws, file, Some(path)));
            effects.origins.insert(path.clone(), file.clone());
        }
    }
    effects.stale_names.push(from.path.join("::") + "::");

    // The declaration moves with its attributes and comments.
    let source_file = model.modules[source].file.clone();
    let source_text = all_texts[&source_file].clone();
    let decl = model.modules[root]
        .decl
        .clone()
        .context("a crate root cannot be moved")?;
    let mut source_edits = outcome.edits.remove(&source_file).unwrap_or_default();
    let decl_range = span(&decl);
    let mut decl_edits = source_edits.extract(&decl_range);
    if let Some(name) = ast::Module::cast(decl.clone()).and_then(|m| m.name()) {
        let at = span(name.syntax());
        decl_edits.replace(
            at.start - decl_range.start..at.end - decl_range.start,
            new_name.clone(),
        );
    }
    let new_decl = decl_edits.apply(&source_text[decl_range.clone()])?;
    source_edits.replace(line_range(&source_text, decl_range), "");
    outcome.edits.insert(source_file, source_edits);

    refuse_conflicts(&outcome)?;
    apply_edits(ws, sources, &model, &mut outcome)?;
    for (module, new) in &new_files {
        let old = &model.modules[*module].file;
        if new != old {
            let text = sources
                .text(old)?
                .context("module file is gone")?
                .to_string();
            sources.remove(old)?;
            sources.set(new, text)?;
        }
    }
    let model = Model::build(ws, sources)?;
    let dest = model
        .find(&parent_addr)
        .context("the destination disappeared")?;
    declare(ws, sources, &model, dest, new_name, &new_decl)?;
    settle(ws, sources, &outcome, &mut effects)?;
    Ok(effects)
}

fn refuse_conflicts(outcome: &Outcome) -> Result<()> {
    if outcome.conflicts.is_empty() {
        return Ok(());
    }
    let list: Vec<&str> = outcome.conflicts.iter().map(String::as_str).collect();
    bail!(
        "this would change what existing code means: {}. Write the path out in one of the two \
         places first (std::result::Result, for example)",
        list.join("; ")
    )
}

fn apply_edits(
    ws: &Workspace,
    sources: &mut Sources,
    model: &Model,
    outcome: &mut Outcome,
) -> Result<()> {
    for (file, edits) in std::mem::take(&mut outcome.edits) {
        if edits.is_empty() {
            continue;
        }
        ensure!(
            !model.broken.contains(&file),
            "{} needs changes but has syntax errors; fix them first",
            ws.display(&file)
        );
        let text = sources.text(&file)?.context("an edited file is gone")?;
        let new = edits
            .apply(&text)
            .with_context(|| format!("editing {}", ws.display(&file)))?;
        sources.set(&file, new)?;
    }
    Ok(())
}

/// Adds the imports and visibility that the moved code and its users need.
fn settle(
    ws: &Workspace,
    sources: &mut Sources,
    outcome: &Outcome,
    effects: &mut Effects,
) -> Result<()> {
    // Re-exports first: they may already provide what a private import would add.
    for private in [false, true] {
        for (addr, specs) in &outcome.imports {
            let specs: Vec<ImportSpec> = specs
                .iter()
                .filter(|s| s.vis.is_empty() == private)
                .cloned()
                .collect();
            add_imports(ws, sources, addr, &specs)?;
        }
    }
    let model = Model::build(ws, sources)?;
    let mut needs = Needs::default();
    for demand in &outcome.demands {
        needs.demand(&model, demand);
    }
    for (addr, name, vis) in &outcome.raises {
        let Some(module) = model.find(addr) else {
            continue;
        };
        let external = vis == "pub";
        for def in model.modules[module]
            .scope
            .defs
            .get(name)
            .into_iter()
            .flatten()
        {
            needs.add(&model, module, &def.node, external);
        }
    }
    effects.widened.extend(needs.apply(ws, sources)?);
    Ok(())
}

/// Adds imports to a module unless the names already mean the same thing there.
///
/// Returns how many were new.
pub fn add_imports(
    ws: &Workspace,
    sources: &mut Sources,
    addr: &Addr,
    specs: &[ImportSpec],
) -> Result<usize> {
    if specs.is_empty() {
        return Ok(0);
    }
    let model = Model::build(ws, sources)?;
    let Some(module) = model.find(addr) else {
        bail!("internal error: module {} is missing", shown(ws, addr));
    };
    let mut wanted: Vec<ImportSpec> = Vec::new();
    for spec in specs {
        if let Some(name) = spec.binding() {
            let here = std::slice::from_ref(&name.to_owned()).to_vec();
            let is_bound = model.modules[module].scope.binds(name);
            let reachable = is_bound || model.glob_origin(module, name).is_some();
            if reachable {
                let current = model.resolve(module, &here, false);
                let new = model.resolve(module, &spec.segs, spec.absolute);
                let same = match (&current, &new) {
                    (Some(a), Some(b)) => a == b,
                    _ => {
                        model.absolutize(module, &here, false)
                            == model.absolutize(module, &spec.segs, spec.absolute)
                    }
                };
                // A private import does not provide the re-export that is asked for.
                if same && (spec.vis.is_empty() || is_bound && model.defines(module, name)) {
                    continue;
                }
                ensure!(
                    same || !is_bound,
                    "`{name}` in {} already means something else than {}; rename one of them first",
                    shown(ws, addr),
                    spec.path()
                );
            }
            if let Some(other) = wanted
                .iter()
                .find(|w| w.binding() == Some(name) && w.attrs == spec.attrs)
            {
                ensure!(
                    other.segs == spec.segs,
                    "{} would need two different things called `{name}`: {} and {}",
                    shown(ws, addr),
                    other.path(),
                    spec.path()
                );
                continue;
            }
        }
        wanted.push(spec.clone());
    }
    let info = &model.modules[module];
    let text = sources.text(&info.file)?.context("module file is gone")?;
    let edition = ws.krates[info.krate].edition;
    let new = imports::add(&text, &info.inline_path(), &wanted, edition)?;
    let file = info.file.clone();
    let count = if *new == *text { 0 } else { wanted.len() };
    sources.set(&file, new)?;
    Ok(count)
}

/// Visibility changes, collected against one model and applied together.
#[derive(Debug, Default)]
pub struct Needs {
    /// `(file, node start)` to the node and whether it must be fully `pub`.
    nodes: BTreeMap<(PathBuf, usize), (SyntaxNode, bool)>,
}

impl Needs {
    pub fn add(&mut self, model: &Model, module: ModuleId, node: &SyntaxNode, external: bool) {
        self.add_in(model.modules[module].file.clone(), node, external);
    }

    pub fn add_in(&mut self, file: PathBuf, node: &SyntaxNode, external: bool) {
        let enough = match Vis::of(node) {
            Vis::Pub => true,
            Vis::Crate => !external,
            _ => false,
        };
        if !enough {
            let entry = self
                .nodes
                .entry((file, span(node).start))
                .or_insert_with(|| (node.clone(), external));
            entry.1 |= external;
        }
    }

    /// Walks a path and records every step that the module asking for it cannot see.
    fn demand(&mut self, model: &Model, demand: &Demand) {
        let Some(from) = model.find(&demand.from) else {
            return;
        };
        let Some(mut at) = model.roots[demand.krate] else {
            return;
        };
        let external = demand.from.krate != demand.krate;
        for name in &demand.path {
            let Some(defs) = model.modules[at].scope.defs.get(name) else {
                return;
            };
            for def in defs.iter().filter(|d| d.kind != SyntaxKind::MACRO_RULES) {
                if !model.is_visible(&Vis::of(&def.node), at, from) {
                    self.add(model, at, &def.node, external);
                }
            }
            match defs.iter().find_map(|d| d.module) {
                Some(child) => at = child,
                None => return,
            }
        }
    }

    pub fn apply(self, ws: &Workspace, sources: &mut Sources) -> Result<Vec<Widened>> {
        let mut widened = Vec::new();
        let mut by_file: BTreeMap<PathBuf, Edits> = BTreeMap::new();
        for ((file, _), (node, external)) in self.nodes {
            let to = if external { "pub" } else { "pub(crate)" };
            let edits = by_file.entry(file.clone()).or_default();
            if let Some(old) = node.children().find_map(ast::Visibility::cast) {
                edits.replace(span(old.syntax()), to);
            } else {
                let at = node
                    .children_with_tokens()
                    .find(|c| {
                        !c.kind().is_trivia()
                            && !matches!(
                                c.kind(),
                                SyntaxKind::ATTR | SyntaxKind::COMMENT | SyntaxKind::DOC_COMMENT
                            )
                    })
                    .map_or(span(&node).start, |c| c.text_range().start().into());
                edits.replace(at..at, format!("{to} "));
            }
            widened.push(Widened {
                what: describe(&node, &ws.display(&file)),
                to,
            });
        }
        for (file, edits) in by_file {
            let text = sources.text(&file)?.context("an edited file is gone")?;
            sources.set(&file, edits.apply(&text)?)?;
        }
        Ok(widened)
    }
}

fn describe(node: &SyntaxNode, file: &str) -> String {
    let keyword = match node.kind() {
        SyntaxKind::FN => "fn",
        SyntaxKind::STRUCT => "struct",
        SyntaxKind::ENUM => "enum",
        SyntaxKind::UNION => "union",
        SyntaxKind::TRAIT => "trait",
        SyntaxKind::TYPE_ALIAS => "type",
        SyntaxKind::CONST => "const",
        SyntaxKind::STATIC => "static",
        SyntaxKind::MODULE => "mod",
        _ => "field",
    };
    let name = node
        .children()
        .find_map(ast::Name::cast)
        .map(|n| n.text().to_string());
    let owner = node.ancestors().skip(1).find_map(|a| {
        if let Some(item) = ast::Impl::cast(a.clone()) {
            return item.self_ty().map(|t| t.syntax().text().to_string());
        }
        matches!(a.kind(), SyntaxKind::STRUCT | SyntaxKind::UNION)
            .then(|| {
                a.children()
                    .find_map(ast::Name::cast)
                    .map(|n| n.text().to_string())
            })
            .flatten()
    });
    let owner = owner.map(|o| format!("{o}::")).unwrap_or_default();
    format!(
        "{keyword} {owner}{} ({file})",
        name.as_deref().unwrap_or("(unnamed)")
    )
}

/// Private items of the source that nothing there needs any more.
fn helpers_left_behind(
    model: &Model,
    source: ModuleId,
    to: &Addr,
    ranges: &[Range<usize>],
    outcome: &Outcome,
) -> Vec<String> {
    let mut still_used: BTreeSet<String> = BTreeSet::new();
    for module in (0..model.modules.len()).filter(|&m| model.is_within(m, source)) {
        for mention in Refs::collect(&model.modules[module].container).mentions {
            if module != source || !ranges.iter().any(|r| r.contains(&mention.start())) {
                still_used.extend(mention.segs);
            }
        }
    }
    let home = model.path_of(source);
    let mut helpers: Vec<String> = outcome
        .imports
        .get(to)
        .into_iter()
        .flatten()
        .filter_map(|spec| {
            let (name, parent) = spec.segs.split_last()?;
            let defs = model.modules[source]
                .scope
                .defs
                .get(name)
                .filter(|_| *parent == home)?;
            let private = defs.iter().all(|d| Vis::of(&d.node) == Vis::Private);
            (private && !still_used.contains(name)).then(|| name.clone())
        })
        .collect();
    helpers.sort();
    helpers
}

/// Deletes the source module once everything in it has moved away.
fn remove_if_empty(
    ws: &Workspace,
    sources: &mut Sources,
    addr: &Addr,
    effects: &mut Effects,
) -> Result<()> {
    let model = Model::build(ws, sources)?;
    let Some(module) = model.find(addr) else {
        return Ok(());
    };
    let info = &model.modules[module];
    let Some(decl) = &info.decl else {
        return Ok(());
    };
    let has_children = model.modules.iter().any(|m| m.parent == Some(module));
    let edition = ws.krates[info.krate].edition;
    let Some((tree, _)) = sources.tree(&info.file, edition)? else {
        return Ok(());
    };
    if info.is_inline() || has_children || !only_private_uses(&tree) {
        effects.notes.push(format!(
            "{} still has content (docs, re-exports or submodules), so it was kept",
            ws.display(&info.file)
        ));
        return Ok(());
    }
    let parent = info.parent.context("a declared module has a parent")?;
    let mut edits: BTreeMap<PathBuf, Edits> = BTreeMap::new();
    for (id, other) in model
        .modules
        .iter()
        .enumerate()
        .filter(|(id, _)| *id != module)
    {
        for stmt in Refs::collect(&other.container).uses {
            let dead: Vec<usize> = leaves(&stmt.node)
                .iter()
                .filter(|l| model.resolve(id, &l.segs, l.absolute) == Some(Found::Module(module)))
                .map(|l| l.offset)
                .collect();
            if dead.is_empty() {
                continue;
            }
            let text = sources.text(&other.file)?.context("module file is gone")?;
            let edits = edits.entry(other.file.clone()).or_default();
            match (
                imports::without_leaves(&stmt.node, &dead),
                stmt.node.use_tree(),
            ) {
                (Some(tree), Some(old)) => edits.replace(span(old.syntax()), tree),
                _ => edits.replace(line_range(&text, span(stmt.node.syntax())), ""),
            }
        }
    }
    let parent_file = model.modules[parent].file.clone();
    let text = sources.text(&parent_file)?.context("module file is gone")?;
    edits
        .entry(parent_file)
        .or_default()
        .replace(line_range(&text, span(decl)), "");
    let file = info.file.clone();
    for (file, edits) in edits {
        let text = sources.text(&file)?.context("module file is gone")?;
        sources.set(&file, edits.apply(&text)?)?;
    }
    effects
        .stale_names
        .extend(stale_file_names(ws, &file, None));
    sources.remove(&file)
}

/// How documents refer to a file that is gone: by its path in the crate, or by its name.
fn stale_file_names(
    ws: &Workspace,
    old: &std::path::Path,
    new: Option<&std::path::Path>,
) -> Vec<String> {
    let shown = ws.display(old);
    let base = old
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let renamed = new.and_then(|n| n.file_name()) != old.file_name();
    if renamed && !matches!(base.as_str(), "mod.rs" | "lib.rs" | "main.rs") {
        return vec![base];
    }
    let from_src = shown.rfind("src/").map(|at| shown[at..].to_owned());
    vec![from_src.unwrap_or(shown)]
}

/// The module whose text contains a byte offset of a file.
pub fn module_at(model: &Model, file: &std::path::Path, offset: usize) -> Option<ModuleId> {
    (0..model.modules.len())
        .filter(|&m| model.modules[m].file == file)
        .filter(|&m| {
            let range = span(&model.modules[m].container);
            range.start <= offset && offset <= range.end
        })
        .min_by_key(|&m| {
            let range = span(&model.modules[m].container);
            range.end - range.start
        })
}

/// One line per item of a module, for deciding what to move.
pub fn list_items(ws: &Workspace, sources: &mut Sources, addr: &Addr) -> Result<Vec<String>> {
    let model = Model::build(ws, sources)?;
    let module = model
        .find(addr)
        .with_context(|| format!("there is no module `{}`", shown(ws, addr)))?;
    let info = &model.modules[module];
    let text = sources.text(&info.file)?.context("module file is gone")?;
    let edition = ws.krates[info.krate].edition;
    let (tree, _) = sources
        .tree(&info.file, edition)?
        .context("module file is gone")?;
    let scope = container(&tree, &info.inline_path()).context("module without a body")?;
    let mut lines = Vec::new();
    for item in scope.children().filter(|c| ast::Item::can_cast(c.kind())) {
        if item.kind() == SyntaxKind::USE {
            continue;
        }
        let range = span(&item);
        let first = text[..range.start].matches('\n').count() + 1;
        let count = text[range.clone()].lines().count();
        let head_start = item
            .children_with_tokens()
            .find(|c| {
                !c.kind().is_trivia()
                    && !matches!(
                        c.kind(),
                        SyntaxKind::ATTR | SyntaxKind::COMMENT | SyntaxKind::DOC_COMMENT
                    )
            })
            .map_or(range.start, |c| usize::from(c.text_range().start()));
        let head = item_header(&item, &text, head_start, range.end);
        lines.push(format!("{first:>6} {count:>5} lines  {head}"));
    }
    Ok(lines)
}

fn item_header(item: &SyntaxNode, text: &str, head_start: usize, range_end: usize) -> String {
    if matches!(item.kind(), SyntaxKind::CONST | SyntaxKind::STATIC) {
        return text[head_start..range_end]
            .lines()
            .next()
            .unwrap_or_default()
            .trim_end_matches([' ', '{'])
            .chars()
            .take(100)
            .collect();
    }
    let body_start = item
        .children()
        .find(|c| {
            matches!(
                c.kind(),
                SyntaxKind::BLOCK_EXPR
                    | SyntaxKind::RECORD_FIELD_LIST
                    | SyntaxKind::VARIANT_LIST
                    | SyntaxKind::ASSOC_ITEM_LIST
                    | SyntaxKind::ITEM_LIST
                    | SyntaxKind::TOKEN_TREE
            )
        })
        .map_or(range_end, |c| usize::from(c.text_range().start()));
    let end = body_start.max(head_start).min(range_end);
    let collapsed = text[head_start..end]
        .lines()
        .map(|l| l.split("//").next().unwrap_or(l))
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("( ", "(")
        .replace(", )", ")")
        .replace(" )", ")");
    let trimmed = collapsed.trim_end_matches([' ', '{']);
    if trimmed.chars().count() > 100 {
        let short: String = trimmed.chars().take(97).collect();
        format!("{}...", short.trim_end())
    } else {
        trimmed.to_owned()
    }
}
