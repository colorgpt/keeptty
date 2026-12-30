# keeptty

**Undo what your coding agent did to your files.** And a terminal multiplexer, with tmux's keys, for people who run many agents. [Website](https://www.colorgpt.io/keeptty) · [Try the terminal in your browser](https://www.colorgpt.io/keeptty/tutorial)

[![An agent deleted 6 of the project's 7 files. After /keeptty:undo, all 7 are there again. Select to watch the 15 second clip.](https://www.colorgpt.io/keeptty/media/undo-poster.jpg)](https://www.colorgpt.io/keeptty)

*A 15 second clip, recorded with keeptty 0.4.0 in a plain terminal. The agent in it is scripted; the deleting and the undo are real. There's also [a 40 second demo](https://www.colorgpt.io/keeptty#demo) of keeptty surviving a crash.*

When an agent deletes or breaks your files, type `/keeptty:undo` in Claude Code. What the last turn changed in your project is put back, whatever changed it: an edit, `rm -rf`, a script. It works in the terminal you already use:

```bash
brew install colorgpt/tap/keeptty
keeptty undo on
```

[More about undo](#undo-for-claude-code-in-any-terminal), and [installing without Homebrew](#install).

keeptty is also a terminal multiplexer for Claude Code, Codex, Gemini CLI, aider and friends. It runs inside the terminal you already use (iTerm2, Ghostty, kitty, WezTerm, Terminal.app, over SSH too) and keeps the tmux keys you know. What it adds:

- **It can undo any agent**, not only Claude. `Ctrl-b u` shows what each turn changed in your project, and puts it back.
- **It never loses anything.** Every pane's output is journaled to disk as it arrives. After a crash or `kill -9`, `keeptty` brings back your sessions, layouts, folders and full scrollback, and resumes each Claude Code conversation exactly, by its session id. (It's built to do the same after a reboot, but that hasn't been tested yet.)
- **It knows what every agent is doing.** Working, done, or waiting for you, with the question it asked. `Ctrl-b Space` jumps to the agent that has waited longest.
- **It remembers.** 30 days of every pane, encrypted on disk. `keeptty search` finds text across all panes and agent conversations; `Ctrl-b t` scrubs a pane's past like a video.
- **Agents never hold your real API keys** (Keyless): they get stand-ins, and a local relay swaps in the real key only for the host it belongs to.

> Status: early (v0.4, [what changed](CHANGELOG.md)). macOS is the main platform and the best tested. Linux passes the same test suites in CI; treat it as a preview. Windows isn't supported.

## Install

```bash
brew install colorgpt/tap/keeptty
```

Or without Homebrew:

```bash
curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh
```

Both get the prebuilt binary for your Mac or Linux machine from [Releases](https://github.com/colorgpt/keeptty/releases) and check its SHA-256. The script puts `keeptty` in `~/.local/bin` (set `KEEPTTY_INSTALL_DIR` to put it elsewhere). Use one or the other, so you don't end up with two copies.

To update, run `brew upgrade keeptty` or the script again, then `keeptty upgrade`: your sessions move to the new version without stopping.

Or build it from source with a Rust toolchain ([rustup.rs](https://rustup.rs)):

```bash
cargo install --git https://github.com/colorgpt/keeptty --locked
```

## Start

```bash
keeptty                      # start or attach to your session
```

Then use tmux's keys after `Ctrl-b`: `%` and `"` split, arrows move, `c` new window, `w` list every window, `z` zoom, `x` close, `[` scroll, `d` detach. `Ctrl-b ?` lists everything.

All of tmux's default keys work. Five do something else, because agents need them more (`Space`, `/`, `t`, `r`, `-`); `tmux_keys = true` in the settings gives them back.

New to this? The [tutorial](https://www.colorgpt.io/keeptty/tutorial) is eight short lessons you play in the browser, with nothing to install.

Describe a project's layout once and bring it up with one command. Each `worktree` pane gets its own git worktree on its own branch, so parallel agents never edit the same checkout:

```toml
# keeptty.toml
session = "myapp"

[[window]]
name = "agents"
layout = "tiled"
panes = [
  { agent = "claude", worktree = "api" },
  { agent = "claude", worktree = "web" },
  { run = "npm run dev", cwd = "web" },
]
```

```bash
keeptty up
```

## Undo for Claude Code, in any terminal

You don't have to switch to keeptty to get undo. After the install above:

```bash
keeptty undo on
```

Then, in Claude Code, in any terminal:

```
/keeptty:undo                put back what the last turn changed, whatever changed it
/keeptty:undo list           what each turn changed
/keeptty:undo 12 src/app.ts  only this file of step 12
/keeptty:redo                take back the last undo
```

- **It brings back what `rm`, `mv` and scripts did,** not only Claude's own edits. Claude Code's `/rewind` restores the files its edit tools changed, and the conversation; it [leaves out files that only a shell command changed](https://code.claude.com/docs/en/checkpointing#limitations).
- **When a turn deletes files, it says so** at the end of the turn.
- **Your own later edits stay.** Undo tells you which files it left alone, and why.
- **It costs no tokens.** The command never reaches the model. Claude learns with your next message which files are different now.
- **Nothing leaves your computer.** The copies are encrypted, in keeptty's folder, and gone after 7 days. There is no server to run.

`keeptty undo off` removes it. The add-on is a [Claude Code plugin](claude-plugin); you can also add it from Claude Code itself with `/plugin marketplace add colorgpt/keeptty` and `/plugin install keeptty@keeptty`.

## Why not just tmux?

| | tmux | keeptty |
|---|---|---|
| Scrollback after a crash | lost (plugins save every 15 min) | kept, journaled every second |
| Claude Code conversations after a crash | gone | each pane resumes its own, with its flags |
| Background work that was running | silently gone | listed, so you can start it again |
| Which agent needs you | no idea | inbox with the question text, notifications |
| Undo an agent's file changes | no | yes, per turn, `rm` included |
| Search everything, time travel | no | yes, 30 days, encrypted |
| Claude Code agent teams | yes (it *is* tmux) | yes, via a tmux-compatible shim |
| Shift+Enter, true color, no flicker | needs config | works out of the box |
| Upgrade without killing sessions | no | `keeptty upgrade` |

## Features

- **Agent inbox.** States come from Claude Code's hooks, OSC 7501/9/777 notifications, the bell, or output activity. Desktop notifications carry the question when nothing is attached.
- **Exact resume.** Inside keeptty, `claude` gets a known `--session-id`. After a restore, each pane runs `claude --resume <id>` with the same model and permission flags. A first prompt typed on the command line is never re-sent.
- **Undo.** Before and after every agent turn, keeptty copies the project (encrypted, 7 days, in its own folder; your git is never touched). `Ctrl-b u` or `keeptty undo` puts a turn back, or only the files you choose; `keeptty redo` takes that back. Files that changed again later are left alone, and so are your own edits between turns. It covers files in the project folder, not databases, pushes or `node_modules`.
- **History, search, time travel.** `keeptty search "migration"`, `Ctrl-b /` inside the app, `Ctrl-b t` to scrub back, `keeptty replay -t %3 --at 14:02`, `keeptty export` to an asciinema recording.
- **Privacy.** History is encrypted at rest (ChaCha20-Poly1305, key in the macOS Keychain or a 0600 file). Known token formats are scrubbed from the archive. `keeptty history off -t %3` keeps nothing from one pane.
- **Keyless.** `keeptty keyless add openai --host api.openai.com` stores the key and prints a stand-in. `keeptty new --keyless` gives agents only stand-ins; other hosts get 403; real keys echoed back are masked. See [docs/keyless.md](docs/keyless.md).
- **Claude Code agent teams as panes.** A `tmux` shim inside keeptty answers the ~55 tmux commands agents call, so teammates open as keeptty panes with their names and colors. Your real tmux is never touched.
- **keeptty as an MCP server.** `claude mcp add keeptty -- keeptty mcp` lets an agent list panes, read the ones you share (`keeptty share -t %3`), wait for text, run commands in background scratch panes, or type into panes you shared for writing.
- **Live upgrade.** `keeptty upgrade` moves every session to a new binary in place: shells, running programs, full-screen apps and attached windows carry on.
- **Passthrough attach.** `keeptty attach -p %3` hands one pane straight to your terminal, so its own scrollback, search and selection work.
- **Usage meter.** Estimated cost of today's Claude Code use in the status bar, and a warning when an agent's context is 80% full.
- **Config, if you want it.** `keeptty config init` writes `~/.config/keeptty/config.toml` with every setting commented out.

The full list, measured numbers and honest limits are in [docs/features.md](docs/features.md). Design notes: [docs/design.md](docs/design.md).

## Privacy

keeptty sends nothing anywhere: no telemetry, no accounts, no network calls, except the Keyless relay forwarding your own agents' traffic. Everything stays in `~/Library/Application Support/keeptty` (macOS) or `~/.local/state/keeptty` (Linux). That includes encrypted copies of the projects your agents work in, for undo: 7 days, up to 2 GB. `keeptty undo status` lists them; `undo.keep = false` in the settings turns it off.

## Free and open source, with paid plans planned

Everything keeptty does on your own machine is open source and stays that way: no crippled build, no license keys. Planned paid plans will only add things that need a server:

- **Pro:** answer your agents from your phone or a browser, and sync encrypted history across your machines.
- **Team:** a shared Keyless vault with spend caps and an audit log, live pane sharing between teammates, and one view of every agent.

Star or watch the repo to hear when they open.

## Tests

```bash
cargo test
cargo build --release
cd e2e && npm install && cd ..
node e2e/e2e.mjs          # core: attach, split, kill -9 and restore, agent states (fake Claude)
node e2e/keys.mjs         # the window list, help, prompts, menus, settings
node e2e/tmux-keys.mjs    # every key after Ctrl-b, compared with tmux 3.4
node e2e/history.mjs      # archive, search, time travel, export
node e2e/undo.mjs         # undo: rm -rf, choosing files, two agents, a crash in mid-turn
node e2e/undo-addon.mjs   # undo in Claude Code without keeptty around it
node e2e/team.mjs         # Claude agent team calls through the tmux shim (fake lead)
node e2e/keyless.mjs      # Keyless with FAKE keys and a local fake API
node e2e/m6.mjs           # config, keeptty up, encryption, MCP, passthrough, live upgrade
```

These run in a temporary HOME with their own keeptty server, make no API calls and never touch your own sessions. `real-addon.mjs` runs your real Claude Code with a throwaway home folder and a stand-in for the model. `real-claude.mjs`, `keyless-claude.mjs` and `mcp-claude.mjs` start your real Claude Code (they send no message). `real-undo.mjs` (about $0.25 in API usage) and `real-team.mjs` (about $1) have real Claude Code do work, so they only run with `KEEPTTY_PAID_OK=1`.

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md). Security problems: please use [private vulnerability reporting](https://github.com/colorgpt/keeptty/security/advisories/new), not a public issue.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Contributions are accepted under the same terms.

The name: keep + tty, the Unix word for a terminal. keeptty keeps your terminals, and the agents in them, alive. "keeptty" is a name of ColorGPT; forks are welcome, please give yours another name.
