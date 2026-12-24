// app.rs — Central application state

use crate::db::{Database, Game};
use anyhow::Result;
use serde::{Deserialize, Serialize};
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
#[derive(Debug, Clone)]
pub enum InstallState {
    Idle,
    Running { app_id: u32, output: Vec<String> },
    Done    { app_id: u32, success: bool, output: Vec<String> },
}

/// Lines kept for the popup; 50GB games emit thousands.
pub const INSTALL_OUTPUT_CAP: usize = 200;

/// What an install or uninstall thread sends. Only `Finished` decides the
/// outcome: steamcmd output often says "error" or "failed" about harmless things.
#[derive(Debug, Clone)]
pub enum InstallMsg {
    Line(String),
    Finished(Result<String, String>),
}

impl InstallState {
    /// Closes the popup of a finished install. Returns true if there was one.
    pub fn dismiss(&mut self) -> bool {
        let done = matches!(self, InstallState::Done { .. });
        if done { *self = InstallState::Idle; }
        done
    }

    /// Takes one message from the install thread. Returns true when the
    /// install just succeeded, so the caller can reload the library.
    pub fn feed(&mut self, msg: InstallMsg) -> bool {
        let InstallState::Running { app_id, output } = self else { return false };
        match msg {
            InstallMsg::Line(line) => {
                if line.contains("Waiting for confirmation") {
                    if !output.iter().any(|l| l.contains("📱")) {
                        output.push("📱 Approve Steam Guard in your mobile app…".to_string());
                    }
                } else {
                    push_bounded(output, line);
                }
                false
            }
            InstallMsg::Finished(result) => {
                let (app_id, mut output) = (*app_id, std::mem::take(output));
                let success = result.is_ok();
                push_bounded(&mut output, match result {
                    Ok(m)  => format!("✅ {m}"),
                    Err(m) => format!("❌ {m}"),
                });
                *self = InstallState::Done { app_id, success, output };
                success
            }
        }
    }
}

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
}

impl WishlistEntry {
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
pub struct App {
    // Navigation
    pub active_tab:    Tab,

    // Library tab
    pub games:         Vec<Game>,
    pub filtered:      Vec<usize>,   // indices into games
    pub selected:      usize,        // index into filtered
    pub search:        String,
    pub search_mode:   bool,
    /// `?` help popup listing every key is open.
    pub show_help:     bool,

    // Install/uninstall
    pub install_state: InstallState,

    // Wishlist tab
    pub wishlist:      Vec<WishlistEntry>,
    pub wishlist_view: Vec<usize>,   // indices into wishlist that pass the filter
    pub wishlist_sel:  usize,        // index into wishlist_view
    pub wishlist_shot: usize,        // screenshot shown for the selected game
    pub wishlist_sort: WishlistSort,
    pub wishlist_filter: WishlistFilter,
    pub wishlist_loading: bool,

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
            active_tab:       Tab::Library,
            games,
            filtered:         (0..count).collect(),
            selected:         0,
            search:           String::new(),
            search_mode:      false,
            show_help:        false,
            install_state:    InstallState::Idle,
            wishlist:         Vec::new(),
            wishlist_view:    Vec::new(),
            wishlist_sel:     0,
            wishlist_shot:    0,
            wishlist_sort:    WishlistSort::Deal,
            wishlist_filter:  WishlistFilter::default(),
            wishlist_loading: false,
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

    // ── Library ──────────────────────────────

    pub fn selected_game(&self) -> Option<&Game> {
        self.filtered
            .get(self.selected)
            .and_then(|&i| self.games.get(i))
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected + 1 < self.filtered.len() {
            self.selected += 1;
        }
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
mod tests {
    use super::*;

    /// 100 reviews, regular price 100.
    fn entry(name: &str, pct: u32, low: f64, reviews: u32) -> WishlistEntry {
        WishlistEntry {
            app_id: 0, name: name.into(), current_price: 100.0 - f64::from(pct), regular_price: 100.0,
            discount_percent: pct, deal_tag: String::new(), store_low: Some(low),
            historical_low: None, url: name.into(), review_pct: Some(reviews), review_count: 100,
            linux: false, deck: 0, early_access: false, tags: vec![],
            description: String::new(), cover_url: None, screenshots: vec![],
            currency: String::new(), sale_ends: None,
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

    fn running() -> InstallState {
        InstallState::Running { app_id: 7, output: vec!["Starting install for X…".into()] }
    }

    fn line(s: &str) -> InstallMsg { InstallMsg::Line(s.into()) }

    fn lines(s: &InstallState) -> Vec<&str> {
        match s {
            InstallState::Running { output, .. } | InstallState::Done { output, .. } => {
                output.iter().map(|l| l.as_str()).collect()
            }
            InstallState::Idle => vec![],
        }
    }

    #[test]
    fn output_mentioning_failure_does_not_end_the_install() {
        let mut s = running();
        s.feed(line("Failed to init SDL priority manager: SDL not found"));
        s.feed(line("Error! App '7' state is 0x202 after update job."));
        assert!(matches!(s, InstallState::Running { .. }));
        assert_eq!(lines(&s).len(), 3);
    }

    #[test]
    fn a_failed_result_ends_it_with_the_reason_last() {
        let mut s = running();
        s.feed(line("Logging in user 'x' to Steam Public...ERROR (Invalid Password)"));
        assert!(!s.feed(InstallMsg::Finished(Err("steamcmd exited with 5 — run `noguisteam login`".into()))));
        assert!(matches!(s, InstallState::Done { success: false, .. }));
        assert!(lines(&s)[1].contains("Invalid Password"));
        assert_eq!(lines(&s).last(), Some(&"❌ steamcmd exited with 5 — run `noguisteam login`"));
    }

    #[test]
    fn a_successful_result_reports_a_reload() {
        let mut s = running();
        assert!(!s.feed(line("Update state (0x61) downloading")));
        assert!(s.feed(InstallMsg::Finished(Ok("7 installed.".into()))));
        assert!(matches!(s, InstallState::Done { success: true, .. }));
        assert_eq!(lines(&s).last(), Some(&"✅ 7 installed."));
    }

    #[test]
    fn only_a_finished_install_can_be_dismissed() {
        let mut s = running();
        assert!(!s.dismiss());
        assert!(matches!(s, InstallState::Running { .. }));
        s.feed(InstallMsg::Finished(Ok("7 installed.".into())));
        assert!(s.dismiss());
        assert!(matches!(s, InstallState::Idle));
        assert!(!s.dismiss());
    }

    #[test]
    fn steam_guard_waiting_is_shown_once() {
        let mut s = running();
        s.feed(line("Waiting for confirmation..."));
        s.feed(line("Waiting for confirmation..."));
        assert_eq!(lines(&s).iter().filter(|l| l.contains("📱")).count(), 1);
    }

    #[test]
    fn output_is_bounded() {
        let mut s = running();
        for i in 0..500 { s.feed(InstallMsg::Line(format!("progress {i}"))); }
        assert_eq!(lines(&s).len(), INSTALL_OUTPUT_CAP);
        assert_eq!(lines(&s).last(), Some(&"progress 499"));
    }
}
