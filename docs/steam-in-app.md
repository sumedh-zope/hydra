# Steam in the app

Hydra Neo installs, updates, repairs and removes Steam games itself, with
its own Steam client ([`hydra-steam`](../crates/hydra-steam), on
[steamroom](https://github.com/landaire/steamroom)). The Steam client is
still what runs the games: Steamworks games only start while Steam runs
and is signed in to an account that owns them.

Everything here is behind the `steam-room` switch: the server's feature
flag, or `HYDRA_STEAM_ROOM=1|0` ahead of it. With it off, Hydra works as
before (`steam://install`, `steam://uninstall`, the OpenID sign-in).

## What the switch turns on

| Where | What happens |
| --- | --- |
| Settings › Integrations › Steam on this device | Sign in with a QR code from the Steam mobile app, or the account name and password with Steam Guard. Hydra keeps the refresh token, sealed with the OS key store, never the password. |
| Library sync | Reads go through the signed-in session first (when it's the linked account), the browser session after a failure. |
| Install on Steam | The install joins the download queue (`Downloader::Steam`, 17): with more than one Steam library a menu (desktop) or one source per library (Big Picture) asks where, with each drive's free space; the files go straight there, then an `appmanifest_<id>.acf` makes the Steam client see the install as its own. It stops before downloading when the drive can't hold what's left to write, and follows the download speed limit live. A failure shows a toast with the reason; an expired sign-in opens the sign-in window. |
| Game options › Danger zone › Update and repair (also Big Picture's game settings › Danger Zone) | Every file is checked against Steam's latest build, and what's missing, changed or out of date downloads. |
| Game hero › Update | When Steam has a newer build than the appmanifest records (checked with a short session, at most every 30 minutes per game), Update and Play without updating take Play's place; Updating… while the update runs. |
| Game options › Remove files | The folder the game's own appmanifest names (a plain folder name inside `steamapps/common` only), then the manifest. |
| Play (a game in its Steam install) | Steam starts with `-silent` first when it isn't running, and the launch waits until it's up (a minute at most), so only the game appears. |

The install and repair need the account signed in; without it the buttons
fall back to the Steam client.

## Testing without Steam

See the `HYDRA_STEAM_ROOM` and `HYDRA_STEAM_DRY_RUN` rows in
[development.md](development.md). `cargo test -p hydra-steam` runs the
installer against a fake CDN; `cargo test -p hydra-launch steam_start --
--include-ignored --test-threads=1` starts a fake Steam.

What needs a real account on a real PC:

1. Sign in with the QR code and with a password and Steam Guard.
2. Install a small free game (Spacewar, 480), and check the Steam client
   lists it as installed with no update pending.
3. Pause and resume it, and cancel one half way.
4. Update and repair after deleting a file from the install.
5. Remove files, and check the Steam client shows it as not installed.
6. Play with Steam closed: Steam starts in the tray, the game opens.

## Removing the old path (later)

Once the switch has been on by default for a release with no regressions:

- the OpenID sign-in window and the hidden Steam pages the library sync
  uses (`hydra-gpui` `steam_sync` browser access, the Linux page helper);
- `steam://install` and `steam://uninstall` in `steam_downloads::install`
  and `option_actions::request_steam_uninstall`;
- the `steam-room` flag checks.
