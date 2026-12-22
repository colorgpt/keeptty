//! keeptty as an MCP server (M6): `keeptty mcp` speaks the Model Context Protocol over stdio, so
//! an agent can look at the other panes you let it see ("what does the dev-server pane
//! say?"), wait for output there, and run commands in scratch panes you can watch.
//!
//! Add it to Claude Code once: `claude mcp add keeptty -- keeptty mcp`.
//!
//! What an agent may do, decided by the daemon:
//! - list panes (number, window, command, folder, agent state): always;
//! - read a pane or wait for its output: its own pane, panes you shared (`keeptty share -t %3`,
//!   or `prefix S`), panes matching `[mcp] read = [...]` in config.toml, and its scratch panes;
//! - type into a pane: panes shared with `--write`, and its scratch panes;
//! - run a command: in a new scratch pane, in a background window called "mcp" (never in
//!   front of you), if `[mcp] run` is on (the default).
//!
//! This is a guide for well-behaved agents, not a sandbox: a program in a keeptty pane can run
//! `keeptty capture` itself. It keeps an agent that follows instructions (including injected
//! ones) to what you shared.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};

use crate::server::Server;

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn tools() -> Value {
    json!([
        {
            "name": "list_panes",
            "description": "List the user's keeptty panes: id (like %3), session and window, the command running, its folder, any agent's state, and whether you may read or type into it. Your own pane is marked.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "read_pane",
            "description": "Read the text of a pane (its screen and recent scrollback), e.g. a dev server's error. Works for panes the user shared with you, your own pane and your scratch panes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane": { "type": "string", "description": "Pane id, like \"%3\"" },
                    "lines": { "type": "integer", "description": "How many lines from the bottom (default 120, max 2000)" }
                },
                "required": ["pane"]
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "wait_for",
            "description": "Wait until new output containing `text` appears in a pane (for example \"ready\" from a dev server, or a test summary). Returns the matching lines, or says it timed out.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane": { "type": "string" },
                    "text": { "type": "string", "description": "Text to wait for (plain text, case-sensitive)" },
                    "timeout_secs": { "type": "integer", "description": "Default 30, max 600" }
                },
                "required": ["pane", "text"]
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "run_command",
            "description": "Run a shell command in a new scratch pane the user can watch (in a background window named \"mcp\"). Waits up to wait_secs for it to finish and returns its output and exit code; long-running commands (servers, watchers) keep running there and can be read later with read_pane.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string", "description": "Folder to run in (default: your pane's folder)" },
                    "wait_secs": { "type": "integer", "description": "Default 30, max 600; 0 returns at once" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "send_keys",
            "description": "Type text into a pane the user shared with write access (or one of your scratch panes), optionally pressing Enter.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane": { "type": "string" },
                    "text": { "type": "string" },
                    "enter": { "type": "boolean", "description": "Press Enter after the text (default true)" }
                },
                "required": ["pane", "text"]
            }
        }
    ])
}

/// One request to the daemon's `mcp` command.
fn ask(op: &str, mut fields: Value) -> Result<(i32, String)> {
    fields["op"] = json!("cmd");
    fields["version"] = json!(crate::proto::VERSION);
    fields["args"] = json!(["mcp", op]);
    fields["caller"] = json!(std::env::var("KEEPTTY_PANE").ok());
    crate::client::request(&fields, false)
}

fn text(s: impl Into<String>, error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": s.into() }], "isError": error })
}

fn count(hay: &str, needle: &str) -> usize {
    if needle.is_empty() {
        0
    } else {
        hay.matches(needle).count()
    }
}

fn call(name: &str, a: &Value) -> Value {
    let r = (|| -> Result<Value> {
        Ok(match name {
            "list_panes" => {
                let (code, out) = ask("list", json!({}))?;
                text(out, code != 0)
            }
            "read_pane" => {
                let lines = a["lines"].as_u64().unwrap_or(120).clamp(1, 2000);
                let (code, out) = ask("read", json!({ "pane": a["pane"], "lines": lines }))?;
                text(out, code != 0)
            }
            "wait_for" => {
                let want = a["text"].as_str().unwrap_or("");
                let secs = a["timeout_secs"].as_u64().unwrap_or(30).min(600);
                let (code, first) = ask("read", json!({ "pane": a["pane"], "lines": 2000 }))?;
                if code != 0 {
                    return Ok(text(first, true));
                }
                let before = count(&first, want);
                let t0 = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    let (code, now) = ask("read", json!({ "pane": a["pane"], "lines": 2000 }))?;
                    if code != 0 {
                        return Ok(text(now, true));
                    }
                    if count(&now, want) > before {
                        let hits: Vec<&str> = now.lines().filter(|l| l.contains(want)).collect();
                        let tail = &hits[hits.len().saturating_sub(5)..];
                        return Ok(text(format!("{} appeared in {} after {:.1}s:\n{}", serde_json::to_string(want)?, a["pane"].as_str().unwrap_or("?"), t0.elapsed().as_secs_f32(), tail.join("\n")), false));
                    }
                    if t0.elapsed() >= Duration::from_secs(secs) {
                        return Ok(text(format!("timed out after {secs}s; {} hasn't appeared in new output yet", serde_json::to_string(want)?), false));
                    }
                }
            }
            "run_command" => {
                let cmd = a["command"].as_str().unwrap_or("").trim().to_string();
                if cmd.is_empty() {
                    return Ok(text("command is empty", true));
                }
                let secs = a["wait_secs"].as_u64().unwrap_or(30).min(600);
                let (code, out) = ask("run", json!({ "command": cmd, "cwd": a["cwd"] }))?;
                if code != 0 {
                    return Ok(text(out, true));
                }
                let pane = out.trim().to_string();
                let t0 = Instant::now();
                loop {
                    let (code, now) = ask("read", json!({ "pane": pane, "lines": 2000 }))?;
                    if code != 0 {
                        return Ok(text(format!("{pane} closed: {now}"), true));
                    }
                    if let Some((body, exit)) = finished(&now) {
                        return Ok(text(format!("ran in {pane} · exit {exit}\n{body}"), exit != 0));
                    }
                    if t0.elapsed() >= Duration::from_secs(secs) {
                        let tail: Vec<&str> = now.lines().collect();
                        let tail = tail[tail.len().saturating_sub(40)..].join("\n");
                        return Ok(text(format!("still running in {pane} after {secs}s (read_pane or wait_for it later). So far:\n{tail}"), false));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            "send_keys" => {
                let (code, out) = ask("send", json!({ "pane": a["pane"], "text": a["text"], "enter": a["enter"].as_bool().unwrap_or(true) }))?;
                text(out, code != 0)
            }
            _ => text(format!("unknown tool {name}"), true),
        })
    })();
    r.unwrap_or_else(|e| text(format!("keeptty: {e:#}"), true))
}

/// The scratch pane's output once its command printed keeptty's end marker.
fn finished(screen: &str) -> Option<(String, i32)> {
    let lines: Vec<&str> = screen.lines().collect();
    let end = lines.iter().rposition(|l| l.trim_start().starts_with("[keeptty: exit "))?;
    let code = lines[end].trim().trim_start_matches("[keeptty: exit ").trim_end_matches(']').parse().unwrap_or(-1);
    // The output starts after the line where the command was typed.
    let start = lines[..end].iter().rposition(|l| l.contains(MARK)).map_or(0, |i| i + 1);
    Some((lines[start..end].join("\n").trim_end().to_string(), code))
}

/// A variable name in the typed line, so the output can be told apart from the command.
const MARK: &str = "__keeptty_rc";

/// `keeptty mcp`: the stdio server.
pub fn serve() -> Result<i32> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            let e = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } });
            writeln!(out, "{e}")?;
            out.flush()?;
            continue;
        };
        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or("");
        let result = match method {
            "initialize" => {
                let asked = msg["params"]["protocolVersion"].as_str().unwrap_or("");
                let v = if VERSIONS.contains(&asked) { asked } else { VERSIONS[0] };
                Some(json!({
                    "protocolVersion": v,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "keeptty", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "keeptty runs this session's terminal panes. Use list_panes to see them, read_pane / wait_for on panes the user shared (for example a dev server's errors), and run_command for commands the user should be able to watch. If a pane isn't shared, ask the user to run `keeptty share -t %N`."
                }))
            }
            "ping" => Some(json!({})),
            "tools/list" => Some(json!({ "tools": tools() })),
            "tools/call" => Some(call(msg["params"]["name"].as_str().unwrap_or(""), &msg["params"]["arguments"])),
            _ if id.is_none() => None, // notifications (initialized, cancelled): no reply
            _ => {
                let e = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("method not found: {method}") } });
                writeln!(out, "{e}")?;
                out.flush()?;
                continue;
            }
        };
        if let (Some(id), Some(result)) = (id, result) {
            writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": id, "result": result }))?;
            out.flush()?;
        }
    }
    Ok(0)
}

pub fn cli(args: &[String]) -> Result<i32> {
    match args.get(1).map(String::as_str) {
        None => serve(),
        Some("help") | Some("--help") | Some("-h") => {
            println!(
                "keeptty mcp: keeptty as an MCP server for agents (stdio).

Add it to Claude Code:   claude mcp add keeptty -- keeptty mcp
Then share panes an agent may read:
  keeptty share -t %3            read only (or press the prefix, then S, in that pane)
  keeptty share -t %3 --write    it may also type into it
  keeptty unshare -t %3
  [mcp] read = [\"dev\"] in ~/.config/keeptty/config.toml shares matching panes by default.

Tools: list_panes, read_pane, wait_for, run_command (in scratch panes in a window
named \"mcp\"), send_keys."
            );
            Ok(0)
        }
        Some(x) => {
            eprintln!("keeptty mcp: unknown {x:?} (keeptty mcp help)");
            Ok(1)
        }
    }
}

// ---------- the daemon side ----------

impl Server {
    fn mcp_matches(&self, id: u32) -> bool {
        let pats = &crate::config::get().mcp.read;
        if pats.is_empty() {
            return false;
        }
        let Some(p) = self.panes.get(&id) else { return false };
        let window = self.find_pane(id).map(|(si, wi)| self.window_name(&self.sessions[si].windows[wi])).unwrap_or_default();
        let fields = [p.label.clone().unwrap_or_default(), window, p.title.clone(), p.fg.as_ref().map(|f| f.args.clone()).unwrap_or_default()];
        pats.iter().any(|pat| !pat.is_empty() && fields.iter().any(|f| f.contains(pat.as_str())))
    }

    fn scratch_of(&self, id: u32, caller: Option<u32>) -> bool {
        self.panes.get(&id).and_then(|p| p.opts.get("@mcp-scratch")).is_some_and(|by| caller.map(|c| c.to_string()).as_deref() == Some(by.as_str()) || by == "-")
    }

    /// (may read, may type) for `caller` (the pane the agent runs in, if any).
    pub fn mcp_access(&self, caller: Option<u32>, id: u32) -> (bool, bool) {
        let Some(p) = self.panes.get(&id) else { return (false, false) };
        let scratch = self.scratch_of(id, caller);
        let write = scratch || p.share.as_deref() == Some("write");
        let read = write || scratch || Some(id) == caller || p.share.is_some() || self.mcp_matches(id);
        (read, write)
    }

    pub fn mcp_cmd(&mut self, rest: &[String], v: &Value) -> (i32, String) {
        let caller = v["caller"].as_str().and_then(crate::server::pane_ref).filter(|id| self.panes.contains_key(id));
        let pane = v["pane"].as_str().and_then(crate::server::pane_ref);
        let not_shared = |id: u32| {
            format!(
                "%{id} isn't shared with agents. Ask the user to run `keeptty share -t %{id}` (or press {} then S in that pane).",
                crate::config::prefix_name()
            )
        };
        match rest.first().map(String::as_str) {
            Some("list") => {
                let mut ids: Vec<u32> = self.panes.keys().copied().collect();
                ids.sort();
                let mut out = Vec::new();
                for id in ids {
                    let p = &self.panes[&id];
                    let (r, w) = self.mcp_access(caller, id);
                    let place = self
                        .find_pane(id)
                        .map(|(si, wi)| {
                            let s = &self.sessions[si];
                            format!("{}:{}", s.name, self.window_name(&s.windows[wi]))
                        })
                        .unwrap_or_default();
                    let what = p.label.clone().or_else(|| p.fg.as_ref().map(|f| f.args.clone())).unwrap_or_else(|| "shell".into());
                    let agent = p.agent.as_ref().map(|a| format!(" · {} {}", a.kind, a.state.map(|s| format!("{s:?}").to_lowercase()).unwrap_or_default())).unwrap_or_default();
                    let access = match (Some(id) == caller, r, w) {
                        (true, _, _) => "you",
                        (_, true, true) => "read+write",
                        (_, true, false) => "read",
                        _ => "not shared",
                    };
                    out.push(format!("%{id} · {place} · {what} · {}{agent} · {access}", crate::server::tilde(&p.cwd)));
                }
                (0, out.join("\n"))
            }
            Some("read") => {
                let Some(id) = pane.filter(|id| self.panes.contains_key(id)) else { return (1, "no such pane".into()) };
                if !self.mcp_access(caller, id).0 {
                    return (1, not_shared(id));
                }
                let n = v["lines"].as_u64().unwrap_or(120) as usize;
                (0, self.panes[&id].capture(n).trim_end().to_string())
            }
            Some("send") => {
                let Some(id) = pane.filter(|id| self.panes.contains_key(id)) else { return (1, "no such pane".into()) };
                if Some(id) == caller {
                    return (1, "that's your own pane".into());
                }
                if !self.mcp_access(caller, id).1 {
                    return (1, format!("%{id} isn't shared for typing. Ask the user to run `keeptty share -t %{id} --write`."));
                }
                let mut bytes = v["text"].as_str().unwrap_or("").as_bytes().to_vec();
                if v["enter"].as_bool().unwrap_or(true) {
                    bytes.push(b'\r');
                }
                self.panes[&id].write(&bytes);
                (0, format!("typed into %{id}"))
            }
            Some("run") => {
                if !crate::config::get().mcp.run {
                    return (1, "running commands through keeptty is off ([mcp] run = false in config.toml)".into());
                }
                let cmd = v["command"].as_str().unwrap_or("").to_string();
                let cwd = v["cwd"].as_str().map(String::from).unwrap_or_else(|| caller.map(|c| self.pane_cwd(c)).unwrap_or_else(crate::shell::home));
                // The caller's session, else the most recently used one.
                let si = caller.and_then(|c| self.find_pane(c)).map(|x| x.0).or_else(|| (0..self.sessions.len()).max_by_key(|&i| self.sessions[i].last_used));
                let Some(si) = si else { return (1, "no keeptty session to run in".into()) };
                let keep_active = self.sessions[si].active;
                let existing = self.sessions[si].windows.iter().position(|w| w.name.as_deref() == Some("mcp"));
                let typed = format!("{cmd}; {MARK}=$?; printf '\\n[keeptty: exit %s]\\n' \"${MARK}\"");
                let r = match existing {
                    Some(wi) => {
                        let last = *self.sessions[si].windows[wi].layout.leaves().last().unwrap();
                        let r = self.split(last, crate::layout::Dir::V, Some(cwd), Some(typed));
                        if let Ok(id) = r {
                            let s = &mut self.sessions[si];
                            let ids = s.windows[wi].layout.leaves();
                            let area = crate::layout::Rect { x: 0, y: 0, w: s.cols, h: s.rows };
                            if let Some(n) = crate::layout::Node::preset("tiled", &ids, area, None) {
                                s.windows[wi].layout = n;
                            }
                            s.windows[wi].active = id;
                        }
                        r
                    }
                    None => {
                        let r = self.new_window(si, &cwd, Some(typed));
                        if r.is_ok() {
                            if let Some(w) = self.sessions[si].windows.last_mut() {
                                w.name = Some("mcp".into());
                            }
                        }
                        r
                    }
                };
                // Never take the user's screen away from what they were looking at.
                self.sessions[si].active = keep_active;
                self.relayout(si);
                match r {
                    Ok(id) => {
                        if let Some(p) = self.panes.get_mut(&id) {
                            p.opts.insert("@mcp-scratch".into(), caller.map(|c| c.to_string()).unwrap_or_else(|| "-".into()));
                            let short: String = cmd.chars().take(40).collect();
                            p.label = Some(format!("mcp: {short}"));
                        }
                        self.dirty_render = true;
                        self.dirty_state = true;
                        eprintln!("[{}] mcp: %{} ran a command in scratch pane %{id}", crate::persist::now_ms(), caller.map(|c| c.to_string()).unwrap_or_else(|| "?".into()));
                        (0, format!("%{id}"))
                    }
                    Err(e) => (1, format!("couldn't open a scratch pane: {e}")),
                }
            }
            _ => (1, "usage: mcp list|read|send|run".into()),
        }
    }

    /// `keeptty share [-t %3] [--write]` / `keeptty unshare [-t %3]`.
    pub fn share_cmd(&mut self, on: bool, rest: &[String], v: &Value) -> (i32, String) {
        let Some(id) = self.target_pane(rest, v) else { return (1, "no such pane".into()) };
        let write = rest.iter().any(|a| a == "--write" || a == "-w");
        let p = self.panes.get_mut(&id).unwrap();
        p.share = on.then(|| if write { "write".to_string() } else { "read".to_string() });
        self.dirty_state = true;
        self.dirty_render = true;
        let msg = match (on, write) {
            (true, false) => format!("%{id} shared with agents (read). keeptty unshare -t %{id} stops it"),
            (true, true) => format!("%{id} shared with agents (read and type). keeptty unshare -t %{id} stops it"),
            _ => format!("%{id} no longer shared with agents"),
        };
        eprintln!("[{}] {msg}", crate::persist::now_ms());
        (0, msg)
    }

    /// `prefix S`: share the active pane (read), or stop sharing it.
    pub fn toggle_share(&mut self, cid: u32, id: u32) {
        let on = self.panes.get(&id).is_some_and(|p| p.share.is_none());
        let (_, msg) = self.share_cmd(on, &["-t".into(), format!("%{id}")], &Value::Null);
        if let Some(c) = self.clients.get_mut(&cid) {
            c.flash(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn finished_output() {
        let screen = "$ echo hi; __keeptty_rc=$?; printf '\\n[keeptty: exit %s]\\n' \"$__keeptty_rc\"\nhi\n\n[keeptty: exit 0]\n$ ";
        let (body, code) = super::finished(screen).unwrap();
        assert_eq!(code, 0);
        assert_eq!(body, "hi");
        assert!(super::finished("$ sleep 5; __keeptty_rc=$?; printf ...\n").is_none());
    }
}
