//! Which of a game's DLC the signed-in account owns, from Steam's store
//! service (`StoreBrowse.GetItems` with the user's filters applied): a few
//! calls whatever the DLC count, over the session's own connection.
//!
//! steamroom doesn't build the StoreBrowse messages, so the few fields used
//! here are declared below (field numbers from
//! `steammessages_storebrowse.steamclient.proto`).
//!
//! The store doesn't know every DLC (a delisted one may not come back): those
//! are left `unknown`, and the install asks for one of their depot keys
//! instead ([`crate::install`]).

use std::collections::HashSet;

use prost::Message;

use crate::Result;
use crate::session::Session;

const GET_ITEMS: &str = "StoreBrowse.GetItems#1";
/// App ids per call.
const BATCH: usize = 200;
/// `StoreItem.success` for an item the store found (`k_EResultOK`).
const FOUND: u32 = 1;

#[derive(Clone, PartialEq, Message)]
struct StoreItemId {
    #[prost(uint32, optional, tag = "1")]
    appid: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
struct StoreBrowseContext {
    #[prost(string, optional, tag = "1")]
    language: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct StoreBrowseItemDataRequest {
    #[prost(bool, optional, tag = "16")]
    apply_user_filters: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
struct GetItemsRequest {
    #[prost(message, repeated, tag = "1")]
    ids: Vec<StoreItemId>,
    #[prost(message, optional, tag = "2")]
    context: Option<StoreBrowseContext>,
    #[prost(message, optional, tag = "3")]
    data_request: Option<StoreBrowseItemDataRequest>,
}

#[derive(Clone, PartialEq, Message)]
struct StoreBrowseFilterFailure {
    #[prost(bool, optional, tag = "5")]
    already_owned: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
struct StoreItem {
    #[prost(uint32, optional, tag = "2")]
    id: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    success: Option<u32>,
    #[prost(uint32, optional, tag = "9")]
    appid: Option<u32>,
    #[prost(message, optional, tag = "70")]
    user_filter_failure: Option<StoreBrowseFilterFailure>,
}

#[derive(Clone, PartialEq, Message)]
struct GetItemsResponse {
    #[prost(message, repeated, tag = "1")]
    store_items: Vec<StoreItem>,
}

/// What the store said about each DLC asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ownership {
    pub owned: HashSet<u32>,
    pub not_owned: HashSet<u32>,
    /// Not in the store's answer (delisted, or unknown to it).
    pub unknown: HashSet<u32>,
}

fn request_body(apps: &[u32], language: &str) -> Vec<u8> {
    GetItemsRequest {
        ids: apps
            .iter()
            .map(|app| StoreItemId { appid: Some(*app) })
            .collect(),
        context: Some(StoreBrowseContext {
            language: Some(language.to_string()),
        }),
        data_request: Some(StoreBrowseItemDataRequest {
            apply_user_filters: Some(true),
        }),
    }
    .encode_to_vec()
}

/// Sorts `apps` by the store's answer; an app it didn't answer for is
/// unknown.
fn read_answer(apps: &[u32], body: &[u8], into: &mut Ownership) -> Result<()> {
    let response = GetItemsResponse::decode(body)
        .map_err(|e| crate::Error::Steam(format!("StoreBrowse.GetItems: {e}")))?;
    let mut answered = HashSet::new();
    for item in response.store_items {
        let Some(app) = item.appid.or(item.id) else {
            continue;
        };
        if item.success != Some(FOUND) || !apps.contains(&app) {
            continue;
        }
        answered.insert(app);
        let owned = item
            .user_filter_failure
            .and_then(|f| f.already_owned)
            .unwrap_or(false);
        if owned {
            into.owned.insert(app);
        } else {
            into.not_owned.insert(app);
        }
    }
    into.unknown
        .extend(apps.iter().filter(|app| !answered.contains(app)));
    Ok(())
}

/// Asks the store which of `apps` the session's account owns.
pub async fn ownership(session: &Session, apps: &[u32], language: &str) -> Result<Ownership> {
    let mut ownership = Ownership::default();
    for batch in apps.chunks(BATCH) {
        let reply = session
            .call_service(GET_ITEMS, &request_body(batch, language))
            .await?;
        read_answer(batch, &reply, &mut ownership)?;
    }
    log::info!(
        "[steam] store: {} of {} DLC owned, {} unknown to it",
        ownership.owned.len(),
        apps.len(),
        ownership.unknown.len()
    );
    Ok(ownership)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(app: u32, success: u32, owned: Option<bool>) -> StoreItem {
        StoreItem {
            id: Some(app),
            success: Some(success),
            appid: Some(app),
            user_filter_failure: owned.map(|owned| StoreBrowseFilterFailure {
                already_owned: Some(owned),
            }),
        }
    }

    #[test]
    fn the_answer_sorts_owned_not_owned_and_unknown() {
        let body = GetItemsResponse {
            store_items: vec![
                item(10, FOUND, Some(true)),
                item(11, FOUND, None),
                item(12, FOUND, Some(false)),
                // not found: delisted
                item(13, 42, None),
                // not asked for
                item(99, FOUND, Some(true)),
            ],
        }
        .encode_to_vec();
        let mut ownership = Ownership::default();
        read_answer(&[10, 11, 12, 13, 14], &body, &mut ownership).unwrap();
        assert_eq!(ownership.owned, HashSet::from([10]));
        assert_eq!(ownership.not_owned, HashSet::from([11, 12]));
        assert_eq!(ownership.unknown, HashSet::from([13, 14]));
    }

    #[test]
    fn the_request_asks_for_the_users_filters() {
        let body = request_body(&[10, 11], "english");
        let request = GetItemsRequest::decode(&*body).unwrap();
        assert_eq!(request.ids.len(), 2);
        assert_eq!(
            request.data_request.and_then(|d| d.apply_user_filters),
            Some(true)
        );
    }
}
