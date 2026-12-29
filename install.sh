#!/bin/sh
# Install the latest keeptty release binary.
#
#   curl -fsSL https://raw.githubusercontent.com/colorgpt/keeptty/main/install.sh | sh
#
# Puts `keeptty` in ~/.local/bin (or $KEEPTTY_INSTALL_DIR). No sudo, nothing else is changed.
set -eu

repo="colorgpt/keeptty"
dir="${KEEPTTY_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-gnu ;;
  *) echo "keeptty: no prebuilt binary for $(uname -s); try: cargo install --git https://github.com/$repo" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64 | aarch64) arch=aarch64 ;;
  x86_64 | amd64) arch=x86_64 ;;
  *) echo "keeptty: no prebuilt binary for $(uname -m)" >&2; exit 1 ;;
esac
target="$arch-$os"

tag=$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)
[ -n "$tag" ] || { echo "keeptty: couldn't find the latest release" >&2; exit 1; }

name="keeptty-$tag-$target"
url="https://github.com/$repo/releases/download/$tag/$name.tar.gz"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

echo "Downloading keeptty $tag for $target"
curl -fsSL "$url" -o "$tmp/$name.tar.gz"
curl -fsSL "$url.sha256" -o "$tmp/$name.tar.gz.sha256"
(cd "$tmp" && if command -v sha256sum >/dev/null 2>&1; then sha256sum -c "$name.tar.gz.sha256"; else shasum -a 256 -c "$name.tar.gz.sha256"; fi) >/dev/null \
  || { echo "keeptty: checksum mismatch, not installing" >&2; exit 1; }
tar xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$dir"
mv "$tmp/$name/keeptty" "$dir/keeptty"
chmod +x "$dir/keeptty"
echo "Installed $dir/keeptty"
echo "Run it:                                  keeptty"
echo "Or only undo, for Claude Code anywhere:  keeptty undo on"
case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "Add $dir to your PATH to run it as \`keeptty\`." ;;
esac
