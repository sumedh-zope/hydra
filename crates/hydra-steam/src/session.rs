//! A signed-in Steam connection, opened from a saved refresh token for one
//! operation (an install's setup, a library read) and dropped after it.
//!
//! Short sessions keep this simple: steamroom sends no heartbeats on its
//! own, and signing in again with a refresh token takes about a second.
//! Requests on one session take turns (see the crate docs).

use steamroom::apps::{AccessToken, UnlockedBranch};
use steamroom::cdn::server::CdnServer;
use steamroom::client::{LoggedIn, SteamClient};
use steamroom::depot::{AppId, CellId, DepotId, DepotKey, ManifestId};
use steamroom::types::key_value::{self, KeyValue};
use steamroom_client::login::LoginBuilder;

use crate::account::DEVICE_NAME;
use crate::{Error, Result};

pub struct Session {
    client: SteamClient<LoggedIn>,
    turn: tokio::sync::Mutex<()>,
}

/// How many CDN servers to ask Steam for.
const MAX_CDN_SERVERS: u32 = 30;

/// A CDN auth token for one server, when the depot needs one.
pub type CdnAuthToken = Option<String>;

impl Session {
    /// Signs in with a refresh token. [`Error::SignInExpired`] means the
    /// token is no good any more and the user signs in again.
    pub async fn open(account_name: &str, refresh_token: &str) -> Result<Self> {
        let client = LoginBuilder::new()
            .device_name(DEVICE_NAME)
            .with_refresh_token(account_name, refresh_token)
            .login()
            .await?;
        Ok(Session {
            client,
            turn: tokio::sync::Mutex::new(()),
        })
    }

    /// The country Steam placed the connection in at sign-in.
    pub fn country(&self) -> Option<&str> {
        self.client.ip_country_code()
    }

    /// The app's product info as a KeyValue tree (its `appinfo` root).
    pub async fn app_info(&self, app: u32) -> Result<KeyValue> {
        Ok(self.app_info_with_token(app).await?.1)
    }

    /// [`Session::app_info`] and the access token it was read with (a
    /// locked branch's depots are asked for with it).
    pub async fn app_info_with_token(&self, app: u32) -> Result<(AccessToken, KeyValue)> {
        let _turn = self.turn.lock().await;
        let app_id = AppId(app);
        let token = self
            .client
            .pics_get_access_tokens(&[app_id])
            .await?
            .into_iter()
            .find(|token| token.app_id == app_id)
            // apps without an access token are read with token 0
            .unwrap_or(AccessToken { app_id, token: 0 });
        let info = self
            .client
            .pics_get_product_info(std::slice::from_ref(&token))
            .await?
            .into_iter()
            .next()
            .ok_or(Error::NoAppInfo { app })?;
        let data = info.kv_data.ok_or(Error::NoAppInfo { app })?;
        let tree = parse_product_info(&data).ok_or(Error::NoAppInfo { app })?;
        Ok((token, tree))
    }

    /// The branches a branch password unlocks (none: a wrong password).
    pub async fn check_branch_password(
        &self,
        app: u32,
        password: &str,
    ) -> Result<Vec<UnlockedBranch>> {
        let _turn = self.turn.lock().await;
        Ok(self
            .client
            .check_app_beta_password(AppId(app), password)
            .await?)
    }

    /// The depot section of an unlocked branch.
    pub async fn private_depots(
        &self,
        token: &AccessToken,
        branch: &UnlockedBranch,
    ) -> Result<KeyValue> {
        let _turn = self.turn.lock().await;
        Ok(self.client.private_depots(token, branch).await?)
    }

    /// The depot's decryption key. [`Error::NotOwned`] when the account
    /// doesn't own it.
    pub async fn depot_key(&self, app: u32, depot: u32) -> Result<DepotKey> {
        let _turn = self.turn.lock().await;
        Ok(self
            .client
            .get_depot_decryption_key(DepotId(depot), AppId(app))
            .await?)
    }

    /// Adds the app's free license to the account (a free-to-play game, a
    /// demo, a free-to-keep promotion). [`Error::NotFree`] when Steam grants
    /// nothing for it.
    pub async fn request_free_license(&self, app: u32) -> Result<()> {
        let _turn = self.turn.lock().await;
        let granted = self.client.request_free_license(&[AppId(app)]).await?;
        log::info!(
            "[steam] free license for app {app}: packages {:?}, apps {:?}",
            granted
                .granted_packages
                .iter()
                .map(|p| p.0)
                .collect::<Vec<_>>(),
            granted.granted_apps.iter().map(|a| a.0).collect::<Vec<_>>()
        );
        if granted_any(&granted, app) {
            Ok(())
        } else {
            Err(Error::NotFree { app })
        }
    }

    /// The code the CDN wants for this manifest (0 when it wants none).
    pub async fn manifest_request_code(
        &self,
        app: u32,
        depot: u32,
        manifest: u64,
        branch: &str,
    ) -> Result<u64> {
        let _turn = self.turn.lock().await;
        let code = self
            .client
            .get_manifest_request_code(
                AppId(app),
                DepotId(depot),
                ManifestId(manifest),
                Some(branch),
                None,
            )
            .await?;
        Ok(code.unwrap_or(0))
    }

    /// A client service method call ("Player.GetOwnedGames#1"): the reply's
    /// protobuf body. Steam refusing is [`Error::Denied`] or
    /// [`Error::RateLimited`].
    pub async fn call_service(&self, method: &str, body: &[u8]) -> Result<Vec<u8>> {
        let _turn = self.turn.lock().await;
        let reply = self.client.call_service_method(method, body).await?;
        Ok(reply.body.to_vec())
    }

    /// Tells Steam the connection is alive (it closes a silent one). Sent
    /// between other requests' turns: it has no answer to wait for.
    pub async fn heartbeat(&self) -> Result<()> {
        Ok(self.client.send_heartbeat().await?)
    }

    /// Download servers for download region `cell` (0: Steam picks by the
    /// connection, [`crate::region`]).
    pub async fn cdn_servers(&self, cell: u32) -> Result<Vec<CdnServer>> {
        let _turn = self.turn.lock().await;
        let servers = self
            .client
            .get_cdn_servers(CellId(cell), Some(MAX_CDN_SERVERS))
            .await?;
        if servers.is_empty() {
            return Err(Error::NoCdnServers);
        }
        Ok(servers)
    }

    /// The CDN servers for `app`, the ones that can't serve it left out and
    /// the rest in Steam's order of preference (`cdn_select::rank`). When
    /// Steam's details on them don't come, the list as it is.
    /// Each server comes with its priority class.
    pub async fn cdn_servers_for(&self, app: u32, cell: u32) -> Result<Vec<(CdnServer, u32)>> {
        let servers = self.cdn_servers(cell).await?;
        let infos = match self.cdn_server_infos(cell).await {
            Ok(infos) => infos,
            Err(error) => {
                log::warn!("[steam] no CDN server details ({error}); using the list as is");
                Vec::new()
            }
        };
        let ranked = crate::cdn_select::rank(servers, |s| s.host.as_str(), &infos, app);
        log::info!(
            "[steam] CDN servers for {app} (region {cell}): {}",
            ranked
                .iter()
                .map(|(s, class)| {
                    let kind = infos
                        .iter()
                        .find(|i| i.host == s.host)
                        .map_or("?", |i| i.kind.as_str());
                    format!("{} ({kind} {class})", s.host)
                })
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(ranked)
    }

    /// What Steam's server list says about each server (its kind, priority,
    /// load, the apps it serves), which steamroom's list leaves out.
    async fn cdn_server_infos(&self, cell: u32) -> Result<Vec<crate::cdn_select::ServerInfo>> {
        use prost::Message;
        use steamroom::generated::{
            CContentServerDirectoryGetServersForSteamPipeRequest as Request,
            CContentServerDirectoryGetServersForSteamPipeResponse as Response,
        };
        let _turn = self.turn.lock().await;
        let request = Request {
            cell_id: Some(cell),
            max_servers: Some(MAX_CDN_SERVERS),
            ..Default::default()
        };
        let reply = self
            .client
            .call_service_method(
                "ContentServerDirectory.GetServersForSteamPipe#1",
                &request.encode_to_vec(),
            )
            .await?;
        let reply: Response = reply.decode().map_err(|e| Error::Steam(e.to_string()))?;
        Ok(reply
            .servers
            .into_iter()
            .filter_map(|s| {
                let host = s.host?;
                // "host:port", as steamroom splits it
                let host = host
                    .rsplit_once(':')
                    .map_or(host.as_str(), |(h, _)| h)
                    .to_string();
                Some(crate::cdn_select::ServerInfo {
                    host,
                    kind: s.r#type.unwrap_or_default(),
                    priority_class: s.priority_class.unwrap_or(u32::MAX),
                    weighted_load: s.weighted_load.unwrap_or(f32::MAX),
                    allowed_app_ids: s.allowed_app_ids,
                    steam_china_only: s.steam_china_only.unwrap_or(false),
                    use_as_proxy: s.use_as_proxy.unwrap_or(false),
                })
            })
            .collect())
    }

    /// The CDN auth token for a depot on `host`. Most depots need none;
    /// Steam answers those with an error, read here as None.
    pub async fn cdn_auth_token(&self, app: u32, depot: u32, host: &str) -> CdnAuthToken {
        let _turn = self.turn.lock().await;
        match self
            .client
            .get_cdn_auth_token(AppId(app), DepotId(depot), host)
            .await
        {
            Ok(token) => token.token,
            Err(error) => {
                log::debug!("[steam] no CDN auth token for depot {depot}: {error}");
                None
            }
        }
    }
}

/// A session for blocking callers (worker threads), opened once and used
/// for several calls; each call waits its turn.
pub struct BlockingSession {
    session: Session,
    steam_id: Option<u64>,
}

impl BlockingSession {
    pub fn open(account: &crate::account::Account) -> Result<Self> {
        let session =
            crate::runtime::block_on(Session::open(&account.account_name, &account.refresh_token))?;
        Ok(BlockingSession {
            session,
            steam_id: account.steam_id,
        })
    }

    pub fn steam_id(&self) -> Option<u64> {
        self.steam_id
    }

    pub fn call_service(&self, method: &str, body: &[u8]) -> Result<Vec<u8>> {
        crate::runtime::block_on(self.session.call_service(method, body))
    }

    /// What Steam has for the game installed in `library` (see
    /// [`crate::update::check`]).
    pub fn check_update(
        &self,
        library: &std::path::Path,
        app_id: u32,
        branch: &str,
    ) -> Result<crate::update::Latest> {
        crate::runtime::block_on(crate::update::check(&self.session, library, app_id, branch))
    }

    /// Adds the app's free license (see [`Session::request_free_license`]).
    pub fn request_free_license(&self, app_id: u32) -> Result<()> {
        crate::runtime::block_on(self.session.request_free_license(app_id))
    }

    /// Whether the app is free to add and already owned (see
    /// [`crate::store::free_status`]).
    pub fn free_status(&self, app_id: u32) -> Result<crate::store::FreeStatus> {
        crate::runtime::block_on(crate::store::free_status(&self.session, app_id, "english"))
    }

    /// The game's branches to offer (see [`crate::branches::offered`]).
    pub fn branches(
        &self,
        app_id: u32,
        state_dir: &std::path::Path,
    ) -> Result<Vec<crate::branches::BranchInfo>> {
        let info = crate::runtime::block_on(self.session.app_info(app_id))?;
        let details = crate::app_info::AppDetails::parse(app_id, &info);
        Ok(crate::branches::offered(&details, state_dir))
    }

    /// Tries a branch password (see [`crate::branches`]): the branches it
    /// unlocked, their keys saved in `state_dir`.
    pub fn unlock_branch(
        &self,
        app_id: u32,
        password: &str,
        state_dir: &std::path::Path,
    ) -> Result<Vec<String>> {
        crate::runtime::block_on(crate::branches::unlock(
            &self.session,
            app_id,
            password,
            state_dir,
        ))
    }

    pub(crate) async fn heartbeat(&self) -> Result<()> {
        self.session.heartbeat().await
    }
}

/// PICS app data is binary KeyValues (first byte 0) or text.
/// Whether a free license answer granted the app (or a package, which is
/// how Steam grants most free licenses).
fn granted_any(granted: &steamroom::apps::FreeLicense, app: u32) -> bool {
    !granted.granted_packages.is_empty() || granted.granted_apps.contains(&AppId(app))
}

pub fn parse_product_info(data: &[u8]) -> Option<KeyValue> {
    if data.first() == Some(&0) {
        return key_value::parse_binary_kv(data).ok();
    }
    let text = String::from_utf8_lossy(data);
    key_value::parse_text_kv(text.trim_matches('\0')).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamroom::apps::FreeLicense;
    use steamroom::depot::PackageId;

    #[test]
    fn a_free_license_counts_when_anything_was_granted() {
        let none = FreeLicense::default();
        assert!(!granted_any(&none, 570));
        let package = FreeLicense {
            granted_packages: vec![PackageId(197846)],
            granted_apps: Vec::new(),
        };
        assert!(granted_any(&package, 570));
        let app = FreeLicense {
            granted_packages: Vec::new(),
            granted_apps: vec![AppId(570)],
        };
        assert!(granted_any(&app, 570));
    }
}
