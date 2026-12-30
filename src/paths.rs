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

/// Where this program will still be after an update. Homebrew gives each version a folder of its
/// own (`Cellar/keeptty/0.4.0`) and deletes it at the next update, so what is written down or
/// kept running must say `opt/keeptty` instead: that always leads to the newest.
pub fn lasting(exe: PathBuf) -> PathBuf {
    let parts: Vec<_> = exe.iter().collect();
    let Some(i) = parts.iter().rposition(|p| *p == "Cellar").filter(|i| parts.len() > i + 3) else { return exe };
    let opt = parts[..i].iter().collect::<PathBuf>().join("opt").join(parts[i + 1]).join(parts[i + 3..].iter().collect::<PathBuf>());
    // Another version than the newest stays what it is, as long as it's there.
    match (opt.canonicalize(), exe.canonicalize()) {
        (Ok(new), Ok(me)) if new != me => exe,
        (Ok(_), _) => opt,
        _ => exe,
    }
}

/// This program, at an address that lasts.
pub fn me() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    // What Linux says once the file is gone.
    Ok(lasting(exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")).map(PathBuf::from).unwrap_or(exe)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homebrew_paths_last() {
        use std::{fs, os::unix::fs::symlink};
        let d = std::env::temp_dir().canonicalize().unwrap().join(format!("keeptty-brew-{}", std::process::id()));
        let bin = |v: &str| d.join("Cellar/keeptty").join(v).join("bin/keeptty");
        for v in ["0.4.0", "0.4.1"] {
            fs::create_dir_all(bin(v).parent().unwrap()).unwrap();
            fs::write(bin(v), v).unwrap();
        }
        fs::create_dir_all(d.join("opt")).unwrap();
        symlink("../Cellar/keeptty/0.4.1", d.join("opt/keeptty")).unwrap();
        let opt = d.join("opt/keeptty/bin/keeptty");
        assert_eq!(lasting(bin("0.4.1")), opt);
        assert_eq!(lasting(bin("0.4.0")), bin("0.4.0"), "an older version, still there, was asked for");
        fs::remove_file(bin("0.4.0")).unwrap();
        assert_eq!(lasting(bin("0.4.0")), opt, "deleted by an update");
        for p in ["/Users/a/.local/bin/keeptty", "/opt/homebrew/bin/keeptty", "/x/Cellar/keeptty"] {
            assert_eq!(lasting(p.into()), PathBuf::from(p));
        }
        fs::remove_dir_all(&d).unwrap();
    }
}
