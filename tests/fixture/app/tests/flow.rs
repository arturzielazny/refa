mod common;

use my_app::library;
use my_app::store::memory;

#[test]
fn flow() {
    let playlist = common::sample();
    assert_eq!(library::label(&playlist), "PLAYLIST SAMPLE");
    assert_eq!(my_app::facade::header(), "head");
    assert_eq!(memory::size(), 14);
}
