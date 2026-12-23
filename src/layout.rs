//! Creates module files and the `mod` declarations that lead to them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use ra_ap_syntax::ast::{self, HasAttrs as _, HasName as _};
use ra_ap_syntax::{AstNode as _, SyntaxKind};

use crate::edits::Edits;
use crate::imports::{container, indent_at};
use crate::model::{Addr, Model, ModuleId, span};
use crate::sources::Sources;
use crate::workspace::{KrateId, Workspace};

/// Whether modules with submodules live in `name/mod.rs` rather than `name.rs` in this crate.
///
/// Without a clear majority it is `name.rs`, which is what the Rust reference recommends.
fn uses_mod_rs(model: &Model, krate: KrateId) -> bool {
    let files = model.modules.iter().filter(|m| !m.is_inline());
    let parents: BTreeSet<ModuleId> = files.filter_map(|m| m.parent).collect();
    let (mut inside, mut beside) = (0, 0);
    for (id, module) in model.modules.iter().enumerate() {
        let is_root = module.parent.is_none();
        if module.krate != krate || is_root || module.is_inline() || module.has_path_attr {
            continue;
        }
        if module.file.ends_with("mod.rs") {
            inside += 1;
        } else if parents.contains(&id) {
            beside += 1;
        }
    }
    inside > beside
}

/// Makes sure the module exists, creating files and declarations for whatever is missing.
///
/// Modules in `folders` will get submodules, so their files follow the style of the crate; the
/// others are plain files in either style. Returns the paths of the created files.
pub fn ensure_module(
    ws: &Workspace,
    sources: &mut Sources,
    folders: &BTreeSet<Addr>,
    addr: &Addr,
    vis: &str,
) -> Result<Vec<PathBuf>> {
    let mut created = Vec::new();
    for depth in 1..=addr.path.len() {
        let here = Addr {
            krate: addr.krate,
            path: addr.path[..depth].to_vec(),
        };
        let model = Model::build(ws, sources)?;
        if model.find(&here).is_some() {
            continue;
        }
        let name = &addr.path[depth - 1];
        check_name(name)?;
        let parent = Addr {
            krate: addr.krate,
            path: addr.path[..depth - 1].to_vec(),
        };
        let parent = model
            .find(&parent)
            .context("the parent module was just created")?;
        if model.defines(parent, name) {
            bail!(
                "`{}` already has something called `{name}`",
                model.path_of(parent).join("::")
            );
        }
        let plain = name.trim_start_matches("r#");
        let dir = &model.modules[parent].child_dir;
        let beside = dir.join(format!("{plain}.rs"));
        let inside = dir.join(plain).join("mod.rs");
        for path in [&beside, &inside] {
            ensure!(
                !sources.exists(path)?,
                "{} already exists but no `mod {name};` declares it",
                ws.display(path)
            );
        }
        let file = if folders.contains(&here) && uses_mod_rs(&model, addr.krate) {
            inside
        } else {
            beside
        };
        sources.set(&file, String::new())?;
        let decl = if vis.is_empty() {
            format!("mod {name};")
        } else {
            format!("{vis} mod {name};")
        };
        declare(ws, sources, &model, parent, name, &decl)?;
        created.push(file);
    }
    Ok(created)
}

/// Inserts a `mod` declaration into `parent`, in alphabetical position when there is one.
pub fn declare(
    ws: &Workspace,
    sources: &mut Sources,
    model: &Model,
    parent: ModuleId,
    name: &str,
    decl: &str,
) -> Result<()> {
    let module = &model.modules[parent];
    let edition = ws.krates[module.krate].edition;
    let (file, _) = sources
        .tree(&module.file, edition)?
        .context("module without a file")?;
    let text = sources
        .text(&module.file)?
        .context("module without a file")?;
    let scope = container(&file, &module.inline_path()).context("module without a body")?;
    let items: Vec<_> = scope
        .children()
        .filter(|c| ast::Item::can_cast(c.kind()))
        .collect();
    let mods: Vec<ast::Module> = items
        .iter()
        .filter_map(|c| ast::Module::cast(c.clone()))
        .filter(|m| m.item_list().is_none())
        .collect();
    // `macro_rules!` are only visible to modules declared after them.
    let macros_end = items
        .iter()
        .filter(|item| {
            item.kind() == SyntaxKind::MACRO_RULES
                || ast::Module::cast((*item).clone()).is_some_and(|m| {
                    m.attrs()
                        .any(|a| a.syntax().text().to_string().contains("macro_use"))
                })
        })
        .map(|item| span(item).end)
        .max()
        .unwrap_or(0);
    let usable: Vec<&ast::Module> = mods
        .iter()
        .filter(|m| span(m.syntax()).start >= macros_end)
        .collect();
    let names: Vec<String> = usable
        .iter()
        .map(|m| m.name().map(|n| n.text().to_string()).unwrap_or_default())
        .collect();
    let mut edits = Edits::default();
    let next = names
        .is_sorted()
        .then(|| names.iter().position(|n| n.as_str() > name))
        .flatten();
    if let Some(next) = next {
        let at = span(usable[next].syntax()).start;
        let indent = indent_at(&text, at);
        edits.replace(at..at, format!("{decl}\n{indent}"));
    } else if let Some(last) = usable.last() {
        let range = span(last.syntax());
        let indent = indent_at(&text, range.start);
        edits.replace(range.end..range.end, format!("\n{indent}{decl}"));
    } else {
        let after_uses = items
            .iter()
            .rfind(|i| i.kind() == SyntaxKind::USE)
            .map(|u| span(u).end);
        let after = after_uses.unwrap_or(0).max(macros_end);
        if after > 0 {
            edits.replace(after..after, format!("\n\n{decl}"));
        } else if let Some(first) = items.first() {
            let at = span(first).start;
            let indent = indent_at(&text, at);
            edits.replace(at..at, format!("{decl}\n\n{indent}"));
        } else if scope.kind() == SyntaxKind::ITEM_LIST {
            let at = span(&scope).start + 1;
            edits.replace(at..at, format!("\n{decl}\n"));
        } else {
            let lead = if text.is_empty() || text.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            edits.replace(text.len()..text.len(), format!("{lead}{decl}\n"));
        }
    }
    let new = edits.apply(&text)?;
    let file = module.file.clone();
    sources.set(&file, new)
}

/// Checks that a new module can have this name.
///
/// # Errors
///
/// Fails for keywords and for anything that is not an identifier.
pub fn check_name(name: &str) -> Result<()> {
    let is_keyword = SyntaxKind::from_keyword(name, ra_ap_syntax::Edition::LATEST).is_some();
    let plain = name.trim_start_matches("r#");
    ensure!(
        crate::refs::is_ident(plain) && !is_keyword && plain != "_",
        "`{name}` is not a usable module name"
    );
    Ok(())
}

/// The path from directory `from` to `to`, for rewriting `include_str!`.
pub fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let up = std::iter::repeat_n("..".to_owned(), from.len() - shared);
    let down = to[shared..]
        .iter()
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    up.chain(down).collect::<Vec<_>>().join("/")
}

/// Resolves `.` and `..` without touching the file system.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_go_up_and_down() {
        assert_eq!(
            relative(Path::new("/r/src/a"), Path::new("/r/data/x.sql")),
            "../../data/x.sql"
        );
        assert_eq!(
            relative(Path::new("/r/src"), Path::new("/r/src/x.sql")),
            "x.sql"
        );
    }
}
