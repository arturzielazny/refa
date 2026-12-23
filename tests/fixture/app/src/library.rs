//! Library.

use std::collections::HashMap;
use std::fmt;
use std::fmt::Write as _;

use helpers::text::Shout;

use crate::model::Seconds;

pub const FACTOR: u32 = 2;
const PREFIX: &str = "playlist ";
const HEADER: &str = include_str!("../data/header.txt");

// @note: keep this comment
/// One playlist, see [`crate::library::label`].
#[derive(Debug, Clone, PartialEq)]
pub struct Playlist {
    name: String,
    pub(super) tracks: u32,
    status: Status,
}

#[derive(Debug, Clone, PartialEq, Default)]
enum Status {
    #[default]
    Draft,
    Shared(Reason),
}

#[derive(Debug, Clone, PartialEq)]
struct Reason(String);

impl Playlist {
    pub fn new(name: &str, tracks: u32) -> Self {
        Self {
            name: name.to_owned(),
            tracks,
            status: Status::default(),
        }
    }

    pub fn total(&self) -> u32 {
        double!(self.tracks)
    }

    fn secret(&self) -> usize {
        self.name.len()
    }

    pub fn share(&mut self) {
        self.status = Status::Shared(Reason("asked".to_owned()));
    }
}

impl fmt::Display for Playlist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}{}", self.name)
    }
}

impl From<&Playlist> for Seconds {
    fn from(playlist: &Playlist) -> Seconds {
        Seconds(playlist.total())
    }
}

/// The label of an playlist.
pub fn label(playlist: &Playlist) -> String {
    let mut out = String::new();
    write!(out, "{playlist}").expect("writing to a string");
    out.shout()
}

pub fn index(playlists: &[Playlist]) -> HashMap<usize, &Playlist> {
    playlists.iter().map(|i| (i.secret(), i)).collect()
}

pub fn header() -> &'static str {
    HEADER.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label(&Playlist::new("x", 1)), "PLAYLIST X");
        assert_eq!(header(), "head");
    }

    #[test]
    fn indexes() {
        let all = [Playlist::new("abc", 1)];
        let by_len: HashMap<usize, &Playlist> = index(&all);
        assert_eq!(by_len[&3].status, Status::Draft);
    }
}
