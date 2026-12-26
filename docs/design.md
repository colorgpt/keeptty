# M6: settings, projects as code, privacy, agents as users, upgrades without restarts

Tests: 69 end-to-end checks in `e2e/m6.mjs` (isolated temp HOME, no API calls), one more in `e2e/keyless.mjs`, and a check that a real Claude Code connects to `keeptty mcp` (`e2e/mcp-claude.mjs`, sends no message).

| Feature | Command | Why it matters against tmux |
|---|---|---|
| Config file | `~/.config/keeptty/config.toml`, `keeptty config` | tmux.conf without the learning curve: a dozen settings, checked, reloadable |
| Projects as code | `keeptty.toml`, `keeptty up` | tmuxinator built in, with git worktrees per agent |
| Encrypted history | automatic | 30 days of terminal output is a liability on disk; now it's sealed |
| Secret scrubbing | automatic | keys printed by accident don't live in the archive or search |
| History off | `keeptty history off -t %3` | a pane for things you never want kept |
| MCP server | `keeptty mcp`, `keeptty share` | agents can watch your dev server, wait for builds, run commands you can see |
| Live upgrade | `keeptty upgrade` | update keeptty without losing a single running agent |
| Passthrough | `keeptty attach -p %3` | one pane with your terminal's native scrollback and keys |

## 1. Config file

`~/.config/keeptty/config.toml`, or `$XDG_CONFIG_HOME/keeptty/config.toml`, or `$KEEPTTY_CONFIG`. A missing file means the defaults. Unknown keys and bad values are errors (`keeptty config check` names the line); a broken file at daemon start is logged and the defaults are used. `keeptty config reload` re-reads it in the running daemon. Environment variables used by the tests (`KEEPTTY_HISTORY_DAYS`, `KEEPTTY_NO_NOTIFY`, ...) still win.

```toml
prefix = "C-a"          # any C-x, or C-space
mouse = true            # false: your terminal keeps the mouse (its own selection)
notify = true
keep_awake = true
scrollback = 10000
# shell = "/opt/homebrew/bin/fish"

[history]
keep = true
days = 30
max_mb = 2048
encrypt = true
scrub_secrets = true

[mcp]
read = ["dev-server"]   # panes whose label, window, title or command contains one of these
run = true              # agents may run commands in scratch panes

[bind]
g = "split -t {pane} -- lazygit"
```

## 2. `keeptty up`

A `keeptty.toml` in the project root (found from the current folder upward):

```toml
session = "myapp"

[[window]]
name = "dev-server"
layout = "even-horizontal"     # tiled, even-horizontal, even-vertical, main-vertical, main-horizontal
panes = [
  { run = "npm run dev" },
  { run = "npm test -- --watch" },
]

[[window]]
name = "agents"
panes = [
  { agent = "claude", worktree = "fix-login", focus = true },
  { agent = "claude", worktree = "add-search", keyless = true },
]
```

`worktree = "name"` makes (or reuses) `<repo>/.keeptty/worktrees/name` on branch `name`, so parallel agents never edit the same checkout. Commands are typed into a real shell, so the pane stays usable after they exit. If the session already exists, `keeptty up` attaches to it.

## 3. Encryption at rest

- **What's sealed:** the crash journal (each record on its own, so a torn write loses at most the last one), checkpoints, history segments, their text index and metadata, and `state.json`. ChaCha20-Poly1305 (ring), a random nonce per file or record, format `PMXE1 | nonce | ciphertext+tag`.
- **The key:** 32 random bytes in the macOS login Keychain (service `keeptty`, account `history-key`). Tests and other setups (a `KEEPTTY_HOME` override, no login keychain, `KEEPTTY_KEY_STORE=file`) use `KEEPTTY_HOME/history.key`, mode 0600. If the key can't be read, keeptty logs it and writes unencrypted rather than losing history.
- **What it protects against:** copies of your disk or home folder (backups, sync tools, a lost laptop image) reading weeks of terminal output. It doesn't protect against programs running as you: they can ask the Keychain (macOS asks you first) or the daemon.
- `keeptty __decrypt FILE` prints a sealed file for debugging.

## 4. Secret scrubbing and history off

Before output goes into the archive, known token formats are overwritten in place with `[secret]***` of the same length, so offsets in recordings don't move: Anthropic, OpenAI, GitHub, GitLab, Slack, AWS access keys, Google API keys, Stripe live keys, Hugging Face, npm, JWTs and PEM private key bodies. Matches must start at a word boundary and mix letters and digits, which keeps false hits low. Keyless stand-ins are left alone; real keys saved in Keyless are masked earlier, on screen too.

The live screen and the one-minute journal keep what was printed (you see what you ran; crash restore stays exact).

`keeptty history off -t %3` stops archiving that pane (live search skips it too); `on` turns it back. It's saved with the pane.

## 5. keeptty as an MCP server

`claude mcp add keeptty -- keeptty mcp` (or any MCP client; stdio, JSON-RPC 2.0, protocol versions 2024-11-05 to 2025-11-25).

| Tool | Does | Needs |
|---|---|---|
| `list_panes` | panes with window, command, folder, agent state, and access | nothing |
| `read_pane` | the screen and recent scrollback (up to 2,000 lines) | read access |
| `wait_for` | blocks until new output contains a text, or a timeout | read access |
| `run_command` | runs a command in a new scratch pane in a background window "mcp"; returns output and exit code, or "still running" | `[mcp] run` (on by default) |
| `send_keys` | types into a pane, Enter by default | write access |

Access, decided in the daemon for the calling pane (`KEEPTTY_PANE`):
- read: the agent's own pane, panes you shared (`keeptty share -t %3`, prefix `S`), panes matching `[mcp] read`, and its scratch panes;
- write: panes shared with `--write`, and its scratch panes.

A refusal says how to share ("ask the user to run `keeptty share -t %3`"). The status bar shows "shared" or "shared r/w" on a shared pane. Sharing is saved with the pane.

**Honest limit:** this guides agents that follow instructions, including injected ones; it's not a sandbox. A program running in a keeptty pane can call `keeptty capture` directly. The value is that a well-behaved agent never reads the pane with your other project's secrets just because a web page told it to.

## 6. Live upgrade

`keeptty upgrade [--to PATH]` (default: the binary you ran):
1. The CLI checks the new binary answers `__handoff-version` with the same number.
2. The daemon finishes this loop turn, feeds output already read onto the screens, tells attached windows to reconnect and waits (0.3 s at most) until each has answered that it holds what you type from now on, syncs journals and saves state.
3. For each pane it writes the screen (main screen with scrollback, plus the full-screen program's screen if one is up), the terminal modes (cursor keys, mouse, bracketed paste, focus, kitty flags), the shell's pid, the pane token, the agent and the keyless token into `handoff.json` (sealed).
4. It clears close-on-exec on each terminal's file descriptor and on the Keyless relay's listening socket, then `exec`s the new binary in the same process. Same pid, so every shell is still its child and exit codes still arrive.
5. The new daemon restores state, takes over each terminal by fd, rebuilds the screens, re-registers keyless tokens on the inherited socket (same port, so the shells' `HTTPS_PROXY` stays valid), and nudges the size so full-screen programs redraw. The handoff file is deleted.
6. Attached windows reconnect within a fraction of a second and send what was typed meanwhile once the new server has answered, and passthrough windows reattach without re-sending scrollback.

The new process knows from `--handoff` and the pid file that it is the server, so it takes the socket without asking whether one is running: a helper being started at that very moment can hold a copy of the old socket for a few milliseconds. (0.1.0 asked, and could quit there, ending every session.) Any other daemon that starts during a handoff waits for the new one. An agent's open turn, for undo, is handed over too.

If `exec` fails, the daemon undoes the fd flags and keeps running the old version. If the handoff versions differ, `keeptty upgrade` refuses and suggests `keeptty kill-server --keep` (restart with resume). The client's version-mismatch message now points at `keeptty upgrade`.

## 7. Passthrough attach

`keeptty attach -p %3` sends the pane's output to your terminal byte for byte, with nothing drawn around it. First it sends the pane's scrollback and screen (and a full-screen program's screen on top), plus the modes the program set. So your terminal's own scrollback, selection, search, kitty keys and hyperlinks work. Keys go to the program as they are; prefix `d` detaches (prefix twice sends the prefix). While attached, the pane takes the window's size, and keeptty stops answering the program's terminal queries (your terminal answers; two answers would type garbage into the program). On detach the pane returns to its layout size, and your terminal leaves the program's full screen if one was up.

## Tests

`node e2e/m6.mjs`, 69 checks:
- config, bindings and reload;
- nothing under `KEEPTTY_HOME` holds a plaintext marker, and every sealed file starts with `PMXE1`;
- a GitHub-token-shaped string is masked in search and archive but shown live;
- history off;
- `keeptty up` with a git worktree;
- the MCP protocol and every permission rule;
- passthrough, with native scrollback and the prefix;
- live upgrade, keeping a running loop, a `less` screen, both attached windows and the shells' parent pid.

The Keyless suite adds a curl through a keyless pane's original proxy after the upgrade. `node e2e/mcp-claude.mjs` starts the real Claude Code with `--mcp-config` and checks `/mcp` shows keeptty connected, with no message sent.
