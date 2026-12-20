//! Which of a game's DLC to install: the ones the account owns. The store
//! answers for most in a few calls ([`crate::store`]); a DLC it doesn't know
//! (delisted) is settled by asking for one of its depot keys, which Steam
//! refuses for a depot the account doesn't own.

use std::collections::{BTreeSet, HashMap, HashSet};

use steamroom::depot::DepotKey;

use crate::store::Ownership;
use crate::{Error, Result};

/// Steam's answers, over a signed-in session.
pub(crate) struct SessionProbe<'a> {
    pub session: &'a crate::session::Session,
    pub app: u32,
    pub language: &'a str,
}

impl Probe for SessionProbe<'_> {
    async fn store(&self, apps: &[u32]) -> Result<Ownership> {
        crate::store::ownership(self.session, apps, self.language).await
    }

    async fn depot_key(&self, depot: u32) -> Result<DepotKey> {
        self.session.depot_key(self.app, depot).await
    }
}

/// Where the answers come from: Steam in an install, a fake in the tests.
pub(crate) trait Probe {
    async fn store(&self, apps: &[u32]) -> Result<Ownership>;
    async fn depot_key(&self, depot: u32) -> Result<DepotKey>;
}

/// The owned DLC among the candidates.
#[derive(Debug, Default)]
pub struct Found {
    /// The DLC app ids the account owns.
    pub apps: HashSet<u32>,
    /// Depot keys already fetched while finding out (no need to ask again).
    pub keys: HashMap<u32, DepotKey>,
}

/// Finds which of `candidates` ((depot, DLC app id)) the account owns. With
/// `fallback`, a DLC the store doesn't know is checked by its first depot's
/// key; without, it counts as not owned. A failed store call falls back to
/// the depot keys for every DLC.
pub(crate) async fn find_owned(
    probe: &impl Probe,
    candidates: &[(u32, u32)],
    fallback: bool,
) -> Result<Found> {
    let apps: Vec<u32> = candidates
        .iter()
        .map(|(_, dlc)| *dlc)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if apps.is_empty() {
        return Ok(Found::default());
    }
    let store = match probe.store(&apps).await {
        Ok(store) => store,
        Err(error) => {
            log::warn!("[steam] the store's DLC ownership failed ({error}); asking per depot");
            Ownership {
                unknown: apps.iter().copied().collect(),
                ..Default::default()
            }
        }
    };
    let mut found = Found {
        apps: store.owned,
        keys: HashMap::new(),
    };
    if !fallback {
        return Ok(found);
    }
    let mut asked = HashSet::new();
    for &(depot, dlc) in candidates {
        if !store.unknown.contains(&dlc) || !asked.insert(dlc) {
            continue;
        }
        match probe.depot_key(depot).await {
            Ok(key) => {
                found.apps.insert(dlc);
                found.keys.insert(depot, key);
            }
            Err(Error::NotOwned { .. } | Error::Denied) => {}
            Err(error) => return Err(error),
        }
    }
    if !asked.is_empty() {
        log::info!(
            "[steam] {} DLC unknown to the store, checked by depot key",
            asked.len()
        );
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::runtime::block_on;

    #[derive(Default)]
    struct Fake {
        store: Option<Ownership>,
        owned_depots: HashSet<u32>,
        asked: RefCell<Vec<u32>>,
    }

    impl Probe for Fake {
        async fn store(&self, _apps: &[u32]) -> Result<Ownership> {
            self.store.clone().ok_or(Error::Denied)
        }

        async fn depot_key(&self, depot: u32) -> Result<DepotKey> {
            self.asked.borrow_mut().push(depot);
            if self.owned_depots.contains(&depot) {
                Ok(DepotKey([depot as u8; 32]))
            } else {
                Err(Error::NotOwned { depot })
            }
        }
    }

    fn set(apps: &[u32]) -> HashSet<u32> {
        apps.iter().copied().collect()
    }

    #[test]
    fn the_store_answers_and_only_its_unknowns_are_asked_per_depot() {
        let fake = Fake {
            store: Some(Ownership {
                owned: set(&[10]),
                not_owned: set(&[11]),
                unknown: set(&[12, 13]),
            }),
            owned_depots: set(&[120]),
            ..Default::default()
        };
        // two depots of DLC 12: only the first is asked
        let candidates = [(100, 10), (110, 11), (120, 12), (121, 12), (130, 13)];
        let found = block_on(find_owned(&fake, &candidates, true)).unwrap();
        assert_eq!(found.apps, set(&[10, 12]));
        assert_eq!(*fake.asked.borrow(), [120, 130]);
        assert!(found.keys.contains_key(&120));
    }

    #[test]
    fn without_the_fallback_the_store_alone_decides() {
        let fake = Fake {
            store: Some(Ownership {
                owned: set(&[10]),
                unknown: set(&[12]),
                ..Default::default()
            }),
            owned_depots: set(&[120]),
            ..Default::default()
        };
        let found = block_on(find_owned(&fake, &[(100, 10), (120, 12)], false)).unwrap();
        assert_eq!(found.apps, set(&[10]));
        assert!(fake.asked.borrow().is_empty());
    }

    #[test]
    fn a_failed_store_call_asks_every_dlc_per_depot() {
        let fake = Fake {
            owned_depots: set(&[110]),
            ..Default::default()
        };
        let found = block_on(find_owned(&fake, &[(100, 10), (110, 11)], true)).unwrap();
        assert_eq!(found.apps, set(&[11]));
        assert_eq!(*fake.asked.borrow(), [100, 110]);
    }

    #[test]
    fn no_dlc_asks_nothing() {
        let fake = Fake::default();
        let found = block_on(find_owned(&fake, &[], true)).unwrap();
        assert!(found.apps.is_empty());
        assert!(fake.asked.borrow().is_empty());
    }
}
