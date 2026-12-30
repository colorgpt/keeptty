# keeptty: undo for Claude Code

`/keeptty:undo` puts back everything Claude's last turn changed in your project, whatever changed it: edits, `rm -rf`, `mv`, a script, a formatter, a subagent. `/keeptty:redo` takes that back.

```
/keeptty:undo                what the last turn changed
/keeptty:undo list           what each turn changed
/keeptty:undo show 12        step 12, line by line
/keeptty:undo 12 src/app.ts  only this file of step 12
/keeptty:undo --since 12     step 12 and everything after it
/keeptty:redo                take back the last undo
```

It works in any terminal. VS Code and the desktop app use the same plugins, but it hasn't been tested there yet.

## How it differs from /rewind

Claude Code's own `/rewind` restores files that Claude changed with its edit tools, and can rewind the conversation too. It leaves out files that only a shell command changed or deleted. keeptty copies the whole project before and after each turn, so it does. Files you changed yourself after the turn stay as they are, and undo tells you which.

## What it needs

The keeptty program, 0.4 or newer, on macOS or Linux:

```
curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh
```

Without it, this add-on does nothing and says so when Claude starts.

Claude Code before 2.1.335 lists the add-on as "failed to load", because it doesn't know one of its hooks (the one for `Esc`). Undo works there all the same. `keeptty undo on` in a terminal adds it without that hook.

## What it does on your computer

- When you send a message and when Claude finishes, a small program copies the files that changed. Your message isn't held up. Claude's first command waits for the copy, at most 4 seconds.
- The copies are encrypted, stay on this computer, and are deleted after 7 days (2 GB at most, for all projects). Nothing is sent anywhere.
- `/keeptty:undo` uses no tokens: the hook answers it before it reaches the model. With your next message, Claude is told which files are different now.

## What it can't bring back

Databases on a server, commits and pushes, sent mail, and anything outside the project folder. `node_modules`, build folders and files over 20 MB aren't copied. There is no undo in your home folder itself.

Source, tests and more: https://github.com/colorgpt/keeptty. License: MIT or Apache-2.0.
