// ui.rs — Ratatui rendering

use crate::cover::ImageRenderer;
use crate::app::{App, BundleDeal, Job, Scroll, Tab, WishlistSort};
use crate::db::Game;
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Bar, BarChart, BarGroup, Block, Borders, Cell, Clear,
        List, ListItem, ListState, Paragraph, Row, Table, Tabs, Wrap,
    },
    Frame,
};
use std::sync::OnceLock;

// ── Palette ──────────────────────────────────
// User-customizable via `~/.config/noguisteam/colors.json` (XDG) or
// `colors.json` at the project root. Values may be hex (`"#00ffff"`),
// `"r,g,b"` triples, or ratatui named colors (`"Cyan"`, `"DarkGray"`,
// `"LightRed"`, etc.). Missing fields fall back to the defaults below.

#[derive(Clone, Copy)]
pub struct Palette {
    pub accent: Color,
    pub dim:    Color,
    pub ok:     Color,
    pub warn:   Color,
    pub err:    Color,
    pub sel:    Color,
    pub border: Color,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            accent: Color::Cyan,
            dim:    Color::DarkGray,
            ok:     Color::Green,
            warn:   Color::Yellow,
            err:    Color::Red,
            sel:    Color::Cyan,
            border: Color::DarkGray,
        }
    }
}

static PALETTE: OnceLock<Palette> = OnceLock::new();

/// Install the active palette. Safe to call once at startup; further calls are
/// silently ignored so colors stay consistent for the lifetime of the process.
pub fn set_palette(p: Palette) { let _ = PALETTE.set(p); }

fn p() -> &'static Palette { PALETTE.get_or_init(Palette::default) }
fn accent() -> Color { p().accent }
fn dim()    -> Color { p().dim    }
fn ok()     -> Color { p().ok     }
fn warn()   -> Color { p().warn   }
fn err()    -> Color { p().err    }
fn sel()    -> Color { p().sel    }
fn border() -> Color { p().border }

/// Parse a JSON file and produce a `Palette`. Unknown keys are ignored,
/// missing keys keep their default colors. Returns the default palette if the
/// file does not exist or cannot be parsed.
pub fn load_palette_from(path: &std::path::Path) -> Palette {
    let Ok(text) = std::fs::read_to_string(path) else { return Palette::default(); };
    let Ok(map) = serde_json::from_str::<std::collections::HashMap<String, String>>(&text) else {
        return Palette::default();
    };
    let mut pal = Palette::default();
    let pick = |key: &str, fallback: Color| -> Color {
        map.get(key)
            .and_then(|s| parse_color(s))
            .unwrap_or(fallback)
    };
    pal.accent = pick("accent", pal.accent);
    pal.dim    = pick("dim",    pal.dim);
    pal.ok     = pick("ok",     pal.ok);
    pal.warn   = pick("warn",   pal.warn);
    pal.err    = pick("err",    pal.err);
    pal.sel    = pick("sel",    pal.sel);
    pal.border = pick("border", pal.border);
    pal
}

fn parse_color(s: &str) -> Option<Color> {
    let s = s.trim();
    if s.is_empty() { return None; }

    // Hex: "#rrggbb" or "rrggbb"
    let hex = s.strip_prefix('#').unwrap_or(s);
    if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(Color::Rgb(r, g, b));
    }

    // "r,g,b"
    if s.contains(',') {
        let parts: Vec<&str> = s.split(',').map(|p| p.trim()).collect();
        if parts.len() == 3 {
            let (Ok(r), Ok(g), Ok(b)) = (parts[0].parse(), parts[1].parse(), parts[2].parse()) else {
                return None;
            };
            return Some(Color::Rgb(r, g, b));
        }
    }

    // ANSI palette index ("9", "208")
    if let Ok(n) = s.parse::<u8>() {
        return Some(Color::Indexed(n));
    }

    // Named colors — case-insensitive
    match s.to_lowercase().as_str() {
        "reset"        => Some(Color::Reset),
        "black"        => Some(Color::Black),
        "red"          => Some(Color::Red),
        "green"        => Some(Color::Green),
        "yellow"       => Some(Color::Yellow),
        "blue"         => Some(Color::Blue),
        "magenta"      => Some(Color::Magenta),
        "cyan"         => Some(Color::Cyan),
        "gray" | "grey" | "white" => Some(Color::White),
        "darkgray" | "darkgrey"   => Some(Color::DarkGray),
        "lightred"     => Some(Color::LightRed),
        "lightgreen"   => Some(Color::LightGreen),
        "lightyellow"  => Some(Color::LightYellow),
        "lightblue"    => Some(Color::LightBlue),
        "lightmagenta" => Some(Color::LightMagenta),
        "lightcyan"    => Some(Color::LightCyan),
        _ => None,
    }
}

pub fn draw(f: &mut Frame, app: &App, covers: &mut ImageRenderer) {
    let area = f.area();

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(if app.jobs.is_empty() { 2 } else { 3 }),
        ])
        .split(area);

    draw_tabs(f, app, root[0]);

    match app.active_tab {
        Tab::Library  => draw_library(f, app, covers, root[1]),
        Tab::Wishlist => draw_wishlist(f, app, covers, root[1]),
        Tab::Stats    => draw_stats(f, app, root[1]),
    }

    draw_status(f, app, root[2]);

    if let Some(job) = app.popup_job() {
        draw_install_popup(f, job, area);
    }
    if let Some(editor) = &app.options {
        draw_options(f, editor, area);
    }
    if app.show_help {
        draw_help(f, area);
    }
}

// ─────────────────────────────────────────────
// Tab bar
// ─────────────────────────────────────────────
fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    let titles: Vec<Line> = Tab::titles().iter().map(|t| Line::from(*t)).collect();
    let tabs = Tabs::new(titles)
        .select(app.active_tab.index())
        .block(Block::default().borders(Borders::BOTTOM).border_style(Style::default().fg(border())))
        .highlight_style(Style::default().fg(accent()).add_modifier(Modifier::BOLD))
        .divider("|")
        .style(Style::default().fg(dim()));
    f.render_widget(tabs, area);
}

// ─────────────────────────────────────────────
// Status bar
// ─────────────────────────────────────────────
/// The latest status message (blank when there is none), the install's
/// progress if there is one, then the key hints for the current tab.
fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let keybinds: &str = key_hints(app);
    let msg = app.status_msg.as_deref().unwrap_or("");
    let mut lines = vec![
        Line::from(Span::styled(format!(" {msg}"), Style::default().fg(ok()))),
        Line::from(Span::styled(keybinds, Style::default().fg(dim()))),
    ];
    if let Some(line) = jobs_line(&app.jobs, app.queue.waiting().len()) { lines.insert(1, line); }
    f.render_widget(Paragraph::new(lines), area);
}

/// The running job and what waits behind it, else how the finished ones ended.
fn jobs_line(jobs: &[Job], queued: usize) -> Option<Line<'static>> {
    let last = jobs.last()?;
    let failed: Vec<&Job> = jobs.iter().filter(|j| j.success == Some(false)).collect();
    if last.running() {
        let mut line = job_line(last);
        if queued > 0 {
            line.push_span(Span::styled(format!("  ·  {queued} queued"), Style::default().fg(dim())));
        }
        if !failed.is_empty() {
            line.push_span(Span::styled(format!("  ·  {} failed", failed.len()), Style::default().fg(err())));
        }
        return Some(line);
    }
    let name = |j: &Job| shorten(&j.name, 30);
    let worked = jobs.len() - failed.len();
    let (text, color) = match failed.as_slice() {
        [] if worked == 1 => (format!("✅ {} {}", name(last), if last.uninstall { "uninstalled" } else { "installed" }), ok()),
        []                => (format!("✅ all {worked} done"), ok()),
        [one]             => (format!("❌ {} failed  ·  i on it in the Library shows why", name(one)), err()),
        many              => (format!("❌ {} failed  ·  i on one in the Library shows why", many.len()), err()),
    };
    Some(Line::from(Span::styled(format!(" {text}  ·  Esc clears"), Style::default().fg(color))))
}

/// ` ⇣ Cursemark  ━━━━━━━━━━━━────────  58%  downloading  2.1 GB / 3.6 GB`
fn job_line(job: &Job) -> Line<'static> {
    const BAR: usize = 20;
    let name = shorten(&job.name, 30);
    let mut spans = vec![Span::styled(
        format!(" {} {name}  ", if job.uninstall { "✕" } else { "⇣" }),
        Style::default().fg(accent()).add_modifier(Modifier::BOLD),
    )];
    let dimmed = Style::default().fg(dim());
    match (&job.note, &job.progress) {
        (Some(note), _) => spans.push(Span::styled(note.clone(), dimmed)),
        (None, Some(p)) => match p.percent() {
            Some(pct) => {
                let full = pct as usize * BAR / 100;
                spans.push(Span::styled("━".repeat(full), Style::default().fg(accent())));
                spans.push(Span::styled("─".repeat(BAR - full), dimmed));
                spans.push(Span::raw(format!(" {pct:>3}%")));
                spans.push(Span::styled(
                    format!("  {}  {} / {}", p.stage, crate::steam::human_bytes(p.done), crate::steam::human_bytes(p.total)), dimmed));
                if let Some((speed, left)) = job.pace() {
                    spans.push(Span::styled(
                        format!("  {}/s  {} left", crate::steam::human_bytes(speed), short_time(left)), dimmed));
                }
            }
            // steamcmd says "unknown" once it is done with the files.
            None if p.stage == "unknown" => spans.push(Span::styled("finishing…", dimmed)),
            None => spans.push(Span::styled(format!("{}…", p.stage), dimmed)),
        },
        (None, None) if job.uninstall => spans.push(Span::styled("uninstalling…", dimmed)),
        (None, None) => spans.push(Span::styled("signing in to steamcmd…", dimmed)),
    }
    Line::from(spans)
}

fn short_time(secs: u64) -> String {
    match secs {
        0..60      => "under 1 min".into(),
        60..3600   => format!("{} min", secs.div_ceil(60)),
        _          => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
    }
}

/// Breaks a line into rows of at most `width` cells, between words where it
/// can and inside a word (file paths) that is longer than a row.
fn wrap(line: &str, width: usize) -> Vec<String> {
    let cells = |s: &str| Span::raw(s).width();
    let mut rows = vec![String::new()];
    for word in line.split_inclusive(' ') {
        if cells(rows.last().unwrap()) + cells(word.trim_end()) > width && !rows.last().unwrap().is_empty() {
            rows.push(String::new());
        }
        for c in word.chars() {
            let row = rows.last_mut().unwrap();
            let mut longer = row.clone();
            longer.push(c);
            if cells(longer.trim_end()) > width && !row.is_empty() {
                rows.push(c.to_string());
            } else {
                *row = longer;
            }
        }
    }
    rows
}

/// The newest rows of `lines` that fit, so the latest news is never cut off.
fn last_rows(lines: &[String], width: u16, height: u16) -> Vec<Line<'static>> {
    let mut rows: Vec<String> = lines.iter().flat_map(|l| wrap(l, usize::from(width).max(1))).collect();
    let extra = rows.len().saturating_sub(usize::from(height));
    rows.drain(..extra);
    rows.into_iter().map(Line::from).collect()
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max { return s.to_string(); }
    s.chars().take(max - 1).chain(['…']).collect()
}

/// Key hints for the active tab.
fn key_hints(app: &App) -> &'static str {
    match app.active_tab {
        Tab::Library | Tab::Wishlist if app.search_mode =>
            " ESC: Cancel search  |  Type to filter",
        Tab::Library =>
           " i install · u uninstall · p play · o options · / search · l sync · ? keys",
        Tab::Wishlist =>
           " / search · l low · d Deck · m price · ] [ shots · s sort · o open · r refresh · ? keys",
        Tab::Stats =>
           " Tab next tab · ? keys · q quit",
    }
}

// ─────────────────────────────────────────────
// Library tab
// ─────────────────────────────────────────────
fn draw_library(f: &mut Frame, app: &App, covers: &mut ImageRenderer, area: Rect) {
    // Detail panel is fixed at 48 cols (46 image cols + 2 border)
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(48)])
        .split(area);

    draw_game_list(f, app, chunks[0]);
    draw_game_detail(f, app, covers, chunks[1]);
}

fn draw_game_list(f: &mut Frame, app: &App, area: Rect) {
    let inner = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(area);

    draw_search_box(f, &app.search, app.search_mode, inner[0]);

    // Game list
    let waiting = app.queue.waiting();
    let items: Vec<ListItem> = app.filtered.iter().map(|&i| {
        let g = &app.games[i];
        let job        = app.jobs.iter().find(|j| j.app_id == g.app_id);
        let installing = job.filter(|j| j.running() && !j.uninstall);
        let queued     = waiting.iter().position(|&id| id == g.app_id);
        let (icon, icon_color) = match job {
            _ if queued.is_some()                 => ("⋯ ", accent()),
            _ if installing.is_some()             => ("⇣ ", accent()),
            Some(j) if j.success == Some(false)   => ("✕ ", err()),
            _ if g.installed                      => ("● ", ok()),
            _                                     => ("○ ", dim()),
        };
        let mut spans = vec![
            Span::styled(icon, Style::default().fg(icon_color)),
            Span::raw(g.name.as_str()),
        ];
        if let Some(pct) = installing.and_then(|j| j.progress.as_ref()?.percent()) {
            spans.push(Span::styled(format!("  {pct}%"), Style::default().fg(accent())));
        }
        if let Some(place) = queued {
            spans.push(Span::styled(format!("  queued {}", place + 1), Style::default().fg(dim())));
        }
        ListItem::new(Line::from(spans))
    }).collect();

    let title = if app.filtered.len() == app.games.len() {
        format!(" Games ({}) ", app.games.len())
    } else {
        format!(" Games ({}/{}) ", app.filtered.len(), app.games.len())
    };

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(title))
        .highlight_style(Style::default().fg(sel()).add_modifier(Modifier::BOLD))
        .highlight_symbol("▶ ");

    let scroll = app.library_scroll.get().fit(app.filtered.len(), inner[1].height.saturating_sub(2).into());
    let mut state = ListState::default().with_offset(scroll.offset);
    state.select(if app.filtered.is_empty() { None } else { Some(app.selected) });
    f.render_stateful_widget(list, inner[1], &mut state);
    app.library_scroll.set(Scroll { offset: state.offset(), ..scroll });
}

fn draw_search_box(f: &mut Frame, search: &str, typing: bool, area: Rect) {
    let text: String = if typing {
        format!("🔍 {}_", search)
    } else if search.is_empty() {
        " Search...".into()
    } else {
        format!("🔍 {}", search)
    };
    let style = Style::default().fg(if typing { accent() } else { dim() });
    f.render_widget(
        Paragraph::new(text)
            .style(style)
            .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(" Filter ")),
        area,
    );
}

fn draw_game_detail(f: &mut Frame, app: &App, covers: &mut ImageRenderer, area: Rect) {
    // Cover block: 11 rows = 9 image cells + 2 border rows
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(11), Constraint::Min(0)])
        .split(area);

    let cover_block = Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(" Cover ").style(Style::default().fg(dim()));
    let cover_area  = cover_block.inner(chunks[0]);
    f.render_widget(cover_block, chunks[0]);
    if let Some(g) = app.selected_game() {
        covers.render(f, g.app_id, cover_area);
    }

    match app.selected_game() {
        None => {
            f.render_widget(
                Paragraph::new("No game selected.")
                    .style(Style::default().fg(dim()))
                    .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border()))),
                chunks[1],
            );
        }
        Some(g) => {
            let mut rows = vec![
                Row::new(vec![
                    Cell::from("AppID").style(Style::default().fg(dim())),
                    Cell::from(g.app_id.to_string()),
                ]),
                Row::new(vec![
                    Cell::from("Playtime").style(Style::default().fg(dim())),
                    Cell::from(format_playtime(g.playtime_mins)),
                ]),
                Row::new(vec![
                    Cell::from("Last played").style(Style::default().fg(dim())),
                    Cell::from(format_timestamp(g.last_played)),
                ]),
                Row::new(vec![
                    Cell::from("Status").style(Style::default().fg(dim())),
                    if g.installed {
                        Cell::from(Span::styled("✅ Installed",     Style::default().fg(ok())))
                    } else {
                        Cell::from(Span::styled("○  Not installed", Style::default().fg(dim())))
                    },
                ]),
            ];
            if g.installed {
                if let Some(bytes) = crate::steam::game_size_on_disk(&app.steamlib, g.app_id) {
                    rows.push(Row::new(vec![
                        Cell::from("Size").style(Style::default().fg(dim())),
                        Cell::from(crate::steam::human_bytes(bytes)),
                    ]));
                }
            }

            let table = Table::new(rows, [Constraint::Length(14), Constraint::Min(0)])
                .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(format!(" {} ", g.name)));
            f.render_widget(table, chunks[1]);
        }
    }
}

// ─────────────────────────────────────────────
// Wishlist tab
// ─────────────────────────────────────────────
fn draw_wishlist(f: &mut Frame, app: &App, covers: &mut ImageRenderer, area: Rect) {
    if app.wishlist.is_empty() {
        let (text, color) = if app.wishlist_loading {
            ("⏳ Fetching wishlist sales…", accent())
        } else {
            ("Press R to fetch wishlist sales", dim())
        };
        f.render_widget(
            Paragraph::new(text)
                .alignment(Alignment::Center)
                .style(Style::default().fg(color))
                .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(" Wishlist ")),
            area,
        );
        return;
    }

    // Preview of the selected game: beside the list, or below it in a narrow window.
    let area = if area.width >= 130 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(48)])
            .split(area);
        draw_wish_side(f, app, covers, cols[1]);
        cols[0]
    } else if area.height >= 24 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(11)])
            .split(area);
        draw_wish_strip(f, app, covers, rows[1]);
        rows[0]
    } else {
        area
    };

    let inner = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(area);
    draw_search_box(f, &app.wishlist_filter.search, app.search_mode, inner[0]);
    let area = inner[1];

    let sort_label = match app.wishlist_sort {
        WishlistSort::Deal     => "Deal",
        WishlistSort::Discount => "Discount",
        WishlistSort::Price    => "Price",
        WishlistSort::Reviews  => "Reviews",
    };

    let sym = app.wishlist.first().map_or(String::new(), |e| currency_symbol(&e.currency));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    // Narrow windows drop the least useful columns; the price keeps the deal's color.
    let show_deal = area.width >= 105;
    let show_all  = area.width >= 130;
    let money = |v: f64| format!("{}{:.2}", sym, v);
    let low   = |v: Option<f64>| Cell::from(v.map_or_else(|| "N/A".into(), money)).style(Style::default().fg(dim()));

    let mut columns = vec![("Game", Constraint::Min(18))];
    if show_deal { columns.push(("Deal", Constraint::Length(21))); }
    columns.push(("Price", Constraint::Length(10)));
    if show_all  { columns.push(("Regular", Constraint::Length(9))); }
    columns.extend([
        ("Discount",  Constraint::Length(8)),
        ("Ends",      Constraint::Length(4)),
        ("Reviews",   Constraint::Length(7)),
        ("EA",        Constraint::Length(2)),
        ("Linux",     Constraint::Length(5)),
        ("Deck",      Constraint::Length(10)),
        ("Steam Low", Constraint::Length(9)),
    ]);
    if show_all  { columns.push(("Historic Low", Constraint::Length(12))); }

    let header = Row::new(columns.iter().map(|(title, _)| *title).collect::<Vec<_>>())
        .style(Style::default().fg(accent()).add_modifier(Modifier::BOLD));

    let rows: Vec<Row> = app.wishlist_view.iter().map(|&i| {
        let e = &app.wishlist[i];
        let deal = Style::default().fg(deal_color(&e.deal_tag));
        let mut cells = vec![Cell::from(e.name.as_str())];
        if show_deal { cells.push(Cell::from(e.deal_tag.as_str()).style(deal)); }
        let price = format!("{}{}", money(e.current_price), if e.bundle.is_some() { "+" } else { "" });
        cells.push(Cell::from(price).style(if show_deal { Style::default() } else { deal }));
        if show_all  { cells.push(Cell::from(money(e.regular_price)).style(Style::default().fg(dim()))); }
        cells.extend([
            Cell::from(format!("-{}%", e.discount_percent)).style(Style::default().fg(warn())),
            Cell::from(e.sale_ends.map_or_else(String::new, |end| time_left(end, now))).style(Style::default().fg(dim())),
            review_cell(e.review_pct),
            Cell::from(if e.early_access { "EA" } else { "" }).style(Style::default().fg(warn())),
            Cell::from(if e.linux { "●" } else { "○" }).style(Style::default().fg(if e.linux { ok() } else { dim() })),
            deck_cell(e.deck),
            low(e.store_low),
        ]);
        if show_all  { cells.push(low(e.historical_low)); }
        Row::new(cells)
    }).collect();

    let table = Table::new(rows, columns.iter().map(|(_, width)| *width).collect::<Vec<_>>())
    .header(header)
    .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border()))
        .title(wishlist_title(app, sort_label, &sym)))
    .row_highlight_style(Style::default().fg(sel()).add_modifier(Modifier::BOLD))
    .highlight_symbol("▶ ");

    // Borders and the header row take three lines.
    let scroll = app.wishlist_scroll.get().fit(app.wishlist_view.len(), area.height.saturating_sub(3).into());
    let mut state = ratatui::widgets::TableState::default().with_offset(scroll.offset);
    state.select(if app.wishlist_view.is_empty() { None } else { Some(app.wishlist_sel) });
    f.render_stateful_widget(table, area, &mut state);
    app.wishlist_scroll.set(Scroll { offset: state.offset(), ..scroll });
}

// ─────────────────────────────────────────────
// Stats tab
// ─────────────────────────────────────────────
pub fn draw_stats(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(5), Constraint::Min(0)])
        .split(area);

    draw_stat_cards(f, app, chunks[0]);
    draw_stat_charts(f, app, chunks[1]);
}

fn draw_stat_cards(f: &mut Frame, app: &App, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(33), Constraint::Percentage(33), Constraint::Percentage(34)])
        .split(area);

    let total     = app.games.len();
    let installed = app.games.iter().filter(|g| g.installed).count();
    let total_h   = app.games.iter().map(|g| g.playtime_mins as u64).sum::<u64>() / 60;

    let cards: [(&str, String, Color); 3] = [
        (" Total Games ",    total.to_string(),          accent()),
        (" Installed ",      installed.to_string(),       ok()),
        (" Total Playtime ", format!("{}h", total_h),    warn()),
    ];

    for (i, (title, value, color)) in cards.iter().enumerate() {
        f.render_widget(
            Paragraph::new(value.as_str())
                .alignment(Alignment::Center)
                .style(Style::default().fg(*color).add_modifier(Modifier::BOLD))
                .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(*title)),
            cols[i],
        );
    }
}

fn draw_stat_charts(f: &mut Frame, app: &App, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    // Top 10 most played bar chart
    let mut top: Vec<&Game> = app.games.iter().collect();
    top.sort_by_key(|g| std::cmp::Reverse(g.playtime_mins));
    top.truncate(10);

    let bar_data: Vec<Bar> = top.iter().map(|g| {
        let label = if g.name.chars().count() > 14 {
            format!("{}…", g.name.chars().take(13).collect::<String>())
        } else {
            g.name.clone()
        };
        Bar::default()
            .value(g.playtime_mins as u64 / 60)
            .label(Line::from(label))
            .style(Style::default().fg(accent()))
    }).collect();

    f.render_widget(
        BarChart::default()
            .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(" Top 10 by Playtime (hours) "))
            .data(BarGroup::default().bars(&bar_data))
            .bar_width(3)
            .bar_gap(1)
            .value_style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD))
            .label_style(Style::default().fg(dim())),
        cols[0],
    );

    // Recently played list
    let mut recent: Vec<&Game> = app.games.iter().filter(|g| g.last_played > 0).collect();
    recent.sort_by_key(|g| std::cmp::Reverse(g.last_played));
    recent.truncate(15);

    let items: Vec<ListItem> = recent.iter().map(|g| {
        ListItem::new(Line::from(vec![
            Span::styled("▸ ", Style::default().fg(accent())),
            Span::raw(g.name.as_str()),
        ]))
    }).collect();

    f.render_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(" Recently Played "))
            .style(Style::default().fg(Color::White)),
        cols[1],
    );
}

// ─────────────────────────────────────────────
// Help popup (`?`)
// ─────────────────────────────────────────────

/// Every key, grouped by where it works. Section titles start with `#`.
const HELP: &[(&str, &str)] = &[
    ("#", "Everywhere"),
    ("Tab / Shift+Tab", "next / previous tab"),
    ("?", "this help (any key closes it)"),
    ("q", "quit"),
    ("#", "Library and Wishlist"),
    ("j / k  ↓ / ↑", "move"),
    ("gg / G", "jump to the top / bottom"),
    ("Ctrl+d / Ctrl+u", "half a screen down / up"),
    ("/", "search as you type (Enter or Esc to stop)"),
    ("#", "Library"),
    ("Esc", "clear the search and the status message"),
    ("i", "install (queued if one is running), or show its output"),
    ("u", "uninstall, or take it out of the queue"),
    ("p", "play (launches through Steam)"),
    ("o", "launch options (saving restarts Steam)"),
    ("l", "sync the library from Steam"),
    ("#", "Wishlist"),
    ("l", "only games at their lowest Steam price"),
    ("d", "only Steam Deck Verified games"),
    ("] / [", "next / previous screenshot"),
    ("m", "max price: 20 → 50 → 100 → any"),
    ("Esc", "clear the search, filters and status message"),
    ("r", "refresh sales from IsThereAnyDeal"),
    ("s", "sort: best deal → discount → price → reviews"),
    ("o", "open the store page in the browser"),
    ("#", "Install popup"),
    ("Esc", "hide it; the install goes on in the background"),
    ("any key", "close it once the install has finished"),
];

fn draw_help(f: &mut Frame, area: Rect) {
    let width = 72.min(area.width);
    let height = (HELP.len() as u16 + 2).min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup);

    let lines: Vec<Line> = HELP.iter().map(|(key, what)| {
        if *key == "#" {
            Line::from(Span::styled(format!(" {what}"), Style::default().fg(accent()).add_modifier(Modifier::BOLD)))
        } else {
            Line::from(vec![
                Span::styled(format!("   {key:<18}"), Style::default().fg(ok())),
                Span::raw(*what),
            ])
        }
    }).collect();

    let block = Block::default()
        .title(" Keys ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(accent()));
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

// ─────────────────────────────────────────────
// Launch options popup (`o`)
// ─────────────────────────────────────────────
fn draw_options(f: &mut Frame, editor: &crate::options::Editor, area: Rect) {
    let width = 90.min(area.width);
    let height = 5.min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup);
    let room = usize::from(width.saturating_sub(5)).max(1);
    let lines = vec![
        input_line(&editor.text, editor.cursor, room),
        Line::from(""),
        Line::from(Span::styled(" Example: PROTON_USE_WINED3D=1 %command%   (empty = none)", Style::default().fg(dim()))),
    ];
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL)
            .title(format!(" Launch options of {} ", shorten(&editor.name, 50)))
            .title_bottom(" Enter: save, Steam restarts · Esc: cancel ")
            .border_style(Style::default().fg(accent()))),
        popup,
    );
}

/// The part of the text around the cursor that fits, with the cursor marked.
fn input_line(text: &str, cursor: usize, room: usize) -> Line<'static> {
    let chars: Vec<char> = text.chars().chain([' ']).collect();
    let start = (cursor + 1).saturating_sub(room);
    let end = chars.len().min(start + room);
    let part = |r: std::ops::Range<usize>| chars[r].iter().collect::<String>();
    Line::from(vec![
        Span::raw(format!(" {}", part(start..cursor))),
        Span::styled(part(cursor..cursor + 1), Style::default().add_modifier(Modifier::REVERSED)),
        Span::raw(part(cursor + 1..end)),
    ])
}

// ─────────────────────────────────────────────
// Install progress popup
// ─────────────────────────────────────────────
fn draw_install_popup(f: &mut Frame, job: &Job, area: Rect) {
    let popup = centered_rect(70, 60, area);
    f.render_widget(Clear, popup);

    let name = &job.name;
    let (title, hint, border_color) = match job.success {
        None if job.uninstall => (format!(" Uninstalling {name} "), " Esc: hide ", accent()),
        None                  => (format!(" Installing {name} "),   " Esc: hide, the install goes on ", accent()),
        Some(true)            => (format!(" {name} — Done ✅ "),    " Any key: close ", ok()),
        Some(false)           => (format!(" {name} — Failed ❌ "),  " Any key: close ", err()),
    };

    let display = last_rows(&job.output, popup.width.saturating_sub(2), popup.height.saturating_sub(2));

    f.render_widget(
        Paragraph::new(display)
            .block(Block::default().borders(Borders::ALL).title(title).title_bottom(hint)
                .border_style(Style::default().fg(border_color))),
        popup,
    );
}

// ─────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────
fn centered_rect(pct_x: u16, pct_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(vert[1])[1]
}

fn format_playtime(mins: u32) -> String {
    let h = mins / 60;
    let m = mins % 60;
    if h == 0 { format!("{}m", m) } else { format!("{}h {}m", h, m) }
}

fn format_timestamp(ts: u64) -> String {
    if ts == 0 { return "Never".into(); }
    let mut rem = ts;
    let days = rem / 86400; rem %= 86400;
    let hours = rem / 3600; rem %= 3600;
    let mins = rem / 60;
    let mut year = 1970u64;
    let mut d = days;
    loop {
        let yd = if is_leap(year) { 366 } else { 365 };
        if d < yd { break; }
        d -= yd; year += 1;
    }
    let mdays: [u64; 12] = [31, if is_leap(year) { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 1u64;
    for m in mdays {
        if d < m { break; }
        d -= m; month += 1;
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", year, month, d + 1, hours, mins)
}

fn is_leap(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

fn deal_color(tag: &str) -> Color {
    if tag.contains("All-Time")   { err()  }
    else if tag.contains("Cross") { Color::LightRed }
    else if tag.contains("1-Year") { warn() }
    else                          { ok()   }
}

/// Cover, screenshot and description, stacked. Short windows skip the cover:
/// the screenshot says more about the game.
fn draw_wish_side(f: &mut Frame, app: &App, covers: &mut ImageRenderer, area: Rect) {
    let cover_rows = if area.height >= 34 { 11 } else { 0 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(cover_rows), Constraint::Length(15), Constraint::Min(0)])
        .split(area);

    if cover_rows > 0 {
        let block = panel(" Cover ".into());
        let inside = block.inner(chunks[0]);
        f.render_widget(block, chunks[0]);
        if let Some(e) = app.selected_wish() {
            match &e.cover_url {
                Some(url) => covers.render_url(f, url, inside),
                None      => covers.render(f, e.app_id, inside),
            }
        }
    }
    draw_screenshot(f, app, covers, chunks[1]);
    draw_wish_text(f, app, chunks[2]);
}

/// Screenshot on the left, description on the right.
fn draw_wish_strip(f: &mut Frame, app: &App, covers: &mut ImageRenderer, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(34), Constraint::Min(0)])
        .split(area);
    draw_screenshot(f, app, covers, cols[0]);
    draw_wish_text(f, app, cols[1]);
}

fn draw_screenshot(f: &mut Frame, app: &App, covers: &mut ImageRenderer, area: Rect) {
    let shots = app.selected_wish().map_or(&[][..], |e| &e.screenshots);
    let title = if shots.is_empty() {
        " Screenshot ".into()
    } else {
        format!(" Screenshot {}/{} ", app.wishlist_shot + 1, shots.len())
    };
    let block = panel(title);
    let inside = block.inner(area);
    f.render_widget(block, area);
    match shots.get(app.wishlist_shot) {
        Some(url) => covers.render_url(f, url, inside),
        None      => f.render_widget(Paragraph::new("No screenshots.").style(Style::default().fg(dim())), inside),
    }
}

fn draw_wish_text(f: &mut Frame, app: &App, area: Rect) {
    let Some(e) = app.selected_wish() else {
        f.render_widget(Paragraph::new("No game selected.").style(Style::default().fg(dim())).block(panel(String::new())), area);
        return;
    };
    let mut lines = vec![Line::from(Span::styled(e.tags.join(" · "), Style::default().fg(accent())))];
    if let Some(b) = &e.bundle { lines.push(Line::from(Span::styled(bundle_text(b, &currency_symbol(&e.currency)), Style::default().fg(ok())))); }
    lines.push(Line::from(e.description.as_str()));
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }).block(panel(format!(" {} ", e.name))), area);
}

/// Why the price has a `+`.
fn bundle_text(b: &BundleDeal, sym: &str) -> String {
    let owned = match b.owned.as_slice() {
        [one]            => one.clone(),
        [one, rest @ ..] => format!("{one} and {} more", rest.len()),
        []               => "the rest".into(),
    };
    format!("+ {}% off in “{}”, as you own {owned} ({sym}{:.2} without)", b.percent, b.name, b.plain_price)
}

fn panel(title: String) -> Block<'static> {
    Block::default().borders(Borders::ALL).border_style(Style::default().fg(border())).title(title)
}

/// Sort order, counts and active filters, plus a mark while refreshing.
fn wishlist_title(app: &App, sort_label: &str, sym: &str) -> String {
    let (shown, total) = (app.wishlist_view.len(), app.wishlist.len());
    let count = if shown == total { total.to_string() } else { format!("{shown}/{total}") };
    let mut title = format!(" Wishlist Sales — sorted by {sort_label} ({count} on sale) ");
    let filter = &app.wishlist_filter;
    if filter.at_low        { title.push_str("· Steam low "); }
    if filter.deck_verified { title.push_str("· Deck verified "); }
    if let Some(max) = filter.max_price { title.push_str(&format!("· up to {sym}{max} ")); }
    if app.wishlist_loading { title.push_str("· ⏳ refreshing… "); }
    title
}

/// Positive reviews, colored at Steam's own thresholds (70% positive, 40% mixed).
fn review_cell(pct: Option<u32>) -> Cell<'static> {
    let (text, color) = match pct {
        None              => ("—".into(), dim()),
        Some(p) if p >= 70 => (format!("{p}%"), ok()),
        Some(p) if p >= 40 => (format!("{p}%"), warn()),
        Some(p)            => (format!("{p}%"), err()),
    };
    Cell::from(text).style(Style::default().fg(color))
}

fn deck_cell(rating: u8) -> Cell<'static> {
    let (text, color) = match rating {
        3 => ("● verified", ok()),
        2 => ("● playable", warn()),
        1 => ("● no",       err()),
        _ => ("○",          dim()),
    };
    Cell::from(text).style(Style::default().fg(color))
}

/// Symbol for an ISO currency code; codes without a familiar one are shown as is.
fn currency_symbol(code: &str) -> String {
    match code {
        "BRL" => "R$",
        "USD" => "$",
        "EUR" => "€",
        "GBP" => "£",
        "AUD" => "A$",
        "CAD" => "C$",
        "JPY" => "¥",
        ""    => "",
        other => return format!("{other} "),
    }.into()
}

/// Whole days left, or hours on the last day.
fn time_left(end: u64, now: u64) -> String {
    match end.saturating_sub(now) {
        0               => "over".into(),
        s if s < 86_400 => format!("{}h", s / 3600),
        s               => format!("{}d", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_job(app_id: u32, name: &str, startup: Vec<String>) -> Job {
        Job::new(crate::steamcmd::Task { app_id, name: name.into(), uninstall: false, startup })
    }

    #[test]
    fn the_progress_line_follows_the_install() {
        let mut job = test_job(7, "X", vec![]);
        assert_eq!(job_line(&job).to_string(), " ⇣ X  signing in to steamcmd…");
        let mut at = |s: &str| {
            job.feed(crate::app::InstallMsg::Line(format!("Update state (0x61) {s}")));
            job_line(&job).to_string()
        };
        assert_eq!(at("reconfiguring, progress: 0.00 (0 / 0)"), " ⇣ X  reconfiguring…");
        let line = at("downloading, progress: 50.00 (1073741824 / 2147483648)");
        assert!(line.starts_with(" ⇣ X  ━━━━━━━━━━──────────  50%  downloading  "), "{line}");
        assert_eq!(at("unknown, progress: 0.00 (0 / 0)"), " ⇣ X  finishing…");
        job.feed(crate::app::InstallMsg::Finished(Err("no space".into())));
        assert!(jobs_line(&[job], 0).unwrap().to_string().contains("X failed"));
    }

    #[test]
    fn the_line_counts_the_queue_and_sums_up_at_the_end() {
        use crate::app::InstallMsg::Finished;
        let text = |jobs: &[Job], queued| jobs_line(jobs, queued).unwrap().to_string();
        assert!(jobs_line(&[], 0).is_none());
        let (mut a, mut b) = (test_job(1, "A", vec![]), test_job(2, "B", vec![]));
        assert!(text(std::slice::from_ref(&a), 2).ends_with("  ·  2 queued"));
        a.feed(Finished(Err("no space".into())));
        assert!(text(&[a.clone(), b.clone()], 0).ends_with("  ·  1 failed"));
        b.feed(Finished(Ok("B installed.".into())));
        assert_eq!(text(std::slice::from_ref(&b), 0), " ✅ B installed  ·  Esc clears");
        assert!(text(&[b.clone(), b.clone()], 0).contains("all 2 done"));
        assert!(text(&[a, b], 0).contains("A failed"), "a later success doesn't hide it");
    }

    #[test]
    fn the_options_line_scrolls_with_the_cursor() {
        let shown = |cursor| input_line("abcdef", cursor, 4).to_string();
        assert_eq!([shown(0), shown(3), shown(6)], [" abcd", " abcd", " def "]);
        assert_eq!(input_line("", 0, 4).to_string(), "  ");

        let editor = crate::options::Editor::new(7, "X".into(), "A=1 %command%".into());
        for (w, h) in [(100, 30), (20, 4), (3, 2)] {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw_options(f, &editor, f.area())).unwrap();
            if w == 100 { assert!(term.backend().to_string().contains(" A=1 %command%")); }
        }
    }

    #[test]
    fn the_popup_always_shows_the_newest_line() {
        let mut output: Vec<String> = (0..30).map(|i| format!("{i} {} '/a/{}'", "long words here ".repeat(4), "path".repeat(40))).collect();
        output.push("newest".into());
        let mut job = test_job(7, "X", output);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|f| draw_install_popup(f, &job, f.area())).unwrap();
        assert!(term.backend().to_string().contains("newest"));
        job.output.clear();
        term.draw(|f| draw_install_popup(f, &job, f.area())).unwrap();
    }

    #[test]
    fn rows_break_between_words_and_inside_long_paths() {
        assert_eq!(wrap("one two three", 8), ["one two ", "three"]);
        assert_eq!(wrap("to /very/long/path", 6), ["to ", "/very/", "long/p", "ath"]);
        assert_eq!(wrap("❌ no", 5), ["❌ no"], "an emoji is two cells wide");
        assert_eq!(wrap("", 5), [""]);
    }

    #[test]
    fn install_time_is_short() {
        assert_eq!(short_time(12), "under 1 min");
        assert_eq!(short_time(61), "2 min");
        assert_eq!(short_time(3600 + 25 * 60), "1 h 25 min");
    }

    #[test]
    fn long_names_are_shortened_by_characters() {
        assert_eq!(shorten("Ação", 4), "Ação");
        assert_eq!(shorten("Açãozinha", 4), "Açã…");
    }

    #[test]
    fn prices_use_the_symbol_of_their_currency() {
        assert_eq!(currency_symbol("EUR"), "€");
        assert_eq!(currency_symbol("BRL"), "R$");
        assert_eq!(currency_symbol("NOK"), "NOK ");
    }

    #[test]
    fn the_bundle_is_explained() {
        let mut b = BundleDeal { name: "Pair".into(), percent: 10, owned: vec!["A".into()], plain_price: 29.24 };
        assert_eq!(bundle_text(&b, "R$"), "+ 10% off in “Pair”, as you own A (R$29.24 without)");
        b.owned.extend(["B".into(), "C".into()]);
        assert!(bundle_text(&b, "R$").contains("as you own A and 2 more"));
    }

    #[test]
    fn time_left_is_in_days_then_hours() {
        assert_eq!(time_left(11 * 86_400 + 5, 0), "11d");
        assert_eq!(time_left(86_399, 0), "23h");
        assert_eq!(time_left(10, 10), "over");
        assert_eq!(time_left(5, 10), "over");
    }

    fn screen(app: &App, height: u16, draw: fn(&mut Frame, &App, Rect)) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, height)).unwrap();
        term.draw(|f| draw(f, app, f.area())).unwrap();
        term.backend().to_string()
    }

    #[test]
    fn the_list_only_scrolls_at_its_edges() {
        let db = crate::db::Database::open(std::path::Path::new(":memory:")).unwrap();
        let mut app = App::new(&db, std::path::PathBuf::new()).unwrap();
        app.games = (0..30).map(crate::app::test_game).collect();
        app.apply_filter();
        app.selected = 20;
        let before = screen(&app, 15, draw_game_list);
        let rows = app.library_scroll.get().height;
        assert!(before.matches("Game 0").count() == rows && rows > 5, "{before}");
        app.selected = 18;
        let after = screen(&app, 15, draw_game_list);
        assert!(after.contains("▶ ○ Game 018") && after.contains("Game 020"), "{after}");

        app.selected = 29;
        screen(&app, 15, draw_game_list);
        let taller = screen(&app, 20, draw_game_list);
        assert_eq!(taller.matches("Game 0").count(), rows + 5, "no blank rows in a taller window: {taller}");
    }
}
