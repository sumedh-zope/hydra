//! Which Steam CDN server each chunk comes from.
//!
//! steamroom's pool sends chunks to every server Steam lists in turn, so one
//! slow server holds the whole download back: on a test line, 134 Mbps over
//! all 20 servers against 238 Mbps without the slowest one. Which server is
//! slow depends on where the user is and their ISP, so nothing here names a
//! host. Steam's own fields drop the servers that can't serve the app and
//! order the rest ([`rank`]); [`Selector`] then works like the Steam client
//! does in its `content_log.txt`:
//!
//! - **One tier.** Chunks come from one priority class, the best one with a
//!   server ready ("Moving to source priority class '7'"); the next class
//!   only while every server of the better one is cooling down or replaced.
//! - **Few servers, more while it helps.** It starts with
//!   [`START_SERVERS`] of the tier and, every [`WINDOW`], adds one while the
//!   download got at least [`GROW_GAIN`] faster than in the last window
//!   ("Increasing target number of download connections to 9 (rate was …)"),
//!   up to [`MAX_SERVERS`]. Once it stops helping it holds, and tries one more
//!   every [`RETRY_GROWTH_AFTER`] windows. Each server is one HTTP/2
//!   connection (reqwest), so fewer servers means fewer, faster connections.
//! - **Slow servers make room.** At the end of a window, a measured server
//!   below [`FAST_ENOUGH`] of the fastest one's speed is replaced by the next
//!   server of the tier.
//! - **Chunks to the fast ones.** Each new server gets its first
//!   [`WARM_UP_SAMPLES`] chunks to be measured; then a chunk goes to the
//!   server with the best `speed / (in flight + 1)`, which spreads chunks in
//!   proportion to speed. A server's speed is its smoothed bytes over its
//!   smoothed time per chunk, so a big chunk counts for what it carries.
//! - **Failures cool down** like steamroom's pool (429 and 503 honour
//!   Retry-After, other errors back off 2 s doubling to 30 s).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use bytes::Bytes;
use steamroom::cdn::CdnClient;
use steamroom::cdn::server::CdnServer;
use steamroom::depot::{ChunkId, DepotId};
use steamroom::error::Error as SteamError;
use steamroom_client::download::{BoxError, ChunkFetcher};

/// Servers a download starts with.
pub const START_SERVERS: usize = 4;
/// The most servers a download uses at once.
pub const MAX_SERVERS: usize = 12;
/// How often the download's speed is looked at.
pub const WINDOW: Duration = Duration::from_secs(3);
/// How much faster a window must be for one more server.
pub const GROW_GAIN: f64 = 0.10;
/// Windows to wait, once growing stopped helping, before trying again.
pub const RETRY_GROWTH_AFTER: u32 = 10;
/// A server below this share of the fastest one's speed makes room.
pub const FAST_ENOUGH: f64 = 0.5;
/// Chunks a server gets before it is judged.
pub const WARM_UP_SAMPLES: u32 = 2;
/// How much a new chunk moves a server's speed.
const SMOOTHING: f64 = 0.2;
/// The class of a server Steam said nothing about: after all the others.
pub const NO_CLASS: u32 = u32::MAX;

/// What Steam's server list says about a server, besides where it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServerInfo {
    pub host: String,
    /// "SteamCache", "CDN", …
    pub kind: String,
    /// Lower is preferred.
    pub priority_class: u32,
    pub weighted_load: f32,
    /// Only these apps, when not empty (an ISP's cache).
    pub allowed_app_ids: Vec<u32>,
    pub steam_china_only: bool,
    /// Reached through a URL template steamroom doesn't support.
    pub use_as_proxy: bool,
}

/// The servers that can serve `app`, each with its priority class
/// ([`NO_CLASS`] without info), in Steam's order of preference: priority
/// class, then load. Never empty when `servers` isn't: with every server
/// filtered out, all of them stay. `host` reads a server's host (generic so
/// the tests need no steamroom server).
pub fn rank<S>(
    servers: Vec<S>,
    host: impl Fn(&S) -> &str,
    infos: &[ServerInfo],
    app: u32,
) -> Vec<(S, u32)> {
    let info = |server: &S| infos.iter().find(|i| i.host == host(server));
    let usable = |server: &S| {
        info(server).is_none_or(|i| {
            !i.steam_china_only
                && !i.use_as_proxy
                && (i.allowed_app_ids.is_empty() || i.allowed_app_ids.contains(&app))
        })
    };
    let (mut kept, dropped): (Vec<S>, Vec<S>) = servers.into_iter().partition(|s| usable(s));
    for server in &dropped {
        log::info!("[steam] CDN {} left out for app {app}", host(server));
    }
    if kept.is_empty() {
        kept = dropped;
    }
    // stable: servers without info keep Steam's order, after the others
    let key = |s: &S| {
        info(s).map_or((NO_CLASS, f32::MAX), |i| {
            (i.priority_class, i.weighted_load)
        })
    };
    kept.sort_by(|a, b| {
        let (ka, kb) = (key(a), key(b));
        ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
    });
    kept.into_iter()
        .map(|s| {
            let class = key(&s).0;
            (s, class)
        })
        .collect()
}

#[derive(Clone, Debug, Default)]
struct Stat {
    class: u32,
    /// In the download's set of servers.
    active: bool,
    /// Replaced for being slow: used again only when nothing else is left.
    retired: bool,
    /// Bytes per chunk and seconds per chunk, smoothed; their ratio is the
    /// server's speed.
    chunk_bytes: f64,
    chunk_secs: f64,
    samples: u32,
    in_flight: u32,
    failures: u32,
    cooling_until: Option<Instant>,
    bytes: u64,
}

impl Stat {
    /// Bytes per second (0 before the first chunk).
    fn speed(&self) -> f64 {
        if self.chunk_secs > 0.0 {
            self.chunk_bytes / self.chunk_secs
        } else {
            0.0
        }
    }

    fn ready(&self, now: Instant) -> bool {
        self.cooling_until.is_none_or(|t| t <= now)
    }
}

/// A change worth a log line.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Chunks now come from this priority class.
    Tier(u32),
    /// The target number of servers changed (bytes/s before, now).
    Servers { target: usize, was: f64, now: f64 },
    /// This server made room for being slow.
    Replaced(usize),
}

struct State {
    stats: Vec<Stat>,
    /// How many ready servers the download wants.
    target: usize,
    /// The tier of the last pick.
    tier: Option<u32>,
    window_start: Instant,
    window_bytes: u64,
    last_rate: Option<f64>,
    /// Windows since growing stopped helping (None while growing).
    holding: Option<u32>,
    events: Vec<Event>,
}

/// The per-server measurements and the choice of server (see the module
/// docs). Index-based and given the time, so it is tested without a network
/// or a clock.
pub struct Selector {
    state: Mutex<State>,
}

impl Selector {
    /// Servers by index, each with its priority class, in order of
    /// preference ([`rank`]).
    pub fn new(classes: &[u32], now: Instant) -> Self {
        assert!(!classes.is_empty(), "a selector needs a server");
        let stats = classes
            .iter()
            .map(|&class| Stat {
                class,
                ..Stat::default()
            })
            .collect();
        Selector {
            state: Mutex::new(State {
                stats,
                target: START_SERVERS,
                tier: None,
                window_start: now,
                window_bytes: 0,
                last_rate: None,
                holding: None,
                events: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The server for the next chunk, and how long to wait first (every
    /// server cooling down). The caller reports back with [`Self::done`] or
    /// [`Self::failed`], and [`Self::release`] in any case.
    pub fn pick(&self, now: Instant) -> (usize, Duration) {
        let mut guard = self.lock();
        let state = &mut *guard;
        let stats = &mut state.stats;
        // the servers that may take chunks: not replaced, unless nothing
        // else is ready
        let any_fresh = stats.iter().any(|s| !s.retired && s.ready(now));
        let usable = |s: &Stat| s.ready(now) && (!s.retired || !any_fresh);
        let Some(tier) = stats.iter().filter(|s| usable(s)).map(|s| s.class).min() else {
            // every server cooling down: the first to come back
            let (i, until) = stats
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.cooling_until.map(|t| (i, t)))
                .min_by_key(|(_, t)| *t)
                .expect("cooling servers have a time");
            stats[i].in_flight += 1;
            return (i, until.saturating_duration_since(now));
        };
        if state.tier != Some(tier) {
            state.tier = Some(tier);
            state.events.push(Event::Tier(tier));
        }
        // fill the set up to the target from the tier, in Steam's order
        let in_set = |s: &Stat| s.active && s.class == tier && usable(s);
        let mut have = stats.iter().filter(|s| in_set(s)).count();
        for stat in stats.iter_mut() {
            if have >= state.target {
                break;
            }
            if !stat.active && stat.class == tier && usable(stat) {
                stat.active = true;
                have += 1;
            }
        }
        let chosen = if let Some(i) = stats
            .iter()
            .position(|s| in_set(s) && s.samples + s.in_flight < WARM_UP_SAMPLES)
        {
            i
        } else {
            stats
                .iter()
                .enumerate()
                .filter(|(_, s)| in_set(s))
                .max_by(|(_, a), (_, b)| {
                    let score = |s: &Stat| s.speed() / f64::from(s.in_flight + 1);
                    score(a).total_cmp(&score(b))
                })
                .map(|(i, _)| i)
                .expect("the tier has a server in the set")
        };
        stats[chosen].in_flight += 1;
        (chosen, Duration::ZERO)
    }

    /// A chunk of `bytes` came from server `i` in `took`, at `now`.
    pub fn done(&self, i: usize, bytes: usize, took: Duration, now: Instant) {
        let mut guard = self.lock();
        let state = &mut *guard;
        let stat = &mut state.stats[i];
        let secs = took.as_secs_f64().max(0.001);
        if stat.samples == 0 {
            stat.chunk_bytes = bytes as f64;
            stat.chunk_secs = secs;
        } else {
            stat.chunk_bytes += SMOOTHING * (bytes as f64 - stat.chunk_bytes);
            stat.chunk_secs += SMOOTHING * (secs - stat.chunk_secs);
        }
        stat.samples += 1;
        stat.failures = 0;
        stat.bytes += bytes as u64;
        state.window_bytes += bytes as u64;
        let elapsed = now.saturating_duration_since(state.window_start);
        if elapsed >= WINDOW {
            let rate = state.window_bytes as f64 / elapsed.as_secs_f64();
            state.end_window(rate);
            state.window_start = now;
            state.window_bytes = 0;
        }
    }

    /// Server `i` failed: it cools down for `retry_after` (a 429 or 503),
    /// else 2 s doubling to 30 s with each failure in a row, and its speed
    /// halves so it isn't the first pick when it's back. It leaves the set
    /// meanwhile: the next of the tier takes its place, and it comes back
    /// only when there is room, so the set never outgrows the target.
    pub fn failed(&self, i: usize, retry_after: Option<Duration>, now: Instant) {
        let mut guard = self.lock();
        let stat = &mut guard.stats[i];
        stat.failures += 1;
        stat.active = false;
        let cooldown = retry_after
            .unwrap_or_else(|| Duration::from_secs((2u64 << stat.failures.min(4)).min(30)));
        stat.cooling_until = Some(now + cooldown);
        stat.chunk_bytes /= 2.0;
    }

    /// The chunk picked for server `i` is over (arrived, failed or dropped).
    pub fn release(&self, i: usize) {
        let mut guard = self.lock();
        let stat = &mut guard.stats[i];
        stat.in_flight = stat.in_flight.saturating_sub(1);
    }

    /// The changes since the last call, for the log.
    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut self.lock().events)
    }

    /// The target number of servers.
    pub fn target(&self) -> usize {
        self.lock().target
    }

    /// (chunks, bytes, speed in bytes/s) per server.
    fn summary(&self) -> Vec<(u32, u64, f64)> {
        self.lock()
            .stats
            .iter()
            .map(|s| (s.samples, s.bytes, s.speed()))
            .collect()
    }
}

impl State {
    /// A window ended at `rate` bytes/s: grow, hold, and replace the
    /// slowest server of the set when it is too slow.
    fn end_window(&mut self, rate: f64) {
        let was = self.last_rate.unwrap_or(0.0);
        let grow = match self.holding {
            None => rate >= was * (1.0 + GROW_GAIN),
            // try one more now and then: the line or the servers changed
            // (the windows held so far, this one counted)
            Some(windows) => windows + 1 >= RETRY_GROWTH_AFTER,
        };
        let room = self.stats.len().min(MAX_SERVERS);
        if grow && self.target < room {
            self.target += 1;
            self.holding = None;
            self.events.push(Event::Servers {
                target: self.target,
                was,
                now: rate,
            });
        } else {
            self.holding = Some(match self.holding {
                Some(windows) if !grow => windows + 1,
                _ => 0,
            });
        }
        self.last_rate = Some(rate);

        // the slowest measured server of the set makes room, when it is
        // too slow and the tier has another server to try
        let tier = self.tier;
        let set = |s: &Stat| s.active && Some(s.class) == tier;
        let measured = |s: &Stat| set(s) && s.samples >= WARM_UP_SAMPLES;
        let fastest = self
            .stats
            .iter()
            .filter(|s| measured(s))
            .map(Stat::speed)
            .fold(0.0, f64::max);
        let spare = self
            .stats
            .iter()
            .any(|s| !s.active && !s.retired && Some(s.class) == tier);
        if !spare {
            return;
        }
        let slowest = self
            .stats
            .iter()
            .enumerate()
            .filter(|(_, s)| measured(s) && s.speed() < fastest * FAST_ENOUGH)
            .min_by(|(_, a), (_, b)| a.speed().total_cmp(&b.speed()))
            .map(|(i, _)| i);
        if let Some(i) = slowest {
            self.stats[i].active = false;
            self.stats[i].retired = true;
            self.events.push(Event::Replaced(i));
        }
    }
}

/// Gives the server back however the chunk's future ends.
struct Ticket<'a> {
    selector: &'a Selector,
    server: usize,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.selector.release(self.server);
    }
}

/// A [`ChunkFetcher`] over Steam's CDN that picks servers with a
/// [`Selector`]; replaces steamroom's `CdnChunkFetcher` and its round-robin
/// pool. Logs what each server delivered every [`LOG_EVERY`] and when the
/// depot is done.
pub struct AdaptiveFetcher {
    cdn: CdnClient,
    servers: Vec<CdnServer>,
    selector: Selector,
    /// The CDN auth token and the host it was issued for: Steam's tokens
    /// are per host, so other servers get none.
    cdn_auth_token: Option<(String, String)>,
    depot: u32,
    /// When the last share was logged, and each server's bytes then.
    logged: Mutex<(Instant, Vec<u64>)>,
}

/// How often a download logs each server's share.
const LOG_EVERY: Duration = Duration::from_secs(20);

impl AdaptiveFetcher {
    /// `servers` with their priority classes, in order of preference
    /// ([`rank`]), not empty. `cdn_auth_token`: (host, token).
    pub fn new(
        cdn: CdnClient,
        servers: Vec<(CdnServer, u32)>,
        cdn_auth_token: Option<(String, String)>,
        depot: u32,
    ) -> Self {
        let classes: Vec<u32> = servers.iter().map(|s| s.1).collect();
        let servers: Vec<CdnServer> = servers.into_iter().map(|s| s.0).collect();
        let selector = Selector::new(&classes, Instant::now());
        let logged = Mutex::new((Instant::now(), vec![0; servers.len()]));
        AdaptiveFetcher {
            cdn,
            servers,
            selector,
            cdn_auth_token,
            depot,
            logged,
        }
    }

    /// One line: the servers that delivered since `since`, most bytes
    /// first, and the total speed.
    fn share(&self, label: &str, since: Instant, before: &[u64]) -> Option<String> {
        let summary = self.selector.summary();
        let secs = since.elapsed().as_secs_f64().max(0.001);
        let mut rows: Vec<(u64, &str, f64)> = summary
            .iter()
            .zip(&self.servers)
            .zip(before)
            .map(|(((_, bytes, speed), server), before)| {
                (bytes - before, server.host.as_str(), *speed)
            })
            .filter(|(bytes, ..)| *bytes > 0)
            .collect();
        if rows.is_empty() {
            return None;
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.0));
        let total: u64 = rows.iter().map(|r| r.0).sum();
        let servers = rows
            .iter()
            .map(|(bytes, host, speed)| {
                format!(
                    "{host} {:.0}% ({:.1} Mbps/chunk)",
                    *bytes as f64 * 100.0 / total as f64,
                    speed * 8.0 / 1e6
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "[steam] depot {} {label}: {:.0} Mbps over {:.0}s from {servers}",
            self.depot,
            total as f64 * 8.0 / secs / 1e6,
            secs
        ))
    }

    /// Logs the selector's changes: its tier, its number of servers, a
    /// server replaced.
    fn log_events(&self) {
        for event in self.selector.take_events() {
            match event {
                Event::Tier(class) => {
                    log::info!("[steam] depot {}: using priority class {class}", self.depot)
                }
                Event::Servers { target, was, now } => log::info!(
                    "[steam] depot {}: {target} CDN servers (was {:.0} Mbps, now {:.0})",
                    self.depot,
                    was * 8.0 / 1e6,
                    now * 8.0 / 1e6
                ),
                Event::Replaced(i) => log::info!(
                    "[steam] depot {}: {} replaced for being slow",
                    self.depot,
                    self.servers[i].host
                ),
            }
        }
    }

    /// Logs the share of the last [`LOG_EVERY`] when it is due.
    fn log_share(&self) {
        let mut logged = self.logged.lock().unwrap_or_else(|e| e.into_inner());
        if logged.0.elapsed() < LOG_EVERY {
            return;
        }
        if let Some(line) = self.share("CDN", logged.0, &logged.1) {
            log::info!("{line}");
        }
        *logged = (
            Instant::now(),
            self.selector.summary().iter().map(|s| s.1).collect(),
        );
    }
}

impl ChunkFetcher for AdaptiveFetcher {
    async fn fetch_chunk(&self, depot_id: DepotId, chunk_id: &ChunkId) -> Result<Bytes, BoxError> {
        let (i, wait) = self.selector.pick(Instant::now());
        let _ticket = Ticket {
            selector: &self.selector,
            server: i,
        };
        let server = &self.servers[i];
        if !wait.is_zero() {
            log::debug!(
                "[steam] every CDN server is cooling down; waiting {:.1}s for {}",
                wait.as_secs_f32(),
                server.host
            );
            tokio::time::sleep(wait).await;
        }
        let started = Instant::now();
        let token = self
            .cdn_auth_token
            .as_ref()
            .filter(|(host, _)| *host == server.host)
            .map(|(_, token)| token.as_str());
        match self
            .cdn
            .download_chunk(server, depot_id, chunk_id, token)
            .await
        {
            Ok(data) => {
                self.selector
                    .done(i, data.len(), started.elapsed(), Instant::now());
                self.log_events();
                self.log_share();
                Ok(data)
            }
            Err(SteamError::CdnStatus {
                status,
                retry_after,
            }) => {
                let code = status.as_u16();
                // 429 and 503 say how long to stay away
                let wait = (code == 429 || code == 503)
                    .then(|| retry_after.map(Duration::from_secs))
                    .flatten();
                log::debug!("[steam] CDN {} answered {code}", server.host);
                self.selector.failed(i, wait, Instant::now());
                Err(Box::new(SteamError::CdnStatus {
                    status,
                    retry_after,
                }))
            }
            Err(error) => {
                log::debug!("[steam] CDN {} failed: {error}", server.host);
                self.selector.failed(i, None, Instant::now());
                Err(Box::new(error))
            }
        }
    }
}

impl Drop for AdaptiveFetcher {
    fn drop(&mut self) {
        // each server's share of the whole depot (its speed is in the
        // 20 s lines)
        let summary = self.selector.summary();
        if summary.iter().all(|(chunks, ..)| *chunks == 0) {
            return;
        }
        let total: u64 = summary.iter().map(|s| s.1).sum();
        let mut rows: Vec<_> = summary
            .iter()
            .zip(&self.servers)
            .filter(|((chunks, ..), _)| *chunks > 0)
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.0.1));
        log::info!(
            "[steam] depot {} done, {:.0} MB from {}",
            self.depot,
            total as f64 / 1e6,
            rows.iter()
                .map(|((chunks, bytes, _), server)| format!(
                    "{} {chunks} chunks {:.0}%",
                    server.host,
                    *bytes as f64 * 100.0 / total.max(1) as f64
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: usize = 1_000_000;

    fn selector(classes: &[u32]) -> (Selector, Instant) {
        let now = Instant::now();
        (Selector::new(classes, now), now)
    }

    /// Server `i` delivers `chunks` chunks of 1 MB at `mb_per_s`, at `at`.
    fn deliver(selector: &Selector, i: usize, chunks: usize, mb_per_s: f64, at: Instant) {
        for _ in 0..chunks {
            selector.done(i, MB, Duration::from_secs_f64(1.0 / mb_per_s), at);
        }
    }

    /// Window `n` (from 1) after `start` delivers `mb` MB from server 0.
    fn window(selector: &Selector, start: Instant, n: u32, mb: usize) {
        deliver(
            selector,
            0,
            mb,
            10.0,
            start + WINDOW * (n - 1) + Duration::from_secs(1),
        );
        // the window ends
        selector.done(0, 0, Duration::from_millis(1), start + WINDOW * n);
    }

    /// `n` picks at once, none back yet.
    fn picks(selector: &Selector, n: usize, now: Instant) -> Vec<usize> {
        (0..n).map(|_| selector.pick(now).0).collect()
    }

    #[test]
    fn it_starts_with_a_few_servers_of_the_best_tier() {
        let (selector, now) = selector(&[7, 7, 7, 7, 7, 7, 9, 9]);
        let got = picks(&selector, 40, now);
        // the warm-up measures them in Steam's order
        assert_eq!(&got[..8], &[0, 0, 1, 1, 2, 2, 3, 3]);
        assert!(got.iter().all(|&i| i < START_SERVERS), "{got:?}");
        assert_eq!(selector.take_events(), vec![Event::Tier(7)]);
    }

    #[test]
    fn the_next_tier_serves_only_while_the_best_one_cant() {
        let (selector, now) = selector(&[7, 7, 9]);
        selector.failed(0, Some(Duration::from_secs(5)), now);
        selector.failed(1, Some(Duration::from_secs(5)), now);
        assert!(picks(&selector, 5, now).iter().all(|&i| i == 2));
        let later = now + Duration::from_secs(6);
        assert!(picks(&selector, 5, later).iter().all(|&i| i < 2));
        assert_eq!(selector.take_events(), vec![Event::Tier(9), Event::Tier(7)]);
    }

    #[test]
    fn it_adds_servers_while_the_download_gets_faster() {
        let (selector, start) = selector(&[7; 10]);
        selector.pick(start);
        selector.take_events();
        // 30 MB in a window = 10 MB/s; the first window always grows
        window(&selector, start, 1, 30);
        assert_eq!(selector.target(), START_SERVERS + 1);
        // 45 MB: 50% faster, one more
        window(&selector, start, 2, 45);
        assert_eq!(selector.target(), START_SERVERS + 2);
        // 46 MB: not 10% faster, it holds
        window(&selector, start, 3, 46);
        assert_eq!(selector.target(), START_SERVERS + 2);
        let events = selector.take_events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            matches!(events[1], Event::Servers { target: 6, .. }),
            "{events:?}"
        );
        // and tries one more after a while
        for n in 4..4 + RETRY_GROWTH_AFTER {
            window(&selector, start, n, 46);
        }
        assert_eq!(selector.target(), START_SERVERS + 3);
    }

    #[test]
    fn it_never_wants_more_than_it_has() {
        let (selector, start) = selector(&[7, 7]);
        selector.pick(start);
        for n in 1..10 {
            // faster every window
            window(&selector, start, n, 30 * n as usize);
        }
        assert!(selector.target() <= START_SERVERS, "{}", selector.target());
    }

    #[test]
    fn a_slow_server_makes_room_for_the_next_of_the_tier() {
        let (selector, now) = selector(&[7, 7, 7, 7, 7]);
        // the first four in the set
        let first = picks(&selector, 8, now);
        assert!(first.iter().all(|&i| i < 4));
        for &i in &first {
            selector.release(i);
        }
        for i in 0..3 {
            deliver(&selector, i, 2, 10.0, now);
        }
        deliver(&selector, 3, 2, 1.0, now);
        // the window ends
        deliver(&selector, 0, 1, 10.0, now + WINDOW);
        assert!(selector.take_events().contains(&Event::Replaced(3)));
        // server 4 takes its place
        assert!(picks(&selector, 20, now + WINDOW).contains(&4));
    }

    #[test]
    fn chunks_in_flight_spread_over_the_fast_servers() {
        let (selector, now) = selector(&[7, 7]);
        for i in picks(&selector, 4, now) {
            selector.release(i);
        }
        deliver(&selector, 0, 2, 10.0, now);
        deliver(&selector, 1, 2, 10.0, now);
        // 8 at once, none back: equal speeds share them
        let got = picks(&selector, 8, now);
        let first = got.iter().filter(|&&i| i == 0).count();
        assert!((3..=5).contains(&first), "{got:?}");
    }

    #[test]
    fn most_chunks_go_to_the_faster_server_of_the_set() {
        let (selector, now) = selector(&[7, 7]);
        for i in picks(&selector, 4, now) {
            selector.release(i);
        }
        deliver(&selector, 0, 2, 10.0, now);
        deliver(&selector, 1, 2, 2.5, now);
        let got = picks(&selector, 10, now);
        let fast = got.iter().filter(|&&i| i == 0).count();
        // in proportion to speed: about 4 in 5
        assert!(fast >= 7, "{got:?}");
    }

    #[test]
    fn a_rate_limited_server_rests_for_its_retry_after() {
        let (selector, now) = selector(&[7, 7]);
        selector.failed(0, Some(Duration::from_secs(5)), now);
        for _ in 0..20 {
            let (i, _) = selector.pick(now);
            assert_eq!(i, 1);
            selector.release(i);
        }
        let later = now + Duration::from_secs(6);
        assert!(picks(&selector, 20, later).contains(&0));
    }

    #[test]
    fn a_server_back_from_cooling_does_not_grow_the_set() {
        let (selector, now) = selector(&[7; 8]);
        picks(&selector, 8, now);
        selector.failed(0, Some(Duration::from_secs(5)), now);
        selector.failed(1, Some(Duration::from_secs(5)), now);
        // two of the tier stand in while they cool down
        picks(&selector, 8, now);
        // back from cooling: the set stays at the target
        let later = now + Duration::from_secs(6);
        picks(&selector, 8, later);
        let active = selector.lock().stats.iter().filter(|s| s.active).count();
        assert_eq!(active, START_SERVERS);
    }

    #[test]
    fn with_every_server_cooling_the_first_back_is_waited_for() {
        let (selector, now) = selector(&[7, 9]);
        selector.failed(0, Some(Duration::from_secs(9)), now);
        selector.failed(1, Some(Duration::from_secs(3)), now);
        assert_eq!(selector.pick(now), (1, Duration::from_secs(3)));
    }

    #[test]
    fn failures_back_off_and_success_resets_them() {
        let (selector, now) = selector(&[7]);
        selector.failed(0, None, now);
        assert_eq!(selector.pick(now).1, Duration::from_secs(4));
        selector.release(0);
        selector.failed(0, None, now);
        assert_eq!(selector.pick(now).1, Duration::from_secs(8));
        selector.release(0);
        selector.done(0, MB, Duration::from_secs(1), now);
        selector.failed(0, None, now);
        assert_eq!(selector.pick(now).1, Duration::from_secs(4));
    }

    fn server(host: &str) -> String {
        host.to_string()
    }

    fn info(host: &str, priority_class: u32, weighted_load: f32) -> ServerInfo {
        ServerInfo {
            host: host.into(),
            kind: "CDN".into(),
            priority_class,
            weighted_load,
            ..Default::default()
        }
    }

    fn hosts(servers: &[String]) -> Vec<&str> {
        servers.iter().map(String::as_str).collect()
    }

    fn rank(servers: Vec<String>, infos: &[ServerInfo], app: u32) -> Vec<String> {
        super::rank(servers, String::as_str, infos, app)
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    #[test]
    fn rank_gives_each_server_its_class() {
        let servers = vec![server("a"), server("b")];
        let infos = [info("a", 7, 1.0)];
        let ranked = super::rank(servers, String::as_str, &infos, 440);
        assert_eq!(
            ranked,
            vec![("a".to_string(), 7), ("b".to_string(), NO_CLASS)]
        );
    }

    #[test]
    fn rank_orders_by_priority_class_then_load() {
        let servers = vec![server("a"), server("b"), server("c"), server("d")];
        let infos = [info("a", 5, 10.0), info("b", 3, 90.0), info("c", 3, 20.0)];
        // d has no info: last
        assert_eq!(hosts(&rank(servers, &infos, 440)), ["c", "b", "a", "d"]);
    }

    #[test]
    fn rank_leaves_out_servers_that_cant_serve_the_app() {
        let servers = vec![
            server("china"),
            server("isp"),
            server("proxy"),
            server("ok"),
        ];
        let infos = [
            ServerInfo {
                steam_china_only: true,
                ..info("china", 1, 0.0)
            },
            ServerInfo {
                allowed_app_ids: vec![730],
                ..info("isp", 1, 0.0)
            },
            ServerInfo {
                use_as_proxy: true,
                ..info("proxy", 1, 0.0)
            },
            info("ok", 9, 0.0),
        ];
        assert_eq!(hosts(&rank(servers.clone(), &infos, 440)), ["ok"]);
        // the ISP cache serves its own apps
        assert_eq!(hosts(&rank(servers, &infos, 730)), ["isp", "ok"]);
    }

    #[test]
    fn rank_keeps_every_server_rather_than_none() {
        let servers = vec![server("china")];
        let infos = [ServerInfo {
            steam_china_only: true,
            ..info("china", 1, 0.0)
        }];
        assert_eq!(hosts(&rank(servers, &infos, 440)), ["china"]);
    }
}
