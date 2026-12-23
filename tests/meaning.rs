//! Moves that could compile and still change what the code does. These must be handled or
//! refused; a clean compile is not enough.

#[allow(
    dead_code,
    reason = "each test binary uses its own part of the helpers"
)]
mod support;

use support::Repo;

/// A `match` on names: without the import, `LOW` would turn into a variable matching anything.
const GRADES: &str = "\
pub const LOW: u8 = 1;
pub const HIGH: u8 = 9;

#[derive(Clone, Copy)]
pub enum Size {
    Small,
    Big,
}

use Size::*;

pub fn grade(n: u8) -> &'static str {
    match n {
        LOW => \"low\",
        HIGH => \"high\",
        _ => \"other\",
    }
}

pub fn size(s: Size) -> u8 {
    match s {
        Small => 1,
        Big => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grades() {
        assert_eq!([grade(1), grade(9), grade(5)], [\"low\", \"high\", \"other\"]);
        assert_eq!([size(Small), size(Big)], [1, 2]);
    }
}
";

#[test]
fn constants_in_patterns_stay_constants() {
    for names in [
        "crate::grades::grade",
        "crate::grades::{LOW, HIGH}",
        "crate::grades::HIGH",
    ] {
        let repo = Repo::new();
        repo.add_module("grades", GRADES);
        repo.check_apply(&["move", names, "--to", "crate::fresh"]);
    }
}

#[test]
fn enum_variants_in_patterns_stay_variants() {
    for names in [
        "crate::grades::size",
        "crate::grades::Size",
        "crate::grades::{Size, size}",
    ] {
        let repo = Repo::new();
        repo.add_module("grades", GRADES);
        repo.check_apply(&["move", names, "--to", "crate::fresh"]);
    }
}

const PLAIN: &str = "\
pub fn parse(text: &str) -> Result<u8, std::num::ParseIntError> {
    text.parse()
}
";

const ALIASED: &str = "\
pub type Result<T, E = String> = std::result::Result<T, E>;

pub fn check(ok: bool) -> Result<u8> {
    if ok { Ok(1) } else { Err(\"no\".to_owned()) }
}
";

#[test]
fn refuses_to_land_where_a_name_means_something_else() {
    let repo = Repo::new();
    repo.add_module("plain", PLAIN);
    repo.add_module("aliased", ALIASED);
    let error = repo.check_refused(&["move", "crate::plain::parse", "--to", "crate::aliased"]);
    assert!(error.contains("`Result`"), "{error}");
}

#[test]
fn refuses_to_shadow_names_the_destination_uses() {
    let repo = Repo::new();
    repo.add_module("plain", PLAIN);
    repo.add_module("aliased", ALIASED);
    let error = repo.check_refused(&["move", "crate::aliased::Result", "--to", "crate::plain"]);
    assert!(error.contains("`Result`"), "{error}");
    let error = repo.check_refused(&["move", "crate::aliased::check", "--to", "crate::plain"]);
    assert!(error.contains("`Result`"), "{error}");
}

#[test]
fn serde_style_string_paths_are_followed() {
    let repo = Repo::new();
    // `doc(alias)` stands in for serde, which would need a registry; the paths must be kept.
    repo.add_module(
        "wire",
        "pub fn seven() -> u8 {\n    7\n}\n\n#[doc(alias = \"crate::wire::seven\")]\npub struct Frame(pub u8);\n",
    );
    repo.check_apply(&["move", "crate::wire::seven", "--to", "crate::fresh"]);
    assert!(
        repo.read("app/src/wire.rs")
            .contains("\"crate::fresh::seven\"")
    );
}

#[test]
fn conditional_modules_are_pointed_out() {
    let repo = Repo::new();
    repo.add_module("plain", PLAIN);
    let lib = repo.read("app/src/lib.rs");
    repo.write(
        "app/src/lib.rs",
        &lib.replace("pub mod plain;", "#[cfg(unix)]\npub mod plain;"),
    );
    let text = repo.check_apply(&["move", "crate::plain::parse", "--to", "crate::model"]);
    assert!(text.contains("#[cfg(unix)]"), "{text}");
}
