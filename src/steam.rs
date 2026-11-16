// steam.rs — steamcmd subprocess, library sync, wishlist API

use crate::app::{InstallMsg, WishlistEntry};
use crate::db::Database;
use crate::steamcmd::CmdHome;
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;

// ─────────────────────────────────────────────
// Config (from .env)
// ─────────────────────────────────────────────
#[derive(Clone)]
pub struct SteamConfig {
    pub api_key:   String,
    pub steam_id:  String,
    /// steamcmd login name. Its session is cached by `noguisteam login`; no
    /// password is ever stored or passed on a command line.
    pub username:  String,
    pub itad_key:  Option<String>,
    pub country:   String,
    pub steamcmd:  PathBuf,
    pub steamlib:  PathBuf,
    /// steamcmd's own Steam directory, apart from the client's.
    pub steamcmd_home: PathBuf,
    pub auto_sync: bool,
}

impl SteamConfig {
    /// Build from the environment (main() has already loaded the settings
    /// file). STEAM_ID and STEAM_USERNAME default to the account the local
    /// Steam client last logged in with. `settings` names the file in errors.
    pub fn from_env(settings: &Path, steamcmd_home: PathBuf) -> Result<Self> {
        let var = |k: &str| std::env::var(k).ok().filter(|s| !s.trim().is_empty());
        let local = crate::setup::local_steam_account();
        let missing = |what: &str| anyhow!(
            "{what} is not set and no Steam client login was found — set it in {}",
            settings.display()
        );

        Ok(Self {
            api_key:     var("STEAM_API_KEY").ok_or_else(|| anyhow!(
                            "STEAM_API_KEY is empty — get one at https://steamcommunity.com/dev/apikey \
                             and put it in {}", settings.display()))?,
            steam_id:    var("STEAM_ID").or_else(|| local.as_ref().map(|l| l.0.clone()))
                            .ok_or_else(|| missing("STEAM_ID"))?,
            username:    var("STEAM_USERNAME").or_else(|| local.as_ref().map(|l| l.1.clone()))
                            .ok_or_else(|| missing("STEAM_USERNAME"))?,
            itad_key:    var("ITAD_KEY"),
            country:     var("COUNTRY").unwrap_or_else(|| "US".into()),
            steamcmd:    PathBuf::from(var("STEAMCMD").unwrap_or_else(|| "steamcmd".into())),
            steamlib:    client_steamapps(),
            steamcmd_home,
            auto_sync:   matches!(
                std::env::var("AUTO_SYNC").unwrap_or_default().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
        })
    }
}

/// The Steam client's library, where games go and the client looks for them.
pub fn client_steamapps() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(format!("{home}/.steam/steam/steamapps"))
}

/// steamcmd's own directory, laid out and ready to run. Shares the steamcmd
/// binary the AUR wrapper already installed, if any, instead of a second copy.
pub fn cmd_home(steamcmd_home: &Path, steamlib: &Path) -> Result<CmdHome> {
    let home = CmdHome::new(steamcmd_home.to_path_buf());
    let shared = std::env::var("HOME").ok()
        .map(|h| PathBuf::from(h).join(".steam/steamcmd"))
        .filter(|p| p.is_dir());
    home.prepare(steamlib, shared.as_deref())?;
    Ok(home)
}

/// What `noguisteam login` needs: the steamcmd binary and the login name
/// (STEAM_USERNAME, else the local Steam client's account). No API key.
pub fn login_target(settings: &Path) -> Result<(PathBuf, String)> {
    let var = |k: &str| std::env::var(k).ok().filter(|s| !s.trim().is_empty());
    let username = var("STEAM_USERNAME")
        .or_else(|| crate::setup::local_steam_account().map(|l| l.1))
        .ok_or_else(|| anyhow!(
            "STEAM_USERNAME is not set and no Steam client login was found — set it in {}",
            settings.display()
        ))?;
    Ok((PathBuf::from(var("STEAMCMD").unwrap_or_else(|| "steamcmd".into())), username))
}

/// steamcmd `+login` arguments: the user name only, so steamcmd uses the
/// session cached by `noguisteam login`. stdin is closed, so a missing cache
/// fails instead of hanging on a password prompt.
fn login_args(config: &SteamConfig) -> Vec<String> {
    vec!["+login".to_string(), config.username.clone()]
}

/// Shown when steamcmd fails: the usual cause is no cached login yet.
const LOGIN_HINT: &str = "if steamcmd needs to log in, run `noguisteam login` in a terminal once";

/// Error for a steamcmd that could not be started.
fn launch_error(config: &SteamConfig) -> String {
    format!(
        "could not run {} — install steamcmd (Arch: AUR `steamcmd`) or set STEAMCMD",
        config.steamcmd.display()
    )
}

/// Bytes free on the filesystem holding `path`. Uses `df -B1` to avoid pulling
/// in a libc/nix dependency. Returns None if df is unavailable or output is
/// unparseable.
pub fn free_bytes_for(path: &Path) -> Option<u64> {
    let out = Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() { return None; }
    let text = String::from_utf8_lossy(&out.stdout);
    // Format:
    //   Avail
    //   123456789
    text.lines().nth(1)?.trim().parse::<u64>().ok()
}

/// Best-effort install size estimate. Steam's store API returns size as a
/// localized free-text string ("Storage: 50 GB") that we can't parse robustly,
/// so we use a coarse heuristic: median SizeOnDisk of currently-installed
/// games (in bytes), or a 10 GB fallback when nothing is installed.
pub fn installed_median_size(steamlib: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(steamlib) else { return 10 * 1024u64.pow(3); };
    let mut sizes: Vec<u64> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("appmanifest_") || !name.ends_with(".acf") { continue; }
        let path = entry.path();
        let Ok(text) = std::fs::read_to_string(&path) else { continue; };
        if let Some(size) = parse_acf_size(&text) {
            sizes.push(size);
        }
    }
    if sizes.is_empty() { return 10 * 1024u64.pow(3); }
    sizes.sort_unstable();
    sizes[sizes.len() / 2]
}

fn parse_acf_size(text: &str) -> Option<u64> {
    // VDF lines look like: "\t\"SizeOnDisk\"\t\t\"1234567\""
    for line in text.lines() {
        let l = line.trim();
        if !l.starts_with("\"SizeOnDisk\"") { continue; }
        // Split out the quoted value at end of line.
        let last_quote_end = l.rfind('"')?;
        let pre = &l[..last_quote_end];
        let last_quote_start = pre.rfind('"')?;
        return l[last_quote_start + 1 .. last_quote_end].parse::<u64>().ok();
    }
    None
}

/// On-disk byte size of an installed game, from its appmanifest.
pub fn game_size_on_disk(steamlib: &Path, app_id: u32) -> Option<u64> {
    let path = steamlib.join(format!("appmanifest_{}.acf", app_id));
    let text = std::fs::read_to_string(&path).ok()?;
    parse_acf_size(&text)
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 { v /= 1024.0; i += 1; }
    if i == 0 { format!("{} {}", n, UNITS[i]) } else { format!("{:.1} {}", v, UNITS[i]) }
}

// ─────────────────────────────────────────────
// Install / Uninstall
// ─────────────────────────────────────────────

/// Strip ANSI escape sequences and progress-bar carriage returns from a line
/// of steamcmd output. Steamcmd uses `\r` to redraw progress in place, so a
/// single `\n`-terminated line can carry many overwritten frames plus CSI
/// codes; rendering that raw produces visible garbage in the popup.
fn sanitize_line(input: &str) -> String {
    let frame = input.rsplit('\r').next().unwrap_or(input);

    let mut out = String::with_capacity(frame.len());
    let mut chars = frame.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // Drop ANSI CSI sequence: ESC [ ... <final byte 0x40..=0x7E>.
                if chars.next() == Some('[') {
                    for b in chars.by_ref() {
                        if matches!(b, '\x40'..='\x7e') { break; }
                    }
                }
            }
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

/// Settings people start Steam with from a shell alias or function (UI
/// scaling). A relaunch without them comes back looking different.
const CLIENT_ENV: &[&str] = &["STEAM_FORCE_DESKTOPUI_SCALING"];

/// The `CLIENT_ENV` entries of a /proc/<pid>/environ; nothing else is read out.
fn client_env(environ: &[u8]) -> Vec<(String, String)> {
    environ.split(|b| *b == 0)
        .filter_map(|kv| std::str::from_utf8(kv).ok()?.split_once('='))
        .filter(|(k, _)| CLIENT_ENV.contains(k))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The running Steam client's `CLIENT_ENV` settings, read before it shuts down.
fn running_client_env() -> Vec<(String, String)> {
    let Ok(out) = Command::new("pgrep").args(["-o", "-x", "steam"]).output() else { return vec![] };
    let pid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if pid.is_empty() {
        return vec![];
    }
    std::fs::read(format!("/proc/{pid}/environ")).map(|e| client_env(&e)).unwrap_or_default()
}

/// Returns true if a `steam` process is currently running on this machine.
fn is_steam_running() -> bool {
    Command::new("pgrep")
        .args(["-x", "steam"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// If Steam is running, ask it to shut down gracefully and relaunch silently.
/// Needed after every steamcmd login, whatever its outcome: steamcmd logging
/// in kicks the client off ("Session Replaced") and the client never logs back
/// in by itself, so games launched afterwards run without achievements. The
/// restart also makes the client re-scan `steamapps/`, so an installed or
/// removed game shows up in the library. `say` reports progress to the user.
pub fn restart_steam_if_running(say: &dyn Fn(&str)) {
    if !is_steam_running() {
        return;
    }
    say("🔄 Restarting Steam so it logs back in and sees any change…");
    let env = running_client_env();

    let _ = Command::new("steam")
        .arg("-shutdown")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .status();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while is_steam_running() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    // Its own process group, so quitting noguisteam or closing its terminal leaves Steam running.
    use std::os::unix::process::CommandExt;
    let _ = Command::new("steam")
        .arg("-silent")
        .envs(env)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Runs a steamcmd command with stdin closed, sending each cleaned stdout line
/// to `tx` as it arrives, and returns its exit status.
fn run_streaming(mut cmd: Command, tx: &Sender<InstallMsg>) -> std::io::Result<std::process::ExitStatus> {
    use std::io::{BufRead, BufReader};
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()?;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let cleaned = sanitize_line(&line);
            if !cleaned.is_empty() {
                let _ = tx.send(InstallMsg::Line(cleaned));
            }
        }
    }
    child.wait()
}

/// Sends `line` to the install popup.
fn popup(tx: &Sender<InstallMsg>) -> impl Fn(&str) + '_ {
    move |line| { let _ = tx.send(InstallMsg::Line(line.to_string())); }
}

/// Runs steamcmd for install, sending each line of output to `tx` as it arrives.
/// Uses the cached login; Steam Guard may still ask for confirmation in the
/// mobile app (steamcmd waits for it).
pub fn install_game(
    app_id: u32,
    config: &SteamConfig,
    db: &Database,
    tx: Sender<InstallMsg>,
) -> Result<()> {
    let home = cmd_home(&config.steamcmd_home, &config.steamlib)?;
    let result = install_with(&home, app_id, config, db, &tx);
    restart_steam_if_running(&popup(&tx));
    result
}

fn install_with(home: &CmdHome, app_id: u32, config: &SteamConfig, db: &Database, tx: &Sender<InstallMsg>) -> Result<()> {
    let mut args = login_args(config);
    args.extend(["+app_update".into(), app_id.to_string(), "validate".into(), "+quit".into()]);

    let mut cmd = home.command(&config.steamcmd);
    cmd.args(&args);
    let status = run_streaming(cmd, tx).with_context(|| launch_error(config))?;
    if !status.success() {
        return Err(anyhow!("steamcmd exited with {status} — {LOGIN_HINT}"));
    }

    // steamcmd wrote the manifest in its own directory; the client needs it in the library.
    if !home.adopt_manifest(app_id, &config.steamlib)? {
        return Err(anyhow!("Manifest not found after install — Steam may not have recognized the game."));
    }
    db.mark_installed(app_id, true)?;
    Ok(())
}

pub fn uninstall_game(app_id: u32, config: &SteamConfig, db: &Database, tx: &Sender<InstallMsg>) -> Result<()> {
    let home = cmd_home(&config.steamcmd_home, &config.steamlib)?;
    home.lend_manifest(app_id, &config.steamlib)?;
    let result = uninstall_with(&home, app_id, config, db, tx);
    // steamcmd runs from its own folder, so the client isn't told about the
    // removal either; the restart makes it drop the game.
    restart_steam_if_running(&popup(tx));
    result
}

fn uninstall_with(home: &CmdHome, app_id: u32, config: &SteamConfig, db: &Database, tx: &Sender<InstallMsg>) -> Result<()> {
    let mut args = login_args(config);
    args.extend(["+app_uninstall".into(), app_id.to_string(), "+quit".into()]);

    let mut cmd = home.command(&config.steamcmd);
    cmd.args(&args);
    let status = run_streaming(cmd, tx).with_context(|| launch_error(config))?;

    if !status.success() {
        return Err(anyhow!("steamcmd app_uninstall exited with {status} — {LOGIN_HINT}"));
    }

    // steamcmd removed the files and its own copy of the manifest; the
    // library's copy is what the client reads.
    let manifest = config.steamlib.join(format!("appmanifest_{}.acf", app_id));
    if manifest.exists() {
        std::fs::remove_file(&manifest)?;
    }

    db.mark_installed(app_id, false)?;
    Ok(())
}

// ─────────────────────────────────────────────
// Library sync (replaces sync.py)
// ─────────────────────────────────────────────
#[derive(Deserialize)]
struct OwnedGamesResponse {
    response: OwnedGamesInner,
}
#[derive(Deserialize)]
struct OwnedGamesInner {
    #[serde(default)]
    games: Vec<SteamGame>,
}
#[derive(Deserialize)]
struct SteamGame {
    appid:            u32,
    name:             String,
    playtime_forever: u32,
    #[serde(default)]
    rtime_last_played: u64,
}

/// Preferred version — takes the DB path directly. Caller supplies the HTTP
/// client so a single connection pool is shared across the app.
pub fn sync_library_to(client: &reqwest::blocking::Client, config: &SteamConfig, db_path: &Path) -> Result<usize> {
    let resp: OwnedGamesResponse = client
        .get("https://api.steampowered.com/IPlayerService/GetOwnedGames/v1/")
        .query(&[
            ("key",                       config.api_key.as_str()),
            ("steamid",                   config.steam_id.as_str()),
            ("include_appinfo",           "true"),
            ("include_played_free_games", "true"),
            ("include_free_sub",          "true"),
            ("skip_unvetted_apps",        "false"),
        ])
        .send()
        .context("Steam API request failed")?
        .json()
        .context("Failed to parse Steam API response")?;

    let games = resp.response.games;

    // Guard: Steam returns empty response for private profiles or wrong Steam ID.
    // If API returns 0 games but DB already has games, abort to prevent data loss.
    if games.is_empty() {
        let conn = rusqlite::Connection::open(db_path)?;
        let existing: i64 = conn
            .query_row("SELECT COUNT(*) FROM games", [], |r| r.get(0))
            .unwrap_or(0);
        if existing > 0 {
            return Err(anyhow!(
                "Steam API returned 0 games — profile may be private or Steam ID is wrong. \
                 Sync aborted to protect your library ({} games).",
                existing
            ));
        }
    }

    let count = games.len();

    // Schema is owned by Database::migrate; open through it so migrations run.
    let db = Database::open(db_path)?;
    let conn = db.conn();

    let tx = conn.unchecked_transaction()?;
    for g in &games {
        let manifest = config.steamlib.join(format!("appmanifest_{}.acf", g.appid));
        let installed = manifest.exists() as u8;

        conn.execute("
            INSERT OR REPLACE INTO games (appid, name, playtime_forever, last_played, installed)
            VALUES (?1, ?2, ?3, ?4, ?5)
        ", rusqlite::params![
            g.appid, g.name, g.playtime_forever, g.rtime_last_played, installed
        ])?;
    }

    // Clear stale installed flags
    let stale_ids: Vec<u32> = {
        let mut stmt = conn.prepare("SELECT appid FROM games WHERE installed=1")?;
        let ids: Vec<u32> = stmt.query_map([], |r| r.get(0))?
            .filter_map(|r| r.ok())
            .collect();
        ids
    };

    for appid in stale_ids {
        let manifest = config.steamlib.join(format!("appmanifest_{}.acf", appid));
        if !manifest.exists() {
            conn.execute(
                "UPDATE games SET installed=0 WHERE appid=?1",
                rusqlite::params![appid],
            )?;
        }
    }

    tx.commit()?;
    Ok(count)
}

// ─────────────────────────────────────────────
// Wishlist + ITAD (replaces wishlist.py)
// ─────────────────────────────────────────────
const ITAD_STEAM_SHOP_ID: u32 = 61;

#[derive(Deserialize)]
struct WishlistResponse {
    response: WishlistInner,
}
#[derive(Deserialize)]
struct WishlistInner {
    #[serde(default)]
    items: Vec<WishlistItem>,
}
#[derive(Deserialize)]
struct WishlistItem {
    appid: u32,
}
#[derive(Deserialize)]
struct AppDetailsWrapper {
    success: bool,
    data:    Option<AppDetailsData>,
}
#[derive(Deserialize)]
struct AppDetailsData {
    name: String,
}
#[derive(Deserialize)]
struct ItadPriceItem {
    id:     String,
    #[serde(default)]
    deals:  Vec<ItadDeal>,
    #[serde(rename = "historyLow")]
    history_low: Option<ItadHistoryLow>,
}
#[derive(Deserialize)]
struct ItadDeal {
    price:    ItadAmount,
    regular:  ItadAmount,
    cut:      u32,
    url:      Option<String>,
    #[serde(rename = "storeLow")]
    store_low: Option<ItadAmount>,
}
#[derive(Deserialize)]
struct ItadAmount {
    amount: f64,
}
#[derive(Deserialize)]
struct ItadHistoryLow {
    all: Option<ItadAmount>,
    y1:  Option<ItadAmount>,
}

pub fn fetch_wishlist_sales(
    client: &reqwest::blocking::Client,
    config: &SteamConfig,
    db: &Database,
) -> Result<Vec<WishlistEntry>> {
    let itad_key = config.itad_key.as_ref()
        .ok_or_else(|| anyhow!("ITAD_KEY not set in .env"))?;

    // 1. Fetch wishlist
    let wl: WishlistResponse = client
        .get("https://api.steampowered.com/IWishlistService/GetWishlist/v1")
        .query(&[("key", &config.api_key), ("steamid", &config.steam_id)])
        .send()?
        .json()?;

    let app_ids: Vec<u32> = wl.response.items.iter().map(|i| i.appid).collect();
    if app_ids.is_empty() {
        return Ok(vec![]);
    }

    // 2. Resolve names: library DB, then names cached from earlier refreshes;
    //    only appids never seen before hit `appdetails` (rate-limited ~200/day).
    let names = resolve_names(&app_ids, db, |appid| fetch_app_name(client, appid));

    // 3. ITAD ID lookup
    let shop_ids: Vec<String> = app_ids.iter().map(|id| format!("app/{}", id)).collect();
    let itad_lookup_resp = client
        .post(format!("https://api.isthereanydeal.com/lookup/id/shop/{}/v1", ITAD_STEAM_SHOP_ID))
        .query(&[("key", itad_key.as_str())])
        .json(&shop_ids)
        .send()
        .context("ITAD lookup request failed")?;
    let itad_lookup_text = itad_lookup_resp.text().context("ITAD lookup: failed to read body")?;
    let itad_map: std::collections::HashMap<String, Option<String>> =
        serde_json::from_str(&itad_lookup_text)
            .with_context(|| format!("ITAD lookup: failed to decode JSON: {}", &itad_lookup_text[..itad_lookup_text.len().min(500)]))?;

    // steam appid → itad uuid
    let steam_to_itad: std::collections::HashMap<u32, String> = itad_map
        .into_iter()
        .filter_map(|(k, v)| {
            let uuid = v?;
            let appid: u32 = k.trim_start_matches("app/").parse().ok()?;
            Some((appid, uuid))
        })
        .collect();

    let itad_to_steam: std::collections::HashMap<String, u32> = steam_to_itad
        .iter()
        .map(|(k, v)| (v.clone(), *k))
        .collect();

    let itad_ids: Vec<String> = steam_to_itad.values().cloned().collect();

    // 4. Fetch prices — ITAD limit is 200 IDs per request, so chunk
    const ITAD_CHUNK: usize = 200;
    let mut price_items: Vec<ItadPriceItem> = Vec::new();

    for chunk in itad_ids.chunks(ITAD_CHUNK) {
        let prices_resp = client
            .post("https://api.isthereanydeal.com/games/prices/v3")
            .query(&[
                ("key",     itad_key.as_str()),
                ("country", config.country.as_str()),
                ("shops",   &ITAD_STEAM_SHOP_ID.to_string()),
                ("deals",   "1"),
            ])
            .json(&chunk)
            .send()
            .context("ITAD prices request failed")?;
        let prices_text = prices_resp.text().context("ITAD prices: failed to read body")?;
        let mut chunk_items: Vec<ItadPriceItem> =
            serde_json::from_str(&prices_text)
                .with_context(|| format!("ITAD prices: failed to decode JSON: {}", &prices_text[..prices_text.len().min(500)]))?;
        price_items.append(&mut chunk_items);
    }

    // 5. Assemble results
    let mut results = Vec::new();
    for item in price_items {
        if item.deals.is_empty() {
            continue;
        }

        let best = item.deals.iter()
            .min_by(|a, b| a.price.amount.total_cmp(&b.price.amount))
            .ok_or_else(|| anyhow!("No deals found for game despite non-empty check"))?;

        let historical_low = item.history_low.as_ref()
            .and_then(|h| h.all.as_ref())
            .map(|a| a.amount);
        let one_year_low = item.history_low.as_ref()
            .and_then(|h| h.y1.as_ref())
            .map(|a| a.amount);
        let store_low = best.store_low.as_ref().map(|a| a.amount);

        let current = best.price.amount;
        let deal_tag = classify_deal(current, store_low, historical_low, one_year_low);

        let steam_appid = itad_to_steam.get(&item.id).copied().unwrap_or(0);
        let name = names.get(&steam_appid)
            .cloned()
            .unwrap_or_else(|| format!("ITAD:{}", item.id));

        // Steam store URL: prefer ITAD deal URL, fall back to constructed store link
        let url = best.url.clone()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| format!("https://store.steampowered.com/app/{}", steam_appid));

        results.push(WishlistEntry {
            name,
            current_price:    current,
            regular_price:    best.regular.amount,
            discount_percent: best.cut,
            deal_tag,
            store_low,
            historical_low,
            url,
        });
    }

    Ok(results)
}

/// Maps each appid to a display name, calling `fetch` only for appids that are
/// neither in the library nor in the name cache. Fetched names are cached.
fn resolve_names(
    app_ids: &[u32],
    db: &Database,
    mut fetch: impl FnMut(u32) -> Option<String>,
) -> std::collections::HashMap<u32, String> {
    app_ids.iter().map(|&appid| {
        let name = db.name_for(appid)
            .or_else(|| db.cached_app_name(appid))
            .or_else(|| {
                let name = fetch(appid)?;
                let _ = db.cache_app_name(appid, &name);
                Some(name)
            })
            .unwrap_or_else(|| format!("AppID {}", appid));
        (appid, name)
    }).collect()
}

fn fetch_app_name(client: &reqwest::blocking::Client, appid: u32) -> Option<String> {
    let url = format!(
        "https://store.steampowered.com/api/appdetails?appids={}&filters=basic",
        appid
    );
    let mut map = client.get(&url).send().ok()?
        .json::<std::collections::HashMap<String, AppDetailsWrapper>>().ok()?;
    let wrapper = map.remove(&appid.to_string())?;
    if !wrapper.success {
        return None;
    }
    wrapper.data.map(|d| d.name)
}

fn classify_deal(
    current:      f64,
    store_low:    Option<f64>,
    hist_low:     Option<f64>,
    one_year_low: Option<f64>,
) -> String {
    if store_low.is_some_and(|l| current <= l) {
        return "🔥 Steam All-Time Low".into();
    }
    if hist_low.is_some_and(|l| current <= l) {
        return "🏆 Cross-Store Low".into();
    }
    if one_year_low.is_some_and(|l| current <= l) {
        return "🔁 Matching Lowest".into();
    }
    "🏷  On Sale".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> SteamConfig {
        SteamConfig {
            api_key: "k".into(), steam_id: "1".into(), username: "me".into(),
            itad_key: None, country: "US".into(), steamcmd: "steamcmd".into(),
            steamlib: PathBuf::from("/nonexistent"), steamcmd_home: PathBuf::from("/nonexistent"),
            auto_sync: false,
        }
    }

    #[test]
    fn relaunch_keeps_only_the_listed_client_settings() {
        let environ = b"HOME=/home/u\0STEAM_FORCE_DESKTOPUI_SCALING=1.5\0STEAM_RUNTIME=1\0TOKEN=x=y\0";
        assert_eq!(client_env(environ), [("STEAM_FORCE_DESKTOPUI_SCALING".to_string(), "1.5".to_string())]);
        assert!(client_env(b"").is_empty());
    }

    #[test]
    fn steamcmd_output_is_streamed_and_the_status_returned() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut c = Command::new("sh");
        c.args(["-c", "echo 'Removing app'; echo; printf 'ERROR! no manifest\\r\\n'; exit 3"]);
        let status = run_streaming(c, &tx).unwrap();
        assert_eq!(status.code(), Some(3));
        let lines: Vec<String> = rx.try_iter().map(|m| match m {
            InstallMsg::Line(l) => l,
            other => panic!("unexpected {other:?}"),
        }).collect();
        assert_eq!(lines, ["Removing app", "ERROR! no manifest"]);
    }

    #[test]
    fn login_never_passes_a_password() {
        assert_eq!(login_args(&config()), ["+login", "me"]);
    }

    #[test]
    fn sanitize_keeps_last_progress_frame_without_escapes() {
        let raw = " Update state (0x61) downloading, progress: 1.00\r\x1b[0m Update state (0x61) downloading, progress: 42.17\t(1 / 2)";
        assert_eq!(sanitize_line(raw), "Update state (0x61) downloading, progress: 42.17 (1 / 2)");
    }

    #[test]
    fn acf_size_is_read_from_manifest() {
        let acf = "\"AppState\"\n{\n\t\"appid\"\t\t\"570\"\n\t\"SizeOnDisk\"\t\t\"123456789\"\n}\n";
        assert_eq!(parse_acf_size(acf), Some(123_456_789));
        assert_eq!(parse_acf_size("\"AppState\"\n{\n}\n"), None);
    }

    #[test]
    fn wishlist_names_are_fetched_once_then_cached() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        db.conn().execute(
            "INSERT INTO games (appid, name, playtime_forever, last_played, installed) VALUES (10, 'Owned', 0, 0, 0)",
            [],
        ).unwrap();

        let mut fetched = Vec::new();
        let names = resolve_names(&[10, 20, 30], &db, |id| {
            fetched.push(id);
            (id == 20).then(|| "Wished".to_string())
        });
        assert_eq!(fetched, [20, 30]);
        assert_eq!(names[&10], "Owned");
        assert_eq!(names[&20], "Wished");
        assert_eq!(names[&30], "AppID 30");

        // Next refresh: 20 comes from the cache; only the unresolved 30 and the
        // genuinely new 40 are looked up.
        let mut fetched = Vec::new();
        let names = resolve_names(&[10, 20, 30, 40], &db, |id| { fetched.push(id); None });
        assert_eq!(fetched, [30, 40]);
        assert_eq!(names[&20], "Wished");
    }

    #[test]
    fn human_bytes_units() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(10 * 1024u64.pow(3)), "10.0 GB");
    }
}
