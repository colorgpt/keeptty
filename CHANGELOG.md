# Changes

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
