//! Finds every path written in a module: in code, macros, attributes, comments and `use`.

use std::collections::HashSet;
use std::ops::Range;

use ra_ap_syntax::ast::{self, HasName as _};
use ra_ap_syntax::{AstNode as _, AstToken as _, NodeOrToken, SyntaxKind, SyntaxNode, SyntaxToken};

/// `#[serde(..)]`-style keys whose string value names a function or type.
const PATH_KEYS: [&str; 10] = [
    "default",
    "deserialize_with",
    "from",
    "getter",
    "into",
    "remote",
    "serialize_with",
    "skip_serializing_if",
    "try_from",
    "with",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An ordinary path in code.
    Code,
    /// A path that is called.
    Call,
    /// The name of a macro that is invoked.
    Bang,
    /// A capitalized name in a pattern. It is a constant or variant if such a thing is in
    /// scope, and silently becomes a new variable if not.
    Pattern,
    /// Found in macro input, so it may not be a path at all.
    Macro,
    /// Inside a string of an attribute.
    Text,
    /// Inside a comment: rewritten when it moves, but it never needs an import.
    Comment,
}

#[derive(Debug, Clone)]
pub struct Mention {
    pub segs: Vec<String>,
    pub ranges: Vec<Range<usize>>,
    /// Written with a leading `::`.
    pub absolute: bool,
    pub kind: Kind,
}

impl Mention {
    pub fn start(&self) -> usize {
        self.ranges[0].start
    }
}

/// One imported name, with its full path.
#[derive(Debug, Clone)]
pub struct Leaf {
    pub segs: Vec<String>,
    pub absolute: bool,
    pub alias: Option<String>,
    pub glob: bool,
    /// Byte offset of the leaf's `USE_TREE`, which identifies it within the file.
    pub offset: usize,
}

impl Leaf {
    /// The name it introduces, or `None` for globs and `as _`.
    pub fn binding(&self) -> Option<&str> {
        if self.glob {
            return None;
        }
        match &self.alias {
            Some(alias) => (alias != "_").then_some(alias),
            None => self.segs.last().map(String::as_str),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UseStmt {
    pub node: ast::Use,
    /// Directly in the module, as opposed to inside a function body.
    pub module_level: bool,
    pub leaves: Vec<Leaf>,
}

#[derive(Debug, Default)]
pub struct Refs {
    pub mentions: Vec<Mention>,
    pub uses: Vec<UseStmt>,
    /// Arguments of `include_str!` and friends: the range inside the quotes, and the path.
    pub includes: Vec<(Range<usize>, String)>,
    /// `pub(in path)` visibilities.
    pub restricted: Vec<ast::Visibility>,
    /// Names bound locally in each item of the module: variables and generic parameters.
    locals: Vec<(Range<usize>, HashSet<String>)>,
}

impl Refs {
    /// Collects everything in `container`, leaving out the contents of nested modules.
    pub fn collect(container: &SyntaxNode) -> Refs {
        let mut refs = Refs::default();
        for child in container.children_with_tokens() {
            match child {
                NodeOrToken::Token(token) => refs.token(&token),
                NodeOrToken::Node(node) => {
                    refs.locals.push((node.text_range().into(), HashSet::new()));
                    refs.node(&node, true);
                }
            }
        }
        refs
    }

    /// Whether a mention is more likely a local variable than something from the module.
    pub fn is_local(&self, mention: &Mention) -> bool {
        let name = &mention.segs[0];
        if mention.kind == Kind::Pattern {
            return false;
        }
        if mention.segs.len() > 1 || matches!(mention.kind, Kind::Call | Kind::Bang) {
            // `T::new()` on a generic parameter is still local.
            return name.starts_with(char::is_uppercase) && self.binds_locally(mention, name);
        }
        self.binds_locally(mention, name)
    }

    fn binds_locally(&self, mention: &Mention, name: &str) -> bool {
        let at = mention.start();
        self.locals
            .iter()
            .any(|(range, names)| range.contains(&at) && names.contains(name))
    }

    fn walk(&mut self, node: &SyntaxNode) {
        for child in node.children_with_tokens() {
            match child {
                NodeOrToken::Token(token) => self.token(&token),
                NodeOrToken::Node(node) => self.node(&node, false),
            }
        }
    }

    fn node(&mut self, node: &SyntaxNode, module_level: bool) {
        match node.kind() {
            SyntaxKind::MODULE => {
                for part in node
                    .children()
                    .filter(|c| c.kind() != SyntaxKind::ITEM_LIST)
                {
                    self.node(&part, false);
                }
            }
            SyntaxKind::USE => {
                if let Some(stmt) = ast::Use::cast(node.clone()) {
                    let leaves = leaves(&stmt);
                    self.uses.push(UseStmt {
                        node: stmt,
                        module_level,
                        leaves,
                    });
                }
                for attr in node.children().filter(|c| c.kind() == SyntaxKind::ATTR) {
                    self.walk(&attr);
                }
            }
            SyntaxKind::VISIBILITY => {
                if let Some(vis) = ast::Visibility::cast(node.clone())
                    && matches!(vis.kind(), ast::VisibilityKind::In(_))
                {
                    self.restricted.push(vis);
                }
            }
            SyntaxKind::PATH => self.path(node),
            SyntaxKind::TOKEN_TREE => self.token_tree(node),
            SyntaxKind::IDENT_PAT | SyntaxKind::TYPE_PARAM | SyntaxKind::CONST_PARAM => {
                if let Some(name) = node.children().find_map(ast::Name::cast) {
                    let text = name.text().to_string();
                    let plain = node.kind() == SyntaxKind::IDENT_PAT
                        && node.children_with_tokens().count() == 1;
                    if plain && text.starts_with(char::is_uppercase) {
                        self.mentions.push(Mention {
                            segs: vec![text],
                            ranges: Vec::from([name.syntax().text_range().into()]),
                            absolute: false,
                            kind: Kind::Pattern,
                        });
                    } else if let Some((_, names)) = self.locals.last_mut() {
                        names.insert(text);
                    }
                }
                self.walk(node);
            }
            SyntaxKind::MACRO_CALL => {
                self.include_macro(node);
                self.walk(node);
            }
            _ => self.walk(node),
        }
    }

    fn token(&mut self, token: &SyntaxToken) {
        if is_comment(token.kind()) {
            let base = usize::from(token.text_range().start());
            for (segs, ranges) in paths_in(token.text()) {
                let ranges = ranges
                    .into_iter()
                    .map(|r| r.start + base..r.end + base)
                    .collect();
                self.mentions.push(Mention {
                    segs,
                    ranges,
                    absolute: false,
                    kind: Kind::Comment,
                });
            }
        }
    }

    fn path(&mut self, node: &SyntaxNode) {
        let mut segments = Vec::new();
        let mut current = ast::Path::cast(node.clone());
        let mut absolute = false;
        while let Some(path) = current {
            if let Some(segment) = path.segment() {
                absolute = path.qualifier().is_none() && segment.coloncolon_token().is_some();
                segments.push(segment);
            }
            current = path.qualifier();
        }
        segments.reverse();
        let mut segs = Vec::new();
        let mut ranges = Vec::new();
        for segment in &segments {
            let Some(name) = segment.name_ref() else {
                break;
            };
            segs.push(name.text().to_string());
            ranges.push(name.syntax().text_range().into());
        }
        // A lone `self` is a method receiver, and `Self` is a type of its own.
        let is_keyword = segs.len() == 1 && matches!(segs[0].as_str(), "self" | "super" | "crate");
        if !segs.is_empty() && !is_keyword && segs[0] != "Self" {
            let parent = node.parent();
            let is_call = parent.as_ref().is_some_and(|p| {
                p.kind() == SyntaxKind::PATH_EXPR
                    && p.parent().is_some_and(|c| {
                        c.kind() == SyntaxKind::CALL_EXPR && c.first_child().as_ref() == Some(p)
                    })
            });
            let is_macro = parent.is_some_and(|p| p.kind() == SyntaxKind::MACRO_CALL);
            let kind = match (is_macro, is_call) {
                (true, _) => Kind::Bang,
                (_, true) => Kind::Call,
                _ => Kind::Code,
            };
            self.mentions.push(Mention {
                segs,
                ranges,
                absolute,
                kind,
            });
        }
        // Generic arguments and `<T as Trait>` contain paths of their own.
        for segment in &segments {
            for child in segment.syntax().children() {
                if child.kind() != SyntaxKind::NAME_REF {
                    self.node(&child, false);
                }
            }
        }
    }

    fn token_tree(&mut self, node: &SyntaxNode) {
        let in_attr = node.ancestors().any(|a| a.kind() == SyntaxKind::ATTR);
        let all: Vec<SyntaxToken> = node
            .descendants_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .collect();
        for token in all
            .iter()
            .filter(|t| t.kind().is_trivia() || is_comment(t.kind()))
        {
            self.token(token);
        }
        let tokens: Vec<SyntaxToken> = all
            .into_iter()
            .filter(|t| !t.kind().is_trivia() && !is_comment(t.kind()))
            .collect();
        let kind = |i: usize| tokens.get(i).map(SyntaxToken::kind);
        // Macro input is not parsed, so `::` arrives as two separate colons.
        let double_colon = |i: usize| {
            kind(i) == Some(SyntaxKind::COLON2)
                || kind(i) == Some(SyntaxKind::COLON)
                    && kind(i + 1) == Some(SyntaxKind::COLON)
                    && tokens[i].text_range().end() == tokens[i + 1].text_range().start()
        };
        let colon_len = |i: usize| {
            if kind(i) == Some(SyntaxKind::COLON2) {
                1
            } else {
                2
            }
        };
        let mut i = 0;
        while i < tokens.len() {
            let token = &tokens[i];
            if token.kind() == SyntaxKind::STRING {
                let key = (i >= 2 && kind(i - 1) == Some(SyntaxKind::EQ))
                    .then(|| tokens[i - 2].text().to_owned());
                self.string(token, in_attr, key.as_deref());
            }
            if !is_path_token(token.kind()) {
                i += 1;
                continue;
            }
            let before = i.checked_sub(1).and_then(kind);
            let mut segs = vec![token.text().to_owned()];
            let mut ranges = vec![token.text_range().into()];
            let mut end = i + 1;
            while double_colon(end) {
                let next = end + colon_len(end);
                let Some(part) = tokens.get(next).filter(|t| is_path_token(t.kind())) else {
                    break;
                };
                segs.push(part.text().to_owned());
                ranges.push(part.text_range().into());
                end = next + 1;
            }
            let start = i;
            i = end;
            let is_range = start >= 2 && kind(start - 2) == Some(SyntaxKind::DOT);
            let is_field = before == Some(SyntaxKind::DOT) && !is_range;
            let is_metavar =
                before == Some(SyntaxKind::DOLLAR) && token.kind() != SyntaxKind::CRATE_KW;
            let after_colons = matches!(before, Some(SyntaxKind::COLON2))
                || start >= 2 && before == Some(SyntaxKind::COLON) && double_colon(start - 2);
            let colons = if before == Some(SyntaxKind::COLON2) {
                1
            } else {
                2
            };
            let continues = after_colons
                && start > colons
                && matches!(kind(start - colons - 1), Some(SyntaxKind::R_ANGLE));
            let is_label = segs.len() == 1 && kind(end) == Some(SyntaxKind::COLON);
            let is_bare_keyword = segs.len() == 1 && token.kind() != SyntaxKind::IDENT;
            if is_field || is_metavar || continues || is_label || is_bare_keyword {
                continue;
            }
            if kind(end) == Some(SyntaxKind::BANG)
                && is_include(segs.last())
                && let Some(literal) = tokens
                    .get(end + 2)
                    .filter(|t| t.kind() == SyntaxKind::STRING)
            {
                self.include(literal);
            }
            let kind = match kind(end) {
                Some(SyntaxKind::BANG) if kind(end + 1) != Some(SyntaxKind::EQ) => Kind::Bang,
                Some(SyntaxKind::L_PAREN) => Kind::Call,
                _ => Kind::Macro,
            };
            self.mentions.push(Mention {
                segs,
                ranges,
                absolute: after_colons,
                kind,
            });
        }
    }

    fn string(&mut self, token: &SyntaxToken, in_attr: bool, key: Option<&str>) {
        // `"text"`, `r"text"` or `r#"text"#`.
        let text = token.text();
        let (Some(open), Some(close)) = (text.find('"'), text.rfind('"')) else {
            return;
        };
        if open >= close || !text[..open].chars().all(|c| matches!(c, 'r' | '#')) {
            return;
        }
        let body = &text[open + 1..close];
        let base = usize::from(token.text_range().start()) + open + 1;
        if in_attr {
            let segs: Vec<String> = body.split("::").map(str::to_owned).collect();
            let known_key = key.is_some_and(|k| PATH_KEYS.contains(&k));
            if (segs.len() > 1 || known_key) && segs.iter().all(|s| is_ident(s)) {
                let mut at = base;
                let mut ranges = Vec::new();
                for seg in &segs {
                    ranges.push(at..at + seg.len());
                    at += seg.len() + 2;
                }
                self.mentions.push(Mention {
                    segs,
                    ranges,
                    absolute: false,
                    kind: Kind::Text,
                });
            }
            return;
        }
        // `format!("{LIMIT}")`: only constants can come from the module.
        let mut from = 0;
        while let Some(open) = body[from..].find('{') {
            let start = from + open + 1;
            if body[start..].starts_with('{') {
                from = start + 1;
                continue;
            }
            let len = body[start..]
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(body.len() - start);
            let name = &body[start..start + len];
            if name.starts_with(char::is_uppercase) && is_ident(name) {
                let range = base + start..base + start + len;
                self.mentions.push(Mention {
                    segs: vec![name.to_owned()],
                    ranges: Vec::from([range]),
                    absolute: false,
                    kind: Kind::Text,
                });
            }
            from = start + len;
        }
    }

    fn include_macro(&mut self, node: &SyntaxNode) {
        let Some(call) = ast::MacroCall::cast(node.clone()) else {
            return;
        };
        let name = call
            .path()
            .and_then(|p| p.segment())
            .and_then(|s| s.name_ref());
        if !is_include(name.map(|n| n.text().to_string()).as_ref()) {
            return;
        }
        let literal = call.token_tree().and_then(|tree| {
            tree.syntax()
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|t| t.kind() == SyntaxKind::STRING)
        });
        if let Some(literal) = literal {
            self.include(&literal);
        }
    }

    fn include(&mut self, literal: &SyntaxToken) {
        let Some(literal) = ast::String::cast(literal.clone()) else {
            return;
        };
        let text = literal.syntax().text();
        if let Some(body) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            let start = usize::from(literal.syntax().text_range().start()) + 1;
            self.includes
                .push((start..start + body.len(), body.to_owned()));
        }
    }
}

/// Every name a `use` item brings in, with nested groups flattened.
pub fn leaves(stmt: &ast::Use) -> Vec<Leaf> {
    fn visit(tree: &ast::UseTree, prefix: &[String], absolute: bool, out: &mut Vec<Leaf>) {
        let mut segs = prefix.to_vec();
        let mut absolute = absolute;
        if let Some(path) = tree.path() {
            let text = path.syntax().text().to_string();
            let text = text.trim();
            absolute |= prefix.is_empty() && text.starts_with("::");
            segs.extend(
                text.split("::")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
            );
        } else if prefix.is_empty() && tree.syntax().text().to_string().starts_with("::") {
            absolute = true;
        }
        if let Some(list) = tree.use_tree_list() {
            for child in list.use_trees() {
                visit(&child, &segs, absolute, out);
            }
            return;
        }
        // `a::{self}` names `a`.
        if !prefix.is_empty() && segs.len() == prefix.len() + 1 && segs.last().unwrap() == "self" {
            segs.pop();
        }
        let alias = tree.rename().map(|r| match r.name() {
            Some(name) => name.text().to_string(),
            None => "_".to_owned(),
        });
        out.push(Leaf {
            segs,
            absolute,
            alias,
            glob: tree.star_token().is_some(),
            offset: tree.syntax().text_range().start().into(),
        });
    }
    let mut out = Vec::new();
    if let Some(tree) = stmt.use_tree() {
        visit(&tree, &[], false, &mut out);
    }
    out
}

fn is_comment(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::COMMENT | SyntaxKind::INNER_DOC_COMMENT | SyntaxKind::OUTER_DOC_COMMENT
    )
}

fn is_path_token(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::IDENT | SyntaxKind::CRATE_KW | SyntaxKind::SELF_KW | SyntaxKind::SUPER_KW
    )
}

fn is_include(name: Option<&String>) -> bool {
    name.is_some_and(|n| matches!(n.as_str(), "include" | "include_str" | "include_bytes"))
}

pub fn is_ident(text: &str) -> bool {
    text.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Finds `a::b`-shaped text with at least two segments.
fn paths_in(text: &str) -> Vec<(Vec<String>, Vec<Range<usize>>)> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(skip) = text[at..].find(is_word) {
        let mut start = at + skip;
        let mut segs = Vec::new();
        let mut ranges = Vec::new();
        loop {
            let len = text[start..]
                .find(|c| !is_word(c))
                .unwrap_or(text.len() - start);
            segs.push(text[start..start + len].to_owned());
            ranges.push(start..start + len);
            at = start + len;
            let next = text[at..].strip_prefix("::");
            if !next.is_some_and(|n| n.starts_with(is_word)) {
                break;
            }
            start = at + 2;
        }
        if segs.len() > 1 && segs.iter().all(|s| is_ident(s)) {
            out.push((segs, ranges));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ra_ap_syntax::{Edition, SourceFile};

    fn mentions(code: &str) -> Vec<String> {
        let tree = SourceFile::parse(code, Edition::Edition2024).tree();
        let refs = Refs::collect(tree.syntax());
        refs.mentions.iter().map(|m| m.segs.join("::")).collect()
    }

    #[test]
    fn sees_paths_in_macros_but_not_fields_or_labels() {
        let found =
            mentions(r#"fn f() { m!(a::b, x.field, S { key: v }, $crate::q::r, 0..END); }"#);
        assert_eq!(found, ["m", "a::b", "x", "S", "v", "crate::q::r", "END"]);
    }

    #[test]
    fn ignores_receivers() {
        assert_eq!(
            mentions("fn f(&self) { self.x; Self::new(); self::g(); }"),
            ["self::g"]
        );
    }

    #[test]
    fn sees_paths_in_attributes() {
        let found =
            mentions(r#"#[serde(default = "make", rename = "other", with = "a::b")] struct S;"#);
        assert_eq!(
            found,
            ["serde", "default", "make", "rename", "with", "a::b"]
        );
    }

    #[test]
    fn sees_constants_in_format_strings() {
        assert_eq!(
            mentions(r#"fn f() { p!("{LIMIT:>3} {local} {{NO}}"); }"#),
            ["p", "LIMIT"]
        );
        let raw = "fn f() { p!(r#\"<a b=\"{NS}\">{{X}}\"#); }";
        assert_eq!(mentions(raw), ["p", "NS"]);
    }

    #[test]
    fn sees_paths_in_doc_comments() {
        assert_eq!(
            mentions("/// See [`crate::a::B`], not c.\nfn f() {}"),
            ["crate::a::B"]
        );
    }

    #[test]
    fn flattens_nested_use() {
        let tree = SourceFile::parse("use a::{b, c::{self, D as E}, f::*};", Edition::Edition2024);
        let stmt = tree
            .tree()
            .syntax()
            .children()
            .find_map(ast::Use::cast)
            .unwrap();
        let found: Vec<_> = leaves(&stmt)
            .iter()
            .map(|l| (l.segs.join("::"), l.binding().map(str::to_owned), l.glob))
            .collect();
        assert_eq!(
            found,
            [
                ("a::b".to_owned(), Some("b".to_owned()), false),
                ("a::c".to_owned(), Some("c".to_owned()), false),
                ("a::c::D".to_owned(), Some("E".to_owned()), false),
                ("a::f".to_owned(), None, true),
            ]
        );
    }
}
