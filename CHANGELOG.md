# Changes

## 0.4.1 (2026-12-30)

- **Homebrew updates no longer cut off running agents.** `brew upgrade` deletes the version before. Open panes could still point into that version's own folder, and then undo and the "needs you" badges stopped working there until you ran `keeptty upgrade`. On a Mac this could happen from the second update on.
  After this update, run `keeptty upgrade` once, as always. Your programs keep running.
- `brew install colorgpt/tap/keeptty` installs keeptty. The install script still works too.

## 0.4.0 (2026-12-29)

**Undo for Claude Code, in any terminal.**

- **`keeptty undo on` adds undo to Claude Code itself.** You don't have to run keeptty around it. `/keeptty:undo` puts back everything the last turn changed in your project: edits, `rm -rf`, `mv`, scripts, subagents. `/keeptty:redo` takes that back. Both cost no tokens.
- When a turn deletes files, Claude Code says so at the end of the turn.
- After an undo, Claude is told with your next message which files are different now. That also works inside keeptty and after `Ctrl-b u`.
- `keeptty undo off` removes it.

**Fixed**

- **On a Mac, `keeptty undo`, `search`, `replay` and `export` typed in a keeptty pane looked for the encryption key in the wrong place.** They could miss what the server had saved, and make a second key next to it. (`Ctrl-b u` and `Ctrl-b /` were not affected.)
- After a redo, `keeptty redo` said how to redo; now it says how to undo it again.

## 0.3.3 (2026-12-28)

- **A Claude you never wrote to no longer quits after a restart.** Claude saves a conversation with its first message. If you had opened Claude, sent nothing, and the computer or keeptty restarted, keeptty asked for a conversation that didn't exist, and Claude ended with "No conversation found". Now it starts as a new Claude, with the same flags. Conversations with messages come back as before.
  A Claude that was already open when you update isn't covered; one you open after that is.
- **A pane no longer shows a Claude that has ended.** If Claude was stopped within about a second of starting, its pane went on saying "claude", and search wouldn't reopen that conversation because it "is running".

## 0.3.2 (2026-12-28)

- **A terminal app that quits can no longer take keeptty down with it.** Some programs, as they quit or update themselves, kill every process they started. The Claude app does this to its Terminal panel. keeptty's server counted as one of those processes, so every pane ended too. Now it belongs to no window, like tmux's.
  If your server is already running when you upgrade, it stays tied to the window that started it until you detach there (`Ctrl-b d`) and run `keeptty` again. Your programs keep running.
- **Search no longer misses text that is just being saved.** About once a minute, and right after a pane closes, its newest text moves to the archive. For a moment `keeptty search` and `Ctrl-b /` said "nothing found" for it: a few milliseconds, or up to half a second after a lot of output. Nothing was lost. `history`, `replay` and `export` had the same gap. Time travel can still open without that newest part after a lot of output; open it again to see it.

## 0.3.1 (2026-12-27)

- **After a "No" to Claude's question, the pane no longer says "working" or "needs you".** Claude sends no signal then; keeptty now reads it from the conversation, as it did after `Esc`. The undo step ends there too, so it doesn't take in what you change next.
- **A question from Claude shows at once, with its own words.** Before, "needs you" came about 6 seconds late. (Permission questions still take those 6 seconds.)

## 0.3.0 (2026-12-26)

**tmux's keys, all of them.**

- **`Ctrl-b w` lists every window of every session,** with what its agent is doing: working, done, or waiting for you, and its question. Up and down move, `Enter` goes there, typing narrows the list, and the chosen window shows underneath. It opens even if you still hold `Ctrl`.
- **`Ctrl-b s` lists the sessions.** Before, it went to the next one; that's `Ctrl-b )` now, as in tmux.
- Every other default key of tmux 3.4 works too: rename (`,` `$`), the last window and pane (`l` `;`), layouts (`Alt-1` to `Alt-5`), resize (`Ctrl` or `Alt` with the arrows), swap and rotate (`{` `}` `Ctrl-o`), move a pane to its own window (`!`), pane numbers (`q`), paste (`]` `=`), find (`f`), menus (`<` `>`), suspend (`Ctrl-z`) and more. `Ctrl-b ?` lists them.
- `Ctrl-b :` runs tmux commands, with `Tab` to complete them.
- `Space`, `/`, `t`, `r` and `-` keep keeptty's meaning: the waiting agent, search, time travel, run again and split. `tmux_keys = true` in the settings gives them tmux's; keeptty's own then stay on `g`, `F`, `T` and `R`.
- Before it closes a pane or a window, keeptty says what still runs in it.
- `Ctrl-b C`, or `keeptty config edit`, opens your settings, points out mistakes and applies them.
- `[bind]` in the settings takes tmux's commands and any key (`C-Up`, `M-1`). `""` makes a key do nothing.

**Fixed**

- **A pane or session that a program opened from a Keyless pane with tmux's `split-window` or `new-session` wasn't Keyless.** That is how Claude opens its team's teammates. Such a pane saw your real keys if your shell sets them. It is Keyless now, like panes you split yourself.
- `keeptty config` in a pane used the default settings file even if keeptty was started with `KEEPTTY_CONFIG`.
- `break-pane` in a session with only one pane closed the session.

**Update**

```bash
curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh
keeptty upgrade
```

Your sessions and agents keep running. A pane that is already open keeps its Keyless state, so close and reopen the teammates' panes if you use Keyless.

## 0.2.1 (2026-12-26)

Found by testing undo with real Claude Code sessions.

**Fixed**

- **After a crash, a conversation could fail to resume,** if the crash came soon after Claude had started. When keeptty brought a pane back, it replayed the old output, answered the questions Claude had once asked the terminal, and typed those answers into the new shell: the resume command became `6cclaude --resume …`. The conversation wasn't lost (`claude --resume` still had it), but you had to resume it yourself.
- A second crash right after the first no longer loses which conversation ran in a pane.
- A resumed Claude keeps its tool lists (`--allowedTools`, `--disallowedTools`, `--tools`), `--setting-sources` and `--strict-mcp-config`. Before, it came back without them.
- Pressing Esc in Claude now ends the turn. Before, the pane stayed on "working", and what you edited yourself before your next prompt counted as the agent's work, so undo would have taken it back too.
- `keeptty undo` could offer an old turn you had already undone, when something else had deleted the same files since.

**Undo**

- What changes between turns is now a step of its own, called "in between": your own edits, or a command the agent left running in the background. Before, no step held such changes, so files deleted by a background command couldn't be put back. Undo names the step and never touches it by itself: `keeptty undo 14` puts it back.

**Update**

```bash
curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh
keeptty upgrade
```

Your sessions and agents keep running.

## 0.2.0 (2026-12-26)

**Undo what an agent did to your files.**

- `Ctrl-b u` lists every agent turn in a project, with your prompt and the files it changed. Put a whole turn back, only the files you choose, or go back to before a turn. `keeptty undo` and `keeptty redo` do the same from any shell, even when keeptty isn't running.
- It works whatever changed the files: an edit, `rm -rf`, a script. keeptty compares the project before and after each turn instead of trusting the agent's own list.
- Files that changed again later are left alone, unless you pass `--all`.
- **On by default.** keeptty keeps encrypted copies of the projects your agents work in: 7 days, up to 2 GB in all, in its own folder. Your git is never touched. `keeptty undo status` lists them, `keeptty undo forget` deletes them, and `undo.keep = false` in the settings turns it off.
- It covers files in the project folder. It doesn't cover databases, pushes, `node_modules`, build folders or single files over 20 MB. The agent isn't told about an undo, so tell it.

**Fixed**

- `keeptty upgrade` could end every session when the computer was busy or another keeptty command ran at the same moment: the new version saw the old one's socket and quit. The fix is in the version you move to, so upgrading from 0.1.0 to 0.2.0 has it.
- A window you typed in at the very moment of an upgrade stopped taking keys. Now nothing typed during an upgrade is lost. This fix is in the window itself, so it starts with windows you open with 0.2.0. If a window from 0.1.0 stops taking keys after the upgrade, close it and run `keeptty` again: your sessions are still there.

**Update**

```bash
curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh
keeptty upgrade
```

Agents that were already running keep going, and undo covers them from their next turn on.

## 0.1.0 (2026-12-22)

First release: sessions that survive a crash, exact Claude Code resume, the agent inbox, encrypted history with search and time travel, Keyless keys, agent teams as panes, an MCP server, live upgrade.
