// app.rs — Central application state

use crate::steamcmd::{Queue, Task};
use crate::db::{Database, Game};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use std::path::PathBuf;

// ─────────────────────────────────────────────
// Tabs
// ─────────────────────────────────────────────
#[derive(Debug, Clone, PartialEq)]
pub enum Tab {
    Library,
    Wishlist,
    Stats,
}

impl Tab {
    pub fn titles() -> Vec<&'static str> {
        vec!["  Library  ", "  Wishlist  ", "  Stats  "]
    }

    pub fn index(&self) -> usize {
        match self {
            Tab::Library  => 0,
            Tab::Wishlist => 1,
            Tab::Stats    => 2,
        }
    }

    pub fn from_index(i: usize) -> Self {
        match i {
            0 => Tab::Library,
            1 => Tab::Wishlist,
            _ => Tab::Stats,
        }
    }
}

// ─────────────────────────────────────────────
// Install progress
// ─────────────────────────────────────────────
/// Lines kept for the popup; 50GB games emit thousands.
pub const INSTALL_OUTPUT_CAP: usize = 200;

/// What an install or uninstall thread sends. Only `Finished` decides the
/// outcome: steamcmd output often says "error" or "failed" about harmless things.
#[derive(Debug, Clone)]
pub enum InstallMsg {
    /// This task's turn has come; what follows is about it.
    Started(Task),
    /// One line of steamcmd output.
    Line(String),
    /// Something noguisteam itself is doing; also shown in the progress line.
    Note(String),
    Finished(Result<String, String>),
}

/// One `Update state (0x61) downloading, progress: 5.72 (55438849 / 970035750)`
/// line. steamcmd prints one every two seconds; each stage counts from zero.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub stage: String,
    pub done:  u64,
    /// 0 while steamcmd doesn't know the size yet.
    pub total: u64,
}

impl Progress {
    pub fn parse(line: &str) -> Option<Self> {
        let rest = line.trim().strip_prefix("Update state (")?;
        let (stage, rest) = rest.split_once(") ")?.1.split_once(", progress: ")?;
        let (done, total) = rest.split_once('(')?.1.strip_suffix(')')?.split_once(" / ")?;
        Some(Self { stage: stage.to_string(), done: done.parse().ok()?, total: total.parse().ok()? })
    }

    pub fn percent(&self) -> Option<u64> {
        (self.total > 0).then(|| (self.done.saturating_mul(100) / self.total).min(100))
    }
}

/// Speed of the current stage, from the last half minute of progress lines.
/// Counts bytes written to disk, like the progress itself; the download is
/// compressed, so Steam's network speed is lower.
#[derive(Debug, Clone, Default)]
pub struct Speed {
    stage:   String,
    samples: VecDeque<(Instant, u64)>,
}

impl Speed {
    const WINDOW: Duration = Duration::from_secs(30);
    /// Less than this says too little.
    const ENOUGH: Duration = Duration::from_secs(6);

    fn add(&mut self, now: Instant, p: &Progress) {
        // Another stage counts from zero again.
        if self.stage != p.stage || self.samples.back().is_some_and(|&(_, done)| p.done < done) {
            self.samples.clear();
            self.stage.clone_from(&p.stage);
        }
        self.samples.push_back((now, p.done));
        while self.samples.front().is_some_and(|&(t, _)| now - t > Self::WINDOW) {
            self.samples.pop_front();
        }
    }

    pub fn per_second(&self) -> Option<u64> {
        let (&(t0, first), &(t1, last)) = (self.samples.front()?, self.samples.back()?);
        (t1 - t0 >= Self::ENOUGH).then(|| ((last - first) as f64 / (t1 - t0).as_secs_f64()) as u64)
    }
}

/// An install or uninstall that is running, or that ended and has not been
/// dismissed. Those still waiting for their turn are in `App::queue`.
#[derive(Debug, Clone)]
pub struct Job {
    pub app_id:    u32,
    pub name:      String,
    pub uninstall: bool,
    pub output:    Vec<String>,
    pub progress:  Option<Progress>,
    pub speed:     Speed,
    /// What noguisteam is doing itself, once steamcmd is out of the way.
    pub note:      Option<String>,
    /// None while running, then whether it worked.
    pub success:   Option<bool>,
}

impl Job {
    pub fn new(task: Task) -> Self {
        let Task { app_id, name, uninstall, startup } = task;
        Self { app_id, name, uninstall, output: startup, progress: None, speed: Speed::default(), note: None, success: None }
    }

    /// Bytes per second and seconds left, while downloading.
    pub fn pace(&self) -> Option<(u64, u64)> {
        let p = self.progress.as_ref().filter(|p| p.stage == "downloading")?;
        let speed = self.speed.per_second().filter(|&s| s > 0)?;
        Some((speed, p.total.saturating_sub(p.done) / speed))
    }

    pub fn running(&self) -> bool { self.success.is_none() }

    /// Takes one message from the install thread. Returns true when the
    /// job just succeeded, so the caller can reload the library.
    pub fn feed(&mut self, msg: InstallMsg) -> bool {
        if !self.running() { return false; }
        match msg {
            InstallMsg::Started(_) => false,
            InstallMsg::Line(line) => {
                if line.contains("Waiting for confirmation") {
                    if !self.output.iter().any(|l| l.contains("📱")) {
                        self.output.push("📱 Approve Steam Guard in your mobile app…".to_string());
                    }
                } else if let Some(progress) = Progress::parse(&line) {
                    // One progress line that moves, not one every two seconds.
                    if self.output.last().is_some_and(|l| Progress::parse(l).is_some()) {
                        self.output.pop();
                    }
                    push_bounded(&mut self.output, line);
                    self.speed.add(Instant::now(), &progress);
                    self.progress = Some(progress);
                } else {
                    push_bounded(&mut self.output, line);
                }
                false
            }
            InstallMsg::Note(line) => {
                push_bounded(&mut self.output, line.clone());
                self.note = Some(line);
                false
            }
            InstallMsg::Finished(result) => {
                let success = result.is_ok();
                push_bounded(&mut self.output, match result {
                    Ok(m)  => format!("✅ {m}"),
                    Err(m) => format!("❌ {m}"),
                });
                self.success = Some(success);
                success
            }
        }
    }
}

/// What a key pressed while the install popup may be open does.
#[derive(Debug, PartialEq, Eq)]
pub enum PopupKey { NotOpen, Handled }

/// An action that needs a second press of the same key while a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm { Quit, Play }

fn push_bounded(output: &mut Vec<String>, line: String) {
    output.push(line);
    if output.len() > INSTALL_OUTPUT_CAP {
        let drop = output.len() - INSTALL_OUTPUT_CAP;
        output.drain(0..drop);
    }
}

// ─────────────────────────────────────────────
// Wishlist entry (populated from API)
// ─────────────────────────────────────────────
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WishlistEntry {
    #[serde(default)]
    pub app_id:           u32,
    pub name:             String,
    pub current_price:    f64,
    pub regular_price:    f64,
    pub discount_percent: u32,
    pub deal_tag:         String,
    pub store_low:        Option<f64>,
    pub historical_low:   Option<f64>,
    pub url:              String,   // Steam store page URL
    // Defaults let a cache written before these fields existed still load.
    /// Positive reviews in all languages, in percent.
    #[serde(default)]
    pub review_pct:       Option<u32>,
    #[serde(default)]
    pub review_count:     u32,
    /// Has a native Linux build.
    #[serde(default)]
    pub linux:            bool,
    /// Steam Deck rating: 3 verified, 2 playable, 1 unsupported, 0 unknown.
    #[serde(default)]
    pub deck:             u8,
    #[serde(default)]
    pub early_access:     bool,
    /// ISO code of every price here, e.g. `EUR`.
    #[serde(default)]
    pub currency:         String,
    /// Unix time the discount ends, when Steam says so.
    #[serde(default)]
    pub sale_ends:        Option<u64>,
    #[serde(default)]
    pub tags:             Vec<String>,
    #[serde(default)]
    pub description:      String,
    #[serde(default)]
    pub cover_url:        Option<String>,
    #[serde(default)]
    pub screenshots:      Vec<String>,
    /// Set when `current_price` is a bundle's price.
    #[serde(default)]
    pub bundle:           Option<BundleDeal>,
}

/// A bundle whose other games are all in the library. Steam then sells the
/// missing one alone, with the bundle's extra discount.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BundleDeal {
    pub name:        String,
    /// Extra discount on top of the sale, in percent.
    pub percent:     u32,
    /// The bundle's games you own.
    pub owned:       Vec<String>,
    /// The game's price without the bundle.
    pub plain_price: f64,
}

impl WishlistEntry {
    /// Makes the bundle's price the entry's price, so that sorting and filters
    /// use what the game would really cost.
    pub fn apply_bundle(&mut self, name: String, percent: u32, owned: Vec<String>) {
        let plain_price = self.current_price;
        let price = plain_price * f64::from(100 - percent.min(100)) / 100.0;
        self.current_price = (price * 100.0).round() / 100.0;
        if self.regular_price > 0.0 {
            self.discount_percent = ((1.0 - self.current_price / self.regular_price) * 100.0).round() as u32;
        }
        self.bundle = Some(BundleDeal { name, percent, owned, plain_price });
    }

    /// Discount × how close the price is to its Steam low × reviews, each 0–1.
    /// The price itself plays no part, so cheap games compete with expensive
    /// ones, and a "sale" at several times the usual low sinks.
    pub fn deal_score(&self) -> f64 {
        let low = self.store_low.or(self.historical_low).unwrap_or(self.current_price);
        let near_low = if self.current_price > 0.0 { (low / self.current_price).clamp(0.0, 1.0) } else { 1.0 };
        f64::from(self.discount_percent) / 100.0 * near_low * self.review_score()
    }

    /// Share of positive reviews, pulled towards 70% while there are few.
    fn review_score(&self) -> f64 {
        const TYPICAL: f64 = 0.7;
        const WEIGHT:  f64 = 50.0;
        let n = f64::from(self.review_count);
        let positive = self.review_pct.map_or(TYPICAL, |p| f64::from(p) / 100.0);
        (positive * n + TYPICAL * WEIGHT) / (n + WEIGHT)
    }
}

// ─────────────────────────────────────────────
// App state
// ─────────────────────────────────────────────
/// Where a list was scrolled to when last drawn, and how many rows it showed.
#[derive(Clone, Copy, Default)]
pub struct Scroll {
    pub offset: usize,
    pub height: usize,
}

impl Scroll {
    /// The same place in a list of `len` rows, now `height` rows high, without
    /// blank rows below the last one.
    pub fn fit(self, len: usize, height: usize) -> Self {
        Self { offset: self.offset.min(len.saturating_sub(height)), height }
    }
}

pub struct App {
    // Navigation
    pub active_tab:    Tab,
    /// `g` was pressed; a second one jumps to the top.
    pub pending_g:     bool,
    pub library_scroll:  Cell<Scroll>,
    pub wishlist_scroll: Cell<Scroll>,

    // Library tab
    pub games:         Vec<Game>,
    pub filtered:      Vec<usize>,   // indices into games
    pub selected:      usize,        // index into filtered
    pub search:        String,
    pub search_mode:   bool,
    /// `?` help popup listing every key is open.
    pub show_help:     bool,

    // Install/uninstall
    /// In the order they started; only the last one can be running.
    pub jobs:          Vec<Job>,
    /// The game whose job the popup shows.
    pub popup:         Option<u32>,
    pub queue:         Queue,
    /// The key that was just answered with a warning.
    pub confirm:       Option<Confirm>,

    // Wishlist tab
    pub wishlist:      Vec<WishlistEntry>,
    pub wishlist_view: Vec<usize>,   // indices into wishlist that pass the filter
    pub wishlist_sel:  usize,        // index into wishlist_view
    pub wishlist_shot: usize,        // screenshot shown for the selected game
    pub wishlist_sort: WishlistSort,
    pub wishlist_filter: WishlistFilter,
    pub wishlist_loading: bool,

    // Launch options
    pub options:        Option<crate::options::Editor>,
    /// Steam is being restarted to save them.
    pub saving_options: bool,

    // Library sync
    pub sync_loading:  bool,

    // Steam library path — used by UI to look up on-disk sizes from appmanifests
    pub steamlib:      PathBuf,

    // Stats tab — derived lazily
    pub stats_dirty:   bool,

    // Global
    pub status_msg:    Option<String>,
    pub should_quit:   bool,
    pub needs_clear:   bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WishlistSort {
    /// Best deal first: see `WishlistEntry::deal_score`.
    Deal,
    Discount,
    Price,
    /// Best reviewed first: see `WishlistEntry::review_score`.
    Reviews,
}

/// Highest prices offered by the max-price filter, in the store's currency.
const PRICE_CAPS: [u32; 3] = [20, 50, 100];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WishlistFilter {
    pub search:        String,
    /// Only games at or below their lowest price on Steam.
    pub at_low:        bool,
    /// Only games Valve rates Verified on the Steam Deck.
    pub deck_verified: bool,
    pub max_price:     Option<u32>,
}

impl WishlistFilter {
    pub fn matches(&self, e: &WishlistEntry) -> bool {
        e.name.to_lowercase().contains(&self.search.to_lowercase())
            && (!self.at_low || e.store_low.is_some_and(|low| e.current_price <= low))
            && (!self.deck_verified || e.deck == 3)
            && self.max_price.is_none_or(|max| e.current_price <= f64::from(max))
    }

    /// No cap → 20 → 50 → 100 → no cap.
    pub fn next_price_cap(&mut self) {
        self.max_price = match self.max_price {
            None      => Some(PRICE_CAPS[0]),
            Some(cap) => PRICE_CAPS.into_iter().find(|&c| c > cap),
        };
    }
}

impl App {
    pub fn new(db: &Database, steamlib: PathBuf) -> Result<Self> {
        let games = db.list_games()?;
        let count = games.len();

        let mut app = Self {
            pending_g:        false,
            library_scroll:   Cell::default(),
            wishlist_scroll:  Cell::default(),
            active_tab:       Tab::Library,
            games,
            filtered:         (0..count).collect(),
            selected:         0,
            search:           String::new(),
            search_mode:      false,
            show_help:        false,
            jobs:             Vec::new(),
            popup:            None,
            queue:            Queue::default(),
            confirm:          None,
            wishlist:         Vec::new(),
            wishlist_view:    Vec::new(),
            wishlist_sel:     0,
            wishlist_shot:    0,
            wishlist_sort:    WishlistSort::Deal,
            wishlist_filter:  WishlistFilter::default(),
            wishlist_loading: false,
            options:          None,
            saving_options:   false,
            sync_loading:     false,
            steamlib,
            stats_dirty:      true,
            status_msg:       None,
            should_quit:      false,
            needs_clear:      false,
        };

        app.apply_filter();
        Ok(app)
    }

    // ── Install / uninstall ──────────────────

    pub fn running_job(&self) -> Option<&Job> {
        self.jobs.last().filter(|j| j.running())
    }

    pub fn popup_job(&self) -> Option<&Job> {
        self.jobs.iter().find(|j| Some(j.app_id) == self.popup)
    }

    /// Drops what is known about a game's previous job.
    pub fn forget_job(&mut self, app_id: u32) {
        self.jobs.retain(|j| j.app_id != app_id);
    }

    /// Takes one message from the worker; true when a job just succeeded.
    pub fn feed_job(&mut self, msg: InstallMsg) -> bool {
        if let InstallMsg::Started(task) = msg {
            self.forget_job(task.app_id);
            self.jobs.push(Job::new(task));
            return false;
        }
        self.jobs.last_mut().is_some_and(|j| j.feed(msg))
    }

    /// Keys while the popup is open go to the popup, so nothing happens unseen
    /// behind it: Esc hides a running job, any key closes a finished one.
    pub fn popup_key(&mut self, esc: bool) -> PopupKey {
        let Some((app_id, running)) = self.popup_job().map(|j| (j.app_id, j.running())) else {
            return PopupKey::NotOpen;
        };
        if !running { self.forget_job(app_id); }
        if !running || esc { self.popup = None; }
        PopupKey::Handled
    }

    /// Esc clears the finished jobs; false if there were none.
    pub fn dismiss_finished(&mut self) -> bool {
        let before = self.jobs.len();
        self.jobs.retain(Job::running);
        self.jobs.len() < before
    }

    /// Opens the popup if this game's job is running or failed.
    pub fn show_job(&mut self, app_id: u32) -> bool {
        let found = self.jobs.iter().any(|j| j.app_id == app_id && j.success != Some(true));
        if found { self.popup = Some(app_id); }
        found
    }

    /// With a job running, true only on the second press in a row; the first
    /// shows `warning`. Without one, always true.
    pub fn confirmed(&mut self, what: Confirm, previous: Option<Confirm>, warning: String) -> bool {
        if self.running_job().is_none() || previous == Some(what) { return true; }
        self.confirm = Some(what);
        self.set_status(warning);
        false
    }

    // ── Lists ────────────────────────────────

    /// Scroll position of the open tab's list.
    pub fn scroll(&self) -> &Cell<Scroll> {
        match self.active_tab {
            Tab::Wishlist => &self.wishlist_scroll,
            _             => &self.library_scroll,
        }
    }

    pub fn selected_row(&self) -> usize {
        match self.active_tab {
            Tab::Wishlist => self.wishlist_sel,
            _             => self.selected,
        }
    }

    /// Selects a row of the open tab's list, at most the last one; true if
    /// that is a different row than before.
    pub fn select_row(&mut self, row: usize) -> bool {
        let len = match self.active_tab {
            Tab::Library  => self.filtered.len(),
            Tab::Wishlist => self.wishlist_view.len(),
            Tab::Stats    => return false,
        };
        let row = row.min(len.saturating_sub(1));
        if row == self.selected_row() { return false; }
        match self.active_tab {
            Tab::Wishlist => self.select_wish(row),
            _             => self.selected = row,
        }
        true
    }

    // ── Library ──────────────────────────────

    pub fn selected_game(&self) -> Option<&Game> {
        self.filtered
            .get(self.selected)
            .and_then(|&i| self.games.get(i))
    }

    pub fn apply_filter(&mut self) {
        let q = self.search.to_lowercase();
        self.filtered = self.games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.name.to_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect();

        // Keep selection in bounds
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
    }

    /// Applies the search as typed and selects the first match.
    pub fn search_library(&mut self) {
        self.apply_filter();
        self.selected = 0;
    }

    pub fn reload_games(&mut self, db: &Database) -> Result<()> {
        self.games = db.list_games()?;
        self.apply_filter();
        self.stats_dirty = true;
        Ok(())
    }

    // ── Wishlist ─────────────────────────────

    pub fn selected_wish(&self) -> Option<&WishlistEntry> {
        self.wishlist_view
            .get(self.wishlist_sel)
            .and_then(|&i| self.wishlist.get(i))
    }

    pub fn select_wish(&mut self, row: usize) {
        self.wishlist_sel = row;
        self.wishlist_shot = 0;
    }

    /// Steps through the selected game's screenshots, wrapping around.
    pub fn step_screenshot(&mut self, forward: bool) {
        let n = self.selected_wish().map_or(0, |e| e.screenshots.len());
        if n > 0 {
            self.wishlist_shot = (self.wishlist_shot + if forward { 1 } else { n - 1 }) % n;
        }
    }

    /// Replaces the sales, keeping the same game selected if it is still listed.
    pub fn set_wishlist(&mut self, entries: Vec<WishlistEntry>) {
        let selected = self.selected_wish().map(|e| e.url.clone());
        self.wishlist = entries;
        self.sort_wishlist();
        self.wishlist_sel = selected
            .and_then(|url| self.wishlist_view.iter().position(|&i| self.wishlist[i].url == url))
            .unwrap_or(0);
    }

    /// Sorts by the current order and selects the first row.
    pub fn sort_wishlist(&mut self) {
        match self.wishlist_sort {
            WishlistSort::Deal     => self.wishlist.sort_by(|a, b| b.deal_score().total_cmp(&a.deal_score())
                                          .then(b.discount_percent.cmp(&a.discount_percent))),
            WishlistSort::Discount => self.wishlist.sort_by_key(|e| std::cmp::Reverse(e.discount_percent)),
            WishlistSort::Price    => self.wishlist.sort_by(|a, b| a.current_price.total_cmp(&b.current_price)),
            WishlistSort::Reviews  => self.wishlist.sort_by(|a, b| b.review_pct.is_some().cmp(&a.review_pct.is_some())
                                          .then(b.review_score().total_cmp(&a.review_score()))),
        }
        self.filter_wishlist();
    }

    /// Applies the current filter and selects the first row.
    pub fn filter_wishlist(&mut self) {
        self.wishlist_view = self.wishlist.iter().enumerate()
            .filter(|(_, e)| self.wishlist_filter.matches(e))
            .map(|(i, _)| i)
            .collect();
        self.select_wish(0);
    }

    // ── Tabs ─────────────────────────────────

    pub fn next_tab(&mut self) {
        let next = (self.active_tab.index() + 1) % Tab::titles().len();
        self.active_tab = Tab::from_index(next);
        self.search_mode = false;
    }

    pub fn prev_tab(&mut self) {
        let i = self.active_tab.index();
        let prev = if i == 0 { Tab::titles().len() - 1 } else { i - 1 };
        self.active_tab = Tab::from_index(prev);
        self.search_mode = false;
    }

    // ── Status bar ───────────────────────────

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some(msg.into());
    }

    pub fn clear_status(&mut self) {
        self.status_msg = None;
    }
}

#[cfg(test)]
pub fn test_game(app_id: u32) -> Game {
    Game { app_id, name: format!("Game {app_id:03}"), playtime_mins: 0, last_played: 0, installed: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searching_the_library_selects_the_first_match() {
        let mut app = app_with(vec![]);
        app.games = (0..30).map(test_game).collect();
        app.apply_filter();
        app.selected = 25;
        app.search = "game 01".into();
        app.search_library();
        assert_eq!(app.selected_game().unwrap().app_id, 10);
    }

    #[test]
    fn reloading_the_library_keeps_the_place() {
        let mut app = app_with(vec![]);
        app.games = (0..30).map(test_game).collect();
        app.apply_filter();
        app.selected = 25;
        app.apply_filter();
        assert_eq!(app.selected, 25);
    }

    /// 100 reviews, regular price 100.
    fn entry(name: &str, pct: u32, low: f64, reviews: u32) -> WishlistEntry {
        WishlistEntry {
            app_id: 0, name: name.into(), current_price: 100.0 - f64::from(pct), regular_price: 100.0,
            discount_percent: pct, deal_tag: String::new(), store_low: Some(low),
            historical_low: None, url: name.into(), review_pct: Some(reviews), review_count: 100,
            linux: false, deck: 0, early_access: false, tags: vec![],
            description: String::new(), cover_url: None, screenshots: vec![],
            currency: String::new(), sale_ends: None, bundle: None,
        }
    }

    fn app_with(entries: Vec<WishlistEntry>) -> App {
        let db = Database::open(std::path::Path::new(":memory:")).unwrap();
        let mut app = App::new(&db, PathBuf::new()).unwrap();
        app.set_wishlist(entries);
        app
    }

    fn shown(app: &App) -> Vec<&str> {
        app.wishlist_view.iter().map(|&i| app.wishlist[i].name.as_str()).collect()
    }

    #[test]
    fn deal_sort_ranks_by_discount_low_and_reviews() {
        let app = app_with(vec![
            entry("small markdown",    20, 80.0, 90),
            entry("far above its low", 75, 5.0, 90),
            entry("badly reviewed",    75, 25.0, 30),
            entry("good deal",         75, 25.0, 90),
            entry("not on sale",        0, 100.0, 90),
        ]);
        assert_eq!(shown(&app), ["good deal", "badly reviewed", "small markdown", "far above its low", "not on sale"]);
    }

    #[test]
    fn review_sort_weighs_the_number_of_reviews() {
        let reviewed = |name: &str, pct, count| WishlistEntry { review_count: count, ..entry(name, 50, 50.0, pct) };
        let mut app = app_with(vec![
            WishlistEntry { review_pct: None, review_count: 0, ..entry("unreviewed", 90, 10.0, 0) },
            reviewed("bad",             30, 5_000),
            reviewed("perfect but few", 100, 5),
            reviewed("loved",           96, 50_000),
            reviewed("good",            85, 5_000),
        ]);
        app.wishlist_sort = WishlistSort::Reviews;
        app.sort_wishlist();
        assert_eq!(shown(&app), ["loved", "good", "perfect but few", "bad", "unreviewed"]);
    }

    #[test]
    fn deal_sort_ignores_how_expensive_a_game_is() {
        let cheap = WishlistEntry { current_price: 5.0, regular_price: 50.0, store_low: Some(5.0), ..entry("cheap", 90, 0.0, 90) };
        let app = app_with(vec![entry("expensive", 67, 33.0, 90), cheap]);
        assert_eq!(shown(&app), ["cheap", "expensive"]);
    }

    #[test]
    fn wishlist_filters_combine() {
        let mut app = app_with(vec![
            WishlistEntry { deck: 3, ..entry("Dome Keeper", 90, 10.0, 90) },
            WishlistEntry { deck: 2, ..entry("Dome Other",  85, 15.0, 90) },
            WishlistEntry { deck: 3, ..entry("Above Low",   85, 5.0, 90) },
            WishlistEntry { deck: 3, ..entry("Pricey",      20, 80.0, 90) },
        ]);
        app.wishlist_filter.at_low = true;
        app.filter_wishlist();
        assert_eq!(shown(&app), ["Dome Keeper", "Dome Other", "Pricey"]);
        app.wishlist_filter.deck_verified = true;
        app.filter_wishlist();
        assert_eq!(shown(&app), ["Dome Keeper", "Pricey"]);
        app.wishlist_filter.max_price = Some(20);
        app.filter_wishlist();
        assert_eq!(shown(&app), ["Dome Keeper"]);

        app.wishlist_filter = WishlistFilter { search: "dOmE".into(), ..Default::default() };
        app.filter_wishlist();
        assert_eq!(shown(&app), ["Dome Keeper", "Dome Other"]);
        app.wishlist_filter.search = "nothing".into();
        app.filter_wishlist();
        assert!(app.selected_wish().is_none());
    }

    #[test]
    fn a_bundle_price_counts_everywhere() {
        // Mind Over Magic on 2026-12-24, with Oxygen Not Included owned.
        let mut e = WishlistEntry { current_price: 27.59, regular_price: 45.99, store_low: Some(22.0), ..entry("m", 40, 0.0, 90) };
        let filter = WishlistFilter { at_low: true, ..Default::default() };
        let (score, at_low) = (e.deal_score(), filter.matches(&e));
        e.apply_bundle("Klei Colony Sim Bundle".into(), 25, vec!["Oxygen Not Included".into()]);
        assert_eq!((e.current_price, e.discount_percent), (20.69, 55), "as on the Steam wishlist page");
        assert_eq!(e.bundle.as_ref().unwrap().plain_price, 27.59);
        assert!(e.deal_score() > score);
        assert!(!at_low && filter.matches(&e));
    }

    #[test]
    fn price_cap_cycles_back_to_none() {
        let mut f = WishlistFilter::default();
        let caps: Vec<_> = (0..4).map(|_| { f.next_price_cap(); f.max_price }).collect();
        assert_eq!(caps, [Some(20), Some(50), Some(100), None]);
    }

    #[test]
    fn a_refresh_keeps_the_selected_game_and_the_filter() {
        let mut app = app_with(vec![entry("a", 90, 10.0, 90), entry("b", 50, 50.0, 90)]);
        app.wishlist_sel = 1;
        app.set_wishlist(vec![entry("a", 90, 10.0, 90), entry("new", 80, 20.0, 90), entry("b", 50, 50.0, 90)]);
        assert_eq!(app.selected_wish().unwrap().name, "b");

        app.wishlist_filter.max_price = Some(20);
        app.set_wishlist(vec![entry("a", 90, 10.0, 90), entry("b", 50, 50.0, 90)]);
        assert_eq!(shown(&app), ["a"]);
        assert_eq!(app.selected_wish().unwrap().name, "a");
    }

    #[test]
    fn screenshots_wrap_and_start_over_on_another_game() {
        let shots = vec!["1".to_string(), "2".into(), "3".into()];
        let mut app = app_with(vec![
            WishlistEntry { screenshots: shots, ..entry("a", 90, 10.0, 90) },
            entry("none", 50, 50.0, 90),
        ]);
        app.step_screenshot(false);
        assert_eq!(app.wishlist_shot, 2);
        app.step_screenshot(true);
        assert_eq!(app.wishlist_shot, 0);
        app.step_screenshot(true);
        app.select_wish(1);
        assert_eq!(app.wishlist_shot, 0);
        app.step_screenshot(true);
        assert_eq!(app.wishlist_shot, 0);
    }

    #[test]
    fn switching_tabs_ends_typing() {
        let mut app = app_with(vec![]);
        app.search_mode = true;
        app.next_tab();
        assert!(!app.search_mode);
    }

    fn task(app_id: u32, name: &str) -> Task {
        Task { app_id, name: name.into(), uninstall: false, startup: vec!["Starting install for X…".into()] }
    }

    fn running() -> Job {
        Job::new(task(7, "X"))
    }

    fn line(s: &str) -> InstallMsg { InstallMsg::Line(s.into()) }

    fn lines(j: &Job) -> Vec<&str> { j.output.iter().map(|l| l.as_str()).collect() }

    fn app_with_job() -> App {
        let mut app = app_with(vec![]);
        app.feed_job(InstallMsg::Started(task(7, "X")));
        app.popup = Some(7);
        app
    }

    #[test]
    fn output_mentioning_failure_does_not_end_the_install() {
        let mut j = running();
        j.feed(line("Failed to init SDL priority manager: SDL not found"));
        j.feed(line("Error! App '7' state is 0x202 after update job."));
        assert!(j.running());
        assert_eq!(lines(&j).len(), 3);
    }

    #[test]
    fn a_failed_result_ends_it_with_the_reason_last() {
        let mut j = running();
        j.feed(line("Logging in user 'x' to Steam Public...ERROR (Invalid Password)"));
        assert!(!j.feed(InstallMsg::Finished(Err("steamcmd exited with 5 — run `noguisteam login`".into()))));
        assert_eq!(j.success, Some(false));
        assert!(lines(&j)[1].contains("Invalid Password"));
        assert_eq!(lines(&j).last(), Some(&"❌ steamcmd exited with 5 — run `noguisteam login`"));
    }

    #[test]
    fn a_successful_result_reports_a_reload() {
        let mut j = running();
        assert!(!j.feed(line("Success! App '7' fully installed.")));
        assert!(j.feed(InstallMsg::Finished(Ok("7 installed.".into()))));
        assert_eq!(j.success, Some(true));
        assert_eq!(lines(&j).last(), Some(&"✅ 7 installed."));
    }

    #[test]
    fn steam_guard_waiting_is_shown_once() {
        let mut j = running();
        j.feed(line("Waiting for confirmation..."));
        j.feed(line("Waiting for confirmation..."));
        assert_eq!(lines(&j).iter().filter(|l| l.contains("📱")).count(), 1);
    }

    #[test]
    fn output_is_bounded() {
        let mut j = running();
        for i in 0..500 { j.feed(line(&format!("progress {i}"))); }
        assert_eq!(lines(&j).len(), INSTALL_OUTPUT_CAP);
        assert_eq!(lines(&j).last(), Some(&"progress 499"));
    }

    #[test]
    fn progress_is_read_from_steamcmd_output() {
        let p = Progress::parse("Update state (0x61) downloading, progress: 5.72 (55438849 / 970035750)").unwrap();
        assert_eq!((p.stage.as_str(), p.done, p.total), ("downloading", 55438849, 970035750));
        assert_eq!(p.percent(), Some(5));
        let p = Progress::parse("Update state (0x81) verifying update, progress: 27.22 (264012055 / 970035750)").unwrap();
        assert_eq!(p.stage, "verifying update");
        let p = Progress::parse("Update state (0x3) reconfiguring, progress: 0.00 (0 / 0)").unwrap();
        assert_eq!(p.percent(), None);
        assert_eq!(Progress::parse("Success! App '90' fully installed."), None);
        assert_eq!(Progress::parse("Update state (0x61) downloading"), None);
    }

    #[test]
    fn time_left_follows_recent_speed_and_starts_over_with_the_stage() {
        let start = Instant::now();
        let mut j = running();
        let mut at = |secs: u64, stage: &str, done: u64| {
            let p = Progress { stage: stage.into(), done, total: 1000 };
            j.speed.add(start + Duration::from_secs(secs), &p);
            j.progress = Some(p);
            j.pace()
        };
        assert_eq!(at(0, "downloading", 0), None);
        assert_eq!(at(2, "downloading", 200), None, "too early to tell");
        assert_eq!(at(10, "downloading", 200), Some((20, 40)));
        // The fast start has left the window: 100 bytes in the last 30 s.
        assert_eq!(at(40, "downloading", 300), Some((3, 233)));
        assert_eq!(at(71, "downloading", 300), None, "only one recent sample");
        assert_eq!(at(80, "downloading", 300), None, "stalled: no made-up time");
        assert_eq!(at(82, "verifying update", 10), None);
        assert_eq!(at(92, "verifying update", 500), None, "only downloads get a time");
    }

    #[test]
    fn progress_moves_one_line_instead_of_adding_more() {
        let mut j = running();
        j.feed(line("Update state (0x61) downloading, progress: 1.00 (1 / 100)"));
        j.feed(line("Update state (0x61) downloading, progress: 9.00 (9 / 100)"));
        assert_eq!(lines(&j), ["Starting install for X…", "Update state (0x61) downloading, progress: 9.00 (9 / 100)"]);
        assert_eq!(j.progress.unwrap().percent(), Some(9));
    }

    #[test]
    fn esc_hides_a_running_install_and_i_brings_it_back() {
        let mut app = app_with_job();
        assert_eq!(app.popup_key(false), PopupKey::Handled, "other keys don't act behind the popup");
        assert!(app.popup.is_some());
        assert_eq!(app.popup_key(true), PopupKey::Handled);
        assert_eq!(app.popup_key(true), PopupKey::NotOpen, "keys work again");
        assert!(!app.dismiss_finished(), "a running job can't be cleared");
        assert!(!app.show_job(8));
        assert!(app.show_job(7));
        assert_eq!(app.popup_key(false), PopupKey::Handled);
    }

    #[test]
    fn a_job_that_ends_hidden_stays_hidden_until_cleared() {
        let mut app = app_with_job();
        app.popup_key(true);
        app.feed_job(InstallMsg::Finished(Err("no space".into())));
        assert_eq!(app.popup_key(false), PopupKey::NotOpen);
        assert!(app.show_job(7), "a failure can be looked at");
        assert_eq!(app.popup_key(false), PopupKey::Handled);
        assert!(app.jobs.is_empty(), "any key closes a finished job");

        app.feed_job(InstallMsg::Started(task(7, "X")));
        app.feed_job(InstallMsg::Finished(Ok("X installed.".into())));
        assert!(!app.show_job(7), "nothing to look at: `i` acts on the game again");
        assert!(app.dismiss_finished());
        assert!(app.jobs.is_empty());
    }

    #[test]
    fn a_failure_stays_readable_while_the_next_game_installs() {
        let mut app = app_with_job();
        app.popup_key(true);
        app.feed_job(InstallMsg::Finished(Err("no space".into())));
        app.feed_job(InstallMsg::Started(task(8, "Y")));
        assert_eq!(app.running_job().unwrap().name, "Y");
        assert_eq!(app.popup_key(false), PopupKey::NotOpen, "a queued game opens no popup by itself");
        assert!(app.show_job(7));
        assert_eq!(lines(app.popup_job().unwrap()).last(), Some(&"❌ no space"));
        app.popup_key(false);
        assert_eq!(app.jobs.len(), 1, "only the failure is gone");

        app.feed_job(InstallMsg::Finished(Err("again".into())));
        app.feed_job(InstallMsg::Started(task(8, "Y")));
        assert_eq!(app.jobs.len(), 1, "a retry replaces the failure");
    }

    #[test]
    fn quitting_and_playing_ask_twice_only_while_a_job_runs() {
        let mut app = app_with(vec![]);
        assert!(app.confirmed(Confirm::Quit, None, String::new()));
        app.jobs.push(running());
        assert!(!app.confirmed(Confirm::Quit, None, "sure?".into()));
        assert_eq!(app.status_msg.as_deref(), Some("sure?"));
        let previous = app.confirm.take();
        assert!(!app.confirmed(Confirm::Play, previous, String::new()), "another key's warning doesn't count");
        assert!(app.confirmed(Confirm::Quit, previous, String::new()));
    }
}
