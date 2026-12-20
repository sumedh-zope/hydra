//! The download region the user chose in the Steam client (Settings ›
//! Downloads › Download Region), so Hydra asks Steam for the same CDN
//! servers the Steam client gets.
//!
//! Steam lists content servers for a cell, a region id. The Steam client
//! asks with the region its settings name (`CellIDServerOverride` in
//! `config/config.vdf`; its `content_log.txt` shows "… via
//! ContentServerDirectoryService::BYieldingGetServersForSteamPipe (CellID
//! 143 …)"). Asked with cell 0, Steam picks by the connection, and on a test
//! line it put a different, slower set of caches first. Without the setting
//! (or without the Steam client) Hydra asks with 0 as before.

use std::path::Path;

use steamroom::types::key_value::{KeyValue, KvValue, parse_text_kv};

/// The Steam client's download region in `steam` (its folder, the one
/// holding `config`), when set: `CellIDServerOverride` anywhere in
/// `config/config.vdf`, case ignored.
pub fn download_region(steam: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(steam.join("config").join("config.vdf")).ok()?;
    region_in(&text)
}

/// [`download_region`] of a `config.vdf`'s text.
pub fn region_in(text: &str) -> Option<u32> {
    let tree = parse_text_kv(text).ok()?;
    find(&tree, "CellIDServerOverride")
}

fn find(kv: &KeyValue, key: &str) -> Option<u32> {
    let KvValue::Children(children) = &kv.value else {
        return None;
    };
    children.iter().find_map(|(name, child)| {
        if name.eq_ignore_ascii_case(key) {
            match &child.value {
                KvValue::String(s) => s.trim().parse().ok(),
                KvValue::Int32(n) => u32::try_from(*n).ok(),
                KvValue::UInt64(n) => u32::try_from(*n).ok(),
                _ => None,
            }
            // 0: Steam picks, like no setting
            .filter(|&cell| cell != 0)
        } else {
            find(child, key)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"AutoUpdateWindowEnabled\"\t\t\"0\"\n\t\t\t\t\"CellIDServerOverride\"\t\t\"143\"\n\t\t\t}\n\t\t}\n\t}\n}\n";

    #[test]
    fn the_region_is_read_from_deep_in_the_config() {
        assert_eq!(region_in(CONFIG), Some(143));
    }

    #[test]
    fn no_setting_or_zero_means_steam_picks() {
        assert_eq!(region_in("\"InstallConfigStore\"\n{\n}\n"), None);
        assert_eq!(region_in(&CONFIG.replace("143", "0")), None);
        assert_eq!(region_in("not a vdf {"), None);
    }
}
