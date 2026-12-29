#!/bin/sh
# Undo for Claude Code: hands each hook to keeptty, a small program on this computer
# (https://github.com/colorgpt/keeptty). It copies your project, encrypted, before and after
# every turn. Nothing is sent anywhere.
root=$(cd "$(dirname "$0")" && pwd)
k=
[ -f "$root/keeptty.path" ] && k=$(cat "$root/keeptty.path")
if [ ! -x "$k" ]; then
  k=
  for p in "$(command -v keeptty 2>/dev/null)" "$HOME/.local/bin/keeptty" "$HOME/.cargo/bin/keeptty" /opt/homebrew/bin/keeptty /usr/local/bin/keeptty; do
    [ -x "$p" ] && { k=$p; break; }
  done
fi
if [ "$1" = SessionStart ]; then
  # Say so once per conversation when undo can't work, instead of failing at every message.
  if [ -z "$k" ]; then
    echo '{"systemMessage":"Undo is not on yet: the keeptty add-on needs the keeptty program. Install it with:  curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh"}'
    exit 0
  elif ! "$k" undo hook check >/dev/null 2>&1; then
    echo '{"systemMessage":"Undo is not on yet: this keeptty is too old for the add-on. Update it with:  curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh"}'
    exit 0
  fi
fi
[ -n "$k" ] || exit 0
"$k" undo hook "$1" 2>/dev/null
exit 0
