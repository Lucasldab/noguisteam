// main.rs — Entry point, event loop

mod app;
mod cover;
mod db;
mod launch;
mod options;
mod setup;
mod steam;
mod steamcmd;
mod ui;

use app::{App, Confirm, InstallMsg, PopupKey, Tab, WishlistEntry, WishlistFilter, WishlistSort};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use db::Database;
use steamcmd::{Steamcmd, Stop, Task};
use cover::ImageRenderer;
use ratatui::{backend::CrosstermBackend, Terminal};
use std::{
    io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

const USAGE: &str = "\
Usage: noguisteam [login]

  (no command)  open the TUI
  login         log steamcmd in once (asks for password + Steam Guard);
                installs and uninstalls then use the cached session

Settings: ~/.config/noguisteam/env (created on first run)
";

/// The link to the install thread. Outlives the TUI, so quitting can still
/// wait for the thread to clean up.
struct Installs {
    tx:   mpsc::Sender<InstallMsg>,
    rx:   mpsc::Receiver<InstallMsg>,
    stop: Stop,
}

fn main() -> anyhow::Result<()> {
    let cmd = std::env::args().nth(1);
    if matches!(cmd.as_deref(), Some("-h" | "--help" | "help")) {
        print!("{USAGE}");
        return Ok(());
    }

    let paths = setup::Paths::resolve();
    if setup::write_env_template(&paths.env_file)? {
        println!("Created {} — put your Steam Web API key in it", paths.env_file.display());
        println!("(https://steamcommunity.com/dev/apikey), then run noguisteam again.");
        return Ok(());
    }
    setup::make_private(&paths.env_file);
    // Real environment variables win over the file.
    dotenv::from_path(&paths.env_file).ok();
    if std::env::var_os("STEAM_PASSWORD").is_some() {
        eprintln!("note: STEAM_PASSWORD is ignored — run `noguisteam login` once instead, and remove it from {}",
                  paths.env_file.display());
    }

    match cmd.as_deref() {
        None => {}
        Some("login") => {
            let (binary, username) = steam::login_target(&paths.env_file)?;
            let cmd = steamcmd::Steamcmd::new(binary, username.clone(),
                                              steam::client_steamapps(), paths.steamcmd_home.clone());
            return setup::login(&cmd, &username);
        }
        Some(other) => anyhow::bail!("unknown command `{other}`\n\n{USAGE}"),
    }

    let config = steam::SteamConfig::from_env(&paths.env_file, paths.steamcmd_home.clone())?;
    if let Some(dir) = paths.db.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let db_path      = paths.db.clone();
    let db           = Database::open(&db_path)?;

    // ── Color palette ─────────────────────────
    // Prefer ~/.config/noguisteam/colors.json (XDG); fall back to an old
    // checkout's colors.json. Missing files use the built-in palette.
    let palette_path = xdg_config_path("colors.json")
        .filter(|p| p.exists())
        .or_else(|| paths.legacy.as_ref().map(|r| r.join("colors.json")))
        .unwrap_or_default();
    ui::set_palette(ui::load_palette_from(&palette_path));

    // One shared HTTP client (connection pool, gzip, timeouts) used for
    // every Steam/ITAD/CDN request in the app.
    let http = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("noguisteam/", env!("CARGO_PKG_VERSION")))
        .build()?;

    let mut app  = App::new(&db, config.steamlib.clone())?;

    // Query the terminal's graphics protocol before raw mode / alt screen.
    // A query nobody answers leaves ratatui-image's reader thread waiting on
    // stdin: it eats the first key and switches the terminal out of raw mode.
    let picker = if in_tmux_without_client() {
        ratatui_image::picker::Picker::halfblocks()
    } else {
        ratatui_image::picker::Picker::from_query_stdio()
            .unwrap_or_else(|_| ratatui_image::picker::Picker::halfblocks())
    };
    let _ = io::Write::flush(&mut io::stdout());
    let mut renderer = ImageRenderer::new(http.clone(), picker);

    // Restore terminal on panic so the user sees a usable shell + panic message
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::event::DisableMouseCapture,
        );
        original_hook(panic_info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend  = CrosstermBackend::new(stdout);
    let mut term = Terminal::new(backend)?;

    let (tx, rx)  = mpsc::channel::<InstallMsg>();
    let installs  = Installs { tx, rx, stop: Stop::default() };

    let result = run(&mut term, &mut app, &db, &db_path, &config, &mut renderer, &http, &installs);

    disable_raw_mode()?;
    execute!(term.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
    term.show_cursor()?;

    if let Err(e) = result {
        eprintln!("Error: {}", e);
    }
    if app.queue.active() {
        wind_down(&app, &installs);
    }
    Ok(())
}

/// Quit while a job runs: the queue is dropped, an install stops (it resumes
/// next time), an uninstall finishes, and Steam comes back before the shell does.
fn wind_down(app: &App, installs: &Installs) {
    println!("Finishing up…");
    app.queue.clear();
    installs.stop.request();
    let mut name = app.running_job().map(|j| j.name.clone()).unwrap_or_default();
    loop {
        match installs.rx.recv_timeout(Duration::from_millis(200)) {
            Ok(InstallMsg::Started(task))       => name = task.name,
            Ok(InstallMsg::Line(_))             => {}
            Ok(InstallMsg::Note(note))          => println!("{note}"),
            Ok(InstallMsg::Finished(Ok(done)))  => println!("{done}"),
            Ok(InstallMsg::Finished(Err(why)))  => println!("{name}: {why}"),
            Err(_) if !app.queue.active()       => break,
            Err(_)                              => {}
        }
    }
}

// ─────────────────────────────────────────────
// Main loop
// ─────────────────────────────────────────────
#[allow(clippy::too_many_arguments)]
fn run(
    term:     &mut Terminal<CrosstermBackend<io::Stdout>>,
    app:      &mut App,
    db:       &Database,
    db_path:  &Path,
    config:   &steam::SteamConfig,
    renderer: &mut ImageRenderer,
    http:     &reqwest::blocking::Client,
    installs: &Installs,
) -> anyhow::Result<()> {

    let (wishlist_tx, wishlist_rx) = mpsc::channel::<Result<Vec<WishlistEntry>, String>>();
    let (sync_tx, sync_rx)         = mpsc::channel::<Result<usize, String>>();

    let launches = launch::Launches::new();
    let (options_tx, options_rx) = mpsc::channel::<String>();

    // ── Hydrate wishlist from on-disk cache; auto-refresh if stale (>6h) ──
    const WISHLIST_TTL_SECS: u64 = 6 * 3600;
    if let Some((entries, age)) = db.load_wishlist_cache::<WishlistEntry>() {
        // A cache written by an older version lacks what the tab shows now.
        let old_cache = entries.iter().any(|e| e.currency.is_empty());
        app.set_wishlist(entries);
        let mins = age / 60;
        let label = if mins < 60 { format!("{}m", mins) } else { format!("{}h", mins / 60) };
        app.set_status(format!("Wishlist cached ({} ago — press R to refresh).", label));

        if (age > WISHLIST_TTL_SECS || old_cache) && config.itad_key.is_some() {
            app.wishlist_loading = true;
            spawn_wishlist_fetch(config, db_path, http, wishlist_tx.clone());
        }
    }

    // ── Optional auto-sync at startup (AUTO_SYNC=1 in .env) ──
    if config.auto_sync {
        app.sync_loading = true;
        app.set_status("Auto-syncing library…");
        let db_p   = db_path.to_path_buf();
        let cfg    = config.clone();
        let tx     = sync_tx.clone();
        let client = http.clone();
        thread::spawn(move || {
            let result = steam::sync_library_to(&client, &cfg, &db_p)
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
    }

    // Draw only when something on screen may have changed.
    let mut dirty = true;

    loop {
        // ── Drain install subprocess output ──
        while let Ok(msg) = installs.rx.try_recv() {
            dirty = true;
            if app.feed_job(msg) {
                let _ = app.reload_games(db);
            }
        }

        // ── Drain wishlist fetch result ──────
        if let Ok(result) = wishlist_rx.try_recv() {
            dirty = true;
            app.wishlist_loading = false;
            match result {
                Ok(entries) => {
                    app.set_wishlist(entries);
                    app.set_status(format!("{} sales found.", app.wishlist.len()));
                }
                Err(e) => app.set_status(format!("Error: {}", e)),
            }
        }

        // ── Drain library sync result ────────
        if let Ok(result) = sync_rx.try_recv() {
            dirty = true;
            app.sync_loading = false;
            match result {
                Ok(n)  => { let _ = app.reload_games(db); app.set_status(format!("Synced — {} games.", n)); }
                Err(e) => app.set_status(format!("Sync failed: {}", e)),
            }
        }

        // ── What became of the last launch ───
        if let Some(text) = launches.message() {
            dirty = true;
            app.set_status(text);
        }

        // ── Launch options saved, or not ─────
        if let Ok(text) = options_rx.try_recv() {
            dirty = true;
            app.saving_options = false;
            app.set_status(text);
        }

        // ── Force full redraw if flagged ─────
        if app.needs_clear {
            app.needs_clear = false;
            term.clear()?;
            dirty = true;
        }

        // ── Draw TUI ─────────────────────────
        if renderer.take_finished() { dirty = true; }
        if dirty {
            term.draw(|f| ui::draw(f, app, renderer))?;
            dirty = false;
        }

        // ── Poll events ──────────────────────
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }

        let ev = event::read()?;
        dirty = !matches!(ev, Event::Mouse(_)); // nothing reacts to the mouse
        if let Event::Key(key) = ev {
            if app.options.is_some() {
                handle_options(key, app, config, &options_tx);
                continue;
            }
            let previous = app.confirm.take();
            let after_g  = std::mem::take(&mut app.pending_g);
            // Help popup: any key closes it.
            if app.show_help {
                app.show_help = false;
                continue;
            }
            let quit = matches!(key.code, KeyCode::Char('q' | 'Q')) && !app.search_mode
                && !key.modifiers.contains(KeyModifiers::CONTROL);
            // `q` still works in the popup of a running job.
            if !(quit && app.running_job().is_some())
                && app.popup_key(key.code == KeyCode::Esc) == PopupKey::Handled
            {
                continue;
            }
            if key.code == KeyCode::Esc && !app.search_mode && app.dismiss_finished() {
                continue;
            }
            if key.code == KeyCode::Char('?') && !app.search_mode {
                app.show_help = true;
                continue;
            }
            if navigate(key, after_g, app) { continue; }
            match key.code {
                _ if quit => {
                    let queued = match app.queue.waiting().len() {
                        0 => String::new(),
                        n => format!(" and drops the {n} queued"),
                    };
                    let warning = match app.running_job() {
                        Some(j) if !j.uninstall => format!("{} is still installing — q again stops it{queued} (it resumes when you install it again).", j.name),
                        Some(j)                 => format!("{} is still uninstalling — q again quits once it is done{queued}.", j.name),
                        None                    => String::new(),
                    };
                    app.should_quit = app.confirmed(Confirm::Quit, previous, warning);
                }
                KeyCode::Tab => {
                    app.next_tab();
                }
                KeyCode::BackTab => {
                    app.prev_tab();
                }
                _ => {}
            }

            if app.should_quit {
                // Steam is stopped for a moment; don't leave it that way.
                if app.saving_options {
                    app.set_status("Waiting for Steam to start again…");
                    term.draw(|f| ui::draw(f, app, renderer))?;
                    let _ = options_rx.recv_timeout(Duration::from_secs(60));
                }
                break;
            }
            if quit { continue; }

            match app.active_tab {
                Tab::Library  => handle_library(key, previous, app, db_path, config, installs, &launches, sync_tx.clone(), http),
                Tab::Wishlist => handle_wishlist(key, app, config, db_path, http, wishlist_tx.clone()),
                Tab::Stats    => {}
            }
        }
    }

    Ok(())
}

/// Moves the selection of the open tab's list; true when the key is used up.
/// Ctrl with any other letter is used up too, so Ctrl+U can never uninstall.
fn navigate(key: crossterm::event::KeyEvent, after_g: bool, app: &mut App) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char(_));
    if app.search_mode { return ctrl; }

    let half = (app.scroll().get().height / 2).max(1);
    let row  = app.selected_row();
    let target = match key.code {
        KeyCode::Char('d') if ctrl        => row + half,
        KeyCode::Char('u') if ctrl        => row.saturating_sub(half),
        _ if ctrl                         => return true,
        KeyCode::Up   | KeyCode::Char('k') => row.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => row + 1,
        KeyCode::Char('g') if after_g     => 0,
        KeyCode::Char('g')                => { app.pending_g = true; return true; }
        KeyCode::Char('G')                => usize::MAX,
        _                                 => return false,
    };
    if app.select_row(target) && app.active_tab == Tab::Wishlist {
        show_wishlist_url(app);
    }
    true
}

// ─────────────────────────────────────────────
// Library key handling
// ─────────────────────────────────────────────
#[allow(clippy::too_many_arguments)]
fn handle_library(
    key:              crossterm::event::KeyEvent,
    previous:         Option<Confirm>,
    app:              &mut App,
    db_path:          &Path,
    config:           &steam::SteamConfig,
    installs:         &Installs,
    launches:         &launch::Launches,
    sync_tx:          mpsc::Sender<Result<usize, String>>,
    http:             &reqwest::blocking::Client,
) {
    if app.search_mode {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => { app.search_mode = false; }
            KeyCode::Backspace => { app.search.pop(); app.search_library(); }
            KeyCode::Char(c)   => { app.search.push(c); app.search_library(); }
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Char('/') => {
            app.search_mode = true;
        }
        KeyCode::Char('i') | KeyCode::Char('I') => {
            if let Some(game) = app.selected_game().cloned() {
                if app.show_job(game.app_id) {
                    return;
                }
                if app.queue.waiting().contains(&game.app_id) {
                    app.set_status(format!("{} is already queued — u takes it out.", game.name));
                    return;
                }
                if game.installed {
                    app.set_status(format!("{} is already installed.", game.name));
                    return;
                }
                let app_id = game.app_id;
                let mut startup = vec![format!("Starting install for {}…", game.name)];
                if let Some(free) = steam::free_bytes_for(&config.steamlib) {
                    startup.push(format!("💾 {} free on the Steam library's disk.", steam::human_bytes(free)));
                }

                start(app, config, db_path, installs, Task { app_id, name: game.name, uninstall: false, startup });
            }
        }
        KeyCode::Char('u') | KeyCode::Char('U') => {
            if let Some(game) = app.selected_game().cloned() {
                if app.queue.remove(game.app_id) {
                    app.set_status(format!("Took {} out of the queue.", game.name));
                    return;
                }
                if app.running_job().is_some_and(|j| j.app_id == game.app_id) {
                    app.show_job(game.app_id);
                    return;
                }
                if !game.installed {
                    app.set_status(format!("{} is not installed.", game.name));
                    return;
                }
                let app_id = game.app_id;
                let startup = vec![format!("Uninstalling {} via steamcmd…", game.name)];
                start(app, config, db_path, installs, Task { app_id, name: game.name, uninstall: true, startup });
            }
        }
        KeyCode::Char('p') | KeyCode::Char('P') => {
            if app.saving_options {
                app.set_status("Steam is restarting to save the launch options, one moment…");
                return;
            }
            if let Some(game) = app.selected_game().cloned() {
                let warning = "steamcmd has signed Steam out, so achievements may not count — p again plays anyway.";
                if !app.confirmed(Confirm::Play, previous, warning.into()) {
                    return;
                }
                app.set_status(format!("Launching {}…", game.name));
                launches.start(game.app_id, game.name, &config.steamlib);
                app.needs_clear = true;
            }
        }
        KeyCode::Char('o') | KeyCode::Char('O') => {
            if app.saving_options {
                app.set_status("Steam is restarting to save the launch options, one moment…");
                return;
            }
            let Some(game) = app.selected_game().cloned() else { return };
            match options::settings_file(&config.steamlib, &config.steam_id)
                .ok_or_else(|| anyhow::anyhow!("STEAM_ID is not a valid id"))
                .and_then(|file| options::read(&file, game.app_id))
            {
                Ok(text) => app.options = Some(options::Editor::new(game.app_id, game.name, text)),
                Err(e)   => app.set_status(format!("No launch options: {e}")),
            }
        }
        KeyCode::Char('l') | KeyCode::Char('L') => {
            if app.sync_loading {
                app.set_status("Already syncing…".to_string());
                return;
            }
            app.sync_loading = true;
            app.set_status("Syncing library… (you can keep using the UI)".to_string());

            let db_p      = db_path.to_path_buf();
            let cfg_clone = config.clone();
            let tx        = sync_tx;
            let client    = http.clone();
            thread::spawn(move || {
                let result = steam::sync_library_to(&client, &cfg_clone, &db_p)
                    .map_err(|e| e.to_string());
                let _ = tx.send(result);
            });
        }
        KeyCode::Esc => {
            if !app.search.is_empty() { app.search.clear(); app.search_library(); }
            app.clear_status();
        }
        _ => {}
    }
}

/// Keys while the launch options are open.
fn handle_options(key: crossterm::event::KeyEvent, app: &mut App, config: &steam::SteamConfig, tx: &mpsc::Sender<String>) {
    let Some(editor) = app.options.as_mut() else { return };
    match key.code {
        KeyCode::Esc => app.options = None,
        KeyCode::Enter => {
            if !editor.changed() {
                app.options = None;
            } else if app.saving_options {
                app.set_status("Still saving the last launch options, one moment…");
            } else if app.queue.active() {
                app.set_status("An install is running and Steam has to restart — press Enter again when it is done.");
            } else if steam::is_game_running() {
                app.set_status("A game is running and Steam has to restart — close it, then press Enter again.");
            } else if let Some(file) = options::settings_file(&config.steamlib, &config.steam_id) {
                let Some(editor) = app.options.take() else { return };
                app.saving_options = true;
                app.set_status(format!("Saving the launch options of {} (Steam restarts)…", editor.name));
                let tx = tx.clone();
                thread::spawn(move || {
                    let text = editor.text.trim();
                    let _ = tx.send(match steam::set_launch_options(&file, editor.app_id, text) {
                        Ok(()) if text.is_empty() => format!("{} has no launch options now.", editor.name),
                        Ok(())                    => format!("Launch options of {} saved.", editor.name),
                        Err(e)                    => format!("Launch options of {} not saved: {e}", editor.name),
                    });
                });
            }
        }
        // Ctrl with a letter types nothing.
        KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::CONTROL) => {}
        code => editor.key(code),
    }
}

// ─────────────────────────────────────────────
// Wishlist key handling
// ─────────────────────────────────────────────
fn handle_wishlist(
    key: crossterm::event::KeyEvent,
    app: &mut App,
    config: &steam::SteamConfig,
    db_path: &Path,
    http: &reqwest::blocking::Client,
    wishlist_tx: mpsc::Sender<Result<Vec<WishlistEntry>, String>>,
) {
    if app.search_mode {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => { app.search_mode = false; }
            KeyCode::Backspace => { app.wishlist_filter.search.pop(); app.filter_wishlist(); }
            KeyCode::Char(c)   => { app.wishlist_filter.search.push(c); app.filter_wishlist(); }
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Char('s') | KeyCode::Char('S') => {
            app.wishlist_sort = match app.wishlist_sort {
                WishlistSort::Deal     => WishlistSort::Discount,
                WishlistSort::Discount => WishlistSort::Price,
                WishlistSort::Price    => WishlistSort::Reviews,
                WishlistSort::Reviews  => WishlistSort::Deal,
            };
            app.sort_wishlist();
        }
        KeyCode::Char('/') => {
            app.search_mode = true;
        }
        KeyCode::Char('l') => {
            app.wishlist_filter.at_low = !app.wishlist_filter.at_low;
            app.filter_wishlist();
        }
        KeyCode::Char('d') => {
            app.wishlist_filter.deck_verified = !app.wishlist_filter.deck_verified;
            app.filter_wishlist();
        }
        KeyCode::Char(c @ (']' | '[')) => {
            app.step_screenshot(c == ']');
        }
        KeyCode::Char('m') => {
            app.wishlist_filter.next_price_cap();
            app.filter_wishlist();
        }
        KeyCode::Esc => {
            if app.wishlist_filter != WishlistFilter::default() {
                app.wishlist_filter = WishlistFilter::default();
                app.filter_wishlist();
            }
            app.clear_status();
        }
        KeyCode::Char('o') | KeyCode::Char('O') => {
            if let Some(entry) = app.selected_wish() {
                let url = entry.url.clone();
                let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                match std::process::Command::new(opener)
                    .arg(&url)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(_)  => {
                        app.set_status(format!("Opening: {}", url));
                        app.needs_clear = true; // xdg-open can briefly corrupt the buffer
                    }
                    Err(e) => app.set_status(format!("Failed to open URL: {}", e)),
                }
            }
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            if app.wishlist_loading {
                app.set_status("Already fetching wishlist…".to_string());
                return;
            }
            app.wishlist_loading = true;
            app.set_status("Fetching wishlist… (you can keep using the UI)".to_string());
            spawn_wishlist_fetch(config, db_path, http, wishlist_tx);
        }
        _ => {}
    }
}

fn spawn_wishlist_fetch(
    config:  &steam::SteamConfig,
    db_path: &Path,
    http:    &reqwest::blocking::Client,
    tx:      mpsc::Sender<Result<Vec<WishlistEntry>, String>>,
) {
    let cfg    = config.clone();
    let db_p   = db_path.to_path_buf();
    let client = http.clone();
    thread::spawn(move || {
        let result = (|| -> Result<Vec<WishlistEntry>, String> {
            let db = Database::open(&db_p).map_err(|e| e.to_string())?;
            let entries = steam::fetch_wishlist_sales(&client, &cfg, &db)
                .map_err(|e| e.to_string())?;
            // Refresh on-disk cache; ignore failure since the data is still good.
            let _ = db.save_wishlist_cache(&entries);
            Ok(entries)
        })();
        let _ = tx.send(result);
    });
}

/// Starts an install or uninstall with its popup open, or queues it quietly
/// if another one is running.
fn start(app: &mut App, config: &steam::SteamConfig, db_path: &Path, installs: &Installs, task: Task) {
    if app.saving_options {
        app.set_status("Steam is restarting to save the launch options, one moment…");
        return;
    }
    let (app_id, name) = (task.app_id, task.name.clone());
    app.forget_job(app_id);
    let starts_now = Steamcmd::from_config(config)
        .enqueue(task, &app.queue, db_path.to_path_buf(), installs.tx.clone(), installs.stop.clone());
    if starts_now {
        app.popup = Some(app_id);
    } else {
        app.set_status(format!("Queued {name} — u takes it out."));
    }
}

fn show_wishlist_url(app: &mut App) {
    if let Some(entry) = app.selected_wish() {
        app.set_status(format!("O: open  |  {}", entry.url));
    }
}

// ─────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────
/// Inside tmux the image query is passed through to the outer terminal; with
/// no client attached (a detached session) there is none to answer it.
fn in_tmux_without_client() -> bool {
    let Some(pane) = std::env::var_os("TMUX_PANE").filter(|_| std::env::var_os("TMUX").is_some()) else {
        return false;
    };
    std::process::Command::new("tmux")
        .arg("display").arg("-p").arg("-t").arg(pane).arg("#{session_attached}")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| no_client_attached(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or(false)
}

/// `#{session_attached}` is the number of clients showing the session.
fn no_client_attached(session_attached: &str) -> bool {
    session_attached.trim() == "0"
}

fn xdg_config_path(file: &str) -> Option<PathBuf> {
    let base = std::env::var("XDG_CONFIG_HOME").ok()
        .map(PathBuf::from)
        .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("noguisteam").join(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tmux_session_with_no_client_cannot_answer_the_image_query() {
        assert!(no_client_attached("0\n"));
        assert!(!no_client_attached("1\n"));
        assert!(!no_client_attached("2"));
        assert!(!no_client_attached(""), "unknown: query as before");
    }

    use crossterm::event::KeyEvent;

    /// A library of `n` games, drawn in a list `height` rows high.
    fn library(n: u32, height: usize) -> App {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let mut app = App::new(&db, PathBuf::new()).unwrap();
        app.games = (0..n).map(app::test_game).collect();
        app.apply_filter();
        app.library_scroll.set(app::Scroll { offset: 0, height });
        app
    }

    fn press(app: &mut App, keys: &str) -> bool {
        press_with(app, keys, KeyModifiers::NONE)
    }

    fn press_with(app: &mut App, keys: &str, modifiers: KeyModifiers) -> bool {
        let mut used = false;
        for c in keys.chars() {
            let after_g = std::mem::take(&mut app.pending_g);
            used = navigate(KeyEvent::new(KeyCode::Char(c), modifiers), after_g, app);
        }
        used
    }

    #[test]
    fn gg_and_shift_g_jump_to_the_ends() {
        let mut app = library(50, 10);
        press(&mut app, "G");
        assert_eq!(app.selected, 49);
        press(&mut app, "g");
        assert_eq!(app.selected, 49, "one g only waits for the second");
        press(&mut app, "g");
        assert_eq!(app.selected, 0);
        press(&mut app, "jgjg");
        assert_eq!(app.selected, 2, "another key in between cancels the g");
    }

    #[test]
    fn ctrl_d_and_ctrl_u_move_half_a_screen() {
        let mut app = library(12, 10);
        assert!(press_with(&mut app, "d", KeyModifiers::CONTROL));
        assert_eq!(app.selected, 5);
        press_with(&mut app, "dd", KeyModifiers::CONTROL);
        assert_eq!(app.selected, 11);
        assert!(press_with(&mut app, "u", KeyModifiers::CONTROL), "must not reach u = uninstall");
        assert_eq!(app.selected, 6);
        press_with(&mut app, "uu", KeyModifiers::CONTROL);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn ctrl_with_a_letter_never_runs_that_letter() {
        let mut app = library(5, 10);
        for c in ["i", "l", "p", "g", "j"] {
            assert!(press_with(&mut app, c, KeyModifiers::CONTROL), "Ctrl+{c}");
        }
        assert_eq!(app.selected, 0);
        assert!(!press(&mut app, "u"), "a plain letter still gets through");
        app.search_mode = true;
        assert!(press_with(&mut app, "d", KeyModifiers::CONTROL), "nor types it");
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn letters_still_type_in_the_search_box() {
        let mut app = library(5, 10);
        app.search_mode = true;
        assert!(!press(&mut app, "g") && !press(&mut app, "G") && !press(&mut app, "j"));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn an_empty_list_does_not_move() {
        let mut app = library(0, 0);
        for tab in [Tab::Library, Tab::Wishlist, Tab::Stats] {
            app.active_tab = tab;
            press(&mut app, "Gggjk");
            press_with(&mut app, "du", KeyModifiers::CONTROL);
        }
        assert_eq!((app.selected, app.wishlist_sel), (0, 0));
    }
}
