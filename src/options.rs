// options.rs — A game's launch options, as in Steam's Properties window
//
// The client keeps them in userdata/<account>/config/localconfig.vdf and writes
// that file when it exits, so it must not be running while they are changed.
// Everything else in the file is left byte for byte as it was.

use anyhow::{anyhow, bail, Context, Result};
use std::{
    fs,
    ops::Range,
    path::{Path, PathBuf},
};

/// Where the games are in the file; Steam's spelling of the case varies.
const APPS: [&str; 5] = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"];
const KEY: &str = "LaunchOptions";
/// SteamID64 of account number 0.
const FIRST_STEAM_ID: u64 = 76_561_197_960_265_728;

/// The settings file of this account, beside the client's library.
pub fn settings_file(steamlib: &Path, steam_id: &str) -> Option<PathBuf> {
    let account = steam_id.parse::<u64>().ok()?.checked_sub(FIRST_STEAM_ID)?;
    Some(steamlib.parent()?.join(format!("userdata/{account}/config/localconfig.vdf")))
}

/// The options set for a game; empty when there are none.
pub fn read(file: &Path, app_id: u32) -> Result<String> {
    let text = fs::read(file).with_context(|| format!("could not read {}", file.display()))?;
    get(&text, app_id)
}

/// Changes one game's options, keeping the previous file as `…vdf.noguisteam`.
/// Steam must be stopped.
pub fn write(file: &Path, app_id: u32, options: &str) -> Result<()> {
    let old = fs::read(file).with_context(|| format!("could not read {}", file.display()))?;
    let new = set(&old, app_id, options)?;
    if get(&new, app_id)? != options {
        bail!("the changed settings did not read back the same, nothing was saved");
    }
    let beside = |ending: &str| {
        let mut name = file.as_os_str().to_owned();
        name.push(ending);
        PathBuf::from(name)
    };
    fs::copy(file, beside(".noguisteam"))?;
    // Swapped in whole, so an interrupted save can't leave half a file.
    let temp = beside(".noguisteam-new");
    fs::write(&temp, new)?;
    fs::set_permissions(&temp, fs::metadata(file)?.permissions())?;
    fs::rename(&temp, file)?;
    Ok(())
}

// ─────────────────────────────────────────────
// The file format: "key" "value" and "key" { … }
// ─────────────────────────────────────────────

enum Token {
    /// The inside of the quotes.
    Text(Range<usize>),
    Open,
    Close(usize),
}

fn tokens(s: &[u8]) -> Result<Vec<Token>> {
    let mut found = vec![];
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'{' => found.push(Token::Open),
            b'}' => found.push(Token::Close(i)),
            b'"' => {
                let start = i + 1;
                i = start;
                while *s.get(i).ok_or_else(|| anyhow!("Steam's settings file ends inside a text"))? != b'"' {
                    i += if s[i] == b'\\' { 2 } else { 1 };
                }
                found.push(Token::Text(start..i));
            }
            c if c.is_ascii_whitespace() => {}
            _ => bail!("Steam's settings file has something unexpected at byte {i}"),
        }
        i += 1;
    }
    Ok(found)
}

/// What there is of a game in the file.
#[derive(Default)]
struct Place {
    options:    Option<Range<usize>>,
    game_close: Option<usize>,
    apps_close: Option<usize>,
}

fn find(s: &[u8], app_id: u32) -> Result<Place> {
    let id = app_id.to_string();
    let same = |a: &Range<usize>, b: &str| s[a.clone()].eq_ignore_ascii_case(b.as_bytes());
    let in_apps = |path: &[Range<usize>]| path.len() >= APPS.len() && path.iter().zip(APPS).all(|(a, b)| same(a, b));
    let in_game = |path: &[Range<usize>]| path.len() == APPS.len() + 1 && in_apps(path) && same(&path[APPS.len()], &id);

    let mut place = Place::default();
    let mut path: Vec<Range<usize>> = vec![];
    let mut key: Option<Range<usize>> = None;
    for token in tokens(s)? {
        match token {
            Token::Text(text) => match key.take() {
                None    => key = Some(text),
                Some(k) => if in_game(&path) && same(&k, KEY) { place.options = Some(text); },
            },
            Token::Open => path.push(key.take().ok_or_else(|| anyhow!("Steam's settings file has a block without a name"))?),
            Token::Close(at) => {
                if in_game(&path) { place.game_close = Some(at); }
                if path.len() == APPS.len() && in_apps(&path) { place.apps_close = Some(at); }
                path.pop().ok_or_else(|| anyhow!("Steam's settings file closes a block too many"))?;
            }
        }
    }
    if !path.is_empty() || key.is_some() {
        bail!("Steam's settings file is incomplete");
    }
    Ok(place)
}

fn get(s: &[u8], app_id: u32) -> Result<String> {
    let Some(range) = find(s, app_id)?.options else { return Ok(String::new()) };
    let mut text = vec![];
    let mut bytes = s[range].iter();
    while let Some(b) = bytes.next() {
        text.push(if *b == b'\\' { *bytes.next().unwrap_or(b) } else { *b });
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

fn set(s: &[u8], app_id: u32, options: &str) -> Result<Vec<u8>> {
    if options.chars().any(char::is_control) {
        bail!("launch options must be a single line");
    }
    let escaped = options.replace('\\', "\\\\").replace('"', "\\\"");
    let line_start = |at: usize| s[..at].iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let place = find(s, app_id)?;
    let tabs = |n: usize| "\t".repeat(n);
    let deep = APPS.len();

    let (cut, insert) = match (place.options, place.game_close, place.apps_close) {
        (Some(range), ..) if options.is_empty() => {
            let end = s[range.end..].iter().position(|b| *b == b'\n').map_or(s.len(), |i| range.end + i + 1);
            (line_start(range.start)..end, String::new())
        }
        (Some(range), ..) => (range, escaped),
        _ if options.is_empty() => return Ok(s.to_vec()),
        (None, Some(close), _) => {
            let at = line_start(close);
            (at..at, format!("{}\"{KEY}\"\t\t\"{escaped}\"\n", tabs(deep + 1)))
        }
        (None, None, Some(close)) => {
            let at = line_start(close);
            let t = tabs(deep);
            (at..at, format!("{t}\"{app_id}\"\n{t}{{\n{t}\t\"{KEY}\"\t\t\"{escaped}\"\n{t}}}\n"))
        }
        (None, None, None) => bail!("Steam's settings file has no list of games"),
    };
    Ok([&s[..cut.start], insert.as_bytes(), &s[cut.end..]].concat())
}

// ─────────────────────────────────────────────
// The editor
// ─────────────────────────────────────────────

/// The one-line editor behind `o`.
#[derive(Debug, Clone, Default)]
pub struct Editor {
    pub app_id: u32,
    pub name:   String,
    pub text:   String,
    /// In characters, not bytes.
    pub cursor: usize,
    saved:      String,
}

impl Editor {
    pub fn new(app_id: u32, name: String, text: String) -> Self {
        Editor { app_id, name, cursor: text.chars().count(), saved: text.clone(), text }
    }

    pub fn changed(&self) -> bool {
        self.text.trim() != self.saved
    }

    fn byte(&self, cursor: usize) -> usize {
        self.text.char_indices().nth(cursor).map_or(self.text.len(), |(i, _)| i)
    }

    pub fn key(&mut self, code: crossterm::event::KeyCode) {
        use crossterm::event::KeyCode;
        let end = self.text.chars().count();
        match code {
            KeyCode::Char(c) => { self.text.insert(self.byte(self.cursor), c); self.cursor += 1; }
            KeyCode::Backspace if self.cursor > 0 => { self.cursor -= 1; self.text.remove(self.byte(self.cursor)); }
            KeyCode::Delete if self.cursor < end  => { self.text.remove(self.byte(self.cursor)); }
            KeyCode::Left  => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(end),
            KeyCode::Home  => self.cursor = 0,
            KeyCode::End   => self.cursor = end,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode;

    const FILE: &str = "\"UserLocalConfigStore\"\n{\n\t\"friends\"\n\t{\n\t\t\"1270580\"\n\t\t{\n\t\t\t\"name\"\t\t\"a \\\"}{ \\\\\"\n\t\t}\n\t}\n\
        \t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"apps\"\n\t\t\t\t{\n\
        \t\t\t\t\t\"10\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"LaunchOptions\"\t\t\"-novid \\\"a b\\\"\"\n\t\t\t\t\t\t\"Playtime\"\t\t\"3\"\n\t\t\t\t\t}\n\
        \t\t\t\t\t\"1270580\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"cloud\"\n\t\t\t\t\t\t{\n\t\t\t\t\t\t\t\"LaunchOptions\"\t\t\"not this\"\n\t\t\t\t\t\t}\n\t\t\t\t\t\t\"Playtime\"\t\t\"1\"\n\t\t\t\t\t}\n\
        \t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n";
    const WINED3D: &str = "PROTON_USE_WINED3D=1 %command%";

    fn with(app_id: u32, options: &str) -> String {
        String::from_utf8(set(FILE.as_bytes(), app_id, options).unwrap()).unwrap()
    }

    #[test]
    fn options_are_read_from_the_games_own_block() {
        assert_eq!(get(FILE.as_bytes(), 10).unwrap(), "-novid \"a b\"");
        assert_eq!(get(FILE.as_bytes(), 1270580).unwrap(), "");
        assert_eq!(get(FILE.as_bytes(), 99).unwrap(), "");
    }

    #[test]
    fn a_game_without_options_gets_one_line_and_loses_it_again() {
        let new = with(1270580, WINED3D);
        let line = format!("\t\t\t\t\t\t\"LaunchOptions\"\t\t\"{WINED3D}\"\n");
        assert_eq!(new.replacen(&line, "", 1), FILE, "nothing else changed");
        assert_eq!(get(new.as_bytes(), 1270580).unwrap(), WINED3D);
        assert_eq!(set(new.as_bytes(), 1270580, "").unwrap(), FILE.as_bytes());
    }

    #[test]
    fn existing_options_are_replaced_with_quotes_kept() {
        let tricky = r#"A="C:\x y" %command%"#;
        let new = with(10, tricky);
        assert_eq!(get(new.as_bytes(), 10).unwrap(), tricky);
        assert_eq!(new.lines().count(), FILE.lines().count());
        assert_eq!(set(new.as_bytes(), 10, "-novid \"a b\"").unwrap(), FILE.as_bytes());
    }

    #[test]
    fn a_game_steam_has_not_listed_yet_gets_a_block() {
        let new = with(99, WINED3D);
        assert_eq!(get(new.as_bytes(), 99).unwrap(), WINED3D);
        assert_eq!(get(new.as_bytes(), 10).unwrap(), "-novid \"a b\"");
        assert_eq!(with(99, ""), FILE);
    }

    #[test]
    fn damaged_files_and_line_breaks_are_refused() {
        for bad in ["\"a\"\n{\n", "\"a\"\n{\n}\n}\n", "\"a", "{\n}\n", "\"a\"\n{\n\t\"b\"\n}\n\"c\"", "plain"] {
            assert!(set(bad.as_bytes(), 10, "x").is_err(), "{bad:?}");
        }
        assert!(set(b"\"UserLocalConfigStore\"\n{\n}\n", 10, "x").is_err());
        assert!(set(FILE.as_bytes(), 10, "a\nb").is_err());
    }

    #[test]
    fn saving_keeps_the_old_file_and_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("noguisteam-options-{}", std::process::id()));
        let lib = dir.join("steamapps");
        let file = settings_file(&lib, "76561197960265738").unwrap();
        assert_eq!(file, dir.join("userdata/10/config/localconfig.vdf"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, FILE).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
        write(&file, 1270580, WINED3D).unwrap();
        assert_eq!(read(&file, 1270580).unwrap(), WINED3D);
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o750);
        assert_eq!(fs::read_to_string(dir.join("userdata/10/config/localconfig.vdf.noguisteam")).unwrap(), FILE);
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 2, "no temporary file stays");
        fs::remove_dir_all(&dir).unwrap();
        assert!(settings_file(&lib, "12").is_none());
    }

    /// NOGUISTEAM_VDF=copy cargo test real_file -- --ignored --nocapture
    #[test]
    #[ignore = "needs a copy of a real localconfig.vdf"]
    fn real_file_round_trip() {
        let old = fs::read(std::env::var("NOGUISTEAM_VDF").unwrap()).unwrap();
        let new = set(&old, 1270580, WINED3D).unwrap();
        assert_eq!(get(&new, 1270580).unwrap(), WINED3D);
        assert_eq!(new.split(|b| *b == b'\n').count(), old.split(|b| *b == b'\n').count() + 1);
        assert_eq!(set(&new, 1270580, "").unwrap(), old);
    }

    #[test]
    fn the_editor_edits_at_the_cursor() {
        let mut e = Editor::new(10, "G".into(), "å%c".into());
        assert!(!e.changed());
        for k in [KeyCode::Home, KeyCode::Right, KeyCode::Char('ö'), KeyCode::Delete, KeyCode::End, KeyCode::Backspace, KeyCode::Char('x')] {
            e.key(k);
        }
        assert_eq!((e.text.as_str(), e.cursor), ("åöx", 3));
        assert!(e.changed());
        for _ in 0..9 { e.key(KeyCode::Backspace); }
        e.key(KeyCode::Left);
        e.key(KeyCode::Delete);
        assert_eq!((e.text.as_str(), e.cursor), ("", 0));
    }
}
