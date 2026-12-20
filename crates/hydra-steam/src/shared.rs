//! One signed-in session shared by the app's short Steam reads (the game
//! page sync, the update check, the library sync), so a page that needs
//! both doesn't sign in twice.
//!
//! steamroom sends no heartbeats, and Steam closes a silent connection, so
//! while the session is kept a task on the crate's runtime sends one every
//! [`BEAT`]. Nobody using it for [`IDLE`] closes it; so does a failed
//! heartbeat or call ([`forget`]), and the next [`shared`] signs in again.
//! Installs keep their own session (they hold it for minutes of setup).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::Result;
use crate::account::Account;
use crate::session::BlockingSession;

/// Between heartbeats (Steam asks for about 9 seconds).
const BEAT: Duration = Duration::from_secs(9);
/// Unused this long, the session closes.
const IDLE: Duration = Duration::from_secs(120);

struct Slot {
    account_name: String,
    refresh_token: String,
    session: Arc<BlockingSession>,
    last_used: Instant,
}

static SLOT: Mutex<Option<Slot>> = Mutex::new(None);
/// Held while signing in, so two callers don't both sign in.
static OPENING: Mutex<()> = Mutex::new(());

fn slot() -> std::sync::MutexGuard<'static, Option<Slot>> {
    SLOT.lock().unwrap_or_else(|e| e.into_inner())
}

/// The kept session for `account`, if it is still open.
fn kept(account: &Account) -> Option<Arc<BlockingSession>> {
    let mut slot = slot();
    let kept = slot.as_mut().filter(|s| {
        s.account_name == account.account_name && s.refresh_token == account.refresh_token
    })?;
    kept.last_used = Instant::now();
    Some(kept.session.clone())
}

/// Blocking: the shared session for `account`, signing in when there is
/// none (or it belongs to another sign-in).
pub fn shared(account: &Account) -> Result<Arc<BlockingSession>> {
    if let Some(session) = kept(account) {
        return Ok(session);
    }
    let _opening = OPENING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = kept(account) {
        return Ok(session);
    }
    let session = Arc::new(BlockingSession::open(account)?);
    *slot() = Some(Slot {
        account_name: account.account_name.clone(),
        refresh_token: account.refresh_token.clone(),
        session: session.clone(),
        last_used: Instant::now(),
    });
    log::info!("[steam] shared session opened");
    crate::runtime::spawn(keep_alive(Arc::downgrade(&session)));
    Ok(session)
}

/// Heartbeats while `session` is the kept one and in use.
async fn keep_alive(session: std::sync::Weak<BlockingSession>) {
    loop {
        tokio::time::sleep(BEAT).await;
        let Some(current) = session.upgrade() else {
            return;
        };
        {
            let mut slot = slot();
            match slot.as_ref() {
                Some(s) if Arc::ptr_eq(&s.session, &current) => {
                    if s.last_used.elapsed() >= IDLE {
                        *slot = None;
                        log::info!("[steam] shared session closed (idle)");
                        return;
                    }
                }
                // replaced or forgotten
                _ => return,
            }
        }
        if let Err(error) = current.heartbeat().await {
            log::warn!("[steam] shared session lost: {error}");
            forget_session(&current);
            return;
        }
    }
}

/// Drops the kept session if it is `session` (a call on it failed).
pub fn forget_session(session: &Arc<BlockingSession>) {
    let mut slot = slot();
    if slot
        .as_ref()
        .is_some_and(|s| Arc::ptr_eq(&s.session, session))
    {
        *slot = None;
    }
}

/// Drops the kept session (sign-out, an expired sign-in).
pub fn forget() {
    *slot() = None;
}

/// Blocking: `call` on the shared session; when the connection failed
/// (nothing Steam answered: [`crate::Error::is_connection`]), once more on
/// a fresh one. A call Steam answered, even with an error, isn't sent
/// twice (a branch password is tried once); an odd answer still drops the
/// session, for the next call to sign in again.
pub fn with_shared<T>(
    account: &Account,
    call: impl Fn(&BlockingSession) -> Result<T>,
) -> Result<T> {
    let session = shared(account)?;
    match call(&session) {
        Err(error) if error.is_connection() => {
            log::info!("[steam] shared session failed ({error}); signing in again");
            forget_session(&session);
            call(&*shared(account)?)
        }
        Err(error @ crate::Error::Steam(_)) => {
            forget_session(&session);
            Err(error)
        }
        other => other,
    }
}
