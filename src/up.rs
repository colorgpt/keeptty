//! Project layouts as code: a `keeptty.toml` in a repo, and `keeptty up` starts it.
//!
//! ```toml
//! session = "shop"                 # default: the folder's name
//!
//! [[window]]
//! name = "dev"
//! layout = "even-horizontal"       # tiled (default), even-vertical, main-vertical, ...
//! panes = [
//!   { run = "npm run dev" },
//!   { run = "npm test -- --watch", cwd = "web" },
//! ]
//!
//! [[window]]
//! name = "agents"
//! panes = [
//!   { agent = "claude", worktree = "fix-login" },
//!   { agent = "codex", worktree = "add-search", keyless = true },
//! ]
//! ```
//!
//! `run` is typed into the pane's shell, so the shell stays when the command ends. `agent` is
//! the same, for an agent program. `worktree = "name"` gives that pane its own git worktree
//! (`.keeptty/worktrees/<name>`, on branch `<name>`), made if it isn't there yet.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    session: Option<String>,
    #[serde(default, rename = "window")]
    windows: Vec<Win>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Win {
    name: Option<String>,
    layout: Option<String>,
    #[serde(default)]
    panes: Vec<PaneSpec>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PaneSpec {
    run: Option<String>,
    agent: Option<String>,
    cwd: Option<String>,
    worktree: Option<String>,
    /// true / false / ["openai", "github"] (only those keys).
    keyless: Option<toml::Value>,
    #[serde(default)]
    focus: bool,
}

const LAYOUTS: [&str; 5] = ["tiled", "even-horizontal", "even-vertical", "main-vertical", "main-horizontal"];

/// The `keeptty.toml` in this folder or the nearest parent.
fn find(start: &Path) -> Option<PathBuf> {
    start.ancestors().map(|d| d.join("keeptty.toml")).find(|p| p.is_file())
}

fn git_root(dir: &Path) -> Option<PathBuf> {
    let out = Command::new("git").arg("-C").arg(dir).args(["rev-parse", "--show-toplevel"]).output().ok()?;
    out.status.success().then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// Makes `<repo>/.keeptty/worktrees/<name>` on branch `<name>` (reused if it exists).
fn worktree(root: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains("..") || name.starts_with('-') || name.contains(char::is_whitespace) {
        bail!("worktree name {name:?}: use letters, digits, - _ / only");
    }
    let repo = git_root(root).with_context(|| format!("worktree {name:?}: {} isn't in a git repository", root.display()))?;
    let path = repo.join(".keeptty/worktrees").join(name);
    if path.exists() {
        return Ok(path);
    }
    let has_branch = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")])
        .output()
        .is_ok_and(|o| o.status.success());
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&repo).args(["worktree", "add", "--quiet"]);
    if has_branch {
        cmd.arg(&path).arg(name);
    } else {
        cmd.arg("-b").arg(name).arg(&path);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        bail!("git worktree add for {name:?} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(path)
}

fn plan(file: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let proj: Project = toml::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
    let root = file.parent().unwrap_or(Path::new(".")).to_path_buf();
    let session = proj.session.clone().unwrap_or_else(|| root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "project".into()));
    if proj.windows.is_empty() {
        bail!("{}: no [[window]] tables", file.display());
    }
    let mut windows = Vec::new();
    for (wi, w) in proj.windows.iter().enumerate() {
        let layout = w.layout.clone().unwrap_or_else(|| "tiled".into());
        if !LAYOUTS.contains(&layout.as_str()) {
            bail!("window {}: layout {layout:?} isn't one of {}", wi + 1, LAYOUTS.join(", "));
        }
        let specs: Vec<&PaneSpec> = if w.panes.is_empty() { vec![] } else { w.panes.iter().collect() };
        let default = PaneSpec::default();
        let specs = if specs.is_empty() { vec![&default] } else { specs };
        let mut panes = Vec::new();
        for (pi, p) in specs.into_iter().enumerate() {
            if p.run.is_some() && p.agent.is_some() {
                bail!("window {} pane {}: use run or agent, not both", wi + 1, pi + 1);
            }
            let mut cwd = match &p.cwd {
                Some(c) if c.starts_with('~') => PathBuf::from(crate::shell::home()).join(c.trim_start_matches('~').trim_start_matches('/')),
                Some(c) => root.join(c),
                None => root.clone(),
            };
            if let Some(name) = &p.worktree {
                cwd = worktree(&cwd, name)?;
            }
            let keyless = match &p.keyless {
                None => Value::Null,
                Some(toml::Value::Boolean(b)) => json!(b),
                Some(toml::Value::Array(a)) => json!(a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>()),
                Some(_) => bail!("window {} pane {}: keyless is true, false or a list of key names", wi + 1, pi + 1),
            };
            panes.push(json!({
                "cwd": cwd.to_string_lossy(),
                "cmd": p.run.clone().or_else(|| p.agent.clone()),
                "keyless": keyless,
                "focus": p.focus,
            }));
        }
        windows.push(json!({ "name": w.name.clone().unwrap_or_else(|| format!("{}", wi + 1)), "layout": layout, "panes": panes }));
    }
    Ok(json!({ "session": session, "windows": windows }))
}

/// `keeptty up [-f keeptty.toml] [-d]`: starts the project's session, then attaches.
pub fn run(args: &[String]) -> Result<i32> {
    let file = match crate::server::opt(args, "-f") {
        Some(f) => PathBuf::from(f),
        None => {
            let here = std::env::current_dir()?;
            match find(&here) {
                Some(f) => f,
                None => {
                    eprintln!("keeptty up: no keeptty.toml in {} or above. Example:\n\n{}", here.display(), EXAMPLE);
                    return Ok(1);
                }
            }
        }
    };
    let file = std::fs::canonicalize(&file).unwrap_or(file);
    let plan = plan(&file)?;
    let session = plan["session"].as_str().unwrap_or("").to_string();
    let v = json!({ "op": "cmd", "version": crate::proto::VERSION, "args": ["up"], "plan": plan, "cwd": file.parent().map(|d| d.to_string_lossy().to_string()) });
    let (code, out) = crate::client::request(&v, true)?;
    if !out.is_empty() {
        println!("{out}");
    }
    if code != 0 {
        return Ok(code);
    }
    let detach = args.iter().any(|a| a == "-d" || a == "--detach");
    if detach || unsafe { libc::isatty(1) } == 0 || std::env::var_os("KEEPTTY_PANE").is_some() {
        return Ok(0);
    }
    crate::client::attach(&["-t".into(), session])
}

pub const EXAMPLE: &str = r#"session = "myapp"

[[window]]
name = "dev"
layout = "even-horizontal"
panes = [
  { run = "npm run dev" },
  { run = "npm test -- --watch" },
]

[[window]]
name = "agents"
panes = [
  { agent = "claude", worktree = "fix-login" },
  { agent = "claude", worktree = "add-search", keyless = true },
]
"#;

impl crate::server::Server {
    /// The daemon side of `keeptty up`: builds the session from the plan.
    pub fn up_cmd(&mut self, v: &Value) -> (i32, String) {
        let plan = &v["plan"];
        let name = plan["session"].as_str().unwrap_or("project").to_string();
        if self.sessions.iter().any(|s| s.name == name) {
            return (0, format!("{name} is already up"));
        }
        let mut focus: Option<u32> = None;
        let mut made = Vec::new();
        let mut si = None;
        for w in plan["windows"].as_array().into_iter().flatten() {
            let mut ids: Vec<u32> = Vec::new();
            for p in w["panes"].as_array().into_iter().flatten() {
                let cwd = p["cwd"].as_str().unwrap_or(".").to_string();
                let cmd = p["cmd"].as_str().map(String::from);
                let flag = match &p["keyless"] {
                    Value::Bool(true) => vec!["--keyless".to_string()],
                    Value::Bool(false) => vec!["--no-keyless".to_string()],
                    Value::Array(a) => vec![format!("--keyless={}", a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(","))],
                    _ => vec![],
                };
                if let Err(e) = self.keyless_flag(&flag) {
                    return (1, e);
                }
                let r = match (si, ids.last()) {
                    (None, _) => self.new_session(&name, &cwd, 120, 40, cmd),
                    (Some(s), None) => self.new_window(s, &cwd, cmd),
                    (Some(_), Some(&last)) => self.split(last, crate::layout::Dir::H, Some(cwd), cmd),
                };
                self.pending_keyless = None;
                let id = match r {
                    Ok(id) => id,
                    Err(e) => return (1, format!("keeptty up: {e}")),
                };
                if si.is_none() {
                    si = self.sessions.iter().position(|s| s.name == name);
                }
                if p["focus"].as_bool() == Some(true) {
                    focus = Some(id);
                }
                ids.push(id);
            }
            let Some(s) = si else { continue };
            let sess = &mut self.sessions[s];
            let area = crate::layout::Rect { x: 0, y: 0, w: sess.cols, h: sess.rows };
            if let Some(win) = sess.windows.last_mut() {
                win.name = w["name"].as_str().map(String::from);
                if ids.len() > 1 {
                    if let Some(n) = crate::layout::Node::preset(w["layout"].as_str().unwrap_or("tiled"), &ids, area, None) {
                        win.layout = n;
                    }
                }
                win.active = ids[0];
            }
            made.push(format!("{} ({} pane{})", w["name"].as_str().unwrap_or("?"), ids.len(), if ids.len() == 1 { "" } else { "s" }));
        }
        let Some(s) = si else { return (1, "keeptty up: nothing to start".into()) };
        self.sessions[s].active = 0;
        self.relayout(s);
        if let Some(f) = focus {
            self.focus_pane(f);
        }
        self.dirty_state = true;
        (0, format!("started {name}: {}", made.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn example_parses() {
        let p: super::Project = toml::from_str(super::EXAMPLE).unwrap();
        assert_eq!(p.windows.len(), 2);
        assert_eq!(p.windows[1].panes[0].worktree.as_deref(), Some("fix-login"));
        assert!(toml::from_str::<super::Project>("[[window]]\npanes = [{ rn = \"x\" }]").is_err());
    }
}
