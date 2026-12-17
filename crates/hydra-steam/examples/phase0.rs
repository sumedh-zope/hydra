//! Phase 0 of the Steam installs: does the Steam client accept a game that
//! Hydra installed? Signs in with a QR code, installs one app into a Steam
//! library with hydra-steam, writes its appmanifest, and says what to check
//! in Steam afterwards.
//!
//!   cargo run -p hydra-steam --example phase0 -- --app <appid> --library <steam library>
//!
//! Options: `--branch <name>` (public), `--language <name>` (english),
//! `--verify` (check every file), `--state <dir>` (where the sign-in and the
//! install records go; default `./hydra-steam-phase0`).
//!
//! The library is the folder that holds `steamapps` (for example
//! `~/.local/share/Steam` or `C:\Program Files (x86)\Steam`). Quit Steam
//! before running it, so Steam reads the new appmanifest when it starts.
//!
//! The sign-in is saved as `<state>/signin.json`: a Steam refresh token,
//! which signs in to the account. Delete the file when done; removing
//! "Hydra Launcher" from the account's authorized devices on Steam revokes it.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hydra_steam::account::{Account, steam_id_from_token};
use hydra_steam::install::{self, Progress, Request, Stage};
use hydra_steam::qr::QrEvent;
use hydra_steam::{Cancel, Error};

struct Args {
    app: u32,
    library: PathBuf,
    branch: String,
    language: String,
    verify: bool,
    state: PathBuf,
}

fn usage() -> ! {
    eprintln!(
        "usage: phase0 --app <appid> --library <steam library> [--branch public] \
         [--language english] [--verify] [--state <dir>]"
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let mut app = None;
    let mut library = None;
    let mut branch = "public".to_string();
    let mut language = "english".to_string();
    let mut verify = false;
    let mut state = PathBuf::from("hydra-steam-phase0");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--app" => app = value().parse().ok(),
            "--library" => library = Some(PathBuf::from(value())),
            "--branch" => branch = value(),
            "--language" => language = value(),
            "--verify" => verify = true,
            "--state" => state = PathBuf::from(value()),
            _ => usage(),
        }
    }
    let (Some(app), Some(library)) = (app, library) else {
        usage()
    };
    Args {
        app,
        library,
        branch,
        language,
        verify,
        state,
    }
}

fn saved_account(path: &PathBuf) -> Option<Account> {
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let token = value.get("refreshToken")?.as_str()?.to_string();
    Some(Account {
        account_name: value.get("accountName")?.as_str()?.to_string(),
        steam_id: steam_id_from_token(&token),
        refresh_token: token,
    })
}

fn save_account(path: &PathBuf, account: &Account) -> std::io::Result<()> {
    let text = serde_json::json!({
        "accountName": account.account_name,
        "refreshToken": account.refresh_token,
    })
    .to_string();
    std::fs::write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn sign_in() -> Result<Account, Error> {
    hydra_steam::qr::sign_in(&Cancel::new(), |event| match event {
        QrEvent::Code(url) => {
            let code = qrcode::QrCode::new(url.as_bytes()).expect("a QR code for the URL");
            let drawn = code
                .render::<qrcode::render::unicode::Dense1x2>()
                .quiet_zone(true)
                .build();
            println!("{drawn}");
            println!("Scan this with the Steam mobile app (Steam Guard tab, scan icon).");
            println!("Steam replaces the code every 30 seconds or so; a new one prints here.");
            println!("Or open: {url}");
        }
        QrEvent::Scanned => println!("Scanned: approve the sign-in in the Steam app."),
    })
}

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

fn main() {
    let args = parse_args();
    if !args.library.join("steamapps").is_dir() {
        eprintln!(
            "{} has no steamapps folder: pass the Steam library folder",
            args.library.display()
        );
        std::process::exit(2);
    }
    std::fs::create_dir_all(&args.state).expect("the state folder");
    let signin = args.state.join("signin.json");
    let account = match saved_account(&signin) {
        Some(account) => {
            println!("Using the saved sign-in for {}.", account.account_name);
            account
        }
        None => match sign_in() {
            Ok(account) => {
                save_account(&signin, &account).expect("saving the sign-in");
                println!("Signed in as {}.", account.account_name);
                account
            }
            Err(error) => {
                eprintln!("sign-in failed: {error}");
                std::process::exit(1);
            }
        },
    };

    let request = Request {
        app_id: args.app,
        account_name: account.account_name.clone(),
        refresh_token: account.refresh_token.clone(),
        steam_id: account.steam_id,
        library: args.library.clone(),
        state_dir: args.state.join("apps").join(args.app.to_string()),
        branch: args.branch.clone(),
        language: args.language.clone(),
        owned_dlc: HashSet::new(),
        find_owned_dlc: true,
        verify: args.verify,
        cell_id: 0,
    };
    let progress = Arc::new(Progress::default());
    let printer = {
        let progress = progress.clone();
        std::thread::spawn(move || {
            let mut last = 0;
            loop {
                let snapshot = progress.snapshot();
                let speed = megabytes(snapshot.bytes_done.saturating_sub(last));
                last = snapshot.bytes_done;
                println!(
                    "{:?}: {:.1}% ({:.0} / {:.0} MB, {} / {} files, {speed:.1} MB/s)",
                    snapshot.stage,
                    snapshot.fraction() * 100.0,
                    megabytes(snapshot.bytes_done),
                    megabytes(snapshot.bytes_total),
                    snapshot.files_done,
                    snapshot.files_total,
                );
                if snapshot.stage == Stage::Done {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        })
    };
    match install::install(&request, &progress, &Cancel::new()) {
        Ok(outcome) => {
            let _ = printer.join();
            println!();
            println!(
                "Installed build {} ({:.0} MB)",
                outcome.build_id,
                megabytes(outcome.size)
            );
            println!("  files:       {}", outcome.install_dir.display());
            println!("  appmanifest: {}", outcome.appmanifest.display());
            for depot in &outcome.depots {
                println!("  depot {} manifest {}", depot.depot, depot.manifest);
            }
            println!();
            println!("Now start Steam and check:");
            println!("  1. The game shows as installed, with no download or update queued.");
            println!("  2. Properties > Installed Files > Verify integrity finds nothing to fix.");
            println!(
                "  3. It launches from Steam (and from Hydra, through steam://rungameid/{}).",
                args.app
            );
            println!("  4. Run this again with Steam open: Steam picks the change up or not?");
        }
        Err(error) => {
            eprintln!("install failed ({}): {error}", error.code());
            std::process::exit(1);
        }
    }
}
