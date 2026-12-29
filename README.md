# No GUI Steam

A terminal UI for managing a Steam library via **SteamCMD**. Install, uninstall, launch, sync, and watch wishlist sales — all from the keyboard.

Built in Rust with [ratatui](https://github.com/ratatui-org/ratatui). Steam client must still be installed; this tool complements it.

---

## Features

* Library tab — install / uninstall / launch games, incremental search, cover art preview.
* Wishlist tab — fetch active sales via [IsThereAnyDeal](https://isthereanydeal.com), sort by deal quality / discount / price / reviews, open store page.
* Local SQLite cache of your Steam library.
* Installs run in the background: hide the popup with `Esc` and a progress line stays visible on every tab. Further installs queue up; Steam restarts once, after the last one.
* Async wishlist fetches — UI stays responsive.
* Panic-safe terminal restore.

---

## Requirements

* Linux
* [SteamCMD](https://developer.valvesoftware.com/wiki/SteamCMD) on `PATH` (Arch: AUR `steamcmd`), or set `STEAMCMD`
* Steam client, logged in (used to launch games and to find your account)

---

## Install

```bash
cargo install --locked --git https://github.com/Lucasldab/noguisteam
```

---

## Setup

1. Run `noguisteam`. The first run creates `~/.config/noguisteam/env` (mode 0600) and exits.
2. Put your [Steam Web API key](https://steamcommunity.com/dev/apikey) in it as `STEAM_API_KEY`.
   Optionally add an [IsThereAnyDeal key](https://isthereanydeal.com/apps/my/) (`ITAD_KEY`) for wishlist sales.
3. Run `noguisteam login` once. SteamCMD asks for your password and Steam Guard code
   and caches the session; installs and uninstalls use it from then on.
   Your password is never stored or put on a command line.
   SteamCMD runs from its own folder (`~/.local/share/noguisteam/steamcmd`) so the
   Steam client cannot log it out; games still install into the client's library.
   Steam allows one session per account, so each SteamCMD login kicks the running
   client offline; noguisteam restarts the client afterwards so it logs back in
   (otherwise games run without achievements or cloud saves).

Your Steam ID and login name are read from the local Steam client
(`~/.steam/steam/config/loginusers.vdf`). Set `STEAM_ID` / `STEAM_USERNAME` in the
env file to override them. Your Steam profile's game details must be **public** for library sync.

| Key | Purpose |
| --- | --- |
| `STEAM_API_KEY` | Steam Web API key (required) |
| `ITAD_KEY` | IsThereAnyDeal API key — wishlist sales |
| `COUNTRY` | Regional pricing code (e.g. `US`, `SE`, `BR`); default `US` |
| `AUTO_SYNC` | `1` to sync the library at every start |
| `STEAM_ID`, `STEAM_USERNAME` | Override the account found in the Steam client |
| `STEAMCMD` | Path to `steamcmd` if it is not on `PATH` |

Environment variables override the file. Data lives in `~/.local/share/noguisteam/`,
cover art in `~/.cache/noguisteam/`. Colors: copy `colors.example.json` to
`~/.config/noguisteam/colors.json`.

A checkout that still has a `.env` or `steam_games.db` in its root (the pre-0.2 layout)
keeps using those files.

---

## Usage

```bash
noguisteam          # open the TUI
noguisteam login    # cache the steamcmd login (once, or when it expires)
```

### Global

* `Tab` / `Shift+Tab` — switch tabs (Library / Wishlist / Stats)
* `q` — quit

### Library

* `↑` / `↓` or `k` / `j` — navigate
* `gg` / `G` — jump to the top / bottom
* `Ctrl+d` / `Ctrl+u` — half a screen down / up
* `/` — incremental search (Esc to clear)
* `i` — install selected game; on a game being installed, show its output again
* `u` — uninstall selected game, or take it out of the queue
* `p` — launch via Steam. The status line follows along: what Steam updates first (often Proton), when the
  game is running, or that Steam gave up. On Hyprland it then takes you to the game's window; `p` on a running game does the same.
* `o` — edit the launch options (what Steam has under Properties). Saving restarts Steam, so it waits for games and
  installs to finish; the previous settings file is kept as `localconfig.vdf.noguisteam`
* `l` — sync library from Steam Web API

### Wishlist

* `/` — incremental search
* `l` — only games at their lowest Steam price
* `d` — only Steam Deck Verified games
* `m` — cycle the maximum price (20 → 50 → 100 → any)
* `]` / `[` — next / previous screenshot
* `Esc` — clear the search and all filters
* `r` — fetch / refresh sales
* `s` — cycle sort (Best Deal → Discount → Price → Reviews)
* `o` — open store page in browser
* `↑` / `↓` or `k` / `j` — navigate
* `gg` / `G` — jump to the top / bottom
* `Ctrl+d` / `Ctrl+u` — half a screen down / up

The selected game's cover, screenshots, tags and short description are shown beside the
list, or below it in a narrow window.

A `+` after a price means it includes a bundle discount you get because you own the bundle's other games; the preview names the bundle. Refresh the library (`l` in Library) after buying games to keep this right.

Best Deal ranks by discount, how close the price is to its Steam low, and reviews.
Reviews ranks by the share of positive reviews, trusting it less while there are few; games without reviews come last.
Each row also shows the days left in the sale, positive reviews, early access (`EA`), whether there is a native
Linux build, and the Steam Deck rating. Narrow windows hide some columns.

---

## Source layout

* `src/main.rs` — entry point, event loop, key dispatch
* `src/setup.rs` — file locations, first-run settings, `login` command
* `src/launch.rs` — follows a launch through Steam's logs to the game's window
* `src/options.rs` — reads and changes launch options in Steam's settings file
* `src/app.rs` — app state (tabs, selection, install state, wishlist)
* `src/ui.rs` — ratatui rendering
* `src/steam.rs` — SteamCMD + Steam Web API + ITAD integration
* `src/steamcmd.rs` — SteamCMD's own Steam folder, sharing only the game files with the client
* `src/db.rs` — SQLite cache
* `src/cover.rs` — cover art download/cache + in-layout rendering via `ratatui-image`

---

## Contributing

1. Fork the repo
2. Branch: `git checkout -b feature/my-feature`
3. Commit and push
4. Open a PR

---

## License

MIT — see [LICENSE](LICENSE).

---

## Disclaimer

Not affiliated with, endorsed by, or associated with Valve Corporation or Steam. All trademarks belong to their respective owners.
