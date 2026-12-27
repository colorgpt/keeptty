//! Your settings: `~/.config/keeptty/config.toml` (or `$KEEPTTY_CONFIG`). Every setting is
//! optional; a missing file means the defaults. `keeptty config init` writes a commented one,
//! `keeptty config` shows what is in effect, and `keeptty config reload` applies changes to a
//! running server. Environment variables used by tests (`KEEPTTY_HISTORY_DAYS`, ...) still win.
//!
//! Not to be confused with a project's `keeptty.toml` (layouts for `keeptty up`, see `up.rs`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};

use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The prefix key, like tmux: "C-b" (default), "C-a", "C-space" ...
    pub prefix: String,
    /// Space, /, t, r and - after the prefix do what they do in tmux, and the lists take vi keys.
    pub tmux_keys: bool,
    /// Mouse: wheel scroll, click to focus, drag to copy. Off gives the mouse to your terminal.
    pub mouse: bool,
    /// Desktop notifications when an agent needs you (macOS; Linux via notify-send).
    pub notify: bool,
    /// Keep the Mac awake while agents work (`caffeinate`; macOS only for now).
    pub keep_awake: bool,
    /// Lines of scrollback per pane in memory (all of it is kept in history anyway).
    pub scrollback: usize,
    /// The shell for new panes (default: `$SHELL`).
    pub shell: Option<String>,
    pub history: History,
    pub mcp: Mcp,
    pub undo: Undo,
    /// Extra keys after the prefix: key → command, e.g. `v = "split-window -h"` (tmux's
    /// commands, the `keeptty` command's, or keeptty's own such as `next-waiting`).
    pub bind: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct History {
    /// Keep every pane's past (search, time travel). Off: only the crash journal is kept.
    pub keep: bool,
    pub days: u64,
    pub max_mb: u64,
    /// Encrypt journals, checkpoints, history and state with a key in the login Keychain.
    pub encrypt: bool,
    /// Mask API keys, tokens and private keys before they reach the history archive.
    pub scrub_secrets: bool,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Mcp {
    /// Panes the keeptty MCP server may read without `keeptty share`: matched against a pane's
    /// label, window name, title or command ("dev", "npm run dev", "tests").
    pub read: Vec<String>,
    /// Let agents open scratch panes and run commands in them through MCP.
    pub run: bool,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Undo {
    /// Copy a project's changed files (encrypted) before and after every agent turn.
    pub keep: bool,
    pub days: u64,
    /// Disk space for all projects together. One project's files may use half of it; its
    /// biggest files are left out first.
    pub max_mb: u64,
    /// More folders not to copy, by name or by path inside the project.
    pub skip: Vec<String>,
}

impl Default for Undo {
    fn default() -> Self {
        Undo { keep: true, days: 7, max_mb: 2048, skip: Vec::new() }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            prefix: "C-b".into(),
            tmux_keys: false,
            mouse: true,
            notify: true,
            keep_awake: true,
            scrollback: 10_000,
            shell: None,
            history: History::default(),
            mcp: Mcp::default(),
            undo: Undo::default(),
            bind: BTreeMap::new(),
        }
    }
}

impl Default for History {
    fn default() -> Self {
        History { keep: true, days: 30, max_mb: 2048, encrypt: true, scrub_secrets: true }
    }
}

impl Default for Mcp {
    fn default() -> Self {
        Mcp { read: Vec::new(), run: true }
    }
}

pub fn path() -> PathBuf {
    if let Some(p) = std::env::var_os("KEEPTTY_CONFIG").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(crate::shell::home()).join(".config"));
    base.join("keeptty/config.toml")
}

/// Reads the file. A missing file is the defaults; a broken one is an error saying where.
pub fn load() -> Result<Config, String> {
    let p = path();
    match std::fs::read_to_string(&p) {
        Ok(s) => {
            let c: Config = toml::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))?;
            parse_key(&c.prefix).ok_or_else(|| format!("{}: prefix {:?} isn't a key like \"C-b\" or \"C-a\"", p.display(), c.prefix))?;
            for k in c.bind.keys() {
                crate::binds::parse_name(k).ok_or_else(|| format!("{}: [bind] {k:?} isn't a key like \"v\", \"C-g\", \"M-1\" or \"C-Up\"", p.display()))?;
            }
            Ok(c)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

fn cell() -> &'static RwLock<(Arc<Config>, Option<String>)> {
    static C: OnceLock<RwLock<(Arc<Config>, Option<String>)>> = OnceLock::new();
    C.get_or_init(|| {
        RwLock::new(match load() {
            Ok(c) => (Arc::new(c), None),
            Err(e) => (Arc::new(Config::default()), Some(e)),
        })
    })
}

/// The settings in effect (read once, then on `reload`).
pub fn get() -> Arc<Config> {
    cell().read().unwrap().0.clone()
}

/// The error from the last read, if the file couldn't be used (the defaults are in effect).
pub fn error() -> Option<String> {
    cell().read().unwrap().1.clone()
}

/// Reads the file again. On an error the old settings stay.
pub fn reload() -> Result<(), String> {
    let c = load()?;
    *cell().write().unwrap() = (Arc::new(c), None);
    Ok(())
}

/// A key name from the config: "g", "C-g", "C-space", "M" → the byte it sends. Only single
/// bytes: printable characters and Ctrl+letter.
pub fn parse_key(s: &str) -> Option<u8> {
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("c-").or_else(|| lower.strip_prefix("ctrl-")) {
        return match rest {
            "space" | "@" => Some(0),
            r if r.len() == 1 && r.as_bytes()[0].is_ascii_lowercase() => Some(r.as_bytes()[0] & 0x1f),
            "[" => Some(0x1b),
            "\\" => Some(0x1c),
            "]" => Some(0x1d),
            _ => None,
        };
    }
    match s {
        "space" | "Space" => Some(b' '),
        _ if s.len() == 1 && s.as_bytes()[0].is_ascii_graphic() => Some(s.as_bytes()[0]),
        _ => None,
    }
}

/// The prefix key's byte (Ctrl-b = 0x02).
pub fn prefix_byte() -> u8 {
    parse_key(&get().prefix).unwrap_or(0x02)
}

/// "C-b" as shown in the status bar and help.
pub fn prefix_name() -> String {
    let p = get().prefix.clone();
    if parse_key(&p).is_some() {
        p
    } else {
        "C-b".into()
    }
}

/// History days: `KEEPTTY_HISTORY_DAYS`, else the config.
pub fn history_days() -> u64 {
    std::env::var("KEEPTTY_HISTORY_DAYS").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| get().history.days)
}

pub fn history_bytes() -> u64 {
    std::env::var("KEEPTTY_HISTORY_MB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or_else(|| get().history.max_mb) << 20
}

/// Splits a command line the way a shell would for simple cases: spaces, 'single' and
/// "double" quotes, and backslash escapes.
pub fn split_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut any = false;
    let mut q: Option<char> = None;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match (q, c) {
            (None, ' ' | '\t') => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            (None, '\'' | '"') => {
                q = Some(c);
                any = true;
            }
            (Some(x), c) if c == x => q = None,
            (Some('\''), c) => cur.push(c),
            (_, '\\') => {
                if let Some(n) = it.next() {
                    cur.push(n);
                    any = true;
                }
            }
            (_, c) => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// `keeptty config [show|init|edit|check|reload|path]`.
pub fn cli(args: &[String]) -> anyhow::Result<i32> {
    let p = path();
    match args.get(1).map(String::as_str) {
        None | Some("show") => {
            let exists = p.exists();
            println!("# {} ({})", p.display(), if exists { "in use" } else { "not created; defaults in effect. keeptty config init makes one" });
            match load() {
                Ok(c) => print!("{}", toml::to_string_pretty(&c)?),
                Err(e) => {
                    eprintln!("keeptty: {e}");
                    return Ok(1);
                }
            }
            Ok(0)
        }
        Some("init") => {
            if p.exists() {
                println!("{} already exists; nothing changed.", p.display());
                return Ok(0);
            }
            write_template(&p)?;
            println!("Wrote {} (every line commented out: the defaults). Edit it, then: keeptty config reload", p.display());
            Ok(0)
        }
        Some("edit") => edit(&p),
        Some("check") => match load() {
            Ok(_) => {
                println!("{}: ok", p.display());
                Ok(0)
            }
            Err(e) => {
                eprintln!("{e}");
                Ok(1)
            }
        },
        Some("reload") => {
            if let Err(e) = load() {
                eprintln!("{e}");
                return Ok(1);
            }
            tell_server()?;
            Ok(0)
        }
        Some("path") => {
            println!("{}", p.display());
            Ok(0)
        }
        Some(x) => {
            eprintln!("keeptty config: unknown {x:?}. Try: keeptty config [show|init|edit|check|reload|path]");
            Ok(1)
        }
    }
}

fn write_template(p: &std::path::Path) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(p, TEMPLATE)
}

fn tell_server() -> anyhow::Result<()> {
    match crate::client::query(&["config-reload"])? {
        Some(out) => println!("{out}"),
        None => println!("no keeptty server is running; the settings apply when it starts"),
    }
    Ok(())
}

/// `keeptty config edit` (`Ctrl-b C`): opens the file in your editor, and puts it to use when
/// you leave the editor. A mistake in it is shown, and you can go back to fix it.
fn edit(p: &std::path::Path) -> anyhow::Result<i32> {
    if !p.exists() {
        write_template(p)?;
    }
    let editor = ["VISUAL", "EDITOR"].iter().filter_map(|v| std::env::var(v).ok()).find(|v| !v.trim().is_empty()).unwrap_or_else(|| "vi".into());
    loop {
        let words = split_words(&editor);
        let ok = std::process::Command::new(&words[0]).args(&words[1..]).arg(p).status().map_err(|e| anyhow::anyhow!("{editor}: {e}"))?.success();
        if !ok {
            eprintln!("{editor} ended with an error; the settings stay as they were");
            return Ok(1);
        }
        let Err(e) = load() else { break };
        eprintln!("{e}\nEnter: back to the file · Ctrl-c: leave it (the old settings stay)");
        if std::io::stdin().read_line(&mut String::new())? == 0 {
            return Ok(1);
        }
    }
    tell_server()?;
    Ok(0)
}

pub const TEMPLATE: &str = r#"# keeptty settings. Every line is optional; delete what you don't change.
# After editing: keeptty config reload   (or restart: keeptty kill-server --keep)

# prefix = "C-b"          # the key before keeptty keys, like tmux ("C-a" for screen habits)
# tmux_keys = false       # true: Space / t r - after the prefix do what they do in tmux (keeptty's
                          # own meanings stay on g F T R), and the lists take vi keys
# mouse = true            # wheel scroll, click to focus, drag to copy
# notify = true           # desktop notification when an agent needs you
# keep_awake = true       # keep the Mac awake while agents work (macOS)
# scrollback = 10000      # lines per pane in memory (history keeps everything anyway)
# shell = "/bin/zsh"      # default: $SHELL

[history]
# keep = true             # keep every pane's past for search and time travel
# days = 30
# max_mb = 2048
# encrypt = true          # encrypt history with a key in your login Keychain
# scrub_secrets = true    # mask API keys and tokens before they reach history

[undo]
# keep = true             # copy changed files around every agent turn, so Ctrl-b u can undo it
# days = 7
# max_mb = 2048           # for all projects together
# skip = ["data", "assets/video"]   # more folders not to copy (node_modules etc. never are)

[mcp]
# Panes agents may read through keeptty's MCP server without `keeptty share`:
# read = ["dev", "tests"]  # matched against a pane's label, window, title or command
# run = true               # agents may open scratch panes and run commands in them

[bind]
# Your own keys after the prefix: key = "command". Commands are tmux's (split-window -h), the
# keeptty command's (up) or keeptty's own: next-waiting, search, time-travel, undo, copy-answer,
# rerun, share. "" makes a key do nothing. Keys: v, C-g, M-1, C-Up, F ...
# v = "split-window -h"
# N = "new-window -c ~/code"
# C-l = "send-keys C-l"
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_words() {
        assert_eq!(parse_key("C-b"), Some(2));
        assert_eq!(parse_key("C-a"), Some(1));
        assert_eq!(parse_key("C-space"), Some(0));
        assert_eq!(parse_key("g"), Some(b'g'));
        assert_eq!(parse_key("F1"), None);
        assert_eq!(split_words(r#"new-window -c "~/my code" 'a b' c\ d"#), vec!["new-window", "-c", "~/my code", "a b", "c d"]);
        let c: Config = toml::from_str("prefix = \"C-a\"\n[history]\ndays = 7\n[bind]\ng = \"new-window\"\n").unwrap();
        assert!(!c.tmux_keys);
        toml::from_str::<Config>(TEMPLATE).unwrap();
        assert_eq!(c.prefix, "C-a");
        assert_eq!(c.history.days, 7);
        assert!(c.history.encrypt);
        assert!(toml::from_str::<Config>("prefx = \"C-a\"").is_err(), "typos are reported");
    }
}
