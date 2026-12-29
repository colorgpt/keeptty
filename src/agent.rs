//! Coding agents in panes: which one is running, what state it's in, which conversation it
//! holds, and the exact command that brings it back after a crash or reboot.
//!
//! A conversation id comes from four sources, best first:
//! 1. Claude's own hooks (`SessionStart`), which also follow `/clear`;
//! 2. the `--session-id` / `--resume` flag on the command line (keeptty's wrapper adds one);
//! 3. an OSC 7577 resume report (Codex sends these);
//! 4. a guess: the newest transcript in `~/.claude/projects/<folder>/` since the agent started.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::persist::SavedFg;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Working,
    Blocked,
    Done,
    Idle,
    Error,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Blocked => "needs you",
            State::Done => "done",
            State::Idle => "idle",
            State::Error => "error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub kind: String,
    pub pid: u32,
    pub args: String,
    pub cwd: String,
    pub session_id: Option<String>,
    pub id_source: String,
    pub state: Option<State>,
    /// True once the agent reported its state itself (hooks or OSC 7501); from then on
    /// keeptty stops guessing from output activity.
    pub explicit: bool,
    pub since: Instant,
    pub msg: Option<String>,
    pub seen: bool,
    pub first_seen: SystemTime,
    pub children: Vec<String>,
}

impl Agent {
    pub fn new(kind: &str, pid: u32, args: &str, cwd: &str) -> Agent {
        let mut a = Agent {
            kind: kind.into(),
            pid,
            args: args.into(),
            cwd: cwd.into(),
            session_id: None,
            id_source: String::new(),
            state: None,
            explicit: false,
            since: Instant::now(),
            msg: None,
            seen: true,
            first_seen: SystemTime::now(),
            children: vec![],
        };
        if let Some(id) = flag_session_id(args) {
            a.session_id = Some(id);
            a.id_source = "command line".into();
        }
        a
    }

    pub fn set_state(&mut self, s: Option<State>, msg: Option<String>) {
        if self.state != s {
            self.since = Instant::now();
            self.seen = !matches!(s, Some(State::Blocked) | Some(State::Done) | Some(State::Error));
        }
        self.state = s;
        self.msg = msg;
    }

    /// Waiting for the human: blocked (a question or permission) or finished its turn.
    pub fn waiting(&self) -> bool {
        matches!(self.state, Some(State::Blocked)) || (matches!(self.state, Some(State::Done) | Some(State::Error)) && !self.seen)
    }
}

fn base(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// Which agent (if any) a command line is.
pub fn detect(args: &str) -> Option<&'static str> {
    let toks: Vec<&str> = args.split_whitespace().collect();
    let mut i = 0;
    if let Some(t) = toks.first() {
        if matches!(base(t), "node" | "bun" | "deno") {
            i = 1;
        }
    }
    let prog = toks.get(i)?;
    match base(prog) {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "gemini" => Some("gemini"),
        "aider" => Some("aider"),
        "opencode" => Some("opencode"),
        "amp" => Some("amp"),
        "goose" => Some("goose"),
        "cursor-agent" => Some("cursor-agent"),
        _ if prog.contains("claude-code") => Some("claude"),
        _ if prog.contains("@openai/codex") => Some("codex"),
        _ => None,
    }
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// `--session-id <uuid>` or `--resume <uuid>` on a command line.
pub fn flag_session_id(args: &str) -> Option<String> {
    let toks: Vec<&str> = args.split_whitespace().collect();
    for (i, t) in toks.iter().enumerate() {
        for f in ["--session-id", "--resume", "-r"] {
            if *t == f {
                if let Some(v) = toks.get(i + 1).filter(|v| is_uuid(v)) {
                    return Some(v.to_string());
                }
            } else if let Some(v) = t.strip_prefix(&format!("{f}=")) {
                if is_uuid(v) {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

const CLAUDE_FLAGS: [&str; 8] =
    ["--model", "--permission-mode", "--add-dir", "--agent", "--fallback-model", "--effort", "--mcp-config", "--setting-sources"];
const CLAUDE_SWITCHES: [&str; 5] = ["--dangerously-skip-permissions", "--verbose", "--ide", "--chrome", "--strict-mcp-config"];
/// Lists of tools it may or may not use. A resumed agent must not be allowed more than before.
const CLAUDE_TOOLS: [&str; 5] = ["--allowedTools", "--allowed-tools", "--disallowedTools", "--disallowed-tools", "--tools"];

/// A list of tools at the start of `toks`, and how many words it takes. The words were split at
/// spaces, also inside `Bash(git push:*)`; Claude takes the whole list as one argument too.
fn tool_list(toks: &[&str]) -> (String, usize) {
    let mut list = String::new();
    let mut n = 0;
    while let Some(t) = toks.get(n) {
        let inside = list.matches('(').count() > list.matches(')').count();
        if t.starts_with('-') && !inside {
            break;
        }
        list += if n == 0 { "" } else { " " };
        list += t;
        n += 1;
    }
    (list, n)
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Was this a Claude nobody had written to yet? It saves its conversation with the first
/// message, not when it starts, and quits if told to resume one without any.
/// A real conversation must never be taken for an empty one, so every doubt is a no.
pub fn claude_unused(fg: &SavedFg) -> bool {
    let mut roots = vec![crate::transcripts::claude_root()];
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        roots.push(PathBuf::from(d).join("projects"));
    }
    unused_in(fg, &roots)
}

fn unused_in(fg: &SavedFg, roots: &[PathBuf]) -> bool {
    let Some(id) = fg.session_id.as_deref().filter(|_| fg.agent.as_deref() == Some("claude")) else { return false };
    // Its hooks say where the file is. Only that is right if the pane's shell sets
    // CLAUDE_CONFIG_DIR, so without it "not found" proves nothing, except for a new
    // conversation whose Claude hasn't got as far as its first hook.
    let known = fg.transcript.is_some() || (!fg.explicit && fg.args.contains(&format!("--session-id {id}")));
    known && !saved_in(id, fg.transcript.as_deref(), roots)
}

/// Is there a file of conversation `id` with a message in it?
fn saved_in(id: &str, transcript: Option<&Path>, roots: &[PathBuf]) -> bool {
    let missing = |e: std::io::Error| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
    let has_message = |f: &Path| match std::fs::File::open(f) {
        Ok(f) => BufReader::new(f).split(b'\n').any(|l| {
            l.map_or(true, |l| {
                let l = String::from_utf8_lossy(&l);
                l.contains("\"user\"") || l.contains("\"assistant\"")
            })
        }),
        Err(e) => !missing(e),
    };
    let name = format!("{id}.jsonl");
    transcript.is_some_and(has_message)
        || roots.iter().any(|r| match std::fs::read_dir(r) {
            Ok(rd) => rd.flatten().any(|d| has_message(&d.path().join(&name))),
            Err(e) => !missing(e),
        })
}

/// The command that brings an agent back, keeping its important flags. A first prompt
/// given on the command line is never re-sent. `fresh`: its conversation has no message
/// yet, so there is nothing to resume and it starts as a new one.
pub fn resume_command(kind: &str, args: &str, session_id: Option<&str>, fresh: bool) -> Option<String> {
    match kind {
        "claude" => {
            let toks: Vec<&str> = args.split_whitespace().collect();
            let start = toks.iter().position(|t| base(t) == "claude" || t.contains("claude-code")).map_or(1, |i| i + 1);
            let mut kept = String::new();
            let mut i = start;
            while i < toks.len() {
                let t = toks[i];
                if CLAUDE_SWITCHES.contains(&t) {
                    kept += &format!(" {t}");
                } else if CLAUDE_TOOLS.contains(&t) {
                    let (list, n) = tool_list(&toks[i + 1..]);
                    kept += &format!(" {t} {}", if n == 0 { "''".into() } else { shell_quote(&list) });
                    i += n;
                } else if CLAUDE_FLAGS.contains(&t) && i + 1 < toks.len() {
                    kept += &format!(" {t} {}", shell_quote(toks[i + 1]));
                    i += 1;
                } else if let Some((f, v)) = t.split_once('=').filter(|(f, _)| CLAUDE_TOOLS.contains(f)) {
                    // Only this word belongs to it, and more while a bracket is open.
                    let mut list = v.to_string();
                    while list.matches('(').count() > list.matches(')').count() && i + 1 < toks.len() {
                        i += 1;
                        list += " ";
                        list += toks[i];
                    }
                    kept += &format!(" {f}={}", shell_quote(&list));
                } else if let Some((f, _)) = t.split_once('=') {
                    if CLAUDE_FLAGS.contains(&f) {
                        kept += &format!(" {}", shell_quote(t));
                    }
                }
                i += 1;
            }
            Some(match session_id {
                _ if fresh => format!("claude{kept}"),
                Some(id) => format!("claude --resume {id}{kept}"),
                None => format!("claude --continue{kept}"),
            })
        }
        "codex" => Some("codex resume --last".into()),
        _ => None,
    }
}

pub fn resume_from_argv(argv: &[String]) -> String {
    argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

/// Guess Claude's conversation from its transcript files: the newest one in the
/// agent's project folder that changed since the agent started.
pub fn claude_session_from_files(cwd: &str, since: SystemTime, taken: &HashSet<String>) -> Option<String> {
    let base = PathBuf::from(crate::shell::home()).join(".claude/projects");
    let slugs: HashSet<String> = [
        cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>(),
        cwd.replace(['/', '.'], "-"),
    ]
    .into();
    let cutoff = since.checked_sub(std::time::Duration::from_secs(5)).unwrap_or(UNIX_EPOCH);
    let mut best: Option<(SystemTime, String)> = None;
    for slug in slugs {
        let Ok(rd) = std::fs::read_dir(base.join(slug)) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(id) = name.strip_suffix(".jsonl") else { continue };
            if !is_uuid(id) || taken.contains(id) {
                continue;
            }
            let Ok(m) = e.metadata().and_then(|m| m.modified()) else { continue };
            if m >= cutoff && best.as_ref().is_none_or(|b| m > b.0) {
                best = Some((m, id.to_string()));
            }
        }
    }
    best.map(|b| b.1)
}

/// An OSC 7501 status report, parsed. `None` for malformed or unknown states.
pub fn parse_7501(body: &str) -> Option<(Option<State>, Option<String>)> {
    let mut state = None;
    let mut msg = None;
    let mut kind = None;
    for pair in body.split(':') {
        let Some((k, v)) = pair.split_once('=') else { continue };
        match k.trim() {
            "state" => state = Some(v.trim().to_string()),
            "msg" => msg = b64(v.trim()),
            "kind" => kind = Some(v.trim().to_string()),
            _ => {}
        }
    }
    let st = match state?.as_str() {
        "working" => Some(State::Working),
        "blocked" => Some(State::Blocked),
        "done" => Some(State::Done),
        "idle" => Some(State::Idle),
        "error" => Some(State::Error),
        "clear" => None,
        _ => return None,
    };
    if msg.is_none() {
        msg = kind.map(|k| match k.as_str() {
            "permission" => "wants permission".to_string(),
            "question" => "has a question".to_string(),
            "auth" => "needs you to sign in".to_string(),
            _ => k,
        });
    }
    Some((st, msg))
}

fn b64(s: &str) -> Option<String> {
    let e = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let bytes = e.decode(s).ok()?;
    let t = String::from_utf8(bytes).ok()?;
    if t.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(t)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Resume {
    pub pid: u32,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

/// Checks an OSC 7577 report against this pane's token (SHA-256 of `body:token`), then
/// parses it. Returns `Some(None)` for a valid "clear" report.
pub fn parse_7577(body: &str, token: &str, last_time: u64) -> Option<(u64, Option<Resume>)> {
    let idx = body.rfind(":mac=")?;
    let (b, mac) = (&body[..idx], &body[idx + 5..]);
    let digest = Sha256::digest(format!("{b}:{token}").as_bytes());
    let hex: String = digest.iter().map(|x| format!("{x:02x}")).collect();
    if hex != mac.trim() {
        return None;
    }
    let (mut pid, mut time, mut argv, mut cwd, mut clear) = (0u32, 0u64, None, None, false);
    for pair in b.split(':') {
        let Some((k, v)) = pair.split_once('=') else { continue };
        match k {
            "pid" => pid = v.parse().ok()?,
            "time" => time = v.parse().ok()?,
            "argv" => argv = Some(v.split(',').map(|e| if e.is_empty() { Some(String::new()) } else { b64(e) }).collect::<Option<Vec<_>>>()?),
            "cwd" => cwd = b64(v),
            "clear" => clear = v == "1",
            _ => {}
        }
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    if pid == 0 || time.abs_diff(now) > 60 || time <= last_time {
        return None;
    }
    if clear {
        return Some((time, None));
    }
    let argv = argv.filter(|a| !a.is_empty() && !a[0].is_empty() && !a[0].starts_with('-'))?;
    Some((time, Some(Resume { pid, argv, cwd })))
}

/// Turns a background process under an agent into a short label, e.g. `npm test`.
/// Claude Code wraps tool commands as `zsh -c ... eval '<cmd>' ...`; this digs the
/// command out.
pub fn label_child(args: &str) -> Option<String> {
    let s = if let Some(i) = args.find("eval '") {
        let rest = &args[i + 6..];
        rest.split('\'').next().unwrap_or(rest).to_string()
    } else {
        let b = args.split_whitespace().next().map(base).unwrap_or("");
        // Skip helpers that agents always run (MCP servers, the agent's own workers).
        if matches!(b, "zsh" | "bash" | "sh" | "caffeinate") || args.contains("mcp") || args.contains("claude") {
            return None;
        }
        args.to_string()
    };
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    Some(if s.chars().count() > 48 { format!("{}…", s.chars().take(47).collect::<String>()) } else { s.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_agents() {
        assert_eq!(detect("/Users/a/.local/bin/claude --model opus"), Some("claude"));
        assert_eq!(detect("node /tmp/fake/bin/claude"), Some("claude"));
        assert_eq!(detect("codex resume --last"), Some("codex"));
        assert_eq!(detect("vim notes.md"), None);
    }

    #[test]
    fn resume_keeps_flags_and_drops_prompts() {
        let a = "/x/claude --settings /h.json --session-id 0b6a5c8e-1b2c-4d3e-8f90-123456789abc --model opus fix the bug";
        assert_eq!(flag_session_id(a).as_deref(), Some("0b6a5c8e-1b2c-4d3e-8f90-123456789abc"));
        assert_eq!(
            resume_command("claude", a, flag_session_id(a).as_deref(), false).unwrap(),
            "claude --resume 0b6a5c8e-1b2c-4d3e-8f90-123456789abc --model opus"
        );
        assert_eq!(resume_command("claude", a, flag_session_id(a).as_deref(), true).unwrap(), "claude --model opus");
    }

    #[test]
    fn only_a_conversation_with_a_message_can_be_resumed() {
        let id = "0b6a5c8e-1b2c-4d3e-8f90-123456789abc";
        let t = std::env::temp_dir().join(format!("keeptty-saved-{}", std::process::id()));
        let (root, moved) = (t.join("projects"), t.join("moved"));
        let file = root.join("-x-proj").join(format!("{id}.jsonl"));
        let elsewhere = moved.join(format!("{id}.jsonl"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&moved).unwrap();
        std::fs::write(root.join("a file, not a folder"), "").unwrap();
        let roots = [root.clone(), t.join("no such folder")];
        let saved = |hook: Option<&Path>| saved_in(id, hook, &roots);

        assert!(!saved(None), "no file");
        assert!(!saved(Some(&elsewhere)), "the hook named a file that was never written");
        std::fs::write(&file, "").unwrap();
        assert!(!saved(None), "an empty file");
        std::fs::write(&file, "{\"type\":\"permission-mode\",\"permissionMode\":\"default\"}\n").unwrap();
        assert!(!saved(None), "settings, but no message");
        std::fs::write(&elsewhere, "{\"type\":\"mode\"}\n{\"type\":\"user\",\"message\":{}}\n").unwrap();
        assert!(saved(Some(&elsewhere)), "the file is where the hook said");
        std::fs::write(&file, b"{\"type\":\"mode\"}\n\xff\xfe\n{\"type\": \"assistant\"}").unwrap();
        assert!(saved(None), "found without the hook, and after bytes that aren't text");
        assert!(saved(Some(&t.join("gone.jsonl"))), "the hook's file is gone, but it's in Claude's folder");
        // A folder where the file should be can't be read: in doubt, resume.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(saved(None), "something is there that can't be read");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn in_doubt_a_conversation_is_resumed() {
        let id = "0b6a5c8e-1b2c-4d3e-8f90-123456789abc";
        let nowhere = [PathBuf::from("/no such folder")];
        let fg = SavedFg {
            args: format!("claude --settings /h.json --session-id {id} --model opus"),
            agent: Some("claude".into()),
            session_id: Some(id.into()),
            explicit: true,
            transcript: Some(format!("/no such folder/{id}.jsonl").into()),
            ..Default::default()
        };
        assert!(unused_in(&fg, &nowhere), "its hooks said where the file would be, and it isn't");
        assert!(!unused_in(&SavedFg { transcript: None, ..fg.clone() }, &nowhere), "hooks, but no path: it may be saved anywhere");
        let early = SavedFg { transcript: None, explicit: false, ..fg.clone() };
        assert!(unused_in(&early, &nowhere), "a new one, still at Claude's first question");
        assert!(!unused_in(&SavedFg { args: format!("claude --resume {id}"), ..early.clone() }, &nowhere), "an old one, still at Claude's first question");
        assert!(!unused_in(&SavedFg { session_id: None, ..early }, &nowhere));
        assert!(!unused_in(&SavedFg { agent: Some("codex".into()), ..fg }, &nowhere));
        // Saved by keeptty 0.3.2 or older: it didn't write down the path.
        let old = format!(r#"{{"name":"claude","args":"claude --session-id {id}","agent":"claude","session_id":"{id}","id_source":"command line","children":[],"state":"idle"}}"#);
        assert!(!unused_in(&serde_json::from_str(&old).unwrap(), &nowhere));
    }

    #[test]
    fn a_resumed_agent_may_do_no_more_than_before() {
        // As `ps` prints it: the quotes around the lists are gone.
        let r = |a: &str| resume_command("claude", a, None, false).unwrap();
        assert_eq!(
            r("claude --strict-mcp-config --setting-sources project,local --dangerously-skip-permissions --disallowedTools Bash(rm -rf:*) Bash(git push:*),Write --model opus"),
            "claude --continue --strict-mcp-config --setting-sources project,local --dangerously-skip-permissions --disallowedTools 'Bash(rm -rf:*) Bash(git push:*),Write' --model opus"
        );
        assert_eq!(r("claude --allowedTools=Bash(npm run x:*) fix it"), "claude --continue --allowedTools='Bash(npm run x:*)'");
        assert_eq!(r("claude --disallowedTools=Bash fix it"), "claude --continue --disallowedTools=Bash");
        assert_eq!(r("claude --tools  --model haiku"), "claude --continue --tools '' --model haiku");
        assert_eq!(r("claude --tools it's"), "claude --continue --tools 'it'\\''s'");
    }

    #[test]
    fn osc_7577_mac_matches_the_spec_example() {
        // Check value from the spec: token dummy-token-replace-me, body pid=74877:time=1795543200:clear=1.
        let digest = Sha256::digest(b"pid=74877:time=1795543200:clear=1:dummy-token-replace-me");
        let hex: String = digest.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(hex, "c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93");
    }

    #[test]
    fn osc_7501() {
        let (s, m) = parse_7501("state=blocked:kind=permission:msg=QnVpbGRpbmc").unwrap();
        assert_eq!(s, Some(State::Blocked));
        assert_eq!(m.as_deref(), Some("Building"));
        assert!(parse_7501("state=dancing").is_none());
    }

    #[test]
    fn labels_claude_tool_commands() {
        let a = "/bin/zsh -c source /x/snap.sh && eval 'npm run dev' < /dev/null && pwd -P";
        assert_eq!(label_child(a).as_deref(), Some("npm run dev"));
    }
}
