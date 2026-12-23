//! Fixes what only the compiler can see: private fields, trait imports, unused imports.
//!
//! Every fix is a visibility change or an import. Nothing here touches the logic of the code.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ra_ap_syntax::ast;
use ra_ap_syntax::{AstNode as _, SyntaxKind, SyntaxNode, TextSize};

use crate::check::{Diagnostic, Run, Span};
use crate::edits::Edits;
use crate::imports::{ImportSpec, line_range, without_leaves};
use crate::model::{Addr, Found, Model, Vis, is_cfg_test, span};
use crate::ops::{Effects, Needs, Widened, add_imports, module_at};
use crate::refs::{Refs, leaves};
use crate::sources::Sources;
use crate::workspace::Workspace;

/// Byte offset of a compiler position.
fn offset(text: &str, line: usize, column: usize) -> Option<usize> {
    let start = if line <= 1 {
        0
    } else {
        text.match_indices('\n')
            .nth(line - 2)
            .map(|(at, _)| at + 1)?
    };
    let rest = &text[start..];
    rest.char_indices()
        .nth(column.saturating_sub(1))
        .map(|(at, _)| start + at)
}

/// The `name` in messages like "function `name` is private".
fn quoted(message: &str) -> Vec<&str> {
    message.split('`').skip(1).step_by(2).collect()
}

/// Fixes compile errors. Returns `false` when it does not know what else to try.
pub fn errors(
    ws: &Workspace,
    sources: &mut Sources,
    run: &Run,
    effects: &mut Effects,
) -> Result<bool> {
    let model = Model::build(ws, sources)?;
    let mut needs = Needs::default();
    let mut missing: BTreeSet<Addr> = BTreeSet::new();
    let mut suggested: BTreeMap<Addr, Vec<ImportSpec>> = BTreeMap::new();
    for error in run.errors() {
        let Some(primary) = error.primary() else {
            continue;
        };
        match error.code.as_str() {
            "E0616" | "E0451" => private_field(&model, sources, error, &mut needs)?,
            "E0603" | "E0624" | "E0364" | "E0365" | "E0423" | "E0532" => {
                private_item(ws, sources, error, &mut needs)?;
            }
            _ => {}
        }
        let unknown_name = matches!(
            error.code.as_str(),
            "E0404"
                | "E0405"
                | "E0412"
                | "E0423"
                | "E0425"
                | "E0432"
                | "E0433"
                | "E0531"
                | "E0532"
                | "E0574"
                | "E0599"
                | "E0576"
                | "E0277"
                | "E0689"
        ) || error.message.starts_with("cannot find");
        if !unknown_name {
            continue;
        }
        let Some(text) = sources.text(&primary.file)? else {
            continue;
        };
        let Some(at) = offset(&text, primary.line, primary.column) else {
            continue;
        };
        let Some(module) = module_at(&model, &primary.file, at) else {
            continue;
        };
        let addr = model.modules[module].addr();
        // Names that `super::*` used to provide are missing here, but known to the parent.
        // Only the module itself and its parents count: the same name elsewhere in the crate may
        // be a different thing that happens to compile.
        for name in quoted(&error.message).iter().take(1) {
            let known = with_parents(&addr).into_iter().find_map(|at| {
                let all = [effects.meanings.get(&at), effects.fallbacks.get(&at)];
                let specs: Vec<ImportSpec> = all
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|s| s.binding() == Some(name))
                    .cloned()
                    .collect();
                (!specs.is_empty()).then_some(specs)
            });
            suggested
                .entry(addr.clone())
                .or_default()
                .extend(known.unwrap_or_default());
        }
        missing.insert(addr);
    }
    let changes = needs.apply(ws, sources)?;
    let mut progress = !changes.is_empty();
    effects.widened.extend(changes);
    for (addr, specs) in suggested {
        progress |= try_imports(ws, sources, &addr, &specs)? > 0;
    }
    for addr in missing {
        // Each candidate is tried once; whatever is not needed is pruned afterwards.
        for at in with_parents(&addr) {
            if let Some(specs) = effects.fallbacks.remove(&at) {
                progress |= try_imports(ws, sources, &addr, &specs)? > 0;
            }
        }
    }
    Ok(progress)
}

/// A module and everything above it, innermost first.
fn with_parents(addr: &Addr) -> Vec<Addr> {
    (0..=addr.path.len())
        .rev()
        .map(|len| Addr {
            krate: addr.krate,
            path: addr.path[..len].to_vec(),
        })
        .collect()
}

/// Adds the imports whose names are still free in the module.
fn try_imports(
    ws: &Workspace,
    sources: &mut Sources,
    addr: &Addr,
    specs: &[ImportSpec],
) -> Result<usize> {
    let mut added = 0;
    for spec in specs {
        let model = Model::build(ws, sources)?;
        let Some(module) = model.find(addr) else {
            return Ok(added);
        };
        let scope = &model.modules[module].scope;
        let taken = spec.binding().is_some_and(|n| scope.binds(n));
        let itself =
            model.resolve(module, &spec.segs, spec.absolute) == Some(Found::Module(module));
        if !taken && !itself {
            added += add_imports(ws, sources, addr, std::slice::from_ref(spec))?;
        }
    }
    Ok(added)
}

/// "field `x` of struct `S` is private" names the field but does not point at it.
///
/// Several fields share one message: "fields `x`, `y` and `z` of struct `S` are private".
fn private_field(
    model: &Model,
    sources: &mut Sources,
    error: &Diagnostic,
    needs: &mut Needs,
) -> Result<()> {
    let names = quoted(&error.message);
    let Some((owner, fields)) = names.split_last() else {
        return Ok(());
    };
    let owner = owner.rsplit("::").next().unwrap_or(owner);
    let owner = owner.split('<').next().unwrap_or(owner);
    for field in fields {
        open_field(model, sources, owner, field, needs);
    }
    Ok(())
}

fn open_field(model: &Model, sources: &mut Sources, owner: &str, field: &str, needs: &mut Needs) {
    let krate_modules = (0..model.modules.len())
        .filter(|&m| sources.exists(&model.modules[m].file).unwrap_or(false));
    let mut found: Vec<(PathBuf, SyntaxNode)> = Vec::new();
    for module in krate_modules {
        for def in model.modules[module]
            .scope
            .defs
            .get(owner)
            .into_iter()
            .flatten()
        {
            let fields = def
                .node
                .descendants()
                .filter(|n| matches!(n.kind(), SyntaxKind::RECORD_FIELD | SyntaxKind::TUPLE_FIELD));
            for (index, node) in fields.enumerate() {
                let name = node.children().find_map(ast::Name::cast);
                let matches = match name {
                    Some(name) => name.text() == field,
                    None => index.to_string() == field,
                };
                if matches {
                    found.push((model.modules[module].file.clone(), node));
                }
            }
        }
    }
    found.dedup_by_key(|(file, node)| (file.clone(), span(node).start));
    // Two structs with the same name and field: guessing could open up the wrong one.
    if let [(file, node)] = found.as_slice() {
        needs.add_in(file.clone(), node, false);
    }
}

/// For private items the compiler points at the definition.
fn private_item(
    ws: &Workspace,
    sources: &mut Sources,
    error: &Diagnostic,
    needs: &mut Needs,
) -> Result<()> {
    let names = quoted(&error.message);
    let constructor =
        error.message.contains("constructor") || error.message.contains("tuple struct");
    let places = error
        .spans
        .iter()
        .filter(|s| !s.primary)
        .chain(&error.notes);
    for place in places {
        let Some((node, module_file)) = item_at(ws, sources, place)? else {
            continue;
        };
        let name = node
            .children()
            .find_map(ast::Name::cast)
            .map(|n| n.text().to_string());
        if constructor {
            let owner = node
                .ancestors()
                .find(|a| a.kind() == SyntaxKind::STRUCT)
                .unwrap_or_else(|| node.clone());
            for field in owner
                .descendants()
                .filter(|n| n.kind() == SyntaxKind::TUPLE_FIELD)
            {
                needs.add_in(module_file.clone(), &field, false);
            }
        } else if name.is_some_and(|n| names.contains(&n.as_str())) {
            needs.add_in(module_file, &node, false);
        }
    }
    Ok(())
}

/// The innermost thing with a visibility at a compiler position.
fn item_at(
    ws: &Workspace,
    sources: &mut Sources,
    place: &Span,
) -> Result<Option<(SyntaxNode, PathBuf)>> {
    if !place.file.starts_with(&ws.root) {
        return Ok(None);
    }
    let Some(text) = sources.text(&place.file)? else {
        return Ok(None);
    };
    let Some(at) = offset(&text, place.line, place.column) else {
        return Ok(None);
    };
    let edition = ws
        .krates
        .first()
        .map_or(ra_ap_syntax::Edition::LATEST, |k| k.edition);
    let Some((tree, _)) = sources.tree(&place.file, edition)? else {
        return Ok(None);
    };
    let Ok(position) = TextSize::try_from(at) else {
        return Ok(None);
    };
    let token = tree.syntax().token_at_offset(position).right_biased();
    let node = token.and_then(|t| {
        t.parent_ancestors()
            .find(|n| ast::AnyHasVisibility::can_cast(n.kind()) && n.kind() != SyntaxKind::USE)
    });
    Ok(node.map(|n| (n, place.file.clone())))
}

/// Removes imports that nothing uses any more, unless they were unused before.
pub fn unused_imports(
    ws: &Workspace,
    sources: &mut Sources,
    run: &Run,
    baseline: &Run,
    touched: &BTreeSet<PathBuf>,
) -> Result<bool> {
    let known: BTreeSet<(&Path, &str)> = baseline
        .lints()
        .filter(|w| w.code == "unused_imports")
        .filter_map(|w| Some((w.primary()?.file.as_path(), w.message.as_str())))
        .collect();
    // An import is dead only if every build of the crate says so: the normal build does not
    // see what the tests use.
    let model = Model::build(ws, sources)?;
    let mut votes: HashMap<(PathBuf, usize), (usize, usize)> = HashMap::new();
    for warning in run.lints().filter(|w| w.code == "unused_imports") {
        let Some(primary) = warning.primary() else {
            continue;
        };
        if !touched.contains(&primary.file)
            || known.contains(&(primary.file.as_path(), warning.message.as_str()))
        {
            continue;
        }
        let Some(text) = sources.text(&primary.file)? else {
            continue;
        };
        // The baseline succeeded, so it knows all builds; a failed one leaves no artifact.
        let builds = baseline
            .builds
            .get(&warning.krate)
            .copied()
            .unwrap_or_default();
        for span in warning.spans.iter().filter(|s| s.primary) {
            if let Some(at) = offset(&text, span.line, span.column) {
                let builds = if in_test_code(&model, &span.file, at) {
                    builds.test
                } else {
                    builds.all
                };
                let vote = votes.entry((span.file.clone(), at)).or_insert((0, builds));
                vote.0 += 1;
            }
        }
    }
    let mut dead: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    let mut for_tests: Vec<(PathBuf, usize)> = Vec::new();
    for ((file, at), (seen, builds)) in votes {
        if seen >= builds {
            dead.entry(file).or_default().push(at);
        } else {
            for_tests.push((file, at));
        }
    }
    let mut moves: Vec<(Addr, ImportSpec)> = Vec::new();
    for (file, at) in for_tests {
        let Some(module) = module_at(&model, &file, at) else {
            continue;
        };
        let specs = test_only_homes(&model, module, at);
        if !specs.is_empty() {
            dead.entry(file).or_default().push(at);
            moves.extend(specs);
        }
    }
    let mut progress = false;
    for (file, offsets) in dead {
        progress |= remove_leaves(&model, sources, &file, &offsets)?;
    }
    for (addr, spec) in moves {
        progress |= add_imports(ws, sources, &addr, &[spec])? > 0;
    }
    Ok(progress)
}

/// Whether only test builds compile this place.
fn in_test_code(model: &Model, file: &Path, at: usize) -> bool {
    let innermost = module_at(model, file, at);
    std::iter::successors(innermost, |&m| model.modules[m].parent)
        .any(|m| model.modules[m].decl.as_ref().is_some_and(is_cfg_test))
}

/// Test modules that use an import of their parent through `use super::*`.
fn test_only_homes(model: &Model, module: usize, at: usize) -> Vec<(Addr, ImportSpec)> {
    let info = &model.modules[module];
    let imports = info.scope.imports.iter().chain(&info.scope.globs);
    let Some(import) = imports
        .filter(|i| i.vis == Vis::Private)
        .find(|i| covers(i.leaf.offset, at, &info.container))
    else {
        return Vec::new();
    };
    let spec = ImportSpec {
        segs: model.absolutize(module, &import.leaf.segs, import.leaf.absolute),
        absolute: import.leaf.absolute,
        alias: import.leaf.alias.clone(),
        glob: import.leaf.glob,
        vis: String::new(),
        attrs: Vec::new(),
    };
    let needs_it = |id: usize| {
        let child = &model.modules[id];
        if child.parent != Some(module) || !child.decl.as_ref().is_some_and(is_cfg_test) {
            return false;
        }
        let Some(name) = import.leaf.binding() else {
            // What a glob provides is unknown here; if it is not needed, it gets pruned.
            return child.scope.globs.iter().any(|g| {
                model.resolve(id, &g.leaf.segs, g.leaf.absolute) == Some(Found::Module(module))
            });
        };
        model.glob_origin(id, name) == Some(module)
            && Refs::collect(&child.container)
                .mentions
                .iter()
                .any(|m| m.segs[0] == name)
    };
    (0..model.modules.len())
        .filter(|&id| needs_it(id))
        .map(|id| (model.modules[id].addr(), spec.clone()))
        .collect()
}

/// Whether the import leaf that starts at `leaf` contains the reported position.
fn covers(leaf: usize, at: usize, container: &SyntaxNode) -> bool {
    container
        .descendants()
        .filter_map(ast::UseTree::cast)
        .find(|t| span(t.syntax()).start == leaf && t.use_tree_list().is_none())
        .is_some_and(|t| span(t.syntax()).contains(&at))
}

fn remove_leaves(
    model: &Model,
    sources: &mut Sources,
    file: &Path,
    offsets: &[usize],
) -> Result<bool> {
    let text = sources.text(file)?.context("a checked file is gone")?;
    let mut edits = Edits::default();
    let Some(module) = model.modules.iter().find(|m| m.file == file) else {
        return Ok(false);
    };
    let Some(root) = module.container.ancestors().last() else {
        return Ok(false);
    };
    for stmt in root.descendants().filter_map(ast::Use::cast) {
        let range = span(stmt.syntax());
        let here: Vec<usize> = offsets
            .iter()
            .copied()
            .filter(|o| range.contains(o))
            .collect();
        if here.is_empty() {
            continue;
        }
        // The compiler points at a leaf, or at the start of a group that is unused as a whole.
        let trees: Vec<ast::UseTree> = stmt
            .syntax()
            .descendants()
            .filter_map(ast::UseTree::cast)
            .collect();
        let dead: Vec<usize> = leaves(&stmt)
            .iter()
            .map(|l| l.offset)
            .filter(|leaf| {
                here.iter().any(|at| {
                    trees.iter().any(|t| {
                        let r = span(t.syntax());
                        r.start == *at && r.contains(leaf) && t.use_tree_list().is_none()
                    }) || stmt
                        .use_tree()
                        .is_some_and(|t| leaves(&stmt).len() == 1 && span(t.syntax()).contains(at))
                })
            })
            .collect();
        if dead.is_empty() {
            continue;
        }
        match (without_leaves(&stmt, &dead), stmt.use_tree()) {
            (Some(tree), Some(old)) => edits.replace(span(old.syntax()), tree),
            _ => {
                let mut cut = line_range(&text, range);
                // A lone import between blank lines would leave two of them.
                let before = &text[..cut.start];
                if (before.is_empty() || before.ends_with("\n\n"))
                    && text[cut.end..].starts_with('\n')
                {
                    cut.end += 1;
                }
                edits.replace(cut, "");
            }
        }
    }
    if edits.is_empty() {
        return Ok(false);
    }
    sources.set(file, edits.apply(&text)?)?;
    Ok(true)
}

/// Fixes "type `T` is more private than the item `f`" for items this run made more visible.
pub fn private_interfaces(
    ws: &Workspace,
    sources: &mut Sources,
    run: &Run,
    baseline: &Run,
    widened: &mut Vec<Widened>,
) -> Result<bool> {
    let known: BTreeSet<_> = baseline.lints().map(Diagnostic::key).collect();
    let mut needs = Needs::default();
    for warning in run
        .lints()
        .filter(|w| w.code == "private_interfaces" || w.code == "private_bounds")
    {
        if known.contains(&warning.key()) {
            continue;
        }
        let names = quoted(&warning.message);
        for note in &warning.notes {
            let Some((node, file)) = item_at(ws, sources, note)? else {
                continue;
            };
            let name = node
                .children()
                .find_map(ast::Name::cast)
                .map(|n| n.text().to_string());
            if name.as_deref() == names.first().copied() {
                needs.add_in(file, &node, false);
            }
        }
    }
    let changes = needs.apply(ws, sources)?;
    let progress = !changes.is_empty();
    widened.extend(changes);
    Ok(progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_positions_count_characters() {
        let text = "let é = 1;\nlet b = é;\n";
        assert_eq!(offset(text, 1, 7), Some(7));
        assert_eq!(&text[offset(text, 2, 5).unwrap()..][..1], "b");
        assert_eq!(offset(text, 9, 1), None);
    }

    #[test]
    fn reads_quoted_names() {
        assert_eq!(
            quoted("field `x` of struct `a::S` is private"),
            ["x", "a::S"]
        );
    }
}
