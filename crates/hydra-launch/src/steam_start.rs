//! Starting the Steam client silently before a launch through Steam.
//!
//! A `steam://rungameid` URL opened while Steam isn't running starts Steam
//! with its window (the library, the store, sometimes an update dialog),
//! and a launch sent while Steam is still starting can be lost. With the
//! switch on (Hydra's own Steam client, set by the app), a launch through
//! Steam first starts Steam with `-silent` (no window, only the tray icon)
//! and waits until its web helper runs (the client is up), so the URL that
//! follows reaches the running client and only the game appears.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// How long a launch waits for a silently started Steam.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(500);
/// Steam's helper starts a moment before the client takes URLs.
const SETTLE: Duration = Duration::from_secs(2);

/// The app turns the silent start on with its Steam switch.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The client's own process, by name.
fn is_client(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "steam.exe" | "steam" | "steam_osx" | "steam.sh" | "steamwebhelper" | "steamwebhelper.exe"
    ) || name.starts_with("steamwebhelper")
}

/// The web helper runs once the client is up.
fn is_ready(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("steamwebhelper")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    NotRunning,
    Starting,
    Ready,
}

fn state_of<'a>(names: impl IntoIterator<Item = &'a str>) -> State {
    let mut state = State::NotRunning;
    for name in names {
        if is_ready(name) {
            return State::Ready;
        }
        if is_client(name) {
            state = State::Starting;
        }
    }
    state
}

/// A fresh list each time: a process that `exec`s keeps its pid, and a
/// kept list would keep its first name.
fn current_state() -> Option<State> {
    let mut system = match System::new() {
        Ok(system) => system,
        Err(error) => {
            log::warn!("[steam] can't see the processes: {error}");
            return None;
        }
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    let names: Vec<String> = system
        .processes()
        .values()
        .map(|p| p.name().to_string_lossy().into_owned())
        .collect();
    Some(state_of(names.iter().map(String::as_str)))
}

/// The command that starts Steam without its window.
fn silent_command(steam_location: Option<&Path>, on_path: Option<PathBuf>) -> Option<Command> {
    if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.args(["-g", "-a", "Steam", "--args", "-silent"]);
        return Some(command);
    }
    let program = if cfg!(windows) {
        steam_location.map(|l| l.join("steam.exe"))
    } else {
        // the distribution's launcher, else the runtime's script
        on_path.or_else(|| steam_location.map(|l| l.join("steam.sh")))
    }
    .filter(|p| p.is_file())?;
    let mut command = Command::new(program);
    command.arg("-silent");
    Some(command)
}

fn steam_on_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("steam"))
        .find(|candidate| candidate.is_file())
}

/// Blocking: with the switch on, starts Steam silently when it isn't
/// running and waits (up to a minute) until it is up. True when Steam is
/// up, or the switch is off (the URL starts Steam as before).
pub fn ensure_running() -> bool {
    if !enabled() {
        return true;
    }
    let Some(state) = current_state() else {
        return false;
    };
    match state {
        State::Ready => return true,
        State::Starting => {}
        State::NotRunning => {
            let location = hydra_core::steam_apps::steam_location();
            let Some(mut command) = silent_command(location.as_deref(), steam_on_path()) else {
                log::warn!("[steam] no Steam client to start silently");
                return false;
            };
            if let Err(error) = command.spawn() {
                log::warn!("[steam] couldn't start Steam silently: {error}");
                return false;
            }
            log::info!("[steam] started Steam silently");
        }
    }
    let deadline = Instant::now() + READY_TIMEOUT;
    while Instant::now() < deadline {
        std::thread::sleep(POLL);
        if current_state() == Some(State::Ready) {
            std::thread::sleep(SETTLE);
            return true;
        }
    }
    log::warn!("[steam] Steam didn't come up in time; launching anyway");
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_means_ready() {
        assert_eq!(state_of(["explorer.exe", "code"]), State::NotRunning);
        assert_eq!(state_of(["steam.exe"]), State::Starting);
        assert_eq!(state_of(["steam"]), State::Starting);
        assert_eq!(state_of(["steam.exe", "steamwebhelper.exe"]), State::Ready);
        assert_eq!(state_of(["steamwebhelper"]), State::Ready);
        // other Steam-named programs don't count
        assert_eq!(state_of(["steamcmd", "SteamVR.exe"]), State::NotRunning);
    }

    #[test]
    fn off_by_default_and_then_never_waits() {
        assert!(!enabled());
        assert!(ensure_running());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_prefers_the_launcher_then_the_script() {
        let dir = std::env::temp_dir().join(format!("hydra-steam-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("steam.sh");
        std::fs::write(&script, "").unwrap();
        let launcher = dir.join("steam");
        std::fs::write(&launcher, "").unwrap();

        let command = silent_command(Some(&dir), Some(launcher.clone())).unwrap();
        assert_eq!(command.get_program(), launcher.as_os_str());
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["-silent"]);

        let command = silent_command(Some(&dir), None).unwrap();
        assert_eq!(command.get_program(), script.as_os_str());

        assert!(silent_command(Some(&dir.join("missing")), None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Starts a fake Steam whose launcher starts a fake web helper, then
    /// waits for it. Changes PATH: run alone, with --ignored.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn starts_steam_and_waits_for_its_helper() {
        let dir = std::env::temp_dir().join(format!("hydra-steam-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let helper = dir.join("steamwebhelper");
        std::fs::copy("/bin/sleep", &helper).unwrap();
        let launcher = dir.join("steam");
        std::fs::write(
            &launcher,
            format!(
                "#!/bin/sh\necho \"$@\" > {}/args\nsleep 1\nexec {} 15\n",
                dir.display(),
                helper.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        unsafe { std::env::set_var("PATH", format!("{}:{path}", dir.display())) };
        set_enabled(true);
        let started = Instant::now();
        assert!(ensure_running());
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(
            std::fs::read_to_string(dir.join("args")).unwrap().trim(),
            "-silent"
        );
        // running now: no second start, no wait
        let again = Instant::now();
        assert!(ensure_running());
        assert!(again.elapsed() < Duration::from_secs(1));
        set_enabled(false);
        let _ = std::process::Command::new("pkill")
            .arg("-f")
            .arg(helper.as_os_str())
            .status();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
