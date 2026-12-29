# keeptty in detail

Everything keeptty does, measured numbers, and its limits. The short version is in the [README](../README.md).

## What works today

**A tmux you already know.**
- One daemon per user owns every shell. Closing the window or the terminal app, or losing SSH, stops nothing.
- `keeptty` attaches from any terminal (iTerm2, Ghostty, kitty, WezTerm, Terminal.app).
- Sessions, windows and split panes, with **tmux's keys after `Ctrl-b`**: every key tmux 3.4 has there works. `e2e/tmux-keys.mjs` presses them in both and compares what happens. `Ctrl-b ?` lists them.
- **`Ctrl-b w` lists every window of every session,** with what its agent is doing: working, done, or waiting for you, and its question. Up and down move, `Enter` goes there, typing narrows the list, and the chosen window shows underneath.
- Five keys do something else, because agents need them more: `Space` (the waiting agent), `/` (search all history), `t` (time travel), `r` (run the restored command again) and `-` (split). `tmux_keys = true` in the settings gives them tmux's meaning; keeptty's own then stay on `g`, `F`, `T` and `R`.
- `Ctrl-b :` runs tmux commands, with `Tab` to complete them. `Ctrl-b C` opens your settings.
- Not from tmux: plugins, `~/.tmux.conf` and status bar formats. Your own keys go in `[bind]` in the settings.
- On a Mac: `Ctrl`+arrows may belong to Mission Control (System Settings, Keyboard, Keyboard Shortcuts), and `Alt` keys need "Option as Meta" (or "Esc+") in your terminal's settings.
- CLI verbs: `ls`, `new`, `split`, `send`, `capture`, `select`, `kill-pane`, `kill-server`.

**Mouse, with no config.**
- The wheel scrolls a pane's history.
- Click focuses a pane, and dragging a border resizes it.
- Dragging over text copies it to the clipboard (OSC 52, and `pbcopy`). Copies stay inside one pane, and soft-wrapped lines are joined.
- Programs that want the mouse (vim, htop) get it. Hold Shift to bypass.

**Fixes for the usual tmux + Claude problems.**
- Frames are drawn inside synchronized output, so there's no tearing.
- True color works.
- Bracketed paste and app cursor keys are passed through.
- **Shift+Enter works:** keeptty turns on the kitty keyboard protocol in your terminal. For programs that didn't ask for it (Claude Code only asks in terminals it recognizes), it translates keys back to classic bytes, and Shift+Enter becomes ESC CR, which Claude treats as a new line.
- Programs asking for colors get your terminal's real colors.
- Programs that copy with OSC 52 reach your clipboard.

**Never loses history.**
- Every byte a pane prints is appended to a journal on disk as it arrives, and fsynced every second.
- Every minute (or 4 MB), a compressed checkpoint of the pane is written. Checkpoints are written to a temp file then renamed, so a half-written one is never used.
- After a crash or `kill -9` (and by design after a reboot, though that isn't tested yet), the next `keeptty` restores sessions, windows, layouts, each pane's folder and its full colored scrollback, plus a dim note saying what happened.

**Knows your agents.**
- Detects Claude Code, Codex, Gemini, aider, opencode, amp, goose and cursor-agent in panes.
- **Exact Claude resume.** Inside keeptty panes, a tiny `claude` wrapper starts your real `claude` with:
  - a known `--session-id`;
  - keeptty's hooks, passed via `--settings` (your `~/.claude/settings.json` is never touched).

  So keeptty knows each pane's conversation, follows `/clear`, and after a restore runs `claude --resume <that id>` with the same `--model`, `--permission-mode`, tool lists (`--allowedTools`, `--disallowedTools`, `--tools`) and similar flags. A first prompt typed on the command line is never re-sent.
- **Lost background work.** keeptty lists what was running under Claude when it stopped (for example `vite --port 5173`). Claude's own resume drops this silently.
- **Agent states.** Each agent is shown as working, needs you or done. The signal comes from:
  - Claude's hooks;
  - OSC 7501 (Claude Code 2.1.295 and later);
  - OSC 9/777 notifications;
  - the bell;
  - for agents that report nothing, output activity.
- **Inbox.**
  - The status bar shows how many agents wait, and a badge marks a waiting pane.
  - `Ctrl-b Space` jumps to the one that has waited longest, with the question text.
  - `keeptty inbox` lists them.
  - Waiting agents in hidden windows trigger a notification: OSC 9 to your terminal, or macOS if nothing is attached.
- **OSC 7577 resume reports are accepted** (Codex sends them), with MAC and time checks.
- `Ctrl-b y` copies Claude's last answer as clean text from its transcript, with no hard wraps or indentation.
- Keeps the Mac awake (`caffeinate -i`) while any agent is working.

**Claude Code agent teams open as keeptty panes (M4, the tmux shim).**
- Inside keeptty, the `claude` wrapper tells Claude it runs inside tmux: it sets `TMUX` (pointing at keeptty) and `TMUX_PANE` for Claude only. When Claude starts an agent team, it calls `tmux`, and `bin/tmux` is keeptty itself under another name. So teammates open as keeptty panes next to the lead, in the same layout real tmux gives (lead on the left at 30%, teammates stacked on the right).
- Each teammate gets a **title line with its name in its color**, and its text in that color. keeptty tracks each teammate as its own Claude, with its own conversation id and state (working / needs you / done).
- Claude's other team moves work too: hiding a teammate (`break-pane` into `claude-hidden`), showing it again (`join-pane`), closing it (`kill-pane`). So does `claude --worktree --tmux`: a new session, and your window switches to it.
- **Fixes the `send-keys` race** ([#23615](https://github.com/anthropics/claude-code/issues/23615)): keys sent to a pane that's still starting wait until its shell is ready, so the teammate's start command is never typed into a half-loaded shell.
- **True color stays on.** Claude drops to 256 colors inside tmux; the wrapper sets `CLAUDE_CODE_TMUX_TRUECOLOR=1` (unless you set it), and escape codes Claude wraps for tmux ("passthrough") are unwrapped.
- Claude's copy (`tmux load-buffer -w -`) reaches your clipboard.
- **Safe for everything else.** The shim answers only callers that carry keeptty's `TMUX`. Anything else, and any call with `-L`, `-S`, `-c` or `-C`, runs your real tmux unchanged. Your own tmux servers are never touched. An agent's `tmux kill-server` can't stop keeptty.
- About 60 tmux commands are understood (targets like `main:0.1`, `%3`, `@2`; formats like `#{pane_id}`, `#{?pane_active,a,b}`, `#S:#I.#P`; flags written the getopt way; `;`-separated command lists). Each call is logged in `keepttyd.log`.
- After a crash, team windows come back with their title lines. The lead resumes its conversation; teammates are **not** resumed on their own (the lead starts new ones), and `Ctrl-b r` resumes one if you want it.

**Undo what an agent did to your files.**
- **It watches the folder, not the agent.** When an agent starts a turn, keeptty copies the project; when the turn ends, it compares. So it catches everything the turn changed: edits, `rm -rf`, `mv`, a script, a code generator. Files that git ignores (like `.env.local`) are covered too, and your git repository is never touched.
- **`Ctrl-b u`** lists the turns, newest first, with your prompt, the files and the lines added and removed. `u` puts a turn back, `Enter` lets you choose files, `d` shows what changed, `b` goes back to before that turn (it and everything after it), `r` redoes.
- **The same in any shell:** `keeptty undo` (shows the newest turn, then asks), `keeptty undo 12 src/app.ts`, `keeptty undo --since 12`, `keeptty undo list`, `keeptty undo show 12`, `keeptty redo`. It works without the daemon, also after a crash in the middle of a turn. `keeptty undo save "before the refactor"` marks a point of your own.
- **Without keeptty around it:** `keeptty undo on` adds undo to Claude Code itself, in any terminal. `/keeptty:undo` and `/keeptty:redo` are answered by a hook, so they cost nothing; the other forms work too (`list`, `show 12`, `12 src/app.ts`, `--since 12`, `save`). `/keeptty:undo` means the newest turn of that conversation. Turns show up in `keeptty undo list` and `Ctrl-b u` as "claude 3e50", the start of the conversation's id. Inside keeptty the server goes on recording the turns, once.
- **Any agent.** Claude Code reports its turns through its hooks. For agents that report nothing, keeptty goes by their output: a turn starts when you press keys and the agent starts printing.
- **It doesn't overwrite newer work.** A file that changed again after the turn stays as it is, and undo says so (`--all` includes it). With two agents in one folder, a file that may be the other agent's isn't picked for you. Undo checks its copies before it touches anything, and an undo can itself be undone.
- **What changes between turns is a step of its own,** called "in between": your own edits, or a command the agent left running in the background, which may delete files after the turn has ended. keeptty names that command. Undo never touches such a step by itself; `keeptty undo 14`, or `Enter` on it in `Ctrl-b u`, puts it back.
- **Esc ends the turn,** and so does a "No" to a question. When you interrupt Claude, what you change afterwards isn't counted as its work.
- **The first tool of a turn waits for the copy**, never longer than about 4 seconds. On a project of 594 files (18 MB) the first copy took 0.15 s and later ones 0.03 s. On one of 51,517 files, 18 s once and then about 1 s.
- **Where the copies are:** in keeptty's own folder, encrypted like history, for 7 days, up to 2 GB for all projects together. `keeptty undo status` shows them, `keeptty undo forget` deletes a project's. Settings: `[undo]` with `keep`, `days`, `max_mb`, `skip`. `keeptty history off` for a pane turns its undo off too.

**Every pane's past, kept and searchable (M5, history).**
- **Kept for 30 days, closed panes included.** Each minute of a pane's output (or each 4 MB) is moved from the journal into `history/<pane id>/` as a compressed segment that starts with a keyframe (the screen at that moment), with a timestamp on every chunk. Older than 30 days, or past 2 GB in all, is deleted oldest first (`KEEPTTY_HISTORY_DAYS`, `KEEPTTY_HISTORY_MB`). The work happens on a background thread, so panes never wait for it.
- **A text index** is built per segment: lines as they scroll off, plus the whole screen each time output pauses for a second. That makes full-screen programs (Claude Code, vim) searchable too, which tmux scrollback can't do.
- **`keeptty search <text>`** searches every pane's history (live and closed, the newest minute included) and every Claude Code and Codex conversation (yours and the agent's messages). It prints when and where each match was, a `keeptty replay` line for the newest pane match, and the `claude --resume` / `codex resume` command for conversations. `-t %3`, `--since 2h`, `--panes`, `--convos`, `--json`. Exit 1 when nothing matches, like grep.
- **`Ctrl-b /`** does the same inside the app: a results box, newest first. Enter on a pane match time-travels to that moment with the line highlighted. Enter on a conversation goes to the pane running it, or opens a new window that runs `claude --resume <id>` in its folder.
- **Time travel, `Ctrl-b t`:** scrub the active pane's past like a video. `←` `→` step between moments (each pause in the output), `[` `]` jump a minute, `{` `}` ten minutes, `g` `G` the oldest and newest moments, wheel and PgUp scroll, `/` `?` `n` `N` find, `y` copies the screen, `q` back to live. A badge shows the time and how long ago.
- **`keeptty replay -t %3 --at 14:02`** prints the screen as it was then (`--ansi` keeps colors). Times can be `14:02`, `14:02:31`, `2026-12-20 09:15`, `-10m`, `2h` or `today`.
- **`keeptty export -t %3 [--from T] [--to T] -o run.cast`** writes an asciinema v2 recording of a pane's history, to share an agent run.
- **`keeptty history`** lists panes with history (live, saved, closed), their time span and disk use. `keeptty history --clear [-t %3]` deletes it.
- **Find in scroll mode:** `/` searches up, `?` down, `n` `N` again; the match is highlighted and scrolled into view.
- **Usage meter.** keeptty reads the agents' transcripts every 30 seconds (it only reads them):
  - the status bar shows **"≈$4.12 today"**, the estimated cost of today's Claude Code use;
  - when an agent's context is **80% full or more**, its title line and the status bar say so ("%3 context 85%"), before Claude compacts or stops;
  - **`keeptty usage`** shows today and the last 5 hours per agent and per model (input, output, cache write, cache read), and each agent pane's model, context fill and conversation cost.
  - Costs are estimates at Anthropic's list API prices (from the claude-api reference, cached Nov 3, 2026; 1-hour cache writes at 2x, 5-minute at 1.25x). On a Claude subscription nothing is billed per token; the figure shows what the same work would cost on the API. Codex is shown in tokens only.

## Measured (Dec 21, 2026, Apple Silicon, release build)

| | keeptty | tmux 3.4 |
|---|---|---|
| Print 1,000,000 lines in a detached pane | 1.03–1.09 s | 0.77–0.79 s |
| Daemon memory, idle | 3.9 MB | |
| Memory per pane with a full 10,000-line history at 120 columns | ~30–35 MB | ~9 MB (tmux keeps only 2,000 lines by default) |
| Restore after `kill -9`, three panes (first screen) | ~150 ms | no restore |
| Binary | 2.5 MB, one file | |

All numbers come from `e2e/e2e.mjs` and a side-by-side run against tmux on an isolated socket (`tmux -L keeptty-test -f /dev/null`).

**Keyless: agents never hold your real API keys.** The full design and its limits are in [keyless.md](keyless.md).
- **One-time setup:** `keeptty keyless add openai --host api.openai.com` stores the key in the macOS login Keychain, tied to that host, and prints a stand-in (`sk-proj-keyless-…`).
- **Keyless panes:** `keeptty new --keyless` (or `keeptty keyless on` for every new pane) gives the agent only the stand-in.
  - Its traffic goes through a relay on 127.0.0.1. keeptty sets the proxy and its own CA per pane, through environment variables only, with nothing installed system-wide.
  - The relay puts the real key in only on a verified TLS connection to the host it's tied to. Any other host gets the stand-in, and hosts off the allow list get 403.
- **Masking:** real keys in replies (bodies, headers, streams) and in pane output and history are masked as `[keyless:openai]****`.
- **Claude Code and Codex:** their own sign-ins pass through as plain tunnels.
- **Commands:** `keeptty keyless log` lists every use (names only). `keeptty keyless allow HOST [-t %3]`, `--keyless=openai,gh` and `--no-keyless` cover the rest.
- **Demo:** `node e2e/keyless-demo.mjs` (FAKE keys, a fake API, one minute).

**Your settings, projects as code, privacy, agents as users, upgrades without restarts (M6).** Design and limits: [design.md](design.md).
- **A config file**, `~/.config/keeptty/config.toml` (or `$KEEPTTY_CONFIG`). `keeptty config init` writes one with every setting commented out. `keeptty config edit` (or `Ctrl-b C`) opens it in your editor, points out mistakes and applies it. Settings: `prefix` (any `C-x`), `tmux_keys`, `mouse`, `notify`, `keep_awake`, `scrollback`, `shell`, `[history]` (keep, days, max_mb, encrypt, scrub_secrets), `[mcp]` (read, run), and `[bind]` (your own keys after the prefix: tmux's commands or keeptty's, `{pane}` filled in). `keeptty config check` names a bad line; `keeptty config reload` applies changes to the running server.
- **`keeptty up`: a project's layout as code.** A `keeptty.toml` in the project (or a folder above) lists windows, their layouts and panes. Each pane has `run` or `agent`, plus `cwd`, `worktree = "name"` (a git worktree on its own branch under `.keeptty/worktrees/`), `keyless`, and `focus`. `keeptty up` builds it and attaches; `-d` stays detached. If the session is already up, it just attaches.
- **History is encrypted at rest.** Journals, checkpoints, history segments and their index, and `state.json` are sealed with ChaCha20-Poly1305. The key lives in the macOS login Keychain (item "keeptty"), or a 0600 file in `KEEPTTY_HOME` for tests and machines without one. `history.encrypt = false` turns it off; older plain files still read.
- **Secrets are scrubbed from history.** Known token formats (Anthropic, OpenAI, GitHub, GitLab, Slack, AWS, Google, Stripe, Hugging Face, npm), JWTs and PEM private keys are replaced with `[secret]***` before they reach the 30-day archive, its index and `keeptty search`. The live screen still shows what you ran.
- **History off for one pane:** `keeptty history off -t %3` (and `on`). Nothing from that pane is archived or searchable, and the setting survives restarts.
- **keeptty is an MCP server for agents:** `claude mcp add keeptty -- keeptty mcp`. An agent can:
  - `list_panes`: see the panes, what runs in them, agent states, and what it may touch;
  - `read_pane` and `wait_for`: read the panes you shared, or wait for text to appear there ("compiled", a test summary);
  - `run_command`: run a command in a scratch pane, in a background window called "mcp", without taking your screen; it gets the output and exit code;
  - `send_keys`: type into a pane you shared for writing.

  You decide what's shared: `keeptty share -t %3` (or prefix `S`; the status bar says "shared"), `--write` to allow typing, `keeptty unshare`, or `[mcp] read = ["dev-server"]` for panes matched by name. Anything else is refused, with the command that would share it. It's a guide for agents, not a sandbox (see design.md).
- **Live upgrade: `keeptty upgrade`.** After installing a new keeptty, every session moves to it without stopping anything. The same daemon process `exec`s the new binary and passes every terminal over. Shells, running programs, full-screen apps, screens, scrollback, agent state, keyless proxies and attached windows all carry on, and the windows reconnect by themselves. If the new binary can't start, the old one keeps running. tmux can't do this.
- **Passthrough attach: `keeptty attach -p %3`.** Hands one pane straight to your terminal, with no keeptty screen around it. Your terminal's own scrollback, selection, search and key handling (kitty keys) work as if the program ran there. Prefix `d` detaches; prefix twice sends the prefix to the program. The pane takes your window's size and goes back to its layout when you leave.

## Limits (honest)

- **Memory per pane is ~3–4× tmux's**, because of the terminal engine's cell size. The next step is keeping only the screen in the engine and history in a compact or disk-backed form.
- **Output is ~25% slower than tmux** on a flood of text. Fine for agents; not yet tuned.
- **The daemon is started with `setsid`, not launchd.** On a future macOS that kills a terminal app's whole process family, it could still die with the app. The fix is an optional LaunchAgent (`~/Library/LaunchAgents`), not built yet.
- **Not yet tested across a real reboot**; tested with `kill -9`.
- **Encryption protects history on disk, not from you or your programs.** Anything running as you can ask the Keychain (after macOS asks you) or the daemon for it. The live screen and the one-minute crash journal keep secrets; only the archive is scrubbed, and only known formats. `keeptty history --clear` deletes history.
- **Live upgrade needs both binaries to speak the same handoff version** (`keeptty upgrade` checks; otherwise `keeptty kill-server --keep` restarts with resume). A pane's journal starts a new generation at the handover.
- **Passthrough attach:** one passthrough window per pane. keeptty keys other than prefix `d` don't work there. Other windows showing that session keep drawing the pane at its layout size, cut to fit, until you detach.
- **The MCP server isn't a sandbox:** a program in a keeptty pane can run `keeptty capture` itself. Sharing rules keep agents that follow instructions (including injected ones) to what you shared.
- **Undo covers files in the project folder, nothing else.** A database on a server, a `git push`, a sent email or a file outside the folder stays as the agent left it. Commits stay too: undo puts the files back and tells you that git moved.
  - Not copied: `node_modules`, `.git`, virtual environments and build folders (reinstall or rebuild them), git repositories inside a repository, files over 20 MB, and in very big projects the largest files, so that one project uses at most half the space. Undo names what it left out.
  - No undo in your home folder itself, or for more than 300,000 files.
  - The agent isn't told. Tell it that you undid its work, or it will go on as if its files were there. (Claude is, with your next message, after `keeptty undo on`.)
  - Claude Code before 2.1.335 doesn't report `Esc` to the add-on. The turn then ends with your next message or `/keeptty:undo`, so what you changed yourself in between counts as part of it. Undo says so.
  - The very first message in a big project starts the first copy. After 4 seconds Claude goes on without waiting for it, so what it changes in the next seconds may be missing. Undo says so too. (The copy starts when Claude does, so usually it's done before you have typed.)
  - If you edit files yourself while an agent works in the same folder, your edits count as part of its turn. Look at the list before you press `u`, or choose files.
  - A command an agent left running that changes files during a *later* turn counts as part of that turn.
  - Tested with scripted agents and with short real Claude Code sessions (2.1.104: `rm -rf`, edits, a generator script, a subagent, a background command, Esc, a crash in the middle of a turn). Not yet with a session of many hours, or with the real Codex.
- **Time travel shows the past as it was when you opened it**; new output after that appears when you go back to live. It replays one segment at a time, so a jump into a busy minute can take a moment.
- **Usage needs the transcripts on this computer.** A pane's context % needs keeptty to know its conversation: exact for Claude started in a keeptty pane; otherwise only when it's the one agent of its kind in that folder. Cost is an estimate, not your bill.
- Searching is a plain scan of the compressed index: fast for weeks of normal use, slower near the 2 GB limit. A real index is later work.
- **Keyless limits** are listed in [keyless.md](keyless.md):
  - It's not a sandbox: a program that ignores the proxy isn't blocked, but it only holds stand-ins.
  - Apple's `/usr/bin/python3` and Go programs on macOS don't trust keeptty's CA, so on keyed hosts they fail closed.
  - Keys in request bodies aren't swapped.
- No hyperlinks (OSC 8) or images in the keeptty screen yet; `keeptty attach -p` shows them, since your terminal draws the pane itself.
- **Shell integration is zsh only.** bash and fish panes work, but the `claude` wrapper isn't put on their PATH, so resume falls back to guessing from the newest transcript.
- Claude Code before 2.1.295 sends no OSC 7501. With older versions, states come from the hooks.
- **Agent teams: one real run so far** (12/12 checks). The real Claude Code 2.1.104 picked keeptty's tmux by itself and made 25 tmux calls with no errors. Teammates alpha and beta opened as keeptty panes with title lines, replied, and their panes closed at shutdown. The free test (`e2e/team.mjs`) replays the same calls with a fake lead. A newer Claude may call tmux commands the shim doesn't know yet; it answers those with a tmux-style error, logged in `keepttyd.log`.
- In that run the Sonnet lead started its teammates on Opus by itself (that's Claude's choice; keeptty passes the command through as typed). Opus teammates were two-thirds of the ~$0.84.
- **Only Claude started by keeptty's wrapper uses the shim.** Claude Squad, agent-deck and other tools that run `tmux` themselves still use your real tmux. Making them open keeptty panes means setting `TMUX` for them too, which is a later choice.
- The shim doesn't do tmux control mode (`-C`), hooks (`set-hook`), `run-shell` or `if-shell`, and it can't change key bindings or open lists such as `choose-tree` for a program; it says so with an error.

## Layout

- [src/main.rs](../src/main.rs): CLI entry and help.
- [src/client.rs](../src/client.rs): attach (raw mode, resize, detach) and one-shot commands.
- [src/server.rs](../src/server.rs): the daemon: sessions, windows, rendering, save and restore, agents, commands.
- [src/history.rs](../src/history.rs): the history archive (M5): segments, text index, search, time travel player, asciinema export, retention.
- [src/transcripts.rs](../src/transcripts.rs): reads Claude Code and Codex transcripts for usage, cost estimates and conversation search.
- [src/recall.rs](../src/recall.rs): M5 in the app: `Ctrl-b /` results, find in scroll mode, time travel keys, usage in the status bar.
- [src/recall_cli.rs](../src/recall_cli.rs): `keeptty search`, `history`, `replay`, `export`, `usage`.
- [src/undo.rs](../src/undo.rs), [src/undo_ui.rs](../src/undo_ui.rs), [src/undo_cli.rs](../src/undo_cli.rs), [src/undo_hook.rs](../src/undo_hook.rs) with [claude-plugin](../claude-plugin): undo. The encrypted store of copies and the rules for putting files back; turns and the `Ctrl-b u` screen; `keeptty undo` and `keeptty redo`; undo in Claude Code without keeptty around it.
- [src/keyless.rs](../src/keyless.rs), [src/relay.rs](../src/relay.rs), [src/keyless_srv.rs](../src/keyless_srv.rs), [src/keyless_cli.rs](../src/keyless_cli.rs): Keyless. They cover the key store (Keychain), stand-ins, host rules, masking, the relay (proxy, local CA, swapping), the daemon side and `keeptty keyless`.
- [src/config.rs](../src/config.rs), [src/up.rs](../src/up.rs): `config.toml` and `keeptty config`; `keeptty.toml` and `keeptty up`.
- [src/crypt.rs](../src/crypt.rs), [src/scrub.rs](../src/scrub.rs): encryption at rest (key in the Keychain) and secret scrubbing for history.
- [src/mcp.rs](../src/mcp.rs): `keeptty mcp` (the stdio MCP server) and the daemon's sharing rules, `keeptty share`/`unshare`.
- [src/upgrade.rs](../src/upgrade.rs): `keeptty upgrade`, the handoff to a new binary.
- [src/passthrough.rs](../src/passthrough.rs): `keeptty attach -p`.
- [src/input.rs](../src/input.rs): keys, prefix commands, scroll mode, mouse, inbox jump, kitty-key translation.
- [src/pane.rs](../src/pane.rs): a shell on a pty plus its terminal engine (`alacritty_terminal`).
- [src/persist.rs](../src/persist.rs): journal, checkpoints, `state.json`.
- [src/agent.rs](../src/agent.rs): agent detection, resume commands, OSC 7501/7577 parsing, transcripts.
- [src/shell.rs](../src/shell.rs): pane environment, zsh integration, the `claude` wrapper, the hooks file, the `bin/tmux` link.
- [src/binds.rs](../src/binds.rs), [src/choose.rs](../src/choose.rs): the table of keys after the prefix and what they run; the lists, help, menus, pane numbers and clock.
- [src/tmux.rs](../src/tmux.rs): the tmux shim: argument parsing, targets, formats and about 60 tmux commands, plus the client side that runs your real tmux when the call isn't for keeptty.
- [src/render.rs](../src/render.rs), [src/layout.rs](../src/layout.rs), [src/osc.rs](../src/osc.rs), [src/procinfo.rs](../src/procinfo.rs), [src/proto.rs](../src/proto.rs): drawing, split tree, OSC scanner, process info, wire format.
