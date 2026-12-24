// steam.rs — steamcmd subprocess, library sync, wishlist API

use crate::app::WishlistEntry;
use crate::db::Database;
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

/// Whether the client has a game running. It starts every game under its
/// `reaper` helper, as `reaper SteamLaunch AppId=<id> -- …`.
pub fn is_game_running() -> bool {
    let Ok(out) = Command::new("pgrep").args(["-x", "reaper"]).output() else { return false };
    String::from_utf8_lossy(&out.stdout).split_whitespace().any(|pid| {
        std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| is_game_launch(&c))
    })
}

fn is_game_launch(cmdline: &[u8]) -> bool {
    cmdline.split(|b| *b == 0).any(|arg| arg == b"SteamLaunch")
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

/// Caller supplies the HTTP client so a single connection pool is shared
/// across the app.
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
    let stale_ids: Vec<u32> = conn.prepare("SELECT appid FROM games WHERE installed=1")?
        .query_map([], |r| r.get(0))?
        .filter_map(|r| r.ok())
        .collect();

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
/// What the store's batch lookup says about one app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoreInfo {
    name:         String,
    review_pct:   Option<u32>,
    review_count: u32,
    linux:        bool,
    deck:         u8,
    early_access: bool,
    tag_ids:      Vec<u32>,
    description:  String,
    cover_url:    Option<String>,
    screenshots:  Vec<String>,
    sale_ends:    Option<u64>,
}
#[derive(Deserialize)]
struct StoreItemsResponse {
    response: StoreItems,
}
#[derive(Deserialize)]
struct StoreItems {
    #[serde(default)]
    store_items: Vec<StoreItem>,
}
#[derive(Deserialize)]
struct StoreItem {
    #[serde(default)]
    appid:           u32,
    #[serde(default)]
    name:            String,
    #[serde(default)]
    is_early_access: bool,
    #[serde(default)]
    platforms:       StorePlatforms,
    #[serde(default)]
    reviews:         StoreReviews,
    #[serde(default)]
    tagids:          Vec<u32>,
    #[serde(default)]
    basic_info:      StoreBasicInfo,
    #[serde(default)]
    assets:          StoreAssets,
    #[serde(default)]
    screenshots:     StoreScreenshots,
    #[serde(default)]
    best_purchase_option: StorePurchase,
}
#[derive(Deserialize, Default)]
struct StorePurchase {
    #[serde(default)]
    active_discounts: Vec<StoreDiscount>,
}
#[derive(Deserialize)]
struct StoreDiscount {
    discount_end_date: Option<u64>,
}
#[derive(Deserialize, Default)]
struct StoreBasicInfo {
    #[serde(default)]
    short_description: String,
}
#[derive(Deserialize, Default)]
struct StoreAssets {
    /// `steam/apps/1/${FILENAME}?t=2`
    #[serde(default)]
    asset_url_format: String,
    header:           Option<String>,
}
#[derive(Deserialize, Default)]
struct StoreScreenshots {
    #[serde(default)]
    all_ages_screenshots: Vec<StoreScreenshot>,
}
#[derive(Deserialize)]
struct StoreScreenshot {
    filename: String,
}
#[derive(Deserialize)]
struct TagListResponse {
    response: TagList,
}
#[derive(Deserialize)]
struct TagList {
    #[serde(default)]
    tags: Vec<StoreTag>,
}
#[derive(Deserialize)]
struct StoreTag {
    tagid: u32,
    name:  String,
}
#[derive(Deserialize, Default)]
struct StorePlatforms {
    #[serde(default)]
    steamos_linux: bool,
    #[serde(default)]
    steam_deck_compat_category: u8,
}
#[derive(Deserialize, Default)]
struct StoreReviews {
    summary_filtered: Option<StoreReviewSummary>,
}
#[derive(Deserialize)]
struct StoreReviewSummary {
    #[serde(default)]
    review_count:     u32,
    #[serde(default)]
    percent_positive: u32,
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
    amount:   f64,
    #[serde(default)]
    currency: String,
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

    let wl: WishlistResponse = client
        .get("https://api.steampowered.com/IWishlistService/GetWishlist/v1")
        .query(&[("key", &config.api_key), ("steamid", &config.steam_id)])
        .send()?
        .json()?;

    let app_ids: Vec<u32> = wl.response.items.iter().map(|i| i.appid).collect();
    if app_ids.is_empty() {
        return Ok(vec![]);
    }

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

    // ITAD takes at most 200 IDs per request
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

    // Names, reviews and Linux support, for the games on sale only.
    let on_sale: Vec<u32> = price_items.iter()
        .filter(|i| !i.deals.is_empty())
        .filter_map(|i| itad_to_steam.get(&i.id).copied())
        .collect();
    let store = fetch_store_info(client, &on_sale, &config.country);
    let names = resolve_names(&on_sale, db, &store);
    let tags = fetch_tag_names(client);

    let mut results = Vec::new();
    for item in price_items {
        let Some(best) = item.deals.iter()
            .min_by(|a, b| a.price.amount.total_cmp(&b.price.amount)) else { continue };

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

        let info = store.get(&steam_appid).cloned().unwrap_or_default();

        results.push(WishlistEntry {
            app_id:           steam_appid,
            name,
            current_price:    current,
            regular_price:    best.regular.amount,
            currency:         best.price.currency.clone(),
            sale_ends:        info.sale_ends,
            discount_percent: best.cut,
            deal_tag,
            store_low,
            historical_low,
            url,
            review_pct:       info.review_pct,
            review_count:     info.review_count,
            linux:            info.linux,
            deck:             info.deck,
            early_access:     info.early_access,
            tags:             info.tag_ids.iter().filter_map(|id| tags.get(id).cloned()).collect(),
            description:      info.description,
            cover_url:        info.cover_url,
            screenshots:      info.screenshots,
        });
    }

    Ok(results)
}

/// Maps each appid to a display name: the library's, then the store's, then one
/// cached from an earlier refresh. Store names are cached for when it is down.
fn resolve_names(
    app_ids: &[u32],
    db: &Database,
    store: &std::collections::HashMap<u32, StoreInfo>,
) -> std::collections::HashMap<u32, String> {
    app_ids.iter().map(|&appid| {
        let cached = db.cached_app_name(appid);
        let from_store = store.get(&appid).map(|i| i.name.clone());
        if let Some(name) = from_store.as_ref().filter(|n| Some(*n) != cached.as_ref()) {
            let _ = db.cache_app_name(appid, name);
        }
        let name = db.name_for(appid)
            .or(from_store)
            .or(cached)
            .unwrap_or_else(|| format!("AppID {}", appid));
        (appid, name)
    }).collect()
}

/// Looks up many apps per request. A failed batch is left out: prices are still
/// worth showing without reviews.
fn fetch_store_info(
    client: &reqwest::blocking::Client,
    app_ids: &[u32],
    country: &str,
) -> std::collections::HashMap<u32, StoreInfo> {
    // The query travels in the URL, so keep each batch well under URL limits.
    const STORE_CHUNK: usize = 100;
    app_ids.chunks(STORE_CHUNK)
        .filter_map(|chunk| {
            let query = serde_json::json!({
                "ids": chunk.iter().map(|id| serde_json::json!({ "appid": id })).collect::<Vec<_>>(),
                "context": { "language": "english", "country_code": country },
                "data_request": { 
                    "include_reviews": true, "include_platforms": true, "include_release": true,
                    "include_basic_info": true, "include_assets": true, "include_screenshots": true,
                    "include_tag_count": 6,
                },
            });
            let text = client
                .get("https://api.steampowered.com/IStoreBrowseService/GetItems/v1/")
                .query(&[("input_json", query.to_string())])
                .send().ok()?
                .error_for_status().ok()?
                .text().ok()?;
            parse_store_info(&text).ok()
        })
        .flatten()
        .collect()
}

/// Names of the store's tags; empty when the lookup fails.
fn fetch_tag_names(client: &reqwest::blocking::Client) -> std::collections::HashMap<u32, String> {
    client.get("https://api.steampowered.com/IStoreService/GetTagList/v1/")
        .query(&[("language", "english")])
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json::<TagListResponse>())
        .map(|b| b.response.tags.into_iter().map(|t| (t.tagid, t.name)).collect())
        .unwrap_or_default()
}

const STORE_ASSETS: &str = "https://shared.akamai.steamstatic.com/store_item_assets";
/// Screenshots kept per game.
const SCREENSHOTS: usize = 5;

fn parse_store_info(text: &str) -> Result<Vec<(u32, StoreInfo)>> {
    let body: StoreItemsResponse = serde_json::from_str(text)?;
    Ok(body.response.store_items.into_iter()
        .filter(|i| i.appid != 0 && !i.name.is_empty()) // unknown apps come back as 0
        .map(|i| {
            let reviews = i.reviews.summary_filtered.filter(|r| r.review_count > 0);
            (i.appid, StoreInfo {
                name:         i.name,
                review_pct:   reviews.as_ref().map(|r| r.percent_positive),
                review_count: reviews.as_ref().map_or(0, |r| r.review_count),
                linux:        i.platforms.steamos_linux,
                deck:         i.platforms.steam_deck_compat_category,
                early_access: i.is_early_access,
                tag_ids:      i.tagids,
                sale_ends:    i.best_purchase_option.active_discounts.iter()
                    .filter_map(|d| d.discount_end_date).min(),
                description:  i.basic_info.short_description.trim().to_string(),
                cover_url:    i.assets.header
                    .filter(|_| !i.assets.asset_url_format.is_empty())
                    .map(|h| format!("{STORE_ASSETS}/{}", i.assets.asset_url_format.replace("${FILENAME}", &h))),
                screenshots:  i.screenshots.all_ages_screenshots.iter()
                    .take(SCREENSHOTS)
                    .map(|s| format!("{STORE_ASSETS}/{}", s.filename.replacen(".jpg", ".600x338.jpg", 1)))
                    .collect(),
            })
        })
        .collect())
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
        return "🔁 1-Year Low".into();
    }
    "🏷  On Sale".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaunch_keeps_only_the_listed_client_settings() {
        let environ = b"HOME=/home/u\0STEAM_FORCE_DESKTOPUI_SCALING=1.5\0STEAM_RUNTIME=1\0TOKEN=x=y\0";
        assert_eq!(client_env(environ), [("STEAM_FORCE_DESKTOPUI_SCALING".to_string(), "1.5".to_string())]);
        assert!(client_env(b"").is_empty());
    }

    #[test]
    fn a_running_game_is_recognised_by_steams_launch_helper() {
        assert!(is_game_launch(b"/home/u/.local/share/Steam/ubuntu12_32/reaper\0SteamLaunch\0AppId=10\0--\0game\0"));
        assert!(!is_game_launch(b"reaper\0--config\0x\0"));
    }

    #[test]
    fn acf_size_is_read_from_manifest() {
        let acf = "\"AppState\"\n{\n\t\"appid\"\t\t\"570\"\n\t\"SizeOnDisk\"\t\t\"123456789\"\n}\n";
        assert_eq!(parse_acf_size(acf), Some(123_456_789));
        assert_eq!(parse_acf_size("\"AppState\"\n{\n}\n"), None);
    }

    #[test]
    fn names_come_from_library_then_store_then_cache() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        db.conn().execute(
            "INSERT INTO games (appid, name, playtime_forever, last_played, installed) VALUES (10, 'Owned', 0, 0, 0)",
            [],
        ).unwrap();
        let wished = StoreInfo { name: "Wished".into(), ..Default::default() };
        let store = std::collections::HashMap::from([(20, wished)]);

        let names = resolve_names(&[10, 20, 30], &db, &store);
        assert_eq!(names[&10], "Owned");
        assert_eq!(names[&20], "Wished");
        assert_eq!(names[&30], "AppID 30");

        // Store unreachable on the next refresh: the cached name is used.
        let names = resolve_names(&[20], &db, &std::collections::HashMap::new());
        assert_eq!(names[&20], "Wished");
    }

    #[test]
    fn store_info_is_read_and_unknown_apps_are_skipped() {
        let info = parse_store_info(r#"{"response":{"store_items":[
            {"appid":5,"name":"Early","is_early_access":true,
             "reviews":{"summary_filtered":{"review_count":200,"percent_positive":66}},
             "platforms":{"windows":true,"steamos_linux":true,"steam_deck_compat_category":3},
             "best_purchase_option":{"active_discounts":[{"discount_end_date":1799085600}]},
             "tagids":[19,122],"basic_info":{"short_description":"Dig. "},
             "assets":{"asset_url_format":"steam/apps/5/${FILENAME}?t=1","header":"ab/header.jpg"},
             "screenshots":{"all_ages_screenshots":[{"filename":"steam/apps/5/ss_1.jpg?t=1","ordinal":1}]}},
            {"appid":6,"name":"Bare","platforms":{"windows":true},"reviews":{}},
            {"id":999999999,"success":15,"name":"","appid":0}]}}"#).unwrap();
        assert_eq!(info, [
            (5, StoreInfo { name: "Early".into(), review_pct: Some(66), review_count: 200, linux: true, deck: 3, early_access: true,
                sale_ends: Some(1_799_085_600), tag_ids: vec![19, 122], description: "Dig.".into(),
                cover_url: Some(format!("{STORE_ASSETS}/steam/apps/5/ab/header.jpg?t=1")),
                screenshots: vec![format!("{STORE_ASSETS}/steam/apps/5/ss_1.600x338.jpg?t=1")] }),
            (6, StoreInfo { name: "Bare".into(), ..Default::default() }),
        ]);
        assert!(parse_store_info(r#"{"response":{}}"#).unwrap().is_empty());
    }

    #[test]
    fn human_bytes_units() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(10 * 1024u64.pow(3)), "10.0 GB");
    }
}
