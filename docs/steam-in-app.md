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
| Install on Steam | The install joins the download queue (`Downloader::Steam`, 17): with more than one Steam library a menu (desktop) or one source per library (Big Picture) asks where, with each drive's free space; the files go straight there, then an `appmanifest_<id>.acf` makes the Steam client see the install as its own. Owned DLC with files of their own install with it: the store service (`StoreBrowse.GetItems` with the user's filters) says which DLC the account owns in a few calls, and a DLC the store doesn't know is checked by asking for one of its depot keys. It stops before downloading when the drive can't hold what's left to write, and follows the download speed limit live. A failure shows a toast with the reason; an expired sign-in opens the sign-in window. |
| Game options › Danger zone › Update and repair (also Big Picture's game settings › Danger Zone) | Every file is checked against Steam's latest build, and what's missing, changed or out of date downloads. |
| Game options › Danger zone › Steam branch (also Big Picture's Danger Zone) | Which branch (beta) the install is on, and the branches Steam offers to switch to; a switch is an install on that branch through the queue (only the files that differ download) and the appmanifest's `BetaKey` records it, so the Steam client keeps it there. "Enter a beta password…" (desktop) unlocks a private beta: the password goes to Steam once and only the key Steam returns is kept, sealed like the refresh token, so later updates on it need no password. Update, Check files and the update check all stay on the branch the install is on, whoever chose it. |
| Game hero › Update (desktop and Big Picture) | When Steam has a newer build than the appmanifest records, or the account owns DLC the install lacks (the store alone, no per-depot check) (checked with a short session, at most every 30 minutes per game), Update and Play without updating take Play's place; Updating… while the update runs. |
| Game options › Remove files | The folder the game's own appmanifest names (a plain folder name inside `steamapps/common` only), then the manifest. |
| Play (a game in its Steam install) | Steam starts with `-silent` first when it isn't running, and the launch waits until it's up (a minute at most), so only the game appears. |

The install and repair need the account signed in; without it the buttons
fall back to the Steam client.

Downloads pick their CDN servers like the Steam client does
([`cdn_select.rs`](../crates/hydra-steam/src/cdn_select.rs)): Steam's list
for the download region set in the Steam client, one priority class at a
time, a few servers to start with and one more every 3 s while the download
gets faster, slow servers replaced by the next of their class, 64 chunks in
flight. `info.txt` logs the class, each change in the number of servers and
every 20 s each server's share (`[steam] depot <id> CDN: …`).

## Testing without Steam

See the `HYDRA_STEAM_ROOM` and `HYDRA_STEAM_DRY_RUN` rows in
[development.md](development.md). `cargo test -p hydra-steam` runs the
installer against a fake CDN; `cargo test -p hydra-launch steam_start --
--include-ignored --test-threads=1` starts a fake Steam.

## Testing with real Steam

A pass on a real PC with a real Steam account, everything the fakes above
can't cover. It takes about an hour on a fast connection.

### Before you start

- Build and run Hydra with `HYDRA_STEAM_ROOM=1`. To keep your everyday
  Hydra data out of it, also set `HYDRA_USER_DATA` to an empty folder:
  the Steam sign-in token and the logs then live there.
- Use Spacewar (480, free, tiny) for most steps, and one free game of a
  few GB (Team Fortress 2, 440) for the pause, speed and free-space steps.
- Have the Steam mobile app at hand for the QR code and Steam Guard.
- In Steam, Settings › Storage, add a second library on another drive (or
  another folder) for the picker steps. Remove it at the end.
- Keep `<userData>/logs/info.txt` and `error.txt` open: every step logs
  `[steam]` or `[Downloads]` lines (`%APPDATA%\hydralauncher-native\logs`
  on Windows without `HYDRA_USER_DATA`).
- Start with the Steam client closed, unless a step says otherwise.

For each step note pass or fail. On a fail, copy the `[steam]` and
`[Downloads]` lines around it and a screenshot.

### 1. Sign-in

| # | Do | Expect |
| --- | --- | --- |
| 1.1 | Settings › Integrations › Steam on this device › Sign in; scan the QR code with the Steam mobile app and approve. | The window closes, the account name shows. `info.txt` never has the token. |
| 1.2 | Restart Hydra. | Still signed in, with no prompt. |
| 1.3 | Sign out; sign in again with the account name, the password and the Steam Guard code. | Signed in. A wrong password and a wrong code each show their own message. |
| 1.4 | On store.steampowered.com, Account › Manage Steam Guard › Deauthorize all other devices. Then install something in Hydra. | A toast says the sign-in expired and the sign-in window opens. Signing in again lets the install run. |

### 2. Install

| # | Do | Expect |
| --- | --- | --- |
| 2.1 | With one Steam library, open Spacewar's page › Download › the Steam source. | No library menu; the download joins the queue and finishes. |
| 2.2 | Open the Steam client. | Spacewar is installed, with no update or "validating" pending, and it is in the library you expect. |
| 2.2b | Before starting Steam, open `steamapps/appmanifest_480.acf`. Then start Steam, quit it, and open it again. | Before: only Hydra's fields (app, name, `StateFlags` 4, folder, size, build, owner, depots, language). After: Steam has rewritten it in its own layout with its own fields added, and `StateFlags` is still 4. If Steam instead marks it for update or validation, note the fields it changed. |
| 2.3 | Uninstall it in Steam. Add the second library, then install again from Hydra. | A menu lists both libraries with their free space. The game goes where you picked, with all its files (none are taken as already there). |
| 2.4 | The same in Big Picture: the game's Download. | One source per library, with its free space. |
| 2.5 | Install a game you don't own (a paid game's page). | A toast saying the account doesn't own it; nothing is written. |

### 3. Big downloads

Team Fortress 2 for these.

| # | Do | Expect |
| --- | --- | --- |
| 3.1 | Start it; pause at about 30%, resume. | It goes on near 30%, not from 0. |
| 3.2 | Quit Hydra mid-download, start it again, resume. | It checks the files already there, then goes on; the bytes fetched again are far fewer than the total. |
| 3.3 | Settings › Downloads › Max download speed: 2 MB/s while it downloads. Then clear it. | The speed drops to about 2 MB/s within a few seconds, then goes back up. |
| 3.4 | Install into a library whose drive has less free space than the game (a small USB stick or a nearly full partition as the second library). | A toast that there isn't enough free space, before any download. |
| 3.5 | Cancel a first install half way, then Remove files. | The half-written folder goes; Steam doesn't list the game. |

### 4. Updates and repair

| # | Do | Expect |
| --- | --- | --- |
| 4.1 | Close Steam. In the game's `steamapps/appmanifest_<id>.acf`, lower `buildid` by one. Open its page in Hydra. | Update and Play without updating replace Play (it may take a few seconds). |
| 4.2 | Press Update. | "Updating…" while it runs; the log says the unchanged depots are up to date and only changed files download. Then Play, and `buildid` is Steam's again. |
| 4.2b | The same in Big Picture, with a gamepad: lower `buildid` again, open the game. | Update and Play without updating, then Options; right moves along them. Update shows a toast and becomes Updating…. |
| 4.3 | Delete one file from the install folder. Options › Danger zone › Check files. | The file comes back; the Steam client still sees no update pending. |
| 4.4 | The same from Big Picture: the game's settings › Danger Zone › Check files. | The same. |
| 4.5 | Start an update in the Steam client itself, then press Check files in Hydra. | A toast: "Steam is updating this game right now. Try again once it's done." Steam's update is left alone. |

### 5. DLC

A game with several DLC that have files of their own, where the account
owns some and not others (any Paradox or simulator game; a free DLC works
as an owned one).

| # | Do | Expect |
| --- | --- | --- |
| 5.1 | Install the game from Hydra. | `info.txt` says `store: N of M DLC owned`, with N matching the account. The owned DLC's depots are in the appmanifest's `InstalledDepots` with their `dlcappid`; the others aren't. The Steam client shows the owned DLC as installed. |
| 5.2 | Start the game. | The owned DLC are there in-game. |
| 5.3 | Claim a free DLC of the game on the store, then open its page in Hydra (restart Hydra first: the check is kept for 30 minutes). | Update shows, its tooltip says 1 owned DLC to install. Update installs just that DLC's depot. |
| 5.4 | If you own a DLC that's no longer on the store: install its game. | `info.txt` says DLC unknown to the store were checked by depot key, and the delisted DLC installs. |
| 5.5 | A family-shared game with DLC (if your family group has one). | Note what installs: whether the store counts the sharer's DLC is unknown. |

### 5b. Branches (betas)

A game with a public beta branch (Team Fortress 2's `prerelease`, many
early-access games), and if you can, one with a password beta.

| # | Do | Expect |
| --- | --- | --- |
| 5b.1 | In the Steam client, set the game to its beta (Properties › Betas) and let it update. Close Steam, open the game in Hydra, Options › Danger zone. | Steam branch says "On <beta>". |
| 5b.2 | Check files. | The files stay the beta's; the Steam client still shows the beta chosen and no update pending. |
| 5b.3 | Steam branch › Change › Public. | A toast; the switch downloads only what differs. Then `BetaKey` is gone from the appmanifest and the Steam client shows no beta. |
| 5b.4 | Change › the beta again. | The beta downloads; `BetaKey` is back under `UserConfig` and `MountedConfig`, and the Steam client shows the beta chosen. |
| 5b.5 | Change › Enter a beta password…, a wrong password. | "Steam didn't accept that beta password." under the field. |
| 5b.6 | The right password (a game with one). | "Unlocked <branch>", the menu reopens with it; picking it installs it. Restart Hydra: an Update on that branch works without the password. `steam/<appid>/branch_keys.json` has no readable key when the OS key store is there. |
| 5b.7 | Big Picture › the game's settings › Danger Zone. | One button per branch, the current one off; pressing another switches (toast). |

### 6. Play

| # | Do | Expect |
| --- | --- | --- |
| 6.1 | Steam closed. Set Spacewar's executable if asked, then Play. | Steam starts in the tray without its window; Spacewar opens. |
| 6.2 | Play again with Steam already running. | It opens at once. |
| 6.3 | Hydra installed the game while the Steam client was open (install it again with Steam running). | Steam picks it up as installed without a restart, or after one. Note which. |
| 6.4 | Open the page of a game Steam imported and installed, then another within a minute. Wait three minutes. | `info.txt` has one `shared session opened` for both pages (the page sync and the update check share it), then `shared session closed (idle)`. No `shared session lost` while in use. |

### 7. Removal

| # | Do | Expect |
| --- | --- | --- |
| 7.1 | Options › Remove files on a game Hydra installed. | Its folder and appmanifest go; other games in `steamapps/common` stay; Steam shows it as not installed. |
| 7.2 | Remove files while the game runs. | Refused: "Close the game first." |
| 7.3 | Remove files on a game the Steam client installed. | The same as 7.1. |

### 8. Switch off

| # | Do | Expect |
| --- | --- | --- |
| 8.1 | Restart with `HYDRA_STEAM_ROOM=0`. | Install opens Steam (`steam://install`) as before; no Steam on this device in Settings; Check files and Update are gone. |

## Removing the old path (later)

Once the switch has been on by default for a release with no regressions:

- the OpenID sign-in window and the hidden Steam pages the library sync
  uses (`hydra-gpui` `steam_sync` browser access, the Linux page helper);
- `steam://install` and `steam://uninstall` in `steam_downloads::install`
  and `option_actions::request_steam_uninstall`;
- the `steam-room` flag checks.
