---
description: Put back what your last turn changed (or list, show 12, 12 src/app.ts)
argument-hint: "[list | show N | N [files] | --since N]"
disable-model-invocation: true
---

keeptty's hook answers /keeptty:undo before it gets here, so if you are reading this, it did not run and nothing was changed.

Do not change any files. Tell the user, in one or two sentences: undo did not run. In a terminal, in this folder, `keeptty undo` does the same. If that command is missing, keeptty is installed with `curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh`; after that, start Claude Code again.
