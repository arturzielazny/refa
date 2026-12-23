use super::shared;
use super::*;

#[derive(Default)]
pub struct Memory {
    pub items: Vec<crate::library::Playlist>,
}

pub fn size() -> u32 {
    limit() + shared::LIMIT
}
