//! Signing in by QR code: the Steam mobile app scans the code and approves.
//!
//! Hydra polls Steam itself instead of using steamroom-client's QR flow:
//! Steam replaces the challenge about every 30 seconds
//! (`new_challenge_url` and `new_client_id` in the poll reply), and the old
//! code stops working. steamroom-client ignores the new challenge, so its
//! code goes stale. Here every new challenge reaches the caller as
//! [`QrEvent::Code`], and a session Steam ends is started again, a few
//! times, while the window stays open.

use crate::account::{Account, DEVICE_NAME, steam_id_from_token};
use crate::runtime::{Cancel, block_on};
use crate::{Error, Result};
use prost::Message as _;
use steamroom::auth::{AuthClientId, PollInterval};
use steamroom::client::{Ready, SteamClient};
use steamroom::connection::{CmServer, Protocol};
use steamroom::error::ConnectionError;
use steamroom::generated::{
    CAuthenticationBeginAuthSessionViaQrRequest, CAuthenticationPollAuthSessionStatusRequest,
    CAuthenticationPollAuthSessionStatusResponse,
};
use steamroom::transport::tcp::TcpTransport;
use steamroom::transport::websocket::WebSocketTransport;

/// `EAuthTokenPlatformType::SteamClient`: tokens valid for a client logon.
const PLATFORM_STEAM_CLIENT: i32 = 1;

/// How many times a session Steam ended starts again before giving up
/// (each lasts a few minutes).
const RESTARTS: usize = 5;

/// How long one connection attempt may take: a blocked network can leave
/// a connection hanging, and the window would wait on it.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// What the QR sign-in tells the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QrEvent {
    /// Draw this URL as the QR code (replacing the last one).
    Code(String),
    /// The code was scanned: the user approves in the app now.
    Scanned,
}

/// What an approved QR session gives.
#[derive(Debug, PartialEq, Eq)]
struct Approved {
    refresh_token: String,
    account_name: Option<String>,
}

/// One QR session's polling: follows the new challenges, notices the scan,
/// and ends with the tokens.
#[derive(Debug)]
struct Poll {
    client_id: u64,
    scanned: bool,
}

impl Poll {
    fn apply(
        &mut self,
        reply: CAuthenticationPollAuthSessionStatusResponse,
    ) -> (Vec<QrEvent>, Option<Approved>) {
        let mut events = Vec::new();
        if let Some(id) = reply.new_client_id.filter(|id| *id != 0) {
            self.client_id = id;
        }
        if let Some(url) = reply.new_challenge_url.filter(|u| !u.is_empty()) {
            events.push(QrEvent::Code(url));
        }
        if reply.had_remote_interaction == Some(true) && !self.scanned {
            self.scanned = true;
            events.push(QrEvent::Scanned);
        }
        let tokens = match (reply.access_token, reply.refresh_token) {
            (Some(access), Some(refresh)) if !access.is_empty() && !refresh.is_empty() => {
                Some(Approved {
                    refresh_token: refresh,
                    account_name: reply.account_name.filter(|n| !n.is_empty()),
                })
            }
            _ => None,
        };
        (events, tokens)
    }
}

/// Signs in by QR code, blocking until the code is approved, Steam ends the
/// sessions [`RESTARTS`] times, or `cancel` fires. `on_event` hears every
/// code to draw and the scan, on Hydra's Steam thread.
pub fn sign_in(cancel: &Cancel, on_event: impl Fn(QrEvent) + Send + Sync) -> Result<Account> {
    block_on(cancel.run(async {
        let client = connect().await?;
        for _ in 0..=RESTARTS {
            match session(&client, &on_event).await {
                Err(Error::QrExpired) => continue,
                other => return other,
            }
        }
        Err(Error::QrExpired)
    }))
}

/// One QR session: the first code, then polling until the tokens.
async fn session(client: &SteamClient<Ready>, on_event: &impl Fn(QrEvent)) -> Result<Account> {
    let started = client
        .begin_auth_session_via_qr(CAuthenticationBeginAuthSessionViaQrRequest {
            device_friendly_name: Some(DEVICE_NAME.to_string()),
            platform_type: Some(PLATFORM_STEAM_CLIENT),
            ..Default::default()
        })
        .await?;
    let missing = |field: &str| Error::Steam(format!("Steam's QR session has no {field}"));
    let mut poll = Poll {
        client_id: started.client_id.ok_or_else(|| missing("client id"))?.raw(),
        scanned: false,
    };
    let request_id = started.request_id.ok_or_else(|| missing("request id"))?;
    let interval = started.poll_interval.unwrap_or(PollInterval::DEFAULT);
    on_event(QrEvent::Code(
        started.challenge_url.ok_or_else(|| missing("challenge"))?,
    ));
    loop {
        tokio::time::sleep(interval.as_duration()).await;
        let request = CAuthenticationPollAuthSessionStatusRequest {
            client_id: Some(AuthClientId::new(poll.client_id).raw()),
            request_id: Some(request_id.clone()),
            ..Default::default()
        };
        let reply = client
            .call_service_method_non_authed(
                "Authentication.PollAuthSessionStatus#1",
                &request.encode_to_vec(),
            )
            .await;
        let reply = match reply {
            Ok(reply) => reply,
            // Steam ended this session (it expired, or the code was declined)
            Err(steamroom::Error::Connection(ConnectionError::ServiceMethodFailed(_))) => {
                return Err(Error::QrExpired);
            }
            Err(error) => return Err(error.into()),
        };
        let reply: CAuthenticationPollAuthSessionStatusResponse = reply
            .decode()
            .map_err(|e| Error::Steam(format!("Steam's QR reply: {e}")))?;
        let (events, tokens) = poll.apply(reply);
        for event in events {
            on_event(event);
        }
        if let Some(approved) = tokens {
            return Ok(Account {
                account_name: approved
                    .account_name
                    .ok_or_else(|| Error::Steam("Steam sent no account name".into()))?,
                steam_id: steam_id_from_token(&approved.refresh_token),
                refresh_token: approved.refresh_token,
            });
        }
    }
}

/// A connection ready for sign-in calls: Steam's server list (or steamroom's
/// built-in servers), TCP first, then WebSocket.
async fn connect() -> Result<SteamClient<Ready>> {
    let servers = CmServer::fetch()
        .await
        .unwrap_or_else(|_| CmServer::defaults());
    let mut last = Error::Steam("no Steam servers to connect to".into());
    for protocol in [Protocol::Tcp, Protocol::WebSocket] {
        let Some(server) = servers.iter().find(|s| s.protocol == protocol) else {
            continue;
        };
        let attempt = async {
            let client = match protocol {
                Protocol::Tcp => {
                    let transport = TcpTransport::connect(server).await?;
                    let (client, _) = SteamClient::connect(transport).await?;
                    client.encrypt().await?
                }
                Protocol::WebSocket => {
                    let transport = WebSocketTransport::connect(server).await?;
                    SteamClient::connect_ws(transport).await?.0
                }
            };
            client.prepare().await
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
            Ok(Ok(client)) => return Ok(client),
            Ok(Err(error)) => {
                log::warn!("[steam] couldn't connect over {protocol:?}: {error}");
                last = error.into();
            }
            Err(_) => {
                log::warn!("[steam] connecting over {protocol:?} timed out");
                last = Error::Steam(format!("connecting over {protocol:?} timed out"));
            }
        }
    }
    Err(last)
}

/// A QR code's modules for drawing: `width` by `width`, row by row, true
/// for dark. No quiet zone: the caller leaves the margin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Modules {
    pub width: usize,
    pub dark: Vec<bool>,
}

impl Modules {
    pub fn of(text: &str) -> Option<Self> {
        let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
        let width = code.width();
        let dark = code
            .to_colors()
            .into_iter()
            .map(|c| c == qrcode::Color::Dark)
            .collect();
        Some(Modules { width, dark })
    }

    /// RGBA pixels, `scale` pixels a module, with a `margin`-module white
    /// border: (side in pixels, the pixels).
    pub fn rgba(&self, scale: usize, margin: usize) -> (usize, Vec<u8>) {
        let side = (self.width + margin * 2) * scale;
        let mut pixels = vec![0xff; side * side * 4];
        for (index, _) in self.dark.iter().enumerate().filter(|(_, dark)| **dark) {
            let (row, column) = (index / self.width, index % self.width);
            for y in 0..scale {
                let start = (((row + margin) * scale + y) * side + (column + margin) * scale) * 4;
                for pixel in pixels[start..start + scale * 4].chunks_mut(4) {
                    pixel.copy_from_slice(&[0, 0, 0, 0xff]);
                }
            }
        }
        (side, pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply() -> CAuthenticationPollAuthSessionStatusResponse {
        CAuthenticationPollAuthSessionStatusResponse::default()
    }

    #[test]
    fn a_new_challenge_replaces_the_code_and_the_client_id() {
        let mut poll = Poll {
            client_id: 1,
            scanned: false,
        };
        let (events, tokens) = poll.apply(CAuthenticationPollAuthSessionStatusResponse {
            new_client_id: Some(2),
            new_challenge_url: Some("https://s.team/q/1/2".into()),
            ..reply()
        });
        assert_eq!(events, vec![QrEvent::Code("https://s.team/q/1/2".into())]);
        assert!(tokens.is_none());
        assert_eq!(poll.client_id, 2);
    }

    #[test]
    fn the_scan_is_told_once() {
        let mut poll = Poll {
            client_id: 1,
            scanned: false,
        };
        let scanned = CAuthenticationPollAuthSessionStatusResponse {
            had_remote_interaction: Some(true),
            ..reply()
        };
        assert_eq!(poll.apply(scanned.clone()).0, vec![QrEvent::Scanned]);
        assert!(poll.apply(scanned).0.is_empty());
    }

    #[test]
    fn an_approval_ends_with_the_tokens() {
        let mut poll = Poll {
            client_id: 1,
            scanned: true,
        };
        let (_, tokens) = poll.apply(CAuthenticationPollAuthSessionStatusResponse {
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            account_name: Some("gaben".into()),
            ..reply()
        });
        let tokens = tokens.unwrap();
        assert_eq!(tokens.refresh_token, "refresh");
        assert_eq!(tokens.account_name.as_deref(), Some("gaben"));
    }

    #[test]
    fn a_challenge_draws_as_a_square_code() {
        let modules = Modules::of("https://s.team/q/1/1234567890123456789").unwrap();
        assert_eq!(modules.dark.len(), modules.width * modules.width);
        // the finder pattern's corner module is dark
        assert!(modules.dark[0]);
        let (side, pixels) = modules.rgba(4, 2);
        assert_eq!(side, (modules.width + 4) * 4);
        assert_eq!(pixels.len(), side * side * 4);
        // the margin is white, the first module black
        assert_eq!(&pixels[..4], &[0xff; 4]);
        let first = ((2 * 4) * side + 2 * 4) * 4;
        assert_eq!(&pixels[first..first + 4], &[0, 0, 0, 0xff]);
    }

    #[test]
    fn empty_tokens_are_still_waiting() {
        let mut poll = Poll {
            client_id: 1,
            scanned: false,
        };
        let (_, tokens) = poll.apply(CAuthenticationPollAuthSessionStatusResponse {
            access_token: Some(String::new()),
            refresh_token: Some(String::new()),
            ..reply()
        });
        assert!(tokens.is_none());
    }
}
