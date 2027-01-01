#!/bin/sh
# Install one shared, versioned Linux executable. No privilege or service changes.
set -eu
version=0.7.0
bin=linux-desktop-mcp
dir=${LDM_BIN_DIR:-"$HOME/.local/bin"}
dest=$dir/$bin
case ${1:-} in
  --from) [ "$#" -eq 2 ] || exit 2 ;;
  '') if command -v "$bin" >/dev/null && [ "$("$bin" --version)" = "$bin $version" ]; then
        echo "Reusing $(command -v "$bin")"; exit 0
      fi ;;
  *) echo "Usage: $0 [--from /path/to/trusted/binary]" >&2; exit 2 ;;
esac
mkdir -p "$dir"
tmp=$(mktemp -d "$dir/.ldm.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
if [ "$#" -eq 2 ]; then
  cp -- "$2" "$tmp/$bin"
else
  [ "$(uname -sm)" = "Linux x86_64" ] || { echo "Build from source on this platform" >&2; exit 1; }
  url=https://github.com/Mayaskara25/linux-computer-use-mcp/releases/download/v$version
  file=$bin-x86_64-unknown-linux-gnu.tar.gz
  (
    cd "$tmp"
    for f in "$file" "$file.sha256"; do
      curl --proto '=https' --proto-redir '=https' -fsSL "$url/$f" -o "$f"
    done
    hash=$(sha256sum "$file")
    [ "$hash" = "$(cat "$file.sha256")" ] || { echo "Checksum mismatch" >&2; exit 1; }
    tar -xOzf "$file" "$bin" > "$bin"
  )
fi
chmod 755 "$tmp/$bin"
[ "$("$tmp/$bin" --version)" = "$bin $version" ] || { echo "Unexpected binary version" >&2; exit 1; }
if [ -e "$dest" ]; then
  backup=$(mktemp "$dir/.ldm-backup.XXXXXXXX")
  cp -p -- "$dest" "$backup"
  echo "Previous binary saved at $backup"
fi
mv -fT -- "$tmp/$bin" "$dest"
echo "Installed $dest. Put $dir first on your client's PATH, then run linux-desktop-mcp doctor."
