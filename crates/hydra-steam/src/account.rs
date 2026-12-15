//! Signing in to Steam. A sign-in ends in an [`Account`]: the account name,
//! its SteamID and the refresh token later sessions open from. The caller
//! keeps the token (sealed, in Hydra's safe storage) and never the password.
//!
//! Two ways in, both blocking until Steam answers:
//! - [`QrSignIn`]: show [`QrSignIn::url`] as a QR code; the Steam mobile app
//!   scans and approves it.
//! - [`PasswordSignIn`]: account name and password, then, when Steam asks,
//!   a Steam Guard code or an approval in the mobile app or by email.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use steamroom::auth::GuardType;
use steamroom_client::login::{
    AuthTokens, ConfirmationChallenge, CredentialsLoginFlow, LoginBuilder, QrLoginFlow,
};

use crate::runtime::{Cancel, block_on};
use crate::{Error, Result};

/// The device name Steam shows in the account's authorized devices.
pub const DEVICE_NAME: &str = "Hydra Launcher";

/// A signed-in Steam account.
#[derive(Clone)]
pub struct Account {
    pub account_name: String,
    /// The SteamID64, read from the token (None if it can't be read).
    pub steam_id: Option<u64>,
    pub refresh_token: String,
}

impl std::fmt::Debug for Account {
    // the token stays out of logs
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("account_name", &self.account_name)
            .field("steam_id", &self.steam_id)
            .finish_non_exhaustive()
    }
}

impl Account {
    fn from_tokens(tokens: AuthTokens, fallback_name: Option<&str>) -> Result<Self> {
        let account_name = tokens
            .account_name
            .or_else(|| fallback_name.map(str::to_string))
            .ok_or_else(|| Error::Steam("Steam sent no account name".into()))?;
        Ok(Account {
            steam_id: steam_id_from_token(&tokens.refresh_token),
            account_name,
            refresh_token: tokens.refresh_token,
        })
    }
}

/// The SteamID64 in a Steam token: tokens are JWTs whose `sub` claim is the
/// SteamID64 as a string.
pub fn steam_id_from_token(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("sub")?.as_str()?.parse().ok()
}

fn builder() -> LoginBuilder {
    LoginBuilder::new().device_name(DEVICE_NAME)
}

/// A QR sign-in waiting for the Steam mobile app.
pub struct QrSignIn {
    flow: QrLoginFlow,
}

impl QrSignIn {
    /// Asks Steam for a QR challenge.
    pub fn begin() -> Result<Self> {
        let flow = block_on(builder().with_qr().begin())?;
        Ok(QrSignIn { flow })
    }

    /// The URL to draw as the QR code.
    pub fn url(&self) -> &str {
        self.flow.challenge_url()
    }

    /// Blocks until the code is scanned and approved, the challenge expires,
    /// or `cancel` fires.
    pub fn wait(self, cancel: &Cancel) -> Result<Account> {
        block_on(cancel.run(async move {
            let approved = self.flow.wait_for_scan().await?;
            Account::from_tokens(approved.tokens().clone(), None)
        }))
    }
}

/// Starts a password sign-in.
pub struct PasswordSignIn;

/// What Steam wants after the password.
pub enum PasswordStep {
    /// No Steam Guard on this account.
    Done(Account),
    /// Steam Guard: a code, an approval in the mobile app or email, or either.
    Guard(GuardStep),
}

impl PasswordSignIn {
    pub fn begin(account_name: &str, password: &str) -> Result<PasswordStep> {
        let name = account_name.to_string();
        block_on(async {
            let flow = builder()
                .with_credentials(account_name, password)
                .begin()
                .await?;
            Ok(match flow {
                CredentialsLoginFlow::Approved(approved) => PasswordStep::Done(
                    Account::from_tokens(approved.tokens().clone(), Some(&name))?,
                ),
                CredentialsLoginFlow::NeedsConfirmation(challenge) => {
                    PasswordStep::Guard(GuardStep::new(challenge, name))
                }
                _ => return Err(Error::UnsupportedConfirmation),
            })
        })
    }
}

/// Where the Steam Guard code comes from, for the prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeSource {
    Authenticator,
    Email,
}

/// A Steam Guard step.
///
/// The UI can wait for an approval in the mobile app or by email
/// ([`GuardStep::wait_for_approval`]) while it shows the code field; sending
/// a code ([`GuardStep::submit_code`]) stops that wait first. They never talk
/// to Steam at the same time: steamroom drops a reply meant for another
/// request on the same connection, so two at once could lose each other's
/// answers.
pub struct GuardStep {
    challenge: ConfirmationChallenge,
    account_name: String,
    turn: tokio::sync::Mutex<()>,
    approval_wait: std::sync::Mutex<Option<Cancel>>,
}

impl GuardStep {
    fn new(challenge: ConfirmationChallenge, account_name: String) -> Self {
        GuardStep {
            challenge,
            account_name,
            turn: tokio::sync::Mutex::new(()),
            approval_wait: std::sync::Mutex::new(None),
        }
    }

    /// The code Steam takes, if it takes one.
    pub fn code_source(&self) -> Option<CodeSource> {
        let kinds = self.challenge.code_kinds();
        if kinds.contains(&GuardType::DeviceCode) {
            Some(CodeSource::Authenticator)
        } else if kinds.contains(&GuardType::EmailCode) {
            Some(CodeSource::Email)
        } else {
            None
        }
    }

    /// Whether approving in the Steam mobile app or by email works.
    pub fn accepts_approval(&self) -> bool {
        self.challenge.accepts_confirmation()
    }

    /// Blocks until the user approves the sign-in in the Steam mobile app or
    /// by email. Returns [`Error::Cancelled`] when `cancel` fires or a code
    /// is sent meanwhile (that call returns the account then).
    pub fn wait_for_approval(&self, cancel: &Cancel) -> Result<Account> {
        if !self.accepts_approval() {
            return Err(Error::UnsupportedConfirmation);
        }
        let stop = Cancel::new();
        *lock(&self.approval_wait) = Some(stop.clone());
        let result = block_on(cancel.run(stop.run(async {
            let _turn = self.turn.lock().await;
            let tokens = self.challenge.wait_for_tokens().await?;
            Account::from_tokens(tokens, Some(&self.account_name))
        })));
        lock(&self.approval_wait).take();
        result
    }

    /// Sends a Steam Guard code and finishes the sign-in. A wrong code is
    /// [`Error::InvalidGuardCode`], and the step stays usable for another
    /// try.
    pub fn submit_code(&self, code: &str) -> Result<Account> {
        let kind = match self.code_source() {
            Some(CodeSource::Authenticator) => GuardType::DeviceCode,
            Some(CodeSource::Email) => GuardType::EmailCode,
            None => return Err(Error::UnsupportedConfirmation),
        };
        if let Some(wait) = lock(&self.approval_wait).take() {
            wait.cancel();
        }
        block_on(async {
            let _turn = self.turn.lock().await;
            self.challenge.submit_code(code.trim(), kind).await?;
            // Steam issues the tokens on the next poll after a good code
            let tokens = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                self.challenge.wait_for_tokens(),
            )
            .await
            .map_err(|_| Error::Steam("Steam didn't confirm the code".into()))??;
            Account::from_tokens(tokens, Some(&self.account_name))
        })
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_with(claims: &str) -> String {
        format!(
            "{}.{}.signature",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(claims.as_bytes())
        )
    }

    #[test]
    fn the_steam_id_comes_from_the_token_subject() {
        let token = token_with(r#"{"iss":"steam","sub":"76561197960287930","aud":["client"]}"#);
        assert_eq!(steam_id_from_token(&token), Some(76561197960287930));
    }

    #[test]
    fn a_token_without_a_subject_has_no_steam_id() {
        assert_eq!(steam_id_from_token(&token_with(r#"{"iss":"steam"}"#)), None);
        assert_eq!(steam_id_from_token("not a token"), None);
    }

    #[test]
    fn the_debug_output_hides_the_token() {
        let account = Account {
            account_name: "gabe".into(),
            steam_id: Some(1),
            refresh_token: "secret-token".into(),
        };
        assert!(!format!("{account:?}").contains("secret-token"));
    }
}
