#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${XDG_BIN_HOME:-}"
DATA_DIR="${XDG_DATA_HOME:-}"
CONFIG_DIR="${XDG_CONFIG_HOME:-}"
[[ "$BIN_DIR" == /* ]] || BIN_DIR="$HOME/.local/bin"
[[ "$DATA_DIR" == /* ]] || DATA_DIR="$HOME/.local/share"
[[ "$CONFIG_DIR" == /* ]] || CONFIG_DIR="$HOME/.config"
APP_DIR="$DATA_DIR/applications"
ICON_DIR="$DATA_DIR/icons/hicolor/scalable/apps"
AUTOSTART="$CONFIG_DIR/autostart/zervelith.desktop"
LEGACY_AUTOSTART="$CONFIG_DIR/autostart/tuf-helper.desktop"

BUILD=1
UNINSTALL=0

for arg in "$@"; do
    case "$arg" in
        --no-build) BUILD=0 ;;
        --uninstall) UNINSTALL=1 ;;
        -h|--help)
            cat <<'EOF'
Usage: ./scripts/install.sh [OPTIONS]

Install Zervelith for the current desktop user (binary, SVG icon, and desktop launcher).

Options:
  --no-build    Install existing target/release/zervelith without running cargo build
  --uninstall   Remove installed binary, icon, and desktop entry
  -h, --help    Show this help message
EOF
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 2
            ;;
    esac
done

refresh_caches() {
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -f -t "$DATA_DIR/icons/hicolor" >/dev/null 2>&1 || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
    fi
}

if [[ "$UNINSTALL" -eq 1 ]]; then
    if [[ -d "$APP_DIR" ]]; then
        exec 9>"$APP_DIR/.zervelith-install.lock"
        flock -x 9
    fi
    rm -f \
        "$BIN_DIR/zervelith" "$ICON_DIR/zervelith.svg" "$APP_DIR/zervelith.desktop" \
        "$BIN_DIR/tuf-gui" "$ICON_DIR/tuf-helper.svg" "$APP_DIR/tuf-helper.desktop"
    if [[ -f "$AUTOSTART" && ! -L "$AUTOSTART" ]] &&
        grep -Fxq 'X-Zervelith-Managed=true' "$AUTOSTART"; then
        rm -f -- "$AUTOSTART"
    fi
    if [[ -f "$LEGACY_AUTOSTART" && ! -L "$LEGACY_AUTOSTART" ]] &&
        grep -Fxq 'X-TUF-Helper-Managed=true' "$LEGACY_AUTOSTART"; then
        rm -f -- "$LEGACY_AUTOSTART"
    fi
    refresh_caches
    echo "Removed Zervelith from $BIN_DIR and $DATA_DIR."
    exit 0
fi

if [[ "$BIN_DIR" == *[[:cntrl:]]* ]]; then
    echo "The executable directory has control characters and cannot be used in a desktop entry." >&2
    exit 1
fi

# A desktop Exec value has a string escaping pass followed by argument quoting.
desktop_quote() {
    local value="$1" char i
    printf '"'
    for (( i=0; i<${#value}; i++ )); do
        char="${value:i:1}"
        case "$char" in
            \\) printf '%s' "\\\\\\\\" ;;
            '"'|'$'|'`') printf '%s%s' "\\\\" "$char" ;;
            '%') printf '%%%%' ;;
            *) printf '%s' "$char" ;;
        esac
    done
    printf '"'
}

if [[ "$BIN_DIR" == *[=%]* ]]; then
    # GIO looks up the executable before expanding %% and Exec forbids '='
    # in the executable token. Pass the path as a positional argument.
    # shellcheck disable=SC2016
    DESKTOP_EXEC='/bin/sh -c "exec \\"\\$0\\""'
    DESKTOP_EXEC+=" $(desktop_quote "$BIN_DIR/zervelith")"
else
    DESKTOP_EXEC="$(desktop_quote "$BIN_DIR/zervelith")"
fi

if [[ "$BUILD" -eq 1 ]]; then
    echo "Building Zervelith release binary..."
    (
        cd "$ROOT_DIR"
        if git diff --quiet HEAD 2>/dev/null; then
            ZERVELITH_BUILD_COMMIT="$(git rev-parse HEAD)"
            export ZERVELITH_BUILD_COMMIT
        fi
        cargo build --release -p zervelith --locked
    )
fi

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
[[ "$TARGET_DIR" == /* ]] || TARGET_DIR="$ROOT_DIR/$TARGET_DIR"
BIN_SRC="$TARGET_DIR/release/zervelith"
if [[ ! -x "$BIN_SRC" ]]; then
    echo "Release binary not found at $BIN_SRC. Run without --no-build first." >&2
    exit 1
fi

install -d "$BIN_DIR" "$ICON_DIR" "$APP_DIR"
exec 9>"$APP_DIR/.zervelith-install.lock"
flock -x 9

destinations=("$BIN_DIR/zervelith" "$ICON_DIR/zervelith.svg" "$APP_DIR/zervelith.desktop")
staging=()
replaced=0
complete=false

finish_install() {
    local result="$?" i
    if [[ "$complete" == false ]]; then
        for (( i=replaced-1; i>=0; i-- )); do
            if [[ -e "${staging[i]}/old" || -L "${staging[i]}/old" ]]; then
                if ! mv -fT -- "${staging[i]}/old" "${destinations[i]}"; then
                    echo "Could not restore ${destinations[i]}. Backup retained at ${staging[i]}/old." >&2
                    unset 'staging[i]'
                    result=1
                fi
            else
                rm -f -- "${destinations[i]}" || result=1
            fi
        done
    fi
    for dir in "${staging[@]}"; do
        rm -rf -- "$dir"
    done
    return "$result"
}

trap finish_install EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

for destination in "${destinations[@]}"; do
    if [[ -d "$destination" ]]; then
        echo "Cannot replace directory $destination." >&2
        exit 1
    fi
    pending="$(mktemp -d "${destination%/*}/.zervelith.XXXXXXXX")"
    staging+=("$pending")
    if [[ -e "$destination" || -L "$destination" ]]; then
        cp -a -- "$destination" "$pending/old"
    fi
done

install -m 0755 "$BIN_SRC" "${staging[0]}/new"
if command -v strip >/dev/null 2>&1; then
    strip -s "${staging[0]}/new" 2>/dev/null || true
fi

install -m 0644 "$ROOT_DIR/assets/zervelith.svg" "${staging[1]}/new"
while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" == Exec=* ]]; then
        printf 'Exec=%s\n' "$DESKTOP_EXEC"
    else
        printf '%s\n' "$line"
    fi
done < "$ROOT_DIR/packaging/zervelith.desktop" > "${staging[2]}/zervelith.desktop"
chmod 0644 "${staging[2]}/zervelith.desktop"
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "${staging[2]}/zervelith.desktop"
fi

staged_files=("${staging[0]}/new" "${staging[1]}/new" "${staging[2]}/zervelith.desktop")
for i in "${!destinations[@]}"; do
    replaced=$((i+1))
    mv -fT -- "${staged_files[i]}" "${destinations[i]}"
done
complete=true
rm -f "$BIN_DIR/tuf-gui" "$ICON_DIR/tuf-helper.svg" "$APP_DIR/tuf-helper.desktop"
refresh_caches

echo "Installed Zervelith to $BIN_DIR/zervelith"
echo "Launcher installed at $APP_DIR/zervelith.desktop"
if ! ls /dev/i2c-* >/dev/null 2>&1; then
    echo "Note: No /dev/i2c-* devices detected. Load 'i2c-dev' (sudo modprobe i2c-dev) for external DDC/CI monitors."
elif [[ ! -w /dev/i2c-0 ]] && ! sh -c 'for f in /dev/i2c-*; do [ -w "$f" ] && exit 0; done; exit 1' 2>/dev/null; then
    echo "Note: For non-root DDC/CI monitor control, install the bundled udev rule:"
    echo "  sudo cp \"$ROOT_DIR/packaging/60-ddcci-linux-i2c.rules\" /etc/udev/rules.d/"
    echo "  sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=i2c-dev"
fi
