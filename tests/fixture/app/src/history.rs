use crate::library::{self, Playlist};

pub(crate) fn record(playlist: &Playlist) -> String {
    let label = library::label(playlist);
    format!("{label}:{}", playlist.tracks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records() {
        assert_eq!(record(&Playlist::new("a", 1)), "PLAYLIST A:1");
    }
}
