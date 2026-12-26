# Changes

## 0.2.0 (2026-12-26)

**Undo what an agent did to your files.**

- `Ctrl-b u` lists every agent turn in a project, with your prompt and the files it changed. Put a whole turn back, only the files you choose, or go back to before a turn. `keeptty undo` and `keeptty redo` do the same from any shell, even when keeptty isn't running.
- It works whatever changed the files: an edit, `rm -rf`, a script. keeptty compares the project before and after each turn instead of trusting the agent's own list.
- Files that changed again later are left alone, unless you pass `--all`.
- **On by default.** keeptty keeps encrypted copies of the projects your agents work in: 7 days, up to 2 GB in all, in its own folder. Your git is never touched. `keeptty undo status` lists them, `keeptty undo forget` deletes them, and `undo.keep = false` in the settings turns it off.
- It covers files in the project folder. It doesn't cover databases, pushes, `node_modules`, build folders or single files over 20 MB. The agent isn't told about an undo, so tell it.

**Fixed**

- `keeptty upgrade` could end every session when the computer was busy or another keeptty command ran at the same moment: the new version saw the old one's socket and quit. If you have 0.1.0, install 0.2.0 first and then run `keeptty upgrade`; the fix is in the version you move to.

**Update**

```bash
curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh
keeptty upgrade
```

Agents that were already running keep going, and undo covers them from their next turn on.

## 0.1.0 (2026-12-22)

First release: sessions that survive a crash, exact Claude Code resume, the agent inbox, encrypted history with search and time travel, Keyless keys, agent teams as panes, an MCP server, live upgrade.
