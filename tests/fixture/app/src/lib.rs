//! The fixture application.

#[macro_use]
mod macros;

pub mod facade;
mod history;
pub mod library;
pub mod model;
pub mod store;

pub use library::Playlist as PublicPlaylist;

pub fn run() -> u32 {
    let playlist = library::Playlist::new("run", 3);
    history::record(&playlist);
    playlist.total() + store::memory::size()
}
