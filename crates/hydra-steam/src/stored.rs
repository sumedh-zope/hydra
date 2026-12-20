//! The signed-in Steam account as Hydra saves it: the account name and
//! SteamID in the clear, the refresh token sealed with the OS key store
//! (`hydra-safe-storage`, the same records as the Electron app's
//! `safeStorage`). Without a key store the token is stored as is, the way
//! Hydra's other secrets are.

use serde::{Deserialize, Serialize};

use crate::account::Account;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredAccount {
    pub account_name: String,
    /// The SteamID64 as a string: JSON readers lose u64 precision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_id: Option<String>,
    /// The refresh token, sealed when `encrypted`.
    pub token: String,
    pub encrypted: bool,
}

impl StoredAccount {
    /// The record to save; fails only when the key store is there but
    /// sealing fails (then nothing should be saved).
    pub fn seal(account: &Account) -> Result<Self, hydra_safe_storage::Error> {
        let (token, encrypted) = hydra_safe_storage::seal(&account.refresh_token)?;
        Ok(StoredAccount {
            account_name: account.account_name.clone(),
            steam_id: account.steam_id.map(|id| id.to_string()),
            token,
            encrypted,
        })
    }

    /// The account, or None when the token can't be opened (another user's
    /// or another machine's key) or the record is empty.
    pub fn open(&self) -> Option<Account> {
        if self.account_name.is_empty() || self.token.is_empty() {
            return None;
        }
        let refresh_token = hydra_safe_storage::open(&self.token, self.encrypted)?;
        Some(Account {
            account_name: self.account_name.clone(),
            steam_id: self.steam_id.as_deref().and_then(|id| id.parse().ok()),
            refresh_token,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            account_name: "gaben".into(),
            steam_id: Some(76561197960287930),
            refresh_token: "eyJ.refresh.token".into(),
        }
    }

    #[test]
    fn a_sealed_account_opens_again() {
        hydra_safe_storage::use_test_keys();
        let stored = StoredAccount::seal(&account()).unwrap();
        if stored.encrypted {
            assert!(!stored.token.contains("refresh"), "the token is sealed");
        }
        let opened = stored.open().unwrap();
        assert_eq!(opened.account_name, "gaben");
        assert_eq!(opened.steam_id, Some(76561197960287930));
        assert_eq!(opened.refresh_token, "eyJ.refresh.token");
    }

    #[test]
    fn the_record_round_trips_through_json_without_losing_the_steam_id() {
        hydra_safe_storage::use_test_keys();
        let stored = StoredAccount::seal(&account()).unwrap();
        let json = serde_json::to_string(&stored).unwrap();
        assert!(json.contains("\"steamId\":\"76561197960287930\""), "{json}");
        let back: StoredAccount = serde_json::from_str(&json).unwrap();
        assert_eq!(back, stored);
    }

    #[test]
    fn a_token_that_wont_open_is_no_account() {
        let stored = StoredAccount {
            account_name: "gaben".into(),
            steam_id: None,
            token: "bm90IGEgYmxvYg==".into(),
            encrypted: true,
        };
        hydra_safe_storage::use_test_keys();
        assert!(stored.open().is_none());
        assert!(StoredAccount::default().open().is_none());
    }
}
