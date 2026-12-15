#!/bin/sh
# Install Blazar for the current user: binary, icon and .desktop entry.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary="$root/target/release/blazar"
"$root/scripts/cargo.sh" build --release

bin_dir="${BIN_DIR:-$HOME/.local/bin}"
data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
mkdir -p "$bin_dir" "$data_dir/icons/hicolor/scalable/apps" "$data_dir/applications"
install -m 0755 "$binary" "$bin_dir/blazar"
install -m 0644 "$root/assets/blazar.svg" "$data_dir/icons/hicolor/scalable/apps/blazar.svg"

cat > "$data_dir/applications/blazar.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Blazar
Comment=Терминал с SSH-профилями, хуками, макросами и записью evidence
Exec=$bin_dir/blazar
Icon=blazar
Terminal=false
Categories=Development;TerminalEmulator;
StartupNotify=true
EOF

echo "Installed: $bin_dir/blazar"
echo "Desktop entry: $data_dir/applications/blazar.desktop"
case ":$PATH:" in
    *":$bin_dir:"*) ;;
    *) echo "Note: $bin_dir is not in PATH. Add it or use the absolute path." ;;
esac
