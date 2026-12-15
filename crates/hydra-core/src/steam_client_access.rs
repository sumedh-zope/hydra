//! The Steam sync's access through Hydra's own Steam sign-in, with the
//! browser profile as the fallback.
//!
//! When the account signed in on this device (hydra-steam) is the one linked
//! to Hydra, the store reads (owned games, family sharing, last played
//! times, achievement schemas) go over its Steam connection as client
//! service calls: no hidden store page, no Web API token. Otherwise, and
//! whenever such a call fails for any reason but a cancel or Steam's own
//! answer (denied, rate limited), the run goes on through the browser as
//! before. The Community pages (unlock times) always take the browser's
//! cookies.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::steam_store_rpc::StoreRequest;
use crate::steam_sync::{SteamError, SteamStoreSession};
use crate::steam_sync_run::{CommunityPage, CommunitySession, SteamAccess};

/// Client service calls on a Steam connection signed in to one account.
pub trait ServiceCalls: Sync {
    /// The signed-in account's SteamID64.
    fn steam_id64(&self) -> String;
    /// One service method call: the reply's protobuf body. Steam's own
    /// refusals come back as [`SteamError::Http`] (403, 429).
    fn call(&self, method: &str, body: &[u8]) -> Result<Vec<u8>, SteamError>;
}

pub struct ClientFirst<'a> {
    browser: &'a dyn SteamAccess,
    client: Option<&'a dyn ServiceCalls>,
    log: &'a (dyn Fn(&str) + Sync),
    /// The run holds the client's store session (no cookies).
    handed_client: AtomicBool,
    /// The client serves this run's store reads.
    using_client: AtomicBool,
    /// The browser's store session, once the run needed it.
    browser_session: Mutex<Option<Arc<SteamStoreSession>>>,
    linked: Mutex<String>,
}

impl<'a> ClientFirst<'a> {
    pub fn new(
        browser: &'a dyn SteamAccess,
        client: Option<&'a dyn ServiceCalls>,
        log: &'a (dyn Fn(&str) + Sync),
    ) -> Self {
        ClientFirst {
            browser,
            client,
            log,
            handed_client: AtomicBool::new(false),
            using_client: AtomicBool::new(false),
            browser_session: Mutex::new(None),
            linked: Mutex::new(String::new()),
        }
    }

    fn browser_session(&self) -> Result<Arc<SteamStoreSession>, SteamError> {
        let mut cached = self
            .browser_session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(session) = cached.as_ref() {
            return Ok(session.clone());
        }
        let session = Arc::new(self.browser.store_session()?);
        let linked = self
            .linked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !linked.is_empty() && session.steam_id64 != linked {
            (self.log)(&format!(
                "Steam Store session does not match linked SteamID64 {} {linked}",
                session.steam_id64
            ));
            return Err(SteamError::AccountMismatch);
        }
        *cached = Some(session.clone());
        Ok(session)
    }

    /// A store read the client couldn't do, through the browser.
    fn through_browser(&self, request: &StoreRequest) -> Result<Value, SteamError> {
        let session = self.browser_session()?;
        self.browser.web_api_get(&session, request)
    }
}

/// Errors the browser wouldn't fix: they end the call as they are.
fn is_final(error: &SteamError) -> bool {
    matches!(
        error,
        SteamError::Aborted | SteamError::RateLimited | SteamError::Http { .. }
    )
}

impl SteamAccess for ClientFirst<'_> {
    fn store_session(&self) -> Result<SteamStoreSession, SteamError> {
        self.browser.store_session()
    }

    fn store_session_for(&self, linked: &str) -> Result<SteamStoreSession, SteamError> {
        *self.linked.lock().unwrap_or_else(|e| e.into_inner()) = linked.to_string();
        if let Some(client) = self.client {
            let signed_in = client.steam_id64();
            if !linked.is_empty() && signed_in == linked {
                (self.log)("Steam store reads go through Hydra's Steam sign-in");
                self.handed_client.store(true, Ordering::SeqCst);
                self.using_client.store(true, Ordering::SeqCst);
                return Ok(SteamStoreSession {
                    steam_id64: signed_in,
                    cookie_header: String::new(),
                    use_store_page: AtomicBool::new(false),
                });
            }
            (self.log)(&format!(
                "Hydra's Steam sign-in is another account ({signed_in}); using the browser"
            ));
        }
        self.browser.store_session_for(linked)
    }

    fn community_session(&self) -> Result<CommunitySession, SteamError> {
        self.browser.community_session()
    }

    fn web_api_get(
        &self,
        session: &SteamStoreSession,
        request: &StoreRequest,
    ) -> Result<Value, SteamError> {
        let client = self
            .client
            .filter(|_| self.using_client.load(Ordering::SeqCst));
        let Some(client) = client else {
            // after a fallback the run still holds the client's session
            if self.handed_client.load(Ordering::SeqCst) {
                return self.through_browser(request);
            }
            return self.browser.web_api_get(session, request);
        };
        let method = request.service_method();
        match client.call(&method, request.body()) {
            Ok(bytes) => request.decode(&bytes),
            Err(error) if is_final(&error) => Err(error),
            Err(error) => {
                (self.log)(&format!(
                    "Steam {method} through Hydra's sign-in failed ({error}); using the browser"
                ));
                // the rest of the run goes through the browser
                self.using_client.store(false, Ordering::SeqCst);
                self.through_browser(request)
            }
        }
    }

    fn community_get(
        &self,
        url: &str,
        session: &CommunitySession,
    ) -> Result<CommunityPage, SteamError> {
        self.browser.community_get(url, session)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::steam_store_rpc as rpc;
    use crate::steam_sync::CommunityLogin;

    #[derive(Default)]
    struct Browser {
        steam_id: String,
        store_sessions: AtomicUsize,
        reads: AtomicUsize,
    }

    impl SteamAccess for Browser {
        fn store_session(&self) -> Result<SteamStoreSession, SteamError> {
            self.store_sessions.fetch_add(1, Ordering::SeqCst);
            Ok(SteamStoreSession {
                steam_id64: self.steam_id.clone(),
                cookie_header: "steamLoginSecure=x".into(),
                use_store_page: AtomicBool::new(false),
            })
        }
        fn community_session(&self) -> Result<CommunitySession, SteamError> {
            Ok(CommunitySession {
                login: CommunityLogin::LoggedOut,
                cookie_header: String::new(),
                time_zone_offset_seconds: 0,
            })
        }
        fn web_api_get(
            &self,
            session: &SteamStoreSession,
            _: &StoreRequest,
        ) -> Result<Value, SteamError> {
            assert!(!session.cookie_header.is_empty(), "a browser session");
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({"from": "browser"}))
        }
        fn community_get(
            &self,
            _: &str,
            _: &CommunitySession,
        ) -> Result<CommunityPage, SteamError> {
            unreachable!()
        }
    }

    struct Client {
        steam_id: String,
        reply: fn() -> Result<Vec<u8>, SteamError>,
        methods: Mutex<Vec<String>>,
    }

    impl ServiceCalls for Client {
        fn steam_id64(&self) -> String {
            self.steam_id.clone()
        }
        fn call(&self, method: &str, _: &[u8]) -> Result<Vec<u8>, SteamError> {
            self.methods.lock().unwrap().push(method.to_string());
            (self.reply)()
        }
    }

    const LINKED: &str = "76561197960287930";

    fn client(reply: fn() -> Result<Vec<u8>, SteamError>) -> Client {
        Client {
            steam_id: LINKED.into(),
            reply,
            methods: Mutex::new(Vec::new()),
        }
    }

    fn browser() -> Browser {
        Browser {
            steam_id: LINKED.into(),
            ..Default::default()
        }
    }

    fn quiet(_: &str) {}

    #[test]
    fn the_linked_account_reads_through_the_client_without_the_browser() {
        let browser = browser();
        let client = client(|| Ok(Vec::new()));
        let access = ClientFirst::new(&browser, Some(&client), &quiet);
        let session = access.store_session_for(LINKED).unwrap();
        assert_eq!(session.steam_id64, LINKED);
        // an empty reply decodes to the empty message
        let reply = access
            .web_api_get(&session, &rpc::last_played_request())
            .unwrap();
        assert!(reply.is_object());
        assert_eq!(
            *client.methods.lock().unwrap(),
            vec!["Player.ClientGetLastPlayedTimes#1"]
        );
        assert_eq!(browser.store_sessions.load(Ordering::SeqCst), 0);
        assert_eq!(browser.reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn another_account_uses_the_browser() {
        let browser = browser();
        let mut client = client(|| Ok(Vec::new()));
        client.steam_id = "76561198000000000".into();
        let access = ClientFirst::new(&browser, Some(&client), &quiet);
        let session = access.store_session_for(LINKED).unwrap();
        assert_eq!(session.cookie_header, "steamLoginSecure=x");
        let reply = access
            .web_api_get(&session, &rpc::last_played_request())
            .unwrap();
        assert_eq!(reply["from"], "browser");
        assert!(client.methods.lock().unwrap().is_empty());
    }

    #[test]
    fn without_a_sign_in_nothing_changes() {
        let browser = browser();
        let access = ClientFirst::new(&browser, None, &quiet);
        let session = access.store_session_for(LINKED).unwrap();
        let reply = access
            .web_api_get(&session, &rpc::last_played_request())
            .unwrap();
        assert_eq!(reply["from"], "browser");
    }

    #[test]
    fn a_failed_call_falls_back_to_the_browser_for_the_rest_of_the_run() {
        let browser = browser();
        let client = client(|| Err(SteamError::Other("connection lost".into())));
        let access = ClientFirst::new(&browser, Some(&client), &quiet);
        let session = access.store_session_for(LINKED).unwrap();
        for _ in 0..3 {
            let reply = access
                .web_api_get(&session, &rpc::last_played_request())
                .unwrap();
            assert_eq!(reply["from"], "browser");
        }
        assert_eq!(client.methods.lock().unwrap().len(), 1, "tried once");
        assert_eq!(browser.store_sessions.load(Ordering::SeqCst), 1, "cached");
        assert_eq!(browser.reads.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn steams_own_refusals_are_not_retried_in_the_browser() {
        let browser = browser();
        let client = client(|| {
            Err(SteamError::Http {
                status: 429,
                body: Value::Null,
                retry_after_seconds: None,
            })
        });
        let access = ClientFirst::new(&browser, Some(&client), &quiet);
        let session = access.store_session_for(LINKED).unwrap();
        let error = access
            .web_api_get(&session, &rpc::last_played_request())
            .unwrap_err();
        assert!(matches!(error, SteamError::Http { status: 429, .. }));
        assert_eq!(browser.reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_fallback_browser_session_of_another_account_is_refused() {
        let mut browser = browser();
        browser.steam_id = "76561198000000000".into();
        let client = client(|| Err(SteamError::SessionRequired));
        let access = ClientFirst::new(&browser, Some(&client), &quiet);
        let session = access.store_session_for(LINKED).unwrap();
        let error = access
            .web_api_get(&session, &rpc::last_played_request())
            .unwrap_err();
        assert!(matches!(error, SteamError::AccountMismatch));
    }
}
