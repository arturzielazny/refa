mod common;

use my_app::PublicPlaylist;
use my_app::facade::{Memory, Playlist};

#[test]
fn names() {
    let same: PublicPlaylist = Playlist::new("sample", 2);
    assert_eq!(same, common::sample());
    assert!(Memory::default().items.is_empty());
}
