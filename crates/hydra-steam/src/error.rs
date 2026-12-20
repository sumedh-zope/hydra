use steamroom::enums::EResultError;
use steamroom::error::ConnectionError;
use steamroom_client::login::LoginError;

/// What went wrong talking to Steam or installing. [`Error::code`] is the
/// stable key the app stores and translates.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Steam refused the saved sign-in (expired, revoked, or the password
    /// changed): the user signs in again.
    #[error("the Steam sign-in expired")]
    SignInExpired,
    #[error("wrong Steam account name or password")]
    InvalidPassword,
    #[error("wrong Steam Guard code")]
    InvalidGuardCode,
    /// Steam asks for a confirmation this client can't answer.
    #[error("Steam asked for a confirmation Hydra can't answer")]
    UnsupportedConfirmation,
    /// The account doesn't own the depot (or the app).
    #[error("the Steam account doesn't own depot {depot}")]
    NotOwned { depot: u32 },
    #[error("Steam has no product info for app {app}")]
    NoAppInfo { app: u32 },
    /// Nothing in the app matches this platform, language and branch.
    #[error("app {app} has no depots to install on branch {branch}")]
    NoDepots { app: u32, branch: String },
    /// The branch needs a password and this game has no saved key for it.
    #[error("branch {branch} of app {app} needs its password")]
    BranchLocked { app: u32, branch: String },
    /// Steam refused the branch password (or the saved key no longer works).
    #[error("Steam refused the branch password")]
    WrongBranchPassword,
    #[error("Steam returned no download servers")]
    NoCdnServers,
    /// The Steam client is installing or updating the app itself.
    #[error("Steam is already installing app {app}")]
    SteamBusy { app: u32 },
    #[error("cancelled")]
    Cancelled,
    /// The library's drive hasn't room for what the install still writes.
    #[error("{needed} bytes needed, {free} free")]
    DiskFull { needed: u64, free: u64 },
    /// No appmanifest for the app in that library.
    #[error("app {app} isn't installed there")]
    NotInstalled { app: u32 },
    /// The appmanifest's install folder isn't a plain folder name.
    #[error("app {app}'s install folder isn't safe to remove")]
    UnsafeInstallDir { app: u32 },
    /// The app has no free license to give (not free, or already owned).
    #[error("app {app} has no free license")]
    NotFree { app: u32 },
    /// Steam refused a call (access denied).
    #[error("Steam refused the request")]
    Denied,
    /// Steam's rate limit.
    #[error("Steam's rate limit")]
    RateLimited,
    /// The QR code wasn't approved before Steam ended its sessions.
    #[error("the QR code expired")]
    QrExpired,
    /// A download failed after steamroom's retries.
    #[error("download failed: {0}")]
    Download(String),
    /// The connection to Steam dropped or never came up: nothing Steam
    /// answered, so the request can be sent again on a new session.
    #[error("the connection to Steam dropped: {0}")]
    Disconnected(String),
    #[error("Steam: {0}")]
    Steam(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    /// Nothing reached Steam or came back: the connection failed, and a
    /// request is safe to send again on a new session.
    pub fn is_connection(&self) -> bool {
        matches!(self, Error::Disconnected(_))
    }

    pub fn code(&self) -> &'static str {
        match self {
            Error::SignInExpired => "steam-sign-in-expired",
            Error::InvalidPassword => "steam-invalid-password",
            Error::InvalidGuardCode => "steam-invalid-guard-code",
            Error::UnsupportedConfirmation => "steam-unsupported-confirmation",
            Error::NotOwned { .. } => "steam-not-owned",
            Error::NoAppInfo { .. } => "steam-no-app-info",
            Error::NoDepots { .. } => "steam-no-depots",
            Error::BranchLocked { .. } => "steam-branch-locked",
            Error::WrongBranchPassword => "steam-wrong-branch-password",
            Error::NoCdnServers => "steam-no-cdn-servers",
            Error::SteamBusy { .. } => "steam-busy",
            Error::Cancelled => "cancelled",
            Error::DiskFull { .. } => "steam-disk-full",
            Error::NotInstalled { .. } => "steam-not-installed",
            Error::UnsafeInstallDir { .. } => "steam-unsafe-install-dir",
            Error::NotFree { .. } => "steam-not-free",
            Error::Denied => "steam-denied",
            Error::RateLimited => "steam-rate-limited",
            Error::QrExpired => "steam-qr-expired",
            Error::Download(_) => "steam-download-failed",
            Error::Disconnected(_) | Error::Steam(_) => "steam-unavailable",
            Error::Io(_) => "steam-disk-error",
        }
    }
}

/// Whether Steam's answer to a logon means the token is no good any more.
fn is_rejected_sign_in(result: &EResultError) -> bool {
    matches!(
        result,
        EResultError::InvalidPassword | EResultError::AccessDenied | EResultError::Expired
    )
}

impl From<LoginError> for Error {
    fn from(error: LoginError) -> Self {
        match error {
            LoginError::InvalidPassword => Error::InvalidPassword,
            LoginError::InvalidGuardCode => Error::InvalidGuardCode,
            LoginError::NoSupportedConfirmation => Error::UnsupportedConfirmation,
            LoginError::LogonFailed(result) if is_rejected_sign_in(&result) => Error::SignInExpired,
            LoginError::Transport(error) => error.into(),
            other => Error::Steam(other.to_string()),
        }
    }
}

impl From<steamroom::Error> for Error {
    fn from(error: steamroom::Error) -> Self {
        match error {
            steamroom::Error::Connection(ConnectionError::DepotAccessDenied(depot)) => {
                Error::NotOwned { depot }
            }
            steamroom::Error::Connection(ConnectionError::LogonFailed(result))
                if is_rejected_sign_in(&result) =>
            {
                Error::SignInExpired
            }
            steamroom::Error::Connection(ConnectionError::ServiceMethodFailed(
                EResultError::AccessDenied,
            )) => Error::Denied,
            steamroom::Error::Connection(ConnectionError::ServiceMethodFailed(
                EResultError::RateLimitExceeded,
            )) => Error::RateLimited,
            steamroom::Error::Connection(ConnectionError::FreeLicenseRejected {
                result: EResultError::RateLimitExceeded,
            }) => Error::RateLimited,
            steamroom::Error::Connection(ConnectionError::FreeLicenseRejected { .. }) => {
                Error::Denied
            }
            steamroom::Error::Connection(
                ConnectionError::BranchPasswordRejected { .. }
                | ConnectionError::PrivateBranchDenied { .. },
            ) => Error::WrongBranchPassword,
            steamroom::Error::Connection(
                error @ (ConnectionError::Disconnected
                | ConnectionError::Io(_)
                | ConnectionError::DnsResolutionFailed),
            ) => Error::Disconnected(error.to_string()),
            // the socket's, not the disk's
            steamroom::Error::Io(error) => Error::Disconnected(error.to_string()),
            other => Error::Steam(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_token_reads_as_an_expired_sign_in() {
        let error: Error = LoginError::LogonFailed(EResultError::Expired).into();
        assert!(matches!(error, Error::SignInExpired));
        assert_eq!(error.code(), "steam-sign-in-expired");
    }

    #[test]
    fn steams_refusals_keep_their_meaning() {
        let denied: Error = steamroom::Error::Connection(ConnectionError::ServiceMethodFailed(
            EResultError::AccessDenied,
        ))
        .into();
        assert!(matches!(denied, Error::Denied));
        let limited: Error = steamroom::Error::Connection(ConnectionError::ServiceMethodFailed(
            EResultError::RateLimitExceeded,
        ))
        .into();
        assert_eq!(limited.code(), "steam-rate-limited");
        let refused: Error = steamroom::Error::Connection(ConnectionError::FreeLicenseRejected {
            result: EResultError::Fail,
        })
        .into();
        assert!(matches!(refused, Error::Denied));
    }

    #[test]
    fn a_denied_depot_reads_as_not_owned() {
        let error: Error =
            steamroom::Error::Connection(ConnectionError::DepotAccessDenied(481)).into();
        assert!(matches!(error, Error::NotOwned { depot: 481 }));
    }

    #[test]
    fn only_a_dropped_connection_counts_as_one() {
        let dropped: Error = steamroom::Error::Connection(ConnectionError::Disconnected).into();
        assert!(dropped.is_connection());
        assert_eq!(dropped.code(), "steam-unavailable");
        let socket: Error = steamroom::Error::Io(std::io::Error::other("reset")).into();
        assert!(socket.is_connection());
        let refused: Error =
            steamroom::Error::Connection(ConnectionError::BranchPasswordRejected {
                app_id: steamroom::depot::AppId(1),
                result: EResultError::Fail,
            })
            .into();
        assert!(!refused.is_connection());
        assert!(!Error::Steam("odd reply".into()).is_connection());
    }
}
