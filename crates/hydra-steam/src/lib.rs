//! Hydra's own Steam client, on [steamroom](https://github.com/landaire/steamroom):
//! signing in to Steam and installing and updating Steam games straight from
//! Steam's servers, so the Steam client's window never opens for an install.
//!
//! - [`account`], [`qr`]: signing in (QR code, or password with Steam
//!   Guard). Hydra keeps the refresh token, never the password.
//! - [`stored`]: the signed-in account as Hydra saves it, its token sealed
//!   with the OS key store.
//! - [`session`]: a signed-in connection, opened from a refresh token for
//!   one operation and dropped after it.
//! - [`app_info`]: a game's product info (depots, branches, install folder)
//!   and the depots an install takes.
//! - [`branches`]: a game's branches (betas), and unlocking a locked one
//!   with its password.
//! - [`appmanifest`]: the `appmanifest_<id>.acf` that makes the Steam client
//!   see an install as its own.
//! - [`install`]: one install or update into a Steam library, with progress
//!   and cancelling.
//! - [`uninstall`]: removing an install the way the Steam client does.
//!
//! Launching stays with the Steam client: games built on Steamworks only
//! start while Steam runs and is signed in to an account that owns them.
//!
//! steamroom answers one request at a time on a connection (a reply to
//! another request is read and dropped), so a [`session::Session`] serializes
//! its requests, and an install only uses the connection to get its keys and
//! servers before the files come over HTTP.
//!
//! Everything public here blocks: call it from worker threads. The work runs
//! on this crate's own tokio runtime ([`runtime`]).

pub mod account;
pub mod app_info;
pub mod appmanifest;
pub mod branches;
pub mod cdn_select;
pub mod dlc;
mod error;
pub mod install;
pub mod qr;
pub mod region;
pub mod runtime;
pub mod session;
pub mod shared;
pub mod store;
pub mod stored;
pub mod throttle;
pub mod uninstall;
pub mod update;

pub use error::Error;
pub use runtime::Cancel;

pub type Result<T> = std::result::Result<T, Error>;
