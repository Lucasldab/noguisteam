// steamcmd.rs — every steamcmd run, and steamcmd's own Steam directory.
//
// Every steamcmd run follows one rule, kept here so callers can't miss it:
//   1. it uses its own HOME (`CmdHome`), never the Steam client's folder;
//   2. its output reaches the user as it arrives (the install popup, or the
//      terminal for the interactive `noguisteam login`);
//   3. the Steam client is restarted afterwards, whatever the outcome:
//      steamcmd logging in kicks the client off, and the client only notices
//      installed or removed games when it re-scans the library.
// Callers pick an `Op` and an `Output`; `Steamcmd::run` does the rest.
//
// Why its own HOME: steamcmd and the Steam client used to share
// ~/.steam/steam. The client rewrites config/config.vdf when it starts and
// drops steamcmd's cached login, so every Steam session logged noguisteam
// out. Only the library's game folder (`steamapps/common`) is shared, and
// app manifests are copied across so the client sees installs.
//
// Layout (what the AUR steamcmd wrapper expects under $HOME):
//   <home>/.steam/root, steam   -> <home>/.steam
//   <home>/.steam/steamcmd      -> the user's ~/.steam/steamcmd (shared binary)
//   <home>/.steam/steamapps/common -> <library>/common
// The library's own steamapps/ is not linked: steamcmd writes its own
// libraryfolders.vdf there, which would replace the client's.

use crate::app::InstallMsg;
use crate::db::Database;
use crate::steam::{acf_number, free_bytes_for, human_bytes};
use anyhow::{anyhow, Context, Result};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub struct CmdHome {
    /// Given to steamcmd as HOME.
    home: PathBuf,
}

impl CmdHome {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    fn root(&self) -> PathBuf {
        self.home.join(".steam")
    }

    fn manifest(&self, app_id: u32) -> PathBuf {
        self.root()
            .join("steamapps")
            .join(format!("appmanifest_{app_id}.acf"))
    }

    /// Creates or repairs the layout; cheap enough to run before every steamcmd call.
    pub fn prepare(&self, steamlib: &Path, shared_steamcmd: Option<&Path>) -> Result<()> {
        let root = self.root();
        for dir in ["config", "steamapps"] {
            std::fs::create_dir_all(root.join(dir))
                .with_context(|| format!("could not create {}", root.join(dir).display()))?;
        }
        link(&root, &root.join("root"))?;
        link(&root, &root.join("steam"))?;
        if let Some(bin) = shared_steamcmd {
            link(bin, &root.join("steamcmd"))?;
        }
        let common = steamlib.join("common");
        std::fs::create_dir_all(&common)
            .with_context(|| format!("could not create {}", common.display()))?;
        link(&common, &root.join("steamapps/common"))
    }

    /// A steamcmd command that uses this directory instead of the client's.
    pub fn command(&self, steamcmd: &Path) -> Command {
        let mut c = Command::new(steamcmd);
        c.env("HOME", &self.home);
        c
    }

    /// After an install: copy steamcmd's app manifest into the library so the
    /// Steam client lists the game. False when steamcmd wrote none.
    pub fn adopt_manifest(&self, app_id: u32, steamlib: &Path) -> Result<bool> {
        let ours = self.manifest(app_id);
        if !ours.exists() {
            return Ok(false);
        }
        let theirs = steamlib.join(format!("appmanifest_{app_id}.acf"));
        std::fs::copy(&ours, &theirs)
            .with_context(|| format!("could not copy the app manifest to {}", theirs.display()))?;
        Ok(true)
    }

    /// Bytes an install since `since` still had to write when steamcmd gave up
    /// for lack of disk space. An older manifest is about another attempt.
    fn disk_shortage(&self, app_id: u32, since: SystemTime) -> Option<u64> {
        /// `UpdateResult` steamcmd records for "Not enough disk space".
        const NO_SPACE: u64 = 12;
        let manifest = self.manifest(app_id);
        // File times lag the clock by a few milliseconds, hence the second of slack.
        if std::fs::metadata(&manifest).ok()?.modified().ok()? + Duration::from_secs(1) < since {
            return None;
        }
        let text = std::fs::read_to_string(&manifest).ok()?;
        let number = |key| acf_number(&text, key);
        (number("UpdateResult")? == NO_SPACE).then(|| {
            number("BytesToStage").unwrap_or(0).saturating_sub(number("BytesStaged").unwrap_or(0))
        })
    }

    /// Before an uninstall: steamcmd only uninstalls apps it has a manifest
    /// for, so give it the library's (the client may have installed the game).
    pub fn lend_manifest(&self, app_id: u32, steamlib: &Path) -> Result<()> {
        let theirs = steamlib.join(format!("appmanifest_{app_id}.acf"));
        if !theirs.exists() {
            return Ok(());
        }
        std::fs::copy(&theirs, self.manifest(app_id))
            .with_context(|| format!("could not copy {}", theirs.display()))?;
        Ok(())
    }
}

/// Makes `at` a symlink to `target`, replacing a stale link but never a real file or folder.
fn link(target: &Path, at: &Path) -> Result<()> {
    if at.is_symlink() {
        if std::fs::read_link(at).ok().as_deref() == Some(target) {
            return Ok(());
        }
        std::fs::remove_file(at)?;
    } else if at.exists() {
        anyhow::bail!(
            "{} exists and is not a link to {}",
            at.display(),
            target.display()
        );
    }
    std::os::unix::fs::symlink(target, at)
        .with_context(|| format!("could not link {} to {}", at.display(), target.display()))
}

/// One steamcmd operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Install(u32),
    Uninstall(u32),
    /// Interactive login that caches the session (`noguisteam login`).
    Login,
}

/// Where steamcmd's output goes.
pub enum Output<'a> {
    /// Cleaned lines to the install popup; stdin closed, so a missing cached
    /// login fails instead of hanging on a password prompt.
    Popup(&'a Sender<InstallMsg>),
    /// The terminal, stdin included (steamcmd asks for password + Steam Guard).
    Terminal,
}

impl Output<'_> {
    /// Reports something noguisteam does itself.
    fn note(&self, line: &str) {
        match self {
            Output::Popup(tx) => {
                let _ = tx.send(InstallMsg::Note(line.to_string()));
            }
            Output::Terminal => println!("{line}"),
        }
    }
}

/// Restarts the Steam client, reporting progress through the callback.
pub type Restart = Arc<dyn Fn(&dyn Fn(&str)) + Send + Sync>;

/// Whether a game started by the Steam client is running.
pub type Playing = Arc<dyn Fn() -> bool + Send + Sync>;

/// Stops an install that is running on another thread (quitting noguisteam).
/// steamcmd keeps what it downloaded, so installing again resumes.
#[derive(Clone, Default)]
pub struct Stop(Arc<Mutex<StopState>>);

#[derive(Default)]
struct StopState {
    requested: bool,
    /// The running steamcmd, for installs only: an uninstall takes seconds
    /// and is better finished than cut short.
    child: Option<u32>,
    killed: bool,
}

impl Stop {
    pub fn request(&self) {
        let mut s = self.0.lock().unwrap();
        s.requested = true;
        s.kill();
    }

    fn requested(&self) -> bool {
        self.0.lock().unwrap().requested
    }

    fn killed(&self) -> bool {
        self.0.lock().unwrap().killed
    }

    fn started(&self, pid: u32) {
        let mut s = self.0.lock().unwrap();
        s.child = Some(pid);
        if s.requested {
            s.kill();
        }
    }

    fn ended(&self) {
        self.0.lock().unwrap().child = None;
    }
}

impl StopState {
    fn kill(&mut self) {
        let Some(pid) = self.child.take() else { return };
        self.killed = true;
        let pid = pid.to_string();
        // steamcmd.sh runs the real steamcmd as its child and doesn't pass signals on.
        let _ = Command::new("pkill").args(["-TERM", "-P", &pid]).status();
        let _ = Command::new("kill").args(["-TERM", &pid]).stderr(Stdio::null()).status();
    }
}

/// One install or uninstall, waiting or handed to the worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub app_id: u32,
    pub name: String,
    pub uninstall: bool,
    /// First lines of its output, before steamcmd says anything.
    pub startup: Vec<String>,
}

/// Tasks waiting for the worker thread. One runs at a time: every steamcmd
/// signs in as the same account and uses the same Steam directory.
#[derive(Clone, Default)]
pub struct Queue(Arc<Mutex<QueueState>>);

#[derive(Default)]
struct QueueState {
    waiting: VecDeque<Task>,
    /// A worker thread exists and will look at `waiting` again.
    active: bool,
}

impl Queue {
    /// Adds a task. True when no worker is active, so the caller must start one.
    fn add(&self, task: Task) -> bool {
        let mut q = self.0.lock().unwrap();
        q.waiting.push_back(task);
        !std::mem::replace(&mut q.active, true)
    }

    fn take(&self) -> Option<Task> {
        self.0.lock().unwrap().waiting.pop_front()
    }

    /// Like `take`, but an empty queue ends the worker. One lock for both, so
    /// a task added at that moment is never left without a worker.
    fn take_or_end(&self) -> Option<Task> {
        let mut q = self.0.lock().unwrap();
        let next = q.waiting.pop_front();
        q.active = next.is_some();
        next
    }

    /// Takes a waiting task out again; false if it isn't waiting.
    pub fn remove(&self, app_id: u32) -> bool {
        let mut q = self.0.lock().unwrap();
        let before = q.waiting.len();
        q.waiting.retain(|t| t.app_id != app_id);
        q.waiting.len() < before
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().waiting.clear();
    }

    pub fn active(&self) -> bool {
        self.0.lock().unwrap().active
    }

    /// AppIDs of the waiting tasks, next one first.
    pub fn waiting(&self) -> Vec<u32> {
        self.0.lock().unwrap().waiting.iter().map(|t| t.app_id).collect()
    }
}

/// Shown when steamcmd fails: the usual cause is no cached login yet.
const LOGIN_HINT: &str = "if steamcmd needs to log in, run `noguisteam login` in a terminal once";

/// Runs steamcmd operations for one account and library.
#[derive(Clone)]
pub struct Steamcmd {
    binary: PathBuf,
    username: String,
    /// The Steam client's library (`.../steamapps`).
    steamlib: PathBuf,
    /// steamcmd's own HOME.
    home: PathBuf,
    /// An already installed steamcmd to share instead of a second copy.
    shared_binary: Option<PathBuf>,
    restart: Restart,
    playing: Playing,
}

impl Steamcmd {
    /// The real thing: restarts the running Steam client after each run and
    /// shares the AUR wrapper's ~/.steam/steamcmd if there is one.
    pub fn new(binary: PathBuf, username: String, steamlib: PathBuf, home: PathBuf) -> Self {
        let shared_binary = std::env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".steam/steamcmd"))
            .filter(|p| p.is_dir());
        Self {
            binary,
            username,
            steamlib,
            home,
            shared_binary,
            restart: Arc::new(|say: &dyn Fn(&str)| crate::steam::restart_steam_if_running(say)),
            playing: Arc::new(crate::steam::is_game_running),
        }
    }

    pub fn from_config(config: &crate::steam::SteamConfig) -> Self {
        Self::new(
            config.steamcmd.clone(),
            config.username.clone(),
            config.steamlib.clone(),
            config.steamcmd_home.clone(),
        )
    }

    /// Replaces the client restart (tests use a fake; nothing else should).
    #[cfg(test)]
    fn with_restart(mut self, restart: Restart, shared_binary: Option<PathBuf>) -> Self {
        self.restart = restart;
        self.playing = Arc::new(|| false);
        self.shared_binary = shared_binary;
        self
    }

    /// Runs `op` on its own: steamcmd, then the client restart, even when
    /// steamcmd failed.
    pub fn run(&self, op: Op, db: Option<&Database>, out: Output, stop: &Stop) -> Result<()> {
        let result = self.run_steamcmd(op, db, &out, stop);
        self.settle(&|line| out.note(line), stop, || None);
        result
    }

    /// The steamcmd part of `op`, without the client restart that must follow.
    /// Updates `db` for installs and uninstalls when given.
    fn run_steamcmd(&self, op: Op, db: Option<&Database>, out: &Output, stop: &Stop) -> Result<()> {
        let home = CmdHome::new(self.home.clone());
        home.prepare(&self.steamlib, self.shared_binary.as_deref())?;
        if let Op::Uninstall(app_id) = op {
            // steamcmd only uninstalls apps it has a manifest for; the client
            // may have installed the game.
            home.lend_manifest(app_id, &self.steamlib)?;
        }

        let mut cmd = home.command(&self.binary);
        cmd.args(["+login", &self.username]);
        match op {
            Op::Install(id) => cmd.args(["+app_update", &id.to_string(), "validate", "+quit"]),
            Op::Uninstall(id) => cmd.args(["+app_uninstall", &id.to_string(), "+quit"]),
            Op::Login => cmd.arg("+quit"),
        };

        let begun = SystemTime::now();
        let status = match out {
            Output::Popup(tx) => run_streaming(cmd, tx, matches!(op, Op::Install(_)).then_some(stop)),
            Output::Terminal => cmd.status(),
        };
        status
            .with_context(|| self.launch_error(op))
            .and_then(|status| {
                if stop.killed() {
                    return Err(anyhow!("stopped — install it again to continue where it left off"));
                }
                if let (Op::Install(app_id), false) = (op, status.success()) {
                    if let Some(needed) = home.disk_shortage(app_id, begun) {
                        // Downloads land in steamcmd's directory before they reach the library.
                        let free = [&self.steamlib, &home.root().join("steamapps")].into_iter()
                            .filter_map(|dir| free_bytes_for(dir)).min().unwrap_or(0);
                        return Err(anyhow!("not enough disk space: it needs {} and {} is free",
                            human_bytes(needed), human_bytes(free)));
                    }
                }
                self.finish(op, &home, status, db)
            })
    }

    /// Once steamcmd is done: restart the client. That would close a game being
    /// played, so wait until it ends; a task from `more` ends the wait instead
    /// and is returned, as the restart can then happen after it.
    fn settle(&self, say: &dyn Fn(&str), stop: &Stop, more: impl Fn() -> Option<Task>) -> Option<Task> {
        if (self.playing)() {
            say("🎮 Waiting for your game to end before restarting Steam…");
            while (self.playing)() {
                if stop.requested() {
                    say("⚠️  Steam was not restarted: restart it after your game to get back online.");
                    return None;
                }
                if let Some(task) = more() {
                    return Some(task);
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
        (self.restart)(say);
        None
    }

    /// Runs `task` in the background, after the ones already waiting. Returns
    /// true if nothing was going on, so it starts now.
    pub fn enqueue(&self, task: Task, queue: &Queue, db_path: PathBuf, tx: Sender<InstallMsg>, stop: Stop) -> bool {
        let idle = queue.add(task);
        if idle {
            let (this, queue) = (self.clone(), queue.clone());
            std::thread::spawn(move || this.work(&queue, &db_path, &tx, &stop));
        }
        idle
    }

    /// The worker thread: each task sends `Started`, its output, then
    /// `Finished` with "<name> installed." / "<name> uninstalled." or the
    /// error. The client is restarted once, after the last task.
    fn work(&self, queue: &Queue, db_path: &Path, tx: &Sender<InstallMsg>, stop: &Stop) {
        let out = Output::Popup(tx);
        let mut next = queue.take_or_end();
        while let Some(task) = next {
            let _ = tx.send(InstallMsg::Started(task.clone()));
            let (op, done) = if task.uninstall {
                (Op::Uninstall(task.app_id), "uninstalled")
            } else {
                (Op::Install(task.app_id), "installed")
            };
            let result = Database::open(db_path)
                .context("failed to open DB")
                .and_then(|db| self.run_steamcmd(op, Some(&db), &out, stop))
                .map(|_| format!("{} {done}.", task.name))
                .map_err(|e| e.to_string());
            next = queue.take()
                .or_else(|| self.settle(&|line| out.note(line), stop, || queue.take()));
            let _ = tx.send(InstallMsg::Finished(result));
            next = next.or_else(|| queue.take_or_end());
        }
    }

    /// After steamcmd exited: check the status and bring the library and
    /// database in line with what steamcmd did.
    fn finish(
        &self,
        op: Op,
        home: &CmdHome,
        status: ExitStatus,
        db: Option<&Database>,
    ) -> Result<()> {
        match op {
            Op::Install(app_id) => {
                if !status.success() {
                    return Err(anyhow!("steamcmd exited with {status} — {LOGIN_HINT}"));
                }
                // steamcmd wrote the manifest in its own directory; the client needs it in the library.
                if !home.adopt_manifest(app_id, &self.steamlib)? {
                    return Err(anyhow!("Manifest not found after install — Steam may not have recognized the game."));
                }
                if let Some(db) = db {
                    db.mark_installed(app_id, true)?;
                }
            }
            Op::Uninstall(app_id) => {
                if !status.success() {
                    return Err(anyhow!(
                        "steamcmd app_uninstall exited with {status} — {LOGIN_HINT}"
                    ));
                }
                // steamcmd removed the files and its own copy of the manifest;
                // the library's copy is what the client reads.
                let manifest = self.steamlib.join(format!("appmanifest_{app_id}.acf"));
                if manifest.exists() {
                    std::fs::remove_file(&manifest)?;
                }
                if let Some(db) = db {
                    db.mark_installed(app_id, false)?;
                }
            }
            Op::Login => {
                if !status.success() {
                    return Err(anyhow!("steamcmd exited with {status}"));
                }
            }
        }
        Ok(())
    }

    fn launch_error(&self, op: Op) -> String {
        match op {
            Op::Login => format!(
                "could not run {} — is steamcmd installed?",
                self.binary.display()
            ),
            _ => format!(
                "could not run {} — install steamcmd (Arch: AUR `steamcmd`) or set STEAMCMD",
                self.binary.display()
            ),
        }
    }
}

/// Runs steamcmd with stdin closed, sending each cleaned stdout line to `tx`
/// as it arrives, and returns its exit status. `stop` may end it early.
fn run_streaming(mut cmd: Command, tx: &Sender<InstallMsg>, stop: Option<&Stop>) -> std::io::Result<ExitStatus> {
    use std::io::{BufRead, BufReader};
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()?;
    if let Some(stop) = stop {
        stop.started(child.id());
    }
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let cleaned = sanitize_line(&line);
            if !cleaned.is_empty() {
                let _ = tx.send(InstallMsg::Line(cleaned));
            }
        }
    }
    // Before wait(): afterwards the pid may belong to another process.
    if let Some(stop) = stop {
        stop.ended();
    }
    child.wait()
}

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
                        if matches!(b, '\x40'..='\x7e') {
                            break;
                        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("noguisteam-cmd-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn setup(tag: &str) -> (PathBuf, CmdHome, PathBuf) {
        let d = scratch(tag);
        let lib = d.join("Steam/steamapps");
        fs::create_dir_all(&lib).unwrap();
        (d.clone(), CmdHome::new(d.join("cmdhome")), lib)
    }

    #[test]
    fn prepare_lays_out_a_steam_root_sharing_only_the_game_folder() {
        let (d, h, lib) = setup("layout");
        let bin = d.join("real-steamcmd");
        fs::create_dir_all(&bin).unwrap();
        h.prepare(&lib, Some(&bin)).unwrap();
        let root = d.join("cmdhome/.steam");
        assert_eq!(fs::read_link(root.join("root")).unwrap(), root);
        assert_eq!(fs::read_link(root.join("steam")).unwrap(), root);
        assert_eq!(fs::read_link(root.join("steamcmd")).unwrap(), bin);
        assert_eq!(
            fs::read_link(root.join("steamapps/common")).unwrap(),
            lib.join("common")
        );
        assert!(
            lib.join("common").is_dir(),
            "the library's game folder is created if missing"
        );
        assert!(
            !root.join("steamapps").is_symlink(),
            "steamapps itself stays steamcmd's own"
        );
        // Every run calls it again.
        h.prepare(&lib, Some(&bin)).unwrap();
    }

    #[test]
    fn without_a_shared_binary_the_wrapper_installs_its_own() {
        let (d, h, lib) = setup("nobin");
        h.prepare(&lib, None).unwrap();
        assert!(!d.join("cmdhome/.steam/steamcmd").exists());
    }

    #[test]
    fn steamcmd_runs_with_its_own_home() {
        let (d, h, _) = setup("cmd");
        let c = h.command(Path::new("steamcmd"));
        let home = c
            .get_envs()
            .find(|(k, _)| *k == "HOME")
            .and_then(|(_, v)| v);
        assert_eq!(home, Some(d.join("cmdhome").as_os_str()));
    }

    #[test]
    fn an_installed_manifest_is_copied_to_the_library() {
        let (d, h, lib) = setup("adopt");
        h.prepare(&lib, None).unwrap();
        assert!(
            !h.adopt_manifest(42, &lib).unwrap(),
            "nothing installed yet"
        );
        fs::write(d.join("cmdhome/.steam/steamapps/appmanifest_42.acf"), "acf").unwrap();
        assert!(h.adopt_manifest(42, &lib).unwrap());
        assert_eq!(
            fs::read_to_string(lib.join("appmanifest_42.acf")).unwrap(),
            "acf"
        );
    }

    #[test]
    fn the_library_manifest_is_lent_for_uninstall() {
        let (d, h, lib) = setup("lend");
        h.prepare(&lib, None).unwrap();
        fs::write(lib.join("appmanifest_42.acf"), "from client").unwrap();
        h.lend_manifest(42, &lib).unwrap();
        let ours = d.join("cmdhome/.steam/steamapps/appmanifest_42.acf");
        assert_eq!(fs::read_to_string(ours).unwrap(), "from client");
        // A game the library doesn't know about is not an error here.
        h.lend_manifest(7, &lib).unwrap();
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// Writes a stand-in program through another process: a test thread that
    /// starts something meanwhile would inherit our open file, and Linux
    /// refuses to run a file still open for writing ("Text file busy").
    fn script(path: &Path, text: &str) {
        let ok = Command::new("sh")
            .args(["-c", "printf %s \"$2\" > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .arg(text)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }

    /// A scratch directory with a fake steamcmd and a library. The fake
    /// records its HOME and arguments, prints some output and, for
    /// `+app_update`, writes a manifest where real steamcmd would.
    struct Fixture {
        dir: PathBuf,
        lib: PathBuf,
        restarts: Arc<AtomicUsize>,
        steamcmd: Steamcmd,
    }

    fn fixture(tag: &str, exit_code: i32) -> Fixture {
        let dir = std::env::temp_dir().join(format!("noguisteam-run-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let lib = dir.join("Steam/steamapps");
        fs::create_dir_all(&lib).unwrap();
        let bin = dir.join("fake-steamcmd");
        script(&bin, &format!(
            "#!/bin/sh\n\
             echo \"$HOME\" > \"{log}/home\"\n\
             echo \"$@\" > \"{log}/args\"\n\
             printf '\\033[1mUpdate state\\033[0m 10%%\\rUpdate state 100%%\\n'\n\
             printf '\\n'\n\
             echo 'Success!'\n\
             case \"$*\" in *app_update*) echo acf > \"$HOME/.steam/steamapps/appmanifest_42.acf\";; esac\n\
             exit {exit_code}\n",
            log = dir.display(),
        ));

        let restarts = Arc::new(AtomicUsize::new(0));
        let counter = restarts.clone();
        let restart: Restart = Arc::new(move |say: &dyn Fn(&str)| {
            counter.fetch_add(1, Ordering::SeqCst);
            say("restarted");
        });
        let steamcmd = Steamcmd::new(bin, "alice".into(), lib.clone(), dir.join("cmdhome"))
            .with_restart(restart, None);
        Fixture {
            dir,
            lib,
            restarts,
            steamcmd,
        }
    }

    fn lines(rx: &mpsc::Receiver<InstallMsg>) -> Vec<String> {
        rx.try_iter()
            .filter_map(|m| match m {
                InstallMsg::Line(l) | InstallMsg::Note(l) => Some(l),
                _ => None,
            })
            .collect()
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name))
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn install_uses_own_home_streams_output_adopts_manifest_and_restarts() {
        let f = fixture("install", 0);
        let (tx, rx) = mpsc::channel();
        f.steamcmd
            .run(Op::Install(42), None, Output::Popup(&tx), &Stop::default())
            .unwrap();

        assert_eq!(
            read(&f.dir, "home"),
            f.dir.join("cmdhome").display().to_string()
        );
        assert_eq!(
            read(&f.dir, "args"),
            "+login alice +app_update 42 validate +quit"
        );
        assert_eq!(lines(&rx), ["Update state 100%", "Success!", "restarted"]);
        assert_eq!(
            fs::read_to_string(f.lib.join("appmanifest_42.acf")).unwrap(),
            "acf\n"
        );
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_install_still_restarts_the_client() {
        let f = fixture("install-fail", 5);
        let (tx, rx) = mpsc::channel();
        let err = f
            .steamcmd
            .run(Op::Install(42), None, Output::Popup(&tx), &Stop::default())
            .unwrap_err();
        assert!(err.to_string().contains("noguisteam login"), "{err}");
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
        assert_eq!(lines(&rx).last().map(String::as_str), Some("restarted"));
    }

    #[test]
    fn a_missing_binary_still_restarts_the_client() {
        let mut f = fixture("nobin", 0);
        f.steamcmd.binary = f.dir.join("does-not-exist");
        let (tx, _rx) = mpsc::channel();
        let err = f
            .steamcmd
            .run(Op::Uninstall(42), None, Output::Popup(&tx), &Stop::default())
            .unwrap_err();
        assert!(err.to_string().contains("could not run"), "{err}");
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn uninstall_lends_the_manifest_removes_it_and_restarts() {
        let f = fixture("uninstall", 0);
        fs::write(f.lib.join("appmanifest_42.acf"), "from client").unwrap();
        let (tx, rx) = mpsc::channel();
        f.steamcmd
            .run(Op::Uninstall(42), None, Output::Popup(&tx), &Stop::default())
            .unwrap();

        assert_eq!(
            read(&f.dir, "home"),
            f.dir.join("cmdhome").display().to_string()
        );
        assert_eq!(read(&f.dir, "args"), "+login alice +app_uninstall 42 +quit");
        let lent = f.dir.join("cmdhome/.steam/steamapps/appmanifest_42.acf");
        assert_eq!(fs::read_to_string(lent).unwrap(), "from client");
        assert!(!f.lib.join("appmanifest_42.acf").exists());
        assert!(lines(&rx).contains(&"Success!".to_string()));
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn login_uses_own_home_and_restarts() {
        let f = fixture("login", 0);
        f.steamcmd.run(Op::Login, None, Output::Terminal, &Stop::default()).unwrap();
        assert_eq!(
            read(&f.dir, "home"),
            f.dir.join("cmdhome").display().to_string()
        );
        assert_eq!(read(&f.dir, "args"), "+login alice +quit");
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn spawn_marks_the_database_and_reports_finished() {
        let f = fixture("spawn", 0);
        let db_path = f.dir.join("games.db");
        let (tx, rx) = mpsc::channel();
        f.steamcmd
            .enqueue(task(42, "Portal"), &Queue::default(), db_path.clone(), tx, Stop::default());
        let finished = rx
            .iter()
            .find_map(|m| match m {
                InstallMsg::Finished(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(finished, Ok("Portal installed.".to_string()));
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn steamcmd_output_is_streamed_and_the_status_returned() {
        let (tx, rx) = mpsc::channel();
        let mut c = Command::new("sh");
        c.args([
            "-c",
            "echo 'Removing app'; echo; printf 'ERROR! no manifest\\r\\n'; exit 3",
        ]);
        let status = run_streaming(c, &tx, None).unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(lines(&rx), ["Removing app", "ERROR! no manifest"]);
    }

    fn task(app_id: u32, name: &str) -> Task {
        Task { app_id, name: name.into(), uninstall: false, startup: vec![] }
    }

    /// Everything the worker sends until it ends, as "started X" / result.
    fn story(rx: mpsc::Receiver<InstallMsg>) -> Vec<String> {
        rx.iter()
            .filter_map(|m| match m {
                InstallMsg::Started(t) => Some(format!("started {}", t.name)),
                InstallMsg::Note(n) => Some(n),
                InstallMsg::Finished(Ok(s)) => Some(s),
                InstallMsg::Finished(Err(_)) => Some("failed".into()),
                InstallMsg::Line(_) => None,
            })
            .collect()
    }

    #[test]
    fn queued_tasks_run_in_order_with_one_restart_and_survive_a_failure() {
        let f = fixture("queue", 0);
        let (tx, rx) = mpsc::channel();
        let queue = Queue::default();
        // Filled before the worker looks, so the order is not up to timing.
        // The fake only writes a manifest for 42: installing 7 fails.
        assert!(queue.add(task(7, "Broken")));
        assert!(!queue.add(task(42, "Portal")));
        assert!(!queue.add(task(8, "Changed My Mind")));
        assert!(!queue.add(Task { uninstall: true, ..task(9, "Old") }));
        assert!(queue.remove(8));
        assert!(!queue.remove(8));
        assert_eq!(queue.waiting(), [7, 42, 9]);
        f.steamcmd.work(&queue, &f.dir.join("games.db"), &tx, &Stop::default());
        drop(tx);
        assert_eq!(story(rx), [
            "started Broken", "failed",
            "started Portal", "Portal installed.",
            "started Old", "restarted", "Old uninstalled.",
        ]);
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
        assert!(!queue.active());
        assert!(queue.add(task(1, "Later")), "the next one needs a new worker");
    }

    #[test]
    fn a_task_queued_while_waiting_for_a_game_starts_right_away() {
        let mut f = fixture("queue-playing", 0);
        let queue = Queue::default();
        queue.add(task(42, "Portal"));
        let (checks, later) = (AtomicUsize::new(0), queue.clone());
        // The game runs through the first wait, and is over after the second task.
        f.steamcmd.playing = Arc::new(move || match checks.fetch_add(1, Ordering::SeqCst) {
            0 => true,
            1 => { later.add(task(42, "Second")); true }
            _ => false,
        });
        let (tx, rx) = mpsc::channel();
        f.steamcmd.work(&queue, &f.dir.join("games.db"), &tx, &Stop::default());
        drop(tx);
        let story = story(rx);
        assert!(story[1].contains("Waiting for your game"));
        assert_eq!(story[2..], ["Portal installed.", "started Second", "restarted", "Second installed."]);
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_full_disk_is_named_with_the_space_it_needs() {
        let mut f = fixture("disk", 0);
        f.steamcmd.binary = f.dir.join("full");
        // What steamcmd left behind on a disk that was really too small.
        let left = f.dir.join("left.acf");
        fs::write(&left, "\"AppState\"\n{\n\t\"UpdateResult\"\t\t\"12\"\n\
            \t\"BytesToStage\"\t\t\"3221225472\"\n\t\"BytesStaged\"\t\t\"1073741824\"\n}\n").unwrap();
        script(&f.steamcmd.binary, &format!(
            "#!/bin/sh\ncat '{}' > \"$HOME/.steam/steamapps/appmanifest_42.acf\"\nexit 8\n", left.display()));
        let (tx, _rx) = mpsc::channel();
        let install = |f: &Fixture| f.steamcmd
            .run(Op::Install(42), None, Output::Popup(&tx), &Stop::default())
            .unwrap_err().to_string();
        let err = install(&f);
        assert!(err.starts_with("not enough disk space: it needs 2.0 GB and "), "{err}");

        // The next attempt fails before steamcmd touches the manifest.
        script(&f.steamcmd.binary, "#!/bin/sh\nexit 5\n");
        let old = SystemTime::now() - std::time::Duration::from_secs(60);
        fs::File::open(f.dir.join("cmdhome/.steam/steamapps/appmanifest_42.acf")).unwrap().set_modified(old).unwrap();
        assert!(install(&f).contains("noguisteam login"));
    }

    #[test]
    fn stopping_an_install_ends_steamcmd_and_still_restarts_the_client() {
        let mut f = fixture("stop", 0);
        // Like steamcmd.sh: the real work is in a child that must be stopped too.
        f.steamcmd.binary = f.dir.join("slow");
        script(&f.steamcmd.binary, "#!/bin/sh\necho started\nsleep 30\nexit 0\n");
        let (tx, rx) = mpsc::channel();
        let stop = Stop::default();
        let begun = std::time::Instant::now();
        f.steamcmd.enqueue(task(42, "Portal"), &Queue::default(), f.dir.join("games.db"), tx, stop.clone());
        assert!(matches!(rx.recv(), Ok(InstallMsg::Started(_))));
        assert!(matches!(rx.recv(), Ok(InstallMsg::Line(l)) if l == "started"));
        stop.request();
        let end = rx.iter().find_map(|m| match m {
            InstallMsg::Finished(r) => Some(r),
            _ => None,
        });
        assert!(end.unwrap().unwrap_err().contains("stopped"));
        assert!(begun.elapsed().as_secs() < 10, "the sleeping child was stopped");
        assert!(!f.lib.join("appmanifest_42.acf").exists());
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_client_restart_waits_for_a_running_game() {
        let mut f = fixture("playing", 0);
        let checks = Arc::new(AtomicUsize::new(0));
        let (seen, restarts) = (checks.clone(), f.restarts.clone());
        f.steamcmd.playing = Arc::new(move || {
            assert_eq!(restarts.load(Ordering::SeqCst), 0, "restarted during the game");
            seen.fetch_add(1, Ordering::SeqCst) < 2
        });
        let (tx, _rx) = mpsc::channel();
        f.steamcmd.run(Op::Install(42), None, Output::Popup(&tx), &Stop::default()).unwrap();
        assert_eq!(checks.load(Ordering::SeqCst), 3);
        assert_eq!(f.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn quitting_during_a_game_leaves_the_client_alone() {
        let mut f = fixture("playing-quit", 0);
        f.steamcmd.playing = Arc::new(|| true);
        let (tx, rx) = mpsc::channel();
        let stop = Stop::default();
        stop.request();
        // An uninstall is never cut short, so it still succeeds.
        f.steamcmd.run(Op::Uninstall(42), None, Output::Popup(&tx), &stop).unwrap();
        assert_eq!(f.restarts.load(Ordering::SeqCst), 0);
        assert!(lines(&rx).last().unwrap().contains("not restarted"));
    }

    #[test]
    fn sanitize_keeps_last_progress_frame_without_escapes() {
        let raw = " Update state (0x61) downloading, progress: 1.00\r\x1b[0m Update state (0x61) downloading, progress: 42.17\t(1 / 2)";
        assert_eq!(
            sanitize_line(raw),
            "Update state (0x61) downloading, progress: 42.17 (1 / 2)"
        );
    }
}
