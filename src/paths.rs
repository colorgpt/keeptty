//! Where keeptty keeps its socket, state and pane history.
//!
//! Default: `~/Library/Application Support/keeptty` on macOS, `$XDG_STATE_HOME/keeptty` (or
//! `~/.local/state/keeptty`) elsewhere. Tests set `KEEPTTY_HOME` to a temp dir, so they never touch
//! a real keeptty server.

use std::path::PathBuf;

pub struct Paths {
    pub home: PathBuf,
    pub sock: PathBuf,
    pub pid: PathBuf,
    pub log: PathBuf,
    pub state: PathBuf,
    pub panes: PathBuf,
    pub bin: PathBuf,
    pub zsh: PathBuf,
    pub hooks: PathBuf,
}

pub fn default_home() -> PathBuf {
    let user = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    if cfg!(target_os = "macos") {
        return user.join("Library/Application Support/keeptty");
    }
    match std::env::var_os("XDG_STATE_HOME") {
        Some(x) if !x.is_empty() => PathBuf::from(x).join("keeptty"),
        _ => user.join(".local/state/keeptty"),
    }
}

pub fn get() -> Paths {
    let home = match std::env::var_os("KEEPTTY_HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h),
        _ => default_home(),
    };
    Paths {
        sock: home.join("keeptty.sock"),
        pid: home.join("keepttyd.pid"),
        log: home.join("keepttyd.log"),
        state: home.join("state.json"),
        panes: home.join("panes"),
        bin: home.join("bin"),
        zsh: home.join("shell/zsh"),
        hooks: home.join("claude-hooks.json"),
        home,
    }
}
