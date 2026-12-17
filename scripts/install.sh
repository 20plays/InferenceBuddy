#!/bin/sh
# InferenceBuddy installer: puts the app and its background service in your home folder.
# No root needed.
#
#   curl -fsSL https://github.com/20plays/InferenceBuddy/releases/latest/download/install.sh | sh
#   ... | sh -s -- --server      # a headless machine: only the service, started now
#   ... | sh -s -- --uninstall   # remove the programs (keeps your data and friends)
#
# Programs go to ~/.local/lib/inferencebuddy (linked from ~/.local/bin). An install.json
# there lets ibd update itself later; see docs/install.md. On a Mac (Apple silicon) the same
# command also makes ~/Applications/InferenceBuddy.app, which opens the app.
set -eu

REPO_URL="https://github.com/20plays/InferenceBuddy/releases"
BASE="${IB_BASE_URL:-$REPO_URL/latest/download}"
DIR="${IB_INSTALL_DIR:-$HOME/.local/lib/inferencebuddy}"
BIN="$HOME/.local/bin"
APPS="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
ICONS="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
UNIT_MARK="# Written by the InferenceBuddy installer."

mode=desktop
for a in "$@"; do
    case "$a" in
        --server) mode=server ;;
        --uninstall) mode=uninstall ;;
        --version=*) BASE="$REPO_URL/download/v${a#--version=}" ;;
        -h|--help) sed -n '2,10p' "$0" 2>/dev/null || true; exit 0 ;;
        *) echo "unknown option: $a" >&2; exit 2 ;;
    esac
done

os=$(uname -s)
case "$os" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
esac

say() { printf '%s\n' "$*"; }
die() { printf 'install: %s\n' "$*" >&2; exit 1; }
has_systemd() { [ -z "${IB_NO_SYSTEMD:-}" ] && command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; }

if [ "$mode" = uninstall ]; then
    if has_systemd; then
        systemctl --user disable --now ibd.service >/dev/null 2>&1 || true
    fi
    for f in "$UNIT_DIR/ibd.service"; do
        if [ -f "$f" ] && head -n1 "$f" | grep -q "^# Written by the InferenceBuddy"; then rm -f "$f"; fi
    done
    rm -f "$BIN/ibd" "$BIN/inferencebuddy" "$APPS/inferencebuddy.desktop" "$ICONS/inferencebuddy.svg"
    if [ "$os" = macos ]; then
        plist="$HOME/Library/LaunchAgents/app.inferencebuddy.ibd.plist"
        launchctl bootout "gui/$(id -u)/app.inferencebuddy.ibd" >/dev/null 2>&1 || true
        if [ -f "$plist" ] && grep -q "Written by the InferenceBuddy app" "$plist"; then rm -f "$plist"; fi
        rm -rf "$HOME/Applications/InferenceBuddy.app"
        data="~/Library/Application Support/inferencebuddy"
    else
        data="~/.local/share/inferencebuddy"
    fi
    rm -rf "$DIR"
    say "InferenceBuddy is removed. Your data (friends, settings, history) is still in $data; delete that folder too to forget everything."
    exit 0
fi

case "$os" in
    linux|macos) ;;
    *) die "InferenceBuddy runs on Linux and macOS here (on Windows, use the installer from the website)." ;;
esac
case "$(uname -m)" in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) die "there's no build for $(uname -m) yet." ;;
esac
[ "$os" = macos ] && [ "$arch" != aarch64 ] && die "on a Mac, InferenceBuddy needs Apple silicon (M1 or newer); Intel Macs aren't supported."
if command -v sha256sum >/dev/null 2>&1; then
    sha() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
    sha() { shasum -a 256 "$1" | awk '{print $1}'; }
else
    die "sha256sum (or shasum) is missing."
fi
if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
else
    die "needs curl or wget."
fi

progs="ibd"
[ "$mode" = desktop ] && progs="ibd inferencebuddy"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
say "Downloading InferenceBuddy for $arch…"
fetch "$BASE/SHA256SUMS" "$tmp/SHA256SUMS" || die "couldn't download from $BASE"
for p in $progs; do
    f="$p-$arch-$os"
    fetch "$BASE/$f" "$tmp/$f" || die "couldn't download $f"
    want=$(awk -v f="$f" '$2 == f || $2 == "*"f {print $1}' "$tmp/SHA256SUMS")
    got=$(sha "$tmp/$f")
    [ -n "$want" ] && [ "$want" = "$got" ] || die "$f doesn't match the release's checksum; not installing it."
    chmod 755 "$tmp/$f"
done
version=$("$tmp/ibd-$arch-$os" --version 2>/dev/null | awk '{print $2}') || die "the downloaded ibd doesn't run here."

mkdir -p "$DIR" "$BIN"
for p in $progs; do
    # Rename over the old one, so a running copy keeps working until it restarts.
    cp "$tmp/$p-$arch-$os" "$DIR/.$p.new"
    mv -f "$DIR/.$p.new" "$DIR/$p"
    ln -sf "$DIR/$p" "$BIN/$p"
done
files=$(for p in $progs; do printf '"%s",' "$p"; done)
printf '{\n  "files": [%s],\n  "version": "%s"\n}\n' "${files%,}" "$version" > "$DIR/install.json"

if [ "$mode" = desktop ] && [ "$os" = macos ]; then
    # A small app bundle that starts the real program, so InferenceBuddy shows up in
    # Launchpad and Spotlight and has its own Dock icon. Updates replace the program it
    # starts, not the bundle.
    APP="$HOME/Applications/InferenceBuddy.app"
    mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
    cat > "$APP/Contents/MacOS/InferenceBuddy" <<LAUNCHEOF
#!/bin/sh
exec "$DIR/inferencebuddy" "\$@"
LAUNCHEOF
    chmod 755 "$APP/Contents/MacOS/InferenceBuddy"
    cat > "$APP/Contents/Info.plist" <<PLISTEOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>InferenceBuddy</string>
  <key>CFBundleDisplayName</key><string>InferenceBuddy</string>
  <key>CFBundleIdentifier</key><string>app.inferencebuddy.app</string>
  <key>CFBundleExecutable</key><string>InferenceBuddy</string>
  <key>CFBundleIconFile</key><string>InferenceBuddy</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLISTEOF
    # The icon is optional: if it can't be fetched or converted the app just has a plain one.
    if fetch "$BASE/inferencebuddy-icon.png" "$tmp/icon.png" 2>/dev/null && command -v sips >/dev/null 2>&1; then
        sips -s format icns "$tmp/icon.png" --out "$APP/Contents/Resources/InferenceBuddy.icns" >/dev/null 2>&1 || true
    fi
    say ""
    say "InferenceBuddy $version is installed. Opening it now; later, find it in Launchpad or Spotlight."
    say "To have it start when you log in, turn that on in the app's Settings."
    # Opening it for them is one step less; skipped when testing the script itself.
    [ -n "${IB_NO_OPEN:-}" ] || open "$APP" >/dev/null 2>&1 || true
elif [ "$mode" = desktop ]; then
    mkdir -p "$APPS" "$ICONS"
    cat > "$ICONS/inferencebuddy.svg" <<'SVG'
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512">
  <rect width="512" height="512" rx="116" fill="#3a63f0"/>
  <circle cx="256" cy="256" r="138" fill="none" stroke="#ffffff" stroke-opacity="0.4" stroke-width="28"/>
  <circle cx="158.4" cy="158.4" r="42" fill="#ffffff"/>
  <circle cx="353.6" cy="353.6" r="42" fill="#ffffff"/>
  <path d="M276 156 202 270h58l-22 86 74-116h-58z" fill="#ffffff" stroke="#ffffff" stroke-width="12" stroke-linejoin="round"/>
</svg>
SVG
    cat > "$APPS/inferencebuddy.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=InferenceBuddy
Comment=Share your idle AI machine with friends
Exec=$DIR/inferencebuddy
Icon=inferencebuddy
StartupWMClass=inferencebuddy
Categories=Network;Utility;
EOF
    # ibd starts with the desktop session, so "share when idle" works without anyone turning
    # it on. It is the same unit the app writes (and can switch off in Settings).
    unit="$UNIT_DIR/ibd.service"
    APP_MARK="# Written by the InferenceBuddy app."
    if [ -f "$unit" ] && ! head -n1 "$unit" | grep -q "^$APP_MARK" && ! head -n1 "$unit" | grep -q "^$UNIT_MARK"; then
        say "Leaving your own $unit as it is; point its ExecStart at $DIR/ibd run."
    elif has_systemd; then
        mkdir -p "$UNIT_DIR"
        cat > "$unit" <<UNITEOF
$APP_MARK
[Unit]
Description=InferenceBuddy (share idle AI compute with friends)
PartOf=graphical-session.target
After=graphical-session.target network-online.target

[Service]
ExecStart=$DIR/ibd run
Restart=on-failure
RestartSec=10
KillMode=mixed
TimeoutStopSec=60
LimitCORE=0
MemorySwapMax=0
NoNewPrivileges=true

[Install]
WantedBy=graphical-session.target
UNITEOF
        systemctl --user daemon-reload || true
        # Turn it on the first time only, so a choice made later in the app is kept.
        if [ ! -e "$DIR/.autostart-set" ]; then
            systemctl --user enable ibd.service >/dev/null 2>&1 || true
            : > "$DIR/.autostart-set"
        fi
        if systemctl --user is-enabled --quiet ibd.service 2>/dev/null || systemctl --user is-active --quiet ibd.service; then
            systemctl --user restart ibd.service || true
        fi
    fi
    say ""
    say "InferenceBuddy $version is installed. Open it from your app menu (or run: $DIR/inferencebuddy)."
elif [ "$os" = macos ]; then
    say ""
    say "ibd $version is installed. Start it with: $DIR/ibd run"
    say "Make it one of your machines: in the app on your desktop, open Your machines → Add a machine,"
    say "then run here: $BIN/ibd join <code>"
else
    unit="$UNIT_DIR/ibd.service"
    if [ -f "$unit" ] && ! head -n1 "$unit" | grep -q "^$UNIT_MARK"; then
        say "Leaving your own $unit as it is; point its ExecStart at $DIR/ibd run."
    elif has_systemd; then
        mkdir -p "$UNIT_DIR"
        cat > "$unit" <<EOF
$UNIT_MARK
[Unit]
Description=InferenceBuddy (share idle AI compute with friends)
After=network-online.target

[Service]
ExecStart=$DIR/ibd run
Restart=on-failure
RestartSec=10
KillMode=mixed
TimeoutStopSec=60
LimitCORE=0
MemorySwapMax=0
NoNewPrivileges=true

[Install]
WantedBy=default.target
EOF
        systemctl --user daemon-reload
        systemctl --user enable ibd.service >/dev/null 2>&1
        systemctl --user restart ibd.service
        running=" and running"
    else
        say "No systemd user session here: run '$DIR/ibd run' yourself (without it ibd can't keep the model out of swap, and won't share)."
    fi
    say ""
    say "ibd $version is installed${running:-}."
    if command -v loginctl >/dev/null 2>&1 && ! loginctl show-user "$(id -un)" -p Linger 2>/dev/null | grep -q yes; then
        # So it keeps running when nobody is logged in.
        if loginctl enable-linger "$(id -un)" 2>/dev/null; then
            say "Turned on keep-running-after-logout for you."
        else
            say "Couldn't turn on keep-running-after-logout without a password; ask an administrator to run: loginctl enable-linger $(id -un)"
        fi
    fi
    say "Make it one of your machines: in the app on your desktop, open Your machines → Add a machine,"
    say "then run here: $BIN/ibd join <code>"
fi
case ":$PATH:" in *":$BIN:"*) ;; *) say "(Add $BIN to your PATH to run ibd by name.)" ;; esac
