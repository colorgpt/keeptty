//! keeptty: a better tmux for coding agents.
//!
//! Sessions live in a background daemon, so closing your terminal loses nothing. Every
//! pane's history is journaled to disk, so even a crash or reboot loses at most a second.
//! keeptty knows what each agent is doing and brings each Claude conversation back exactly.

mod agent;
mod binds;
mod choose;
mod client;
mod config;
mod crypt;
mod history;
mod input;
mod keyless;
mod keyless_cli;
mod keyless_srv;
mod layout;
mod mcp;
mod osc;
mod pane;
mod passthrough;
mod paths;
mod persist;
mod procinfo;
mod proto;
mod recall;
mod recall_cli;
mod relay;
mod render;
mod scrub;
mod server;
mod shell;
mod tmux;
mod transcripts;
mod undo;
mod undo_cli;
mod undo_hook;
mod undo_ui;
mod upgrade;
mod up;

const HELP: &str = "keeptty: a better tmux for coding agents

  keeptty                      attach to your last session (starts the server if needed)
  keeptty attach [-t name]     attach to a session (creates it if it doesn't exist)
  keeptty attach -p %3         hand one pane straight to this terminal: its own scrollback,
                            selection and keys (prefix d detaches)
  keeptty new [-s name] [-c dir] [-- command]
  keeptty ls                   sessions, windows and panes, with agent states
  keeptty inbox                agents waiting for you (blocked first, oldest first)
  keeptty split [-t %pane] [-h|-v] [-c dir] [-- command]
  keeptty send -t %pane [-l] keys...     (Enter, C-c, Escape, Up, ... or text)
  keeptty capture -t %pane [-n lines]
  keeptty select -t %pane | kill-pane -t %pane
  keeptty up [-d]              start this project's layout from its keeptty.toml (windows, panes,
                            commands, agents in git worktrees)
  keeptty config [edit|reload] your settings (~/.config/keeptty/config.toml)
  keeptty share -t %pane [--write] | unshare -t %pane
                            let agents read (or type into) a pane through keeptty's MCP
                            server (claude mcp add keeptty -- keeptty mcp; keeptty mcp help)
  keeptty upgrade              after installing a new keeptty: move every session to it without
                            stopping any program (tmux can't)
  keeptty save                 write state to disk now
  keeptty status               server info
  keeptty kill-server [--keep] stop the server (--keep restores everything next start)

History (every pane's past is kept 30 days, searchable):
  keeptty search <text> [-t %pane] [--since 2h] [--panes|--convos]
                            find text in every pane's history and in Claude/Codex conversations
  keeptty history [--clear [-t %pane]]   panes with history, closed ones too
  keeptty history off|on [-t %pane]      stop (or restart) keeping a pane's history
  keeptty replay -t %pane [--at 14:02]   print the screen as it was then
  keeptty export -t %pane [--from T] [--to T] [-o file.cast]   asciinema recording
  keeptty usage                what agents used today (tokens, est. cost) and context per pane

Undo (your files are copied, encrypted, before and after every agent turn; keeptty undo help):
  keeptty undo [12]            put back what an agent's newest turn (or step 12) changed,
                            whatever changed it: edits, rm, mv, scripts. Asks first.
  keeptty redo                 take back the last undo
  keeptty undo list | show 12  what each turn changed
  keeptty undo on              the same for Claude Code in any terminal, without keeptty around
                            it: /keeptty:undo in Claude puts the last turn back

Keyless (agents only ever see stand-in keys; keeptty keyless help):
  keeptty keyless add openai --host api.openai.com   save a real key in the Keychain
  keeptty new --keyless        a session whose agents get stand-ins; the real key is put in
                            only on the way to its own host. Other hosts: allow list.
  keeptty keyless log          every key use and blocked host

Keys: tmux's, after Ctrl-b. The ones you'll use most (Ctrl-b ? lists them all):
  w  list every window, with what its agent is doing     s  sessions     c  new window
  % \"  split     arrows o  move between panes     z  zoom     x  close     [  scroll
  n p l 0-9  next, previous, last, numbered window     , $  rename     :  type a command
  d  detach     Ctrl-z  back to the shell (fg returns)

keeptty's own:
  Space  go to the agent that has waited longest     y  copy Claude's last answer
  u  undo: see what each agent turn changed, and put it back
  t  time travel: scrub back through this pane     /  search all history
  r  run the restored command again     S  share this pane with agents (MCP)
  (tmux_keys = true in your settings gives Space / t r - tmux's meaning; then use g F T R)

Mouse: wheel scrolls history, click focuses a pane, drag a border to resize,
drag over text to copy it (soft-wrapped lines are joined). Hold Shift to give the
mouse to the terminal instead.

Files live in ~/Library/Application Support/keeptty on macOS, ~/.local/state/keeptty on
Linux, or $KEEPTTY_HOME.
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Started as `tmux` (keeptty's bin/tmux link): speak tmux.
    let argv0 = std::env::args().next().unwrap_or_default();
    if std::path::Path::new(&argv0).file_name().is_some_and(|n| n == "tmux") {
        match tmux::shim(&args) {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                eprintln!("tmux: {e:#}");
                std::process::exit(1);
            }
        }
    }
    let first = args.first().map(String::as_str);
    let result = match first {
        None => client::attach(&[]),
        Some("attach") | Some("a") | Some("attach-session") => client::attach(&args[1..]),
        Some("__daemon") => server::run(),
        Some("hook") => client::hook(&args[1..]),
        Some("help") | Some("-h") | Some("--help") => {
            print!("{HELP}");
            Ok(0)
        }
        Some("-V") | Some("--version") | Some("version") => {
            println!("keeptty {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some("search") | Some("grep") | Some("history") | Some("replay") | Some("export") | Some("usage") => recall_cli::run(&args),
        Some("undo") | Some("redo") => undo_cli::run(&args),
        Some("keyless") => keyless_cli::run(&args),
        Some("config") => config::cli(&args),
        Some("__decrypt") => crypt::cli(&args),
        Some("up") => up::run(&args[1..]),
        Some("mcp") => mcp::cli(&args),
        Some("upgrade") => upgrade::cli(&args[1..]),
        Some("__handoff-version") => {
            println!("{}", upgrade::HANDOFF_VERSION);
            Ok(0)
        }
        Some(_) => client::command(&args),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("keeptty: {e:#}");
            std::process::exit(1);
        }
    }
}
