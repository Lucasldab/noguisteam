// launch.rs — What Steam does after `p`: updates first, starts the game, or gives up
//
// `steam steam://run/<id>` returns at once and says nothing. Steam's own logs
// do: console_log.txt has the steps of the launch, content_log.txt the updates
// it waits for (often of Proton, not of the game).

use crate::steam::acf_number;
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(400);
/// An update has ended and the launch has not moved on.
const DROPPED_AFTER: Duration = Duration::from_secs(12);
/// Steam's own dialogs usually answer themselves within a second.
const ASKING_AFTER: Duration = Duration::from_secs(5);
/// Nothing at all in the logs: no reaction, or stuck at a step.
const STUCK_AFTER: Duration = Duration::from_secs(120);
/// A game that runs this long without a window is left alone.
const WINDOW_WAIT: Duration = Duration::from_secs(300);

// ─────────────────────────────────────────────
// Reading the logs
// ─────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
struct Update {
    app_id: u32,
    bytes:  u64,
    active: bool,
}

/// What the logs have said about one launch so far.
#[derive(Debug, Default)]
struct Trace {
    app_id:  u32,
    task:    Option<String>,
    asking:  bool,
    failed:  Option<String>,
    started: bool,
    update:  Option<Update>,
}

impl Trace {
    fn new(app_id: u32) -> Self {
        Trace { app_id, ..Default::default() }
    }

    /// A line of console_log.txt; true when it is about this launch.
    fn console(&mut self, line: &str) -> bool {
        if line.contains(&format!("Game process added : AppID {} ", self.app_id)) {
            self.started = true;
            return true;
        }
        if !line.contains(&format!("GameAction [AppID {},", self.app_id)) {
            return false;
        }
        let Some((_, step)) = line.split_once(" : LaunchApp ") else { return false };
        let word = |s: &str| s.split_whitespace().next().unwrap_or_default().to_string();
        if let Some(task) = step.strip_prefix("changed task to ") {
            self.task = Some(word(task));
            self.asking = false;
        } else if step.starts_with("waiting for user response") {
            self.asking = true;
        } else if step.starts_with("continues with") {
            self.asking = false;
        } else if let Some(why) = step.strip_prefix("failed with ") {
            self.failed = Some(word(why));
        }
        true
    }

    /// A line of content_log.txt; true when it is about an update.
    fn content(&mut self, line: &str) -> bool {
        let Some((_, rest)) = line.split_once("] AppID ") else { return false };
        let Some((id, what)) = rest.split_once(' ') else { return false };
        let Ok(app_id) = id.parse::<u32>() else { return false };
        let same = self.update.as_ref().is_some_and(|u| u.app_id == app_id);

        if let Some(sizes) = what.strip_prefix("update started : download ") {
            let bytes = sizes.split(['/', ',']).nth(1).and_then(|n| n.trim().parse().ok()).unwrap_or(0);
            self.update = Some(Update { app_id, bytes, active: true });
        } else if what.starts_with("state changed") && what.contains("Update Running") {
            match &mut self.update {
                Some(u) if same => u.active = true,
                _ => self.update = Some(Update { app_id, bytes: 0, active: true }),
            }
        } else if what.starts_with("scheduler finished") && same {
            if let Some(u) = &mut self.update { u.active = false; }
        } else {
            return same;
        }
        true
    }
}

#[derive(Debug, PartialEq)]
enum Step {
    /// Still going; the text for the status line.
    Wait(String),
    /// Steam has started the game.
    Started,
    /// Steam gave up.
    Stopped(String),
}

/// `quiet` = time since the logs last mentioned the launch or an update.
/// `label` names an app; `percent` is how far its download is, if known.
fn step(trace: &Trace, name: &str, quiet: Duration, label: &dyn Fn(u32) -> String, percent: &dyn Fn(u32) -> Option<u64>) -> Step {
    if trace.started {
        return Step::Started;
    }
    if let Some(why) = &trace.failed {
        return Step::Stopped(format!("Steam could not start {name} ({why})."));
    }
    let downloading = matches!(trace.task.as_deref(), None | Some("DownloadingDepots" | "CheckShaderDepotManifest"));
    if let Some(u) = trace.update.as_ref().filter(|_| downloading) {
        let what = if u.app_id == trace.app_id { name.to_string() } else { label(u.app_id) };
        if u.active {
            let detail = match (percent(u.app_id), u.bytes) {
                (Some(p), _) => format!(" ({p}%)"),
                (None, 0)    => String::new(),
                (None, n)    => format!(" ({})", crate::steam::human_bytes(n)),
            };
            return Step::Wait(format!("Steam is updating {what} first{detail}…"));
        }
        if quiet >= DROPPED_AFTER {
            return Step::Stopped(format!("Steam updated {what} but did not start {name} — press p again."));
        }
        return Step::Wait(format!("Steam has updated {what}, waiting for {name} to start…"));
    }
    if trace.asking && quiet >= ASKING_AFTER {
        return Step::Wait(format!("Steam is asking something about {name} in its own window."));
    }
    if quiet >= STUCK_AFTER {
        return Step::Stopped(match &trace.task {
            None    => format!("Steam did not react to {name} — is it running and logged in?"),
            Some(t) => format!("Steam got stuck starting {name} (at {t}) — press p again."),
        });
    }
    Step::Wait(match trace.task.as_deref() {
        Some("DownloadingDepots")    => format!("Steam is checking for updates before {name}…"),
        Some("SynchronizingCloud")   => format!("Syncing the saves of {name}…"),
        Some("ProcessingShaderCache") => format!("Preparing the shaders of {name}…"),
        _                            => format!("Launching {name}…"),
    })
}

/// Whole lines added to a file since the last look.
struct Tail {
    path: PathBuf,
    pos:  u64,
}

impl Tail {
    fn from_end(path: PathBuf) -> Self {
        let pos = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Tail { path, pos }
    }

    fn lines(&mut self) -> Vec<String> {
        let Ok(mut file) = fs::File::open(&self.path) else { return vec![] };
        // Steam starts a new file once in a while.
        if file.metadata().is_ok_and(|m| m.len() < self.pos) { self.pos = 0; }
        let mut bytes = vec![];
        if file.seek(SeekFrom::Start(self.pos)).is_err() || file.read_to_end(&mut bytes).is_err() {
            return vec![];
        }
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        self.pos += whole as u64;
        String::from_utf8_lossy(&bytes[..whole]).lines().map(str::to_string).collect()
    }
}

/// Steam's log directory: beside the library, else the client's usual places.
fn logs_dir(steamlib: &Path) -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let beside = steamlib.parent().map(|p| p.join("logs"));
    beside.into_iter()
        .chain([".local/share/Steam/logs", ".steam/steam/logs"].map(|p| Path::new(&home).join(p)))
        .find(|p| p.join("console_log.txt").is_file())
}

/// The name in an app manifest: `\t"name"\t\t"Proton Experimental"`.
fn manifest_name(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let mut quoted = l.split('"').skip(1).step_by(2);
        (quoted.next()? == "name").then(|| quoted.next().map(str::to_string))?
    })
}

// ─────────────────────────────────────────────
// The game's process and window
// ─────────────────────────────────────────────

/// The `reaper` process Steam runs this game under.
fn reaper(app_id: u32) -> Option<u32> {
    let out = Command::new("pgrep").args(["-x", "reaper"]).output().ok()?;
    let wanted = format!("AppId={app_id}");
    String::from_utf8_lossy(&out.stdout).split_whitespace().filter_map(|p| p.parse().ok()).find(|pid: &u32| {
        fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|c| c.split(|b| *b == 0).any(|arg| arg == wanted.as_bytes()))
    })
}

/// The parent in a /proc/<pid>/stat, whose second field may hold spaces and ')'.
fn parent_in(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

fn descends_from(mut pid: u32, ancestor: u32) -> bool {
    while pid > 1 {
        if pid == ancestor { return true; }
        let Some(parent) = fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|s| parent_in(&s)) else { return false };
        pid = parent;
    }
    false
}

#[derive(Debug, PartialEq)]
struct Window {
    address:   String,
    workspace: String,
}

/// The game's window in `hyprctl clients -j`. Proton names the class after the
/// app; a native game is known by its process.
fn window_in(clients: &str, app_id: u32, is_game: &dyn Fn(u32) -> bool) -> Option<Window> {
    let clients: serde_json::Value = serde_json::from_str(clients).ok()?;
    let class = format!("steam_app_{app_id}");
    clients.as_array()?.iter().find(|c| {
        c["mapped"] != false
            && (c["class"] == class.as_str() || c["pid"].as_u64().is_some_and(|p| is_game(p as u32)))
    }).map(|c| Window {
        address:   c["address"].as_str().unwrap_or_default().to_string(),
        workspace: c["workspace"]["name"].as_str().unwrap_or("?").to_string(),
    })
}

fn hyprctl(args: &[&str]) -> Option<String> {
    let out = Command::new("hyprctl").args(args).stderr(Stdio::null()).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Hyprland is the only desktop asked about windows.
fn on_hyprland() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
}

fn find_window(app_id: u32, reaper: u32) -> Option<Window> {
    window_in(&hyprctl(&["clients", "-j"])?, app_id, &|pid| descends_from(pid, reaper))
}

/// Go to the window. A Lua config takes only the first form, a classic one only the second.
fn focus(window: &Window) {
    let lua = format!("hl.dsp.focus({{ window = \"address:{}\" }})", window.address);
    if hyprctl(&["dispatch", &lua]).is_none_or(|out| out.trim() != "ok") {
        hyprctl(&["dispatch", "focuswindow", &format!("address:{}", window.address)]);
    }
}

// ─────────────────────────────────────────────
// Watching a launch
// ─────────────────────────────────────────────

/// The latest launch and the messages about it. A new launch silences the old one.
pub struct Launches {
    tx:      mpsc::Sender<(u64, String)>,
    rx:      mpsc::Receiver<(u64, String)>,
    current: Arc<AtomicU64>,
}

impl Launches {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Launches { tx, rx, current: Arc::default() }
    }

    /// The next status line about the latest launch.
    pub fn message(&self) -> Option<String> {
        let current = self.current.load(Ordering::Relaxed);
        self.rx.try_iter().filter(|(id, _)| *id == current).last().map(|(_, text)| text)
    }

    /// Asks Steam to run the game and reports what comes of it. A game that is
    /// already running is only brought to the front.
    pub fn start(&self, app_id: u32, name: String, steamlib: &Path) {
        let id = self.current.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, current, steamlib) = (self.tx.clone(), self.current.clone(), steamlib.to_path_buf());
        thread::spawn(move || {
            let mut last = String::new();
            // False once a newer launch has taken over.
            let mut say = |text: String| {
                if text != last {
                    let _ = tx.send((id, text.clone()));
                    last = text;
                }
                current.load(Ordering::Relaxed) == id
            };
            if reaper(app_id).is_none() && !launch(app_id, &name, &steamlib, &mut say) {
                return;
            }
            wait_for_window(app_id, &name, &mut say);
        });
    }
}

/// True once Steam has started the game.
fn launch(app_id: u32, name: &str, steamlib: &Path, say: &mut dyn FnMut(String) -> bool) -> bool {
    // Opened before Steam is asked, so nothing it logs is missed.
    let mut logs = logs_dir(steamlib)
        .map(|d| (Tail::from_end(d.join("console_log.txt")), Tail::from_end(d.join("content_log.txt"))));
    let asked = Command::new("steam")
        .args(["-silent", &format!("steam://run/{app_id}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(e) = asked {
        say(format!("Could not run steam: {e}"));
        return false;
    }

    let manifest = |id: u32| fs::read_to_string(steamlib.join(format!("appmanifest_{id}.acf"))).unwrap_or_default();
    let label = |id: u32| manifest_name(&manifest(id)).unwrap_or_else(|| format!("app {id}"));
    let percent = |id: u32| {
        let text = manifest(id);
        let (done, all) = (acf_number(&text, "BytesDownloaded")?, acf_number(&text, "BytesToDownload")?);
        (done > 0 && done < all).then(|| done * 100 / all)
    };

    let mut trace = Trace::new(app_id);
    let mut heard = Instant::now();
    loop {
        if let Some((console, content)) = &mut logs {
            for line in console.lines() { if trace.console(&line) { heard = Instant::now(); } }
            for line in content.lines() { if trace.content(&line) { heard = Instant::now(); } }
        }
        // The process itself counts too, in case the log's wording changes.
        trace.started |= reaper(app_id).is_some();
        match step(&trace, name, heard.elapsed(), &label, &percent) {
            Step::Started       => return true,
            Step::Stopped(text) => { say(text); return false; }
            Step::Wait(text)    => if !say(text) { return false; },
        }
        thread::sleep(POLL);
    }
}

fn wait_for_window(app_id: u32, name: &str, say: &mut dyn FnMut(String) -> bool) {
    if !on_hyprland() {
        say(format!("{name} is running."));
        return;
    }
    let since = Instant::now();
    let mut seen = false;
    while since.elapsed() < WINDOW_WAIT {
        match reaper(app_id) {
            Some(pid) => {
                seen = true;
                if let Some(window) = find_window(app_id, pid) {
                    // Not if another game was launched meanwhile.
                    if say(format!("{name} is running on workspace {}.", window.workspace)) { focus(&window); }
                    return;
                }
            }
            None if seen || since.elapsed() > ASKING_AFTER => {
                say(format!("{name} closed before it opened a window."));
                return;
            }
            None => {}
        }
        if !say(format!("Starting {name}…")) { return; }
        thread::sleep(POLL);
    }
    say(format!("{name} is running, but has not opened a window."));
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: u32 = 3526710;
    const SOON: Duration = Duration::from_secs(1);

    fn now(trace: &Trace, quiet: Duration) -> Step {
        step(trace, "Crab", quiet, &|id| if id == 1493710 { "Proton Experimental".into() } else { format!("app {id}") }, &|_| None)
    }
    fn wait(text: &str) -> Step { Step::Wait(text.into()) }
    fn action(rest: &str) -> String {
        format!("[2026-12-24 22:41:35] GameAction [AppID {GAME}, ActionID 2] : LaunchApp {rest}")
    }

    // Steam's log of 2026-12-24: a Proton update hit damaged files, Steam
    // repaired it and never went back to starting the game.
    #[test]
    fn a_launch_dropped_after_a_proton_update_is_noticed() {
        let mut t = Trace::new(GAME);
        assert_eq!(now(&t, SOON), wait("Launching Crab…"));
        assert!(t.console("[2026-12-24 22:39:17] GameAction [AppID 3526710, ActionID 1] : LaunchApp changed task to DownloadingDepots with \"\""));
        assert_eq!(now(&t, SOON), wait("Steam is checking for updates before Crab…"));

        t.content("[2026-12-24 22:39:17] AppID 3526710 state changed : Fully Installed,Update Queued,Update Running,");
        t.content("[2026-12-24 22:39:17] AppID 3526710 scheduler finished : staying in schedule (result Suspended, state 0xc) ");
        t.content("[2026-12-24 22:39:17] AppID 1493710 state changed : Update Required,Fully Installed,Update Queued,Update Running,");
        assert_eq!(now(&t, SOON), wait("Steam is updating Proton Experimental first…"));
        t.content("[2026-12-24 22:39:18] AppID 1493710 update started : download 0/71152, store 0/0, reuse 0/747587932, delta 0/614187947, stage 0/796967498 ");
        t.content("[2026-12-24 22:39:18] AppID 1493710 scheduler finished : removed from schedule (result Corrupt game files, state 0x48e) ");
        assert_eq!(now(&t, SOON), wait("Steam has updated Proton Experimental, waiting for Crab to start…"));

        t.content("[2026-12-24 22:39:23] AppID 1493710 update started : download 0/124858144, store 0/0, reuse 0/274351386, delta 0/140951401, stage 0/796967498 ");
        assert_eq!(now(&t, Duration::from_secs(600)), wait("Steam is updating Proton Experimental first (119.1 MB)…"));
        t.content("[2026-12-24 22:39:46] AppID 1493710 finished update, 2 mounted depots (BuildID 27566432) : 1493711 (96115516423999185)");
        t.content("[2026-12-24 22:39:46] AppID 1493710 scheduler finished : removed from schedule (result No Error, state 0xc) ");
        assert_eq!(now(&t, DROPPED_AFTER), Step::Stopped("Steam updated Proton Experimental but did not start Crab — press p again.".into()));
    }

    #[test]
    fn a_launch_that_goes_on_after_an_update_is_not_called_dropped() {
        let mut t = Trace::new(GAME);
        t.content("[x] AppID 1493710 update started : download 0/10, store 0/0");
        t.content("[x] AppID 1493710 scheduler finished : removed from schedule (result No Error, state 0xc) ");
        t.console(&action("changed task to SynchronizingCloud with \"\""));
        assert_eq!(now(&t, DROPPED_AFTER), wait("Syncing the saves of Crab…"));
        t.console(&action("changed task to CreatingProcess with \"\""));
        assert!(t.console(&format!("[x] Game process added : AppID {GAME} \"/home/u/steam-launch-wrapper -- reaper SteamLaunch AppId={GAME}\"")));
        assert_eq!(now(&t, SOON), Step::Started);
    }

    #[test]
    fn a_question_from_steam_is_reported_only_when_it_stays_open() {
        let mut t = Trace::new(GAME);
        t.console(&action("changed task to ShowInterstitials with \"\""));
        t.console(&action("waiting for user response to ShowInterstitials \"\""));
        assert_eq!(now(&t, SOON), wait("Launching Crab…"));
        assert_eq!(now(&t, ASKING_AFTER), wait("Steam is asking something about Crab in its own window."));
        t.console(&action("continues with user response \"ShowInterstitials\""));
        assert_eq!(now(&t, ASKING_AFTER), wait("Launching Crab…"));
    }

    #[test]
    fn failures_and_silence_end_the_wait() {
        let mut t = Trace::new(GAME);
        assert!(matches!(now(&t, STUCK_AFTER), Step::Stopped(s) if s.contains("did not react")));
        t.console(&action("failed with AppError_51 with \"\""));
        assert_eq!(now(&t, SOON), Step::Stopped("Steam could not start Crab (AppError_51).".into()));
    }

    #[test]
    fn other_games_and_their_updates_do_not_count() {
        let mut t = Trace::new(GAME);
        assert!(!t.console("[x] GameAction [AppID 35267, ActionID 1] : LaunchApp changed task to Completed with \"\""));
        assert!(!t.console("[x] Game process added : AppID 35267101 \"x\""));
        assert!(!t.content("[x] AppID 10 state changed : Fully Installed,"));
        assert!(!t.content("[x] Current download rate: 0.000 Mbps"));
        // Once the launch is past its downloads, a background update is not what it waits for.
        t.console(&action("changed task to SynchronizingCloud with \"\""));
        t.content("[x] AppID 10 update started : download 0/99, store 0/0");
        assert_eq!(now(&t, SOON), wait("Syncing the saves of Crab…"));
    }

    #[test]
    fn a_known_percentage_replaces_the_size() {
        let mut t = Trace::new(GAME);
        t.content("[x] AppID 3526710 update started : download 0/1000, store 0/0");
        let s = step(&t, "Crab", SOON, &|_| unreachable!(), &|_| Some(40));
        assert_eq!(s, wait("Steam is updating Crab first (40%)…"));
    }

    #[test]
    fn a_log_is_read_from_its_end_in_whole_lines() {
        let path = std::env::temp_dir().join(format!("noguisteam-tail-{}", std::process::id()));
        fs::write(&path, "old\n").unwrap();
        let mut tail = Tail::from_end(path.clone());
        assert!(tail.lines().is_empty());
        fs::write(&path, "old\none\ntw").unwrap();
        assert_eq!(tail.lines(), ["one"]);
        fs::write(&path, "old\none\ntwo\n").unwrap();
        assert_eq!(tail.lines(), ["two"]);
        fs::write(&path, "new\n").unwrap();
        assert_eq!(tail.lines(), ["new"], "Steam started a new file");
        fs::remove_file(&path).unwrap();
        assert!(tail.lines().is_empty());
    }

    #[test]
    fn a_window_is_found_by_class_or_by_process() {
        let clients = r#"[
            {"address":"0x1","class":"steam","pid":5,"mapped":true,"workspace":{"name":"8"}},
            {"address":"0x2","class":"steam_app_35","pid":6,"mapped":true,"workspace":{"name":"8"}},
            {"address":"0x3","class":"Blasphemous.x86_64","pid":7,"mapped":true,"workspace":{"name":"2"}}]"#;
        let window = |id, pid| window_in(clients, id, &move |p| p == pid).map(|w| (w.address, w.workspace));
        assert_eq!(window(35, 0), Some(("0x2".into(), "8".into())));
        assert_eq!(window(77, 7), Some(("0x3".into(), "2".into())));
        assert_eq!(window(77, 0), None);
        assert_eq!(window_in("not json", 35, &|_| true), None);
    }

    #[test]
    fn small_parsers() {
        assert_eq!(parent_in("12 (a) b (c)) S 34 12 12 0"), Some(34));
        assert_eq!(manifest_name("\"AppState\"\n{\n\t\"appid\"\t\t\"1\"\n\t\"name\"\t\t\"Proton Experimental\"\n}\n").as_deref(), Some("Proton Experimental"));
        assert!(descends_from(std::process::id(), std::process::id()));
        assert!(!descends_from(std::process::id(), u32::MAX));
    }
}
