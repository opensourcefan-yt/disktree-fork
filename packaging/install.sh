#!/bin/sh
# Install a SapiaOStree release: the binary, a desktop entry and an icon.
#
#   ./install.sh                  # into ~/.local, no root needed
#   sudo PREFIX=/usr/local ./install.sh
#
# The same three files `make install` puts in place, for a machine without a
# Rust toolchain.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
PREFIX=${PREFIX:-"$HOME/.local"}
BINDIR=${BINDIR:-"$PREFIX/bin"}
APPDIR=${APPDIR:-"$PREFIX/share/applications"}
ICONDIR=${ICONDIR:-"$PREFIX/share/icons/hicolor/scalable/apps"}
VERSION=$(cat "$here/VERSION")

install -d "$BINDIR" "$APPDIR" "$ICONDIR"
install -m755 "$here/sapiaostree" "$BINDIR/sapiaostree"
# The languages live beside the binary; that is where it looks first.
for file in "$here"/disktree.*.i18n.txt; do
    [ -e "$file" ] || continue
    install -m644 "$file" "$BINDIR/"
done
install -m644 "$here/sapiaostree.svg" "$ICONDIR/sapiaostree.svg"
sed -e "s|@BINDIR@|$BINDIR|" -e "s|@VERSION@|$VERSION|" \
    "$here/sapiaostree.desktop.in" > "$APPDIR/sapiaostree.desktop"
chmod 644 "$APPDIR/sapiaostree.desktop"
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPDIR" 2>/dev/null || true
fi

echo "installed SapiaOStree $VERSION:"
echo "  $BINDIR/sapiaostree"
echo "  $APPDIR/sapiaostree.desktop"
echo "  $ICONDIR/sapiaostree.svg"
case ":$PATH:" in
    *":$BINDIR:"*) ;;
    *) echo; echo "note: $BINDIR is not on PATH in this shell" ;;
esac
