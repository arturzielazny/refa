//! Adds `use` declarations to a module and removes names from existing ones.

use std::ops::Range;

use anyhow::{Context, Result};
use ra_ap_syntax::ast::{self, HasAttrs as _, HasModuleItem as _, HasName as _};
use ra_ap_syntax::{AstNode as _, Edition, SourceFile, SyntaxKind, SyntaxNode};

use crate::edits::Edits;
use crate::model::{span, vis_text};
use crate::refs::{Leaf, leaves};

/// One `use` to add: `{attrs} {vis} use {segs} as {alias};`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ImportSpec {
    pub segs: Vec<String>,
    pub absolute: bool,
    pub alias: Option<String>,
    pub glob: bool,
    pub vis: String,
    pub attrs: Vec<String>,
}

impl ImportSpec {
    pub fn private(segs: Vec<String>) -> Self {
        Self {
            segs,
            absolute: false,
            alias: None,
            glob: false,
            vis: String::new(),
            attrs: Vec::new(),
        }
    }

    pub fn binding(&self) -> Option<&str> {
        match (&self.alias, self.glob) {
            (_, true) => None,
            (Some(alias), _) => (alias != "_").then_some(alias),
            (None, _) => self.segs.last().map(String::as_str),
        }
    }

    pub fn path(&self) -> String {
        let lead = if self.absolute { "::" } else { "" };
        format!("{lead}{}", self.segs.join("::"))
    }

    /// The complete `use` item.
    pub fn render(&self) -> String {
        let attrs: String = self.attrs.iter().map(|a| format!("{a}\n")).collect();
        let vis = if self.vis.is_empty() {
            String::new()
        } else {
            format!("{} ", self.vis)
        };
        let tail = match (&self.alias, self.glob) {
            (_, true) => "::*".to_owned(),
            (Some(alias), _) => format!(" as {alias}"),
            (None, _) => String::new(),
        };
        format!("{attrs}{vis}use {}{tail};", self.path())
    }

    fn matches(&self, leaf: &Leaf) -> bool {
        let same_alias = leaf
            .alias
            .as_deref()
            .or(leaf.segs.last().map(String::as_str))
            == self
                .alias
                .as_deref()
                .or(self.segs.last().map(String::as_str));
        leaf.segs == self.segs && leaf.glob == self.glob && (same_alias || leaf.glob)
    }

    /// Standard library first, then other crates, then this crate.
    fn group(&self) -> u8 {
        group_of(self.segs.first().map_or("", String::as_str))
    }
}

fn group_of(first: &str) -> u8 {
    match first {
        "std" | "core" | "alloc" => 0,
        "crate" | "self" | "super" => 2,
        _ => 1,
    }
}

/// Finds the item container of a (possibly inline) module within a file.
pub fn container(file: &SourceFile, inline: &[String]) -> Option<SyntaxNode> {
    let mut current = file.syntax().clone();
    for name in inline {
        current = current
            .children()
            .filter_map(ast::Module::cast)
            .find(|m| m.name().is_some_and(|n| n.text() == name.as_str()))?
            .item_list()?
            .syntax()
            .clone();
    }
    Some(current)
}

/// Adds `specs` to the module at `inline` inside `text`, reusing existing groups.
pub fn add(
    text: &str,
    inline: &[String],
    specs: &[ImportSpec],
    edition: Edition,
) -> Result<String> {
    let mut specs = specs.to_vec();
    specs.sort_by(|a, b| (a.group(), &a.segs).cmp(&(b.group(), &b.segs)));
    specs.dedup();
    let mut text = text.to_owned();
    for spec in &specs {
        let file = SourceFile::parse(&text, edition).tree();
        let scope = container(&file, inline).context("the module disappeared while editing")?;
        let mut edits = Edits::default();
        add_one(&scope, spec, &text, &mut edits);
        text = edits.apply(&text)?;
    }
    Ok(text)
}

fn add_one(scope: &SyntaxNode, spec: &ImportSpec, text: &str, edits: &mut Edits) {
    let uses: Vec<ast::Use> = scope.children().filter_map(ast::Use::cast).collect();
    let same_shape = |u: &&ast::Use| {
        let attrs: Vec<String> = u.attrs().map(|a| a.syntax().text().to_string()).collect();
        attrs == spec.attrs && vis_text(u.syntax()) == spec.vis
    };
    if uses
        .iter()
        .filter(same_shape)
        .any(|u| leaves(u).iter().any(|l| spec.matches(l)))
    {
        return;
    }
    let name = match &spec.alias {
        Some(alias) => format!("{} as {alias}", spec.segs.last().map_or("", String::as_str)),
        None => spec.segs.last().cloned().unwrap_or_default(),
    };
    if !spec.glob && spec.segs.len() > 1 {
        let prefix = &spec.segs[..spec.segs.len() - 1];
        for stmt in uses.iter().filter(same_shape) {
            if extend(stmt, prefix, spec.absolute, &name, edits) {
                return;
            }
        }
    }
    let rendered = spec.render();
    let same_group = |u: &&ast::Use| {
        leaves(u)
            .first()
            .and_then(|l| l.segs.first())
            .is_some_and(|s| group_of(s) == spec.group())
    };
    if let Some(after) = uses.iter().rev().find(same_group).or(uses.last()) {
        let at = span(after.syntax()).end;
        let indent = indent_at(text, span(after.syntax()).start);
        edits.replace(
            at..at,
            format!("\n{}", rendered.replace('\n', &format!("\n{indent}"))),
        );
        edits_indent_first_line(edits, at, &indent);
        return;
    }
    let first_item = scope
        .children()
        .find(|c| ast::Item::can_cast(c.kind()))
        .map(|item| span(&item).start);
    match first_item {
        Some(at) => {
            let indent = indent_at(text, at);
            let rendered = rendered.replace('\n', &format!("\n{indent}"));
            edits.replace(at..at, format!("{rendered}\n\n{indent}"));
        }
        None if scope.kind() == SyntaxKind::ITEM_LIST => {
            let at = span(scope).start + 1;
            edits.replace(at..at, format!("\n{rendered}\n"));
        }
        None => {
            let at = text.len();
            let lead = if text.is_empty() || text.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            edits.replace(at..at, format!("{lead}{rendered}\n"));
        }
    }
}

/// Puts the indentation in front of the line that was just inserted at `at`.
fn edits_indent_first_line(edits: &mut Edits, at: usize, indent: &str) {
    if indent.is_empty() {
        return;
    }
    let inserted = edits.extract(&(at..at)).apply("").unwrap_or_default();
    let body = inserted.strip_prefix('\n').unwrap_or(&inserted).to_owned();
    edits.replace(at..at, format!("\n{indent}{body}"));
}

/// Tries to add `name` to a flat `use prefix::..;`.
fn extend(
    stmt: &ast::Use,
    prefix: &[String],
    absolute: bool,
    name: &str,
    edits: &mut Edits,
) -> bool {
    let Some(tree) = stmt.use_tree() else {
        return false;
    };
    let existing = leaves(stmt);
    if existing.iter().any(|l| l.absolute != absolute) {
        return false;
    }
    let path: Vec<String> = tree
        .path()
        .map(|p| p.syntax().text().to_string())
        .unwrap_or_default()
        .split("::")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(list) = tree.use_tree_list() {
        if path != prefix {
            return false;
        }
        let Some(last) = list.use_trees().last() else {
            return false;
        };
        let at = span(last.syntax()).end;
        edits.replace(at..at, format!(", {name}"));
        return true;
    }
    let is_plain = tree.star_token().is_none() && path.len() == prefix.len() + 1;
    if !is_plain || path[..prefix.len()] != *prefix {
        return false;
    }
    let Some(last) = tree.path().and_then(|p| p.segment()) else {
        return false;
    };
    let range = span(last.syntax()).start..span(tree.syntax()).end;
    let old = &tree.syntax().text().to_string()[range.start - span(tree.syntax()).start..];
    edits.replace(range.clone(), format!("{{{old}, {name}}}"));
    true
}

/// The whitespace at the start of the line that contains `at`.
pub fn indent_at(text: &str, at: usize) -> String {
    let line = text[..at].rfind('\n').map_or(0, |n| n + 1);
    text[line..at]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect()
}

/// Extends an item's range over the rest of its line, so removing it leaves no blank line.
pub fn line_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = range.start - indent_at(text, range.start).len();
    let rest = &text[range.end..];
    let line_end = rest.find('\n').map_or(rest.len(), |n| n + 1);
    if rest[..line_end].trim().is_empty() && (start == 0 || text[..start].ends_with('\n')) {
        start..range.end + line_end
    } else {
        range
    }
}

/// Removes the leaves at the given offsets from a `use` item.
///
/// Returns the new text of the item's use tree, or `None` if nothing is left of it.
pub fn without_leaves(stmt: &ast::Use, removed: &[usize]) -> Option<String> {
    fn render(tree: &ast::UseTree, removed: &[usize]) -> Option<String> {
        let node = tree.syntax();
        let Some(list) = tree.use_tree_list() else {
            let gone = removed.contains(&usize::from(node.text_range().start()));
            return (!gone).then(|| node.text().to_string());
        };
        let mut kept = Vec::new();
        let mut body = String::new();
        let mut skipping = false;
        let mut has_comment = false;
        for part in list.syntax().children_with_tokens() {
            match part.kind() {
                SyntaxKind::USE_TREE => {
                    let child = part.as_node().cloned().and_then(ast::UseTree::cast)?;
                    match render(&child, removed) {
                        Some(text) => {
                            skipping = false;
                            body.push_str(&text);
                            kept.push(text);
                        }
                        None => skipping = true,
                    }
                }
                SyntaxKind::COMMA if skipping => {}
                SyntaxKind::WHITESPACE if skipping => skipping = false,
                kind => {
                    has_comment |= kind == SyntaxKind::COMMENT;
                    if kind == SyntaxKind::R_CURLY {
                        let trimmed = body.trim_end();
                        let had_comma = list.syntax().text().to_string();
                        let had_comma = had_comma.trim_end_matches('}').trim_end().ends_with(',');
                        if !had_comma && trimmed.ends_with(',') {
                            let len = trimmed.len() - 1;
                            body.truncate(len);
                        }
                    }
                    body.push_str(&part.to_string());
                }
            }
        }
        let prefix_end = list.syntax().text_range().start() - node.text_range().start();
        let prefix = node.text().to_string()[..usize::from(prefix_end)].to_owned();
        match kept.as_slice() {
            [] => None,
            [only] if !has_comment && !prefix.is_empty() => {
                let parent = prefix.trim_end().trim_end_matches("::");
                match only
                    .strip_prefix("self")
                    .filter(|r| r.is_empty() || r.starts_with(' '))
                {
                    Some(alias) => Some(format!("{parent}{alias}")),
                    None => Some(format!("{prefix}{only}")),
                }
            }
            _ => Some(format!("{prefix}{body}")),
        }
    }
    render(&stmt.use_tree()?, removed)
}

/// Whether nothing but private `use` items is left in a file.
pub fn only_private_uses(file: &SourceFile) -> bool {
    let plain = file
        .items()
        .all(|item| matches!(&item, ast::Item::Use(u) if vis_text(u.syntax()).is_empty()));
    let loose_text = file
        .syntax()
        .children_with_tokens()
        .any(|c| !matches!(c.kind(), SyntaxKind::USE | SyntaxKind::WHITESPACE));
    plain && !loose_text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(path: &str) -> ImportSpec {
        ImportSpec::private(path.split("::").map(str::to_owned).collect())
    }

    fn added(text: &str, paths: &[&str]) -> String {
        let specs: Vec<_> = paths.iter().map(|p| spec(p)).collect();
        add(text, &[], &specs, Edition::Edition2024).unwrap()
    }

    #[test]
    fn adds_to_an_empty_file() {
        assert_eq!(added("", &["crate::a::B"]), "use crate::a::B;\n");
    }

    #[test]
    fn keeps_inner_docs_and_leading_comments_in_place() {
        assert_eq!(
            added("//! Docs.\n\n// note\nfn f() {}\n", &["std::mem"]),
            "//! Docs.\n\nuse std::mem;\n\n// note\nfn f() {}\n"
        );
    }

    #[test]
    fn extends_a_matching_use() {
        assert_eq!(
            added("use crate::a::B;\n", &["crate::a::C"]),
            "use crate::a::{B, C};\n"
        );
        assert_eq!(
            added("use crate::a::{B, D};\n", &["crate::a::C"]),
            "use crate::a::{B, D, C};\n"
        );
    }

    #[test]
    fn does_not_duplicate() {
        assert_eq!(
            added("use crate::a::{B, C};\n", &["crate::a::C"]),
            "use crate::a::{B, C};\n"
        );
    }

    #[test]
    fn indents_inside_inline_modules() {
        let text = "mod t {\n    use super::*;\n\n    fn f() {}\n}\n";
        let new = add(
            text,
            &["t".to_owned()],
            &[spec("crate::a::B")],
            Edition::Edition2024,
        );
        assert_eq!(
            new.unwrap(),
            "mod t {\n    use super::*;\n    use crate::a::B;\n\n    fn f() {}\n}\n"
        );
    }

    fn removed(text: &str, names: &[&str]) -> Option<String> {
        let file = SourceFile::parse(text, Edition::Edition2024).tree();
        let stmt = file.syntax().children().find_map(ast::Use::cast).unwrap();
        let offsets: Vec<usize> = leaves(&stmt)
            .iter()
            .filter(|l| names.contains(&l.binding().unwrap_or("*")))
            .map(|l| l.offset)
            .collect();
        without_leaves(&stmt, &offsets)
    }

    #[test]
    fn removes_names_from_groups() {
        assert_eq!(
            removed("use a::{b, c, d};", &["c"]).as_deref(),
            Some("a::{b, d}")
        );
        assert_eq!(
            removed("use a::{b, c, d};", &["d"]).as_deref(),
            Some("a::{b, c}")
        );
        assert_eq!(removed("use a::{b, c};", &["b"]).as_deref(), Some("a::c"));
        assert_eq!(removed("use a::{self, c};", &["c"]).as_deref(), Some("a"));
        assert_eq!(
            removed("use a::{self as x, c};", &["c"]).as_deref(),
            Some("a as x")
        );
        assert_eq!(
            removed("use a::{b, x::{c, d}};", &["c", "d"]).as_deref(),
            Some("a::b")
        );
        assert_eq!(removed("use a::{b, c};", &["b", "c"]), None);
    }
}
