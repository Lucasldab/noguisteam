// cover.rs — Cover art: download/cache plus in-layout rendering via ratatui-image
//
// ratatui-image picks the best protocol the terminal supports (kitty, sixel,
// iTerm2, or unicode half-blocks) and handles tmux passthrough, so the cover
// is an ordinary widget drawn inside the ratatui layout.

use ratatui::{layout::Rect, Frame};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, StatefulImage};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};

/// Decoded images kept in memory.
const LOADED_MAX: usize = 8;

/// Where to download an image from.
#[derive(Clone)]
enum Source {
    /// The app's header, tried at every place Steam may keep it.
    Header(u32),
    Url(String),
}

pub struct ImageRenderer {
    picker:    Picker,
    cache_dir: PathBuf,
    /// Decoded images by cache key: the ones on screen and a few recent ones.
    loaded:    HashMap<String, StatefulProtocol>,
    client:    reqwest::blocking::Client,
    /// Keys we've already determined have no usable artwork. Avoids
    /// hammering the CDN every frame for genuinely-missing games.
    failed:    Arc<Mutex<HashSet<String>>>,
    /// Keys currently being downloaded in a background worker thread.
    in_flight: Arc<Mutex<HashSet<String>>>,
    /// Set by a worker when its download ends, so the UI knows to redraw.
    finished:  Arc<AtomicBool>,
}

impl ImageRenderer {
    pub fn new(client: reqwest::blocking::Client, picker: Picker) -> Self {
        let cache_dir = cache_dir();
        let _ = std::fs::create_dir_all(&cache_dir);
        Self {
            picker,
            cache_dir,
            loaded:    HashMap::new(),
            client,
            failed:    Arc::new(Mutex::new(HashSet::new())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            finished:  Arc::new(AtomicBool::new(false)),
        }
    }

    /// True once after any cover download has ended since the last call.
    pub fn take_finished(&self) -> bool {
        self.finished.swap(false, Ordering::AcqRel)
    }

    /// Draw the game header image into `area`.
    ///
    /// If the image isn't cached yet, kicks off a background fetch and draws
    /// nothing; a later frame picks the file up once it exists.
    pub fn render(&mut self, f: &mut Frame, app_id: u32, area: Rect) {
        self.render_from(f, app_id.to_string(), Source::Header(app_id), area);
    }

    /// Like `render`, for an image at a known address.
    pub fn render_url(&mut self, f: &mut Frame, url: &str, area: Rect) {
        self.render_from(f, url_key(url), Source::Url(url.into()), area);
    }

    fn render_from(&mut self, f: &mut Frame, key: String, source: Source, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        if !self.loaded.contains_key(&key) {
            let path = self.cache_dir.join(format!("{key}.jpg"));
            if !path.exists() {
                if !self.failed.lock().map(|f| f.contains(&key)).unwrap_or(false) {
                    self.spawn_fetch(key, source, path);
                }
                return;
            }
            match image::open(&path) {
                Ok(img) => {
                    if self.loaded.len() >= LOADED_MAX { self.loaded.clear(); }
                    self.loaded.insert(key.clone(), self.picker.new_resize_protocol(img));
                }
                Err(_) => {
                    // Corrupt cache entry: drop it so a later pass can refetch.
                    let _ = std::fs::remove_file(&path);
                    return;
                }
            }
        }

        if let Some(protocol) = self.loaded.get_mut(&key) {
            f.render_stateful_widget(StatefulImage::default(), area, protocol);
        }
    }

    fn spawn_fetch(&self, key: String, source: Source, dest: PathBuf) {
        {
            let mut g = match self.in_flight.lock() { Ok(g) => g, Err(_) => return };
            if !g.insert(key.clone()) { return; } // already fetching
        }
        let client     = self.client.clone();
        let failed     = Arc::clone(&self.failed);
        let in_flight  = Arc::clone(&self.in_flight);
        let finished   = Arc::clone(&self.finished);
        std::thread::spawn(move || {
            let result = match source {
                Source::Header(app_id) => fetch_header(&client, app_id, &dest),
                Source::Url(url)       => try_fetch(&client, &url, &dest),
            };
            if result.is_err() {
                if let Ok(mut f) = failed.lock() { f.insert(key.clone()); }
            }
            if let Ok(mut g) = in_flight.lock() { g.remove(&key); }
            finished.store(true, Ordering::Release);
        });
    }
}

// ─────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────

/// Cache file name for an image address: its path, without the query, reduced
/// to characters that are safe in a file name.
fn url_key(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let path = path.split_once("/apps/").map_or(path, |(_, rest)| rest);
    path.trim_end_matches(".jpg")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' })
        .collect()
}

fn cache_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache")
        });
    base.join("noguisteam").join("headers")
}

fn fetch_header(client: &reqwest::blocking::Client, app_id: u32, dest: &Path) -> anyhow::Result<()> {
    // Try a chain of CDN variants. Some apps lack header.jpg but have
    // capsule/library art. First validated JPEG wins.
    const VARIANTS: &[&str] = &[
        "header.jpg",
        "capsule_616x353.jpg",
        "library_600x900.jpg",
        "library_hero.jpg",
        "capsule_231x87.jpg",
    ];

    let mut last_err: Option<anyhow::Error> = None;
    for variant in VARIANTS {
        let url = format!(
            "https://cdn.cloudflare.steamstatic.com/steam/apps/{}/{}",
            app_id, variant
        );
        match try_fetch(client, &url, dest) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }

    // Newer apps keep their art under a hashed path
    // (store_item_assets/steam/apps/{id}/{hash}/header.jpg) that only the
    // store API knows; the fixed URLs above 404 for them.
    match store_header_url(client, app_id).and_then(|url| try_fetch(client, &url, dest)) {
        Ok(()) => Ok(()),
        Err(e) => Err(last_err.unwrap_or(e)),
    }
}

/// `header_image` from the store's appdetails API.
fn store_header_url(client: &reqwest::blocking::Client, app_id: u32) -> anyhow::Result<String> {
    let body: serde_json::Value = client
        .get("https://store.steampowered.com/api/appdetails")
        .query(&[("appids", app_id.to_string()), ("filters", "basic".into())])
        .send()?
        .error_for_status()?
        .json()?;
    header_image_from(&body, app_id)
        .ok_or_else(|| anyhow::anyhow!("appdetails has no header_image for {app_id}"))
}

fn header_image_from(body: &serde_json::Value, app_id: u32) -> Option<String> {
    body.get(app_id.to_string())?
        .get("data")?
        .get("header_image")?
        .as_str()
        .map(str::to_string)
}

fn try_fetch(client: &reqwest::blocking::Client, url: &str, dest: &Path) -> anyhow::Result<()> {
    let resp = client.get(url).send()?.error_for_status()?;
    let bytes = resp.bytes()?;

    // JPEG magic: FF D8 FF. Reject HTML 404 bodies and other garbage.
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 || bytes[2] != 0xFF {
        anyhow::bail!("not a JPEG ({} bytes)", bytes.len());
    }

    // Atomic write: temp file + rename so partial downloads never poison cache.
    let tmp = dest.with_extension("jpg.tmp");
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_key_is_a_plain_file_name_per_image() {
        let base = "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps";
        assert_eq!(url_key(&format!("{base}/5/ab12/header.jpg?t=1")), "5-ab12-header");
        assert_eq!(url_key(&format!("{base}/5/ss_9f.600x338.jpg?t=2")), "5-ss_9f-600x338");
        assert_eq!(url_key("https://x/apps/../../etc/a.jpg"), "------etc-a");
    }

    #[test]
    fn header_image_is_read_from_appdetails() {
        let body: serde_json::Value = serde_json::from_str(r#"{"4038320":{"success":true,"data":{
            "header_image":"https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/4038320/5754be/header.jpg?t=1"}}}"#).unwrap();
        assert_eq!(
            header_image_from(&body, 4038320).as_deref(),
            Some("https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/4038320/5754be/header.jpg?t=1"),
        );
        let missing: serde_json::Value = serde_json::from_str(r#"{"1":{"success":false}}"#).unwrap();
        assert_eq!(header_image_from(&missing, 1), None);
    }
}
