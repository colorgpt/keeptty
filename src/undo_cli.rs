//! `keeptty undo` and `keeptty redo`: the same as `Ctrl-b u`, from any shell (and without a
//! running daemon). See `undo.rs` for what is copied and the rules for putting it back.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::history::fmt_ago;
use crate::persist::now_ms;
use crate::undo::{self, FileView, Pick, Status, Store, TurnView, BETWEEN};
use crate::undo_hook;
use crate::undo_ui::{about, report_line, who};

/// Set to the conversation's id when this answers `/keeptty:undo` in Claude Code: there is
/// nobody to ask, and "the newest turn" is this conversation's.
pub const CHAT: &str = "KEEPTTY_UNDO_CHAT";

const CHAT_HELP: &str = "/keeptty:undo                put back what the last turn changed, whatever changed it
/keeptty:undo list           what each turn changed
/keeptty:undo show 12        step 12, line by line
/keeptty:undo 12 [files...]  put back step 12, or only these files or folders of it
/keeptty:undo --since 12     step 12 and everything after it
/keeptty:undo --all          also files that changed again later, and other agents' files
/keeptty:undo save [name]    a point of your own to come back to
/keeptty:redo                take back the last undo

It covers files in the project folder: not databases, commits, pushes, or anything outside it.
node_modules, build folders and very big files aren't copied; undo leaves those alone.
";

const HELP: &str = "keeptty undo: put back what an agent's turn changed, whatever changed it (edits, rm, mv, scripts)

  keeptty undo                 the newest turn: shows its files, then asks
  keeptty undo 12 [files...]   step 12, or only these files or folders of it
  keeptty undo --since 12      step 12 and everything after it
  keeptty redo                 take back the last undo
  keeptty undo list [-n 20] [--json]    this project's steps
  keeptty undo show [12] [files...]     what a step changed, line by line
  keeptty undo save [name]     a point of your own to come back to
  keeptty undo status          every project with saved copies, and their size
  keeptty undo forget          delete this project's saved copies
  keeptty undo on | off        undo for Claude Code in any terminal, without keeptty around it:
                               /keeptty:undo in Claude

  -y      don't ask
  --all   also files that changed again later, and other agents' files
  -C dir  another project

In keeptty: Ctrl-b u.

A step called \"in between\" is what changed while no agent was in a turn: your own edits, or a
command an agent left running. Undo only touches it when you name it.

What it can't do: databases on a server, git commits and pushes, sent mail, anything outside
the project folder. node_modules, build folders and very big files aren't copied; undo leaves
those alone and tells you. Copies are encrypted and kept 7 days (undo.days in your settings).
";

fn paint(s: &str, code: &str) -> String {
    if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

struct Args {
    words: Vec<String>,
    since: Option<u64>,
    yes: bool,
    all: bool,
    json: bool,
    limit: usize,
    dir: PathBuf,
}

fn number(s: &str) -> Result<u64> {
    s.trim_start_matches('#').parse().map_err(|_| anyhow!("{s:?} isn't a step number (see: keeptty undo list)"))
}

fn parse(args: &[String]) -> Result<Args> {
    let mut a = Args { words: vec![], since: None, yes: false, all: false, json: false, limit: 20, dir: std::env::current_dir().unwrap_or_default() };
    let mut it = args.iter();
    let mut rest = false;
    while let Some(x) = it.next() {
        let mut val = || it.next().ok_or_else(|| anyhow!("{x} needs a value"));
        match x.as_str() {
            _ if rest => a.words.push(x.clone()),
            "--" => rest = true,
            "-y" | "--yes" => a.yes = true,
            "--all" => a.all = true,
            "--json" => a.json = true,
            "--since" => a.since = Some(number(val()?)?),
            "-n" => a.limit = number(val()?)? as usize,
            "-C" => {
                let d = PathBuf::from(val()?);
                a.dir = if d.is_absolute() { d } else { a.dir.join(d) };
            }
            f if f.starts_with('-') && f.len() > 1 => bail!("unknown option {f} (keeptty undo help)"),
            _ => a.words.push(x.clone()),
        }
    }
    Ok(a)
}

/// The project around a folder. One that was deleted is found by its saved copies.
fn project(home: &Path, dir: &Path) -> Result<PathBuf> {
    if !dir.exists() {
        if let Some(d) = dir.ancestors().find(|d| undo::exists(home, d)) {
            return Ok(d.to_path_buf());
        }
    }
    undo::root_of(dir).map_err(|e| anyhow!(e))
}

/// File arguments, as paths inside the project.
fn paths(root: &Path, words: &[String]) -> Result<Option<HashSet<Vec<u8>>>> {
    if words.is_empty() {
        return Ok(None);
    }
    let cwd = std::env::current_dir().and_then(std::fs::canonicalize).unwrap_or_else(|_| root.to_path_buf());
    let mut out = HashSet::new();
    for w in words {
        let mut p = if Path::new(w).is_absolute() { PathBuf::new() } else { cwd.clone() };
        for c in Path::new(w).components() {
            match c {
                Component::ParentDir => {
                    p.pop();
                }
                Component::CurDir => {}
                c => p.push(c),
            }
        }
        let inside = p.strip_prefix(root).ok().filter(|r| !r.as_os_str().is_empty());
        // Run from outside the project (-C): relative to it.
        let rel = match inside {
            Some(r) => r.to_path_buf(),
            None if !Path::new(w).is_absolute() && !cwd.starts_with(root) => PathBuf::from(w),
            None => bail!("{w} isn't inside {}", crate::server::tilde(&root.to_string_lossy())),
        };
        out.insert(rel.as_os_str().as_bytes().to_vec());
    }
    Ok(Some(out))
}

fn picked(f: &FileView, only: &Option<HashSet<Vec<u8>>>, all: bool) -> bool {
    let named = only.as_ref().map(|o| o.iter().any(|p| f.raw == *p || Path::new(OsStr::from_bytes(&f.raw)).starts_with(OsStr::from_bytes(p))));
    match (named, f.status) {
        (Some(false), _) => false,
        (_, Status::Ready) => f.pick || all || named == Some(true),
        (_, Status::Later) => all,
        _ => false,
    }
}

fn print_file(f: &FileView, mark: &str) {
    let word = match f.change {
        'A' => paint("added  ", "32"),
        'D' => paint("deleted", "31"),
        'P' => paint("mode   ", "33"),
        _ => paint("changed", "33"),
    };
    let lines = f.lines.map(|(a, d)| format!("  +{a} -{d}")).unwrap_or_default();
    let note = if f.note.is_empty() { String::new() } else { format!("  ({})", f.note) };
    println!("  {mark}{word} {}{}", f.path, paint(&format!("{lines}{note}"), "90"));
}

/// What changed between turns after step `n`, and is still there: undo leaves it out. Worth a
/// word when an agent left a command running; otherwise it's just your own work (`any`).
fn beside(turns: &[TurnView], n: u64, any: bool) -> Option<String> {
    let t = turns.iter().find(|t| t.n > n && t.kind == BETWEEN && (any || !t.prompt.is_empty()) && t.files.iter().any(|f| f.status == Status::Ready))?;
    let why = t.notes.first().map(|n| format!(" ({n})")).unwrap_or_default();
    Some(format!("step {} changed {} in between turns{why}. To put that back: keeptty undo {}", t.n, t.summary(), t.n))
}

fn headline(t: &TurnView, now: u64) -> String {
    let mut s = format!("#{:<4} {:>9}  {:<12}  {}", t.n, fmt_ago(t.start, now).trim_end_matches(" ago"), who(t), t.summary());
    let (a, d) = t.lines();
    if a + d > 0 {
        s.push_str(&format!("  +{a} -{d}"));
    }
    if !t.state().is_empty() {
        s.push_str(&format!("  [{}]", t.state()));
    }
    if t.end.is_none() && t.kind == "turn" {
        s.push_str("  [running]");
    }
    let about = about(t);
    if !about.is_empty() {
        s.push_str(&format!("  {}", about.chars().take(70).collect::<String>()));
    }
    s
}

/// An agent at work in this project right now: in one of keeptty's panes, or a Claude with the
/// add-on (not the one you type this in).
fn working(home: &Path, root: &Path, chat: Option<&str>) -> Option<String> {
    in_pane(root).or_else(|| {
        let turns = Store::open(home, root).ok()?.turns();
        let t = turns.iter().find(|t| undo_hook::is_ours(t) && t.end.is_none() && t.session.as_deref() != chat)?;
        Some(format!("{} {} is working in this folder right now", t.agent, undo::tag(t.pane, t.session.as_deref())))
    })
}

fn in_pane(root: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&crate::client::query(&["json"]).ok()??).ok()?;
    let root = root.to_string_lossy();
    v["panes"].as_object()?.iter().find(|(_, p)| p["agent"]["state"] == "working" && p["undo"]["root"] == *root).map(|(id, p)| {
        format!("{} in %{id} is working in this folder right now", p["agent"]["kind"].as_str().unwrap_or("an agent"))
    })
}

/// Asks on the terminal. Without one, says how to go ahead.
fn ask(q: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        println!("Nothing was changed. Add -y to do it.");
        return Ok(false);
    }
    print!("{q} [y/N] ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    let ok = matches!(s.trim().to_lowercase().as_str(), "y" | "yes");
    if !ok {
        println!("Nothing was changed.");
    }
    Ok(ok)
}

fn print_report(r: &undo::Report, json: bool, redo: bool, told: bool) -> i32 {
    if json {
        println!("{}", serde_json::to_string_pretty(r).unwrap_or_default());
        return !r.failed.is_empty() as i32;
    }
    match r.put_back.len() + r.removed.len() {
        1 if redo => println!("Redone: 1 file is as the turn left it."),
        n if redo && n > 0 => println!("Redone: {n} files are as the turn left them."),
        _ => {
            let s = report_line(r);
            println!("{}{}.", s[..1].to_uppercase(), &s[1..]);
        }
    }
    for (p, why) in &r.left {
        println!("  {} {p}{}", paint("left", "90"), if why.is_empty() { String::new() } else { format!(": {why}") });
    }
    for (p, why) in &r.failed {
        println!("  {} {p}: {why}", paint("failed", "31"));
    }
    if r.n > 0 {
        let agent = if told { "Claude hears about it with your next message." } else { "The agent doesn't know its files changed, so tell it." };
        println!("{}", paint(&format!("{} takes this back. {agent}", if redo { "keeptty undo" } else { "keeptty redo" }), "90"));
    }
    !r.failed.is_empty() as i32
}

pub fn run(args: &[String]) -> Result<i32> {
    let redo = args.first().is_some_and(|a| a == "redo");
    crate::crypt::no_new_item();
    let home = crate::paths::get().home;
    match args.get(1).map(String::as_str).filter(|_| !redo) {
        Some("hook") => return undo_hook::run(&args[2..]),
        Some("on") if args.len() == 2 => return undo_hook::on(&home),
        Some("off") if args.len() == 2 => return undo_hook::off(&home),
        _ => {}
    }
    let chat = std::env::var(CHAT).ok().filter(|s| !s.is_empty());
    let chat = chat.as_deref();
    let mut a = parse(&args[1..])?;
    a.yes |= chat.is_some();
    let now = now_ms();
    let first = a.words.first().map(String::as_str);
    match first {
        Some("help") => {
            print!("{}", if chat.is_some() { CHAT_HELP } else { HELP });
            return Ok(0);
        }
        Some("forget" | "on" | "off") if chat.is_some() => {
            println!("In a terminal: keeptty undo {}", first.unwrap_or(""));
            return Ok(1);
        }
        Some("status") if !redo => {
            let ps = undo::projects(&home);
            if a.json {
                println!("{}", json!(ps.iter().map(|m| json!({ "root": m.root, "bytes": m.size, "files": m.files, "last_ms": m.last_ms })).collect::<Vec<_>>()));
                return Ok(0);
            }
            let cfg = crate::config::get();
            let u = &cfg.undo;
            println!("undo is {}: kept {} days, up to {} for all projects together", if u.keep { "on" } else { "off (undo.keep)" }, u.days, undo::size(u.max_mb << 20));
            match undo_hook::last_used(&home) {
                Some(ms) => println!("in Claude Code outside keeptty: last used {}", fmt_ago(ms, now)),
                None => println!("in Claude Code outside keeptty: keeptty undo on"),
            }
            for m in &ps {
                println!("  {:>9}  {:>7} files  {:>10}  {}", undo::size(m.size), m.files, fmt_ago(m.last_ms, now), crate::server::tilde(&m.root));
            }
            return Ok(0);
        }
        _ => {}
    }
    let root = project(&home, &a.dir)?;
    let place = crate::server::tilde(&root.to_string_lossy());
    if first == Some("save") && !redo {
        let name = a.words[1..].join(" ");
        let n = Store::open(&home, &root)?.save(&name)?;
        println!("Saved {place} as step {n}. To come back to this point: keeptty undo {n}");
        return Ok(0);
    }
    if !undo::exists(&home, &root) {
        match chat {
            Some(_) => println!("Nothing saved for {place} yet. That starts with your next message to Claude."),
            None => println!("Nothing saved for {place} yet. keeptty copies a project when an agent works in it inside keeptty, when Claude Code does in any terminal (keeptty undo on), or with: keeptty undo save"),
        }
        return Ok(1);
    }
    // A Claude outside keeptty that was killed in a turn: nobody else ends that.
    let told = {
        let mut s = Store::open(&home, &root)?;
        s.end_dead(|t| !undo_hook::is_ours(t) || undo_hook::alive(&home, t))?;
        chat.is_some() || s.turns().iter().any(|t| undo_hook::is_ours(t) && undo_hook::alive(&home, t))
    };
    if redo {
        let pick = Pick { paths: None, all: a.all };
        if let Some(w) = working(&home, &root, chat) {
            println!("{w}.");
        }
        return match Store::open(&home, &root)?.redo(&pick)? {
            Some(r) => Ok(print_report(&r, a.json, true, told)),
            None => {
                println!("Nothing to redo in {place}.");
                Ok(1)
            }
        };
    }
    match first {
        Some("forget") => {
            let size = undo::size(Store::open(&home, &root)?.meta.size);
            if !ask(&format!("Delete every saved copy of {place} ({size})? Your files stay; earlier turns can't be undone any more."), a.yes)? {
                return Ok(1);
            }
            Store::open(&home, &root)?.forget()?;
            println!("Deleted.");
            Ok(0)
        }
        Some("list") | Some("ls") => {
            let v = Store::open(&home, &root)?.view(a.limit)?;
            if a.json {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(0);
            }
            println!("{place}");
            for t in &v.turns {
                println!("  {}", headline(t, now));
            }
            if v.turns.is_empty() {
                println!("  no agent has changed files here in the last {} days", crate::config::get().undo.days);
            }
            if v.left_out > 0 {
                println!("{}", paint(&format!("{} files over {} (or unreadable) aren't copied", v.left_out, undo::size(v.limit)), "90"));
            }
            Ok(0)
        }
        Some("show") | Some("diff") => {
            let mut s = Store::open(&home, &root)?;
            let (n, files) = match a.words.get(1).map(|w| number(w)) {
                Some(Ok(n)) => (n, &a.words[2..]),
                _ => {
                    let v = s.view(20)?.turns;
                    match v.iter().find(|t| t.kind != BETWEEN).or(v.first()) {
                        Some(t) => (t.n, &a.words[1..]),
                        None => bail!("no steps in {place} yet"),
                    }
                }
            };
            for (k, l) in s.show(n, paths(&root, files)?.as_ref())? {
                println!("{}", match k {
                    '@' => paint(&format!("\n{l}"), "1;36"),
                    '+' => paint(&format!("+ {l}"), "32"),
                    '-' => paint(&format!("- {l}"), "31"),
                    '~' => paint(&format!("  {l}"), "90"),
                    _ => format!("  {l}"),
                });
            }
            Ok(0)
        }
        _ => {
            let (n, words) = match (a.since, first) {
                (Some(n), _) => (Some(n), &a.words[..]),
                (None, Some(w)) => (Some(number(w)?), &a.words[1..]),
                (None, None) => (None, &a.words[..]),
            };
            let since = a.since.is_some();
            let only = paths(&root, words)?;
            // Look first, without keeping the project locked while you decide.
            let (n, files, notes) = {
                let mut s = Store::open(&home, &root)?;
                let n = match n {
                    Some(n) => n,
                    None => match if let Some(c) = chat { s.newest_in(c)? } else { s.newest()? } {
                        Some(n) => n,
                        None if chat.is_some() => {
                            println!("Nothing to undo in this conversation.");
                            if s.newest()?.is_some() {
                                println!("What else changed in {place}: keeptty undo list");
                            }
                            return Ok(1);
                        }
                        None => {
                            println!("Nothing to undo in {place}.");
                            if let Some(b) = beside(&s.view(usize::MAX)?.turns, 0, true) {
                                println!("But {b}");
                            }
                            return Ok(1);
                        }
                    },
                };
                if since {
                    if !a.json {
                        println!("{place}, everything since step {n}");
                    }
                    let files = s.since(n)?;
                    (n, files, beside(&s.view(usize::MAX)?.turns, n, false).into_iter().collect())
                } else {
                    let v = s.view(usize::MAX)?;
                    let beside = beside(&v.turns, n, false);
                    let Some(mut t) = v.turns.into_iter().find(|t| t.n == n) else { bail!("there is no step {n} (see: keeptty undo list)") };
                    t.notes.extend(beside);
                    if !a.json {
                        if chat.is_none() {
                            println!("{place}");
                        }
                        println!("{}", headline(&t, now));
                    }
                    (n, t.files, t.notes)
                }
            };
            if let Some(o) = &only {
                for p in o {
                    if !files.iter().any(|f| Path::new(OsStr::from_bytes(&f.raw)).starts_with(OsStr::from_bytes(p))) {
                        bail!("step {n} didn't change {}", String::from_utf8_lossy(p));
                    }
                }
            }
            let go: Vec<&FileView> = files.iter().filter(|f| picked(f, &only, a.all)).collect();
            if !a.json {
                for f in go.iter().take(30) {
                    print_file(f, "");
                }
                if go.len() > 30 {
                    println!("  … and {} more", go.len() - 30);
                }
                let left: Vec<&FileView> = files.iter().filter(|f| f.status != Status::Undone && !picked(f, &only, a.all) && !f.note.is_empty()).collect();
                if !left.is_empty() && only.is_none() {
                    println!("Left alone:");
                    for f in left.iter().take(15) {
                        print_file(f, "");
                    }
                    if left.len() > 15 {
                        println!("  … and {} more", left.len() - 15);
                    }
                    if left.iter().any(|f| matches!(f.status, Status::Ready | Status::Later)) {
                        println!("{}", paint("(to include them: name them, or --all)", "90"));
                    }
                }
                for n in &notes {
                    println!("{}", paint(&format!("Note: {n}."), "33"));
                }
                if let Some(w) = working(&home, &root, chat) {
                    println!("{}", paint(&format!("Note: {w}."), "33"));
                }
            }
            if go.is_empty() {
                println!("Nothing to put back.");
                return Ok(1);
            }
            let q = format!("Put {} back as {} before?", if go.len() == 1 { "this file".into() } else { format!("these {} files", go.len()) }, if go.len() == 1 { "it was" } else { "they were" });
            if !ask(&q, a.yes)? {
                return Ok(1);
            }
            let pick = Pick { paths: Some(go.iter().map(|f| f.raw.clone()).collect()), all: true };
            // Without a choice of files, let undo tidy up folders and report what it left.
            let pick = if only.is_none() { Pick { paths: None, all: a.all } } else { pick };
            let r = Store::open(&home, &root)?.undo(n, since, &pick)?;
            Ok(print_report(&r, a.json, false, told))
        }
    }
}
