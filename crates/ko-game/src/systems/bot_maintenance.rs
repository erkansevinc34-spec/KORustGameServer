//! Bot-only conveniences for whitelisted hybrid bot characters.
//!
//! A character name listed in `HYBRID_BOT_NAMES` (comma separated, case
//! insensitive) may cast potion-type skills without owning the consumable
//! item. Everything else keeps the normal player rules — an empty/unset env
//! variable makes `is_bot` return `false` for every name.

use std::sync::OnceLock;

static BOT_NAMES: OnceLock<Vec<String>> = OnceLock::new();

fn names() -> &'static Vec<String> {
    BOT_NAMES.get_or_init(|| {
        std::env::var("HYBRID_BOT_NAMES")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// `true` only for whitelisted bot character names.
pub fn is_bot(name: &str) -> bool {
    let list = names();
    !list.is_empty() && list.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// Session-level helper used from packet handlers.
pub fn is_bot_session(world: &crate::world::WorldState, sid: crate::zone::SessionId) -> bool {
    world
        .get_character_info(sid)
        .map(|c| is_bot(&c.name))
        .unwrap_or(false)
}
