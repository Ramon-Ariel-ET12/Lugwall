#!/usr/bin/env bash
# Install Lugwall from a published binary or from upstream master, validate the
# candidate release binary with the production performance audit, and only then
# install the package and start the installed daemon.
#
# Usage: scripts/setup.sh bin
#        scripts/setup.sh git
#
#   bin  install the latest published binary through packaging/aur/lugwall-bin
#        (no compilation; the release asset is fetched by makepkg).
#   git  build and install packaging/aur/lugwall-git from upstream master
#        (release build only, performed by the PKGBUILD).
#
# The script never creates or overwrites ~/.config/lugwall. It requires an
# existing, valid production configuration (config.toml) and wallpapers.
set -Eeuo pipefail

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
KEEP_BUILD=0

usage() {
    sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
}

say() { printf 'setup: %s\n' "$*"; }
warn() { printf 'setup: warning: %s\n' "$*" >&2; }
die() { printf 'setup: error: %s\n' "$*" >&2; exit 1; }

if [ "$#" -ne 1 ]; then
    usage >&2
    exit 2
fi
MODE=$1
case "$MODE" in
    bin|git) ;;
    -h|--help)
        usage
        exit 0
        ;;
    *)
        printf "setup: unknown source '%s' (expected bin or git)\n" "$MODE" >&2
        exit 2
        ;;
esac

if [ "${EUID:-$(id -u)}" -eq 0 ]; then
    die "run as your normal user, not root (makepkg refuses root; sudo is used only for pacman)"
fi

if [ ! -r /etc/os-release ]; then
    die "unsupported environment: /etc/os-release is missing"
fi
# shellcheck disable=SC1091
. /etc/os-release
if ! [[ " ${ID:-} ${ID_LIKE:-} " == *" arch "* ]]; then
    die "unsupported distribution '${PRETTY_NAME:-unknown}': this script supports Arch Linux and Arch-like systems with pacman/makepkg"
fi

for cmd in pacman makepkg sudo python3 tar zstd fakeroot; do
    command -v "$cmd" >/dev/null 2>&1 || die "required command '$cmd' is missing (install base-devel and zstd)"
done
if [ "$MODE" = "git" ]; then
    for cmd in git cargo rustc cc; do
        command -v "$cmd" >/dev/null 2>&1 || die "required command '$cmd' is missing for git mode (install rust and base-devel)"
    done
fi

PKG_NAME="lugwall-$MODE"
PKG_DIR="$ROOT/packaging/aur/$PKG_NAME"
for required in \
    "$ROOT/Cargo.toml" "$ROOT/Cargo.lock" \
    "$PKG_DIR/PKGBUILD" "$PKG_DIR/lugwall.install" \
    "$ROOT/packaging/lugwall.service" \
    "$ROOT/README.md" "$ROOT/CHANGELOG.md" "$ROOT/LICENSE-MIT" \
    "$ROOT/scripts/audit/main.py"
do
    [ -e "$required" ] || die "missing required source path: $required"
done
grep -q "^pkgname=$PKG_NAME\$" "$PKG_DIR/PKGBUILD" \
    || die "unexpected pkgname in $PKG_DIR/PKGBUILD (expected $PKG_NAME)"

# -- configuration -----------------------------------------------------------
if [ -n "${LUGWALL_CONFIG:-}" ]; then
    CONFIG_PATH=$LUGWALL_CONFIG
else
    CONFIG_HOME=${XDG_CONFIG_HOME:-$HOME/.config}
    CONFIG_PATH="$CONFIG_HOME/lugwall/config.toml"
fi
case "$CONFIG_PATH" in
    "~/"*) CONFIG_PATH="$HOME/${CONFIG_PATH#\~/}" ;;
esac
if [ ! -f "$CONFIG_PATH" ]; then
    die "missing Lugwall configuration: $CONFIG_PATH
Create ~/.config/lugwall/config.toml first (see /usr/share/doc/lugwall/config.toml.example
or packaging/config.toml.example). This script will not create or overwrite it."
fi
if [ ! -s "$CONFIG_PATH" ]; then
    die "Lugwall configuration is empty: $CONFIG_PATH (refusing to create a misleading default)"
fi
if ! python3 - "$CONFIG_PATH" <<'PY'
import sys, tomllib
from pathlib import Path
path = Path(sys.argv[1])
try:
    data = tomllib.loads(path.read_text(encoding="utf-8"))
except Exception as exc:
    print(f"setup: invalid configuration {path}: {exc}", file=sys.stderr)
    sys.exit(1)
if not isinstance(data, dict) or not data:
    print(f"setup: configuration {path} is not a usable Lugwall table", file=sys.stderr)
    sys.exit(1)
templates = data.get("templates")
if templates is not None and not isinstance(templates, dict):
    print(f"setup: [templates] must be a table in {path}", file=sys.stderr)
    sys.exit(1)
palette = data.get("palette", {})
if isinstance(palette, dict):
    contrast = palette.get("contrast", 0.0)
    if not isinstance(contrast, (int, float)) or not (-1.0 <= float(contrast) <= 1.0):
        print(f"setup: invalid palette.contrast in {path}: {contrast!r}", file=sys.stderr)
        sys.exit(1)
PY
then
    die "Lugwall configuration is not usable: $CONFIG_PATH
Fix or replace the file manually; no default configuration was written."
fi
say "configuration: $CONFIG_PATH"

# -- privileges --------------------------------------------------------------
sudo_args=()
if [ -n "${SUDO_ASKPASS:-}" ]; then
    sudo_args=(-A)
fi
run_privileged() {
    if [ "${EUID:-$(id -u)}" -eq 0 ]; then
        "$@"
    else
        sudo "${sudo_args[@]}" "$@"
    fi
}
authenticate_sudo() {
    if [ "${EUID:-$(id -u)}" -eq 0 ]; then
        return 0
    fi
    sudo "${sudo_args[@]}" -v
}

# -- dependencies through pacman --------------------------------------------
missing_pkgs=()
for dep in glibc libgcc ffmpeg git zstd fakeroot curl python; do
    if ! pacman -T "$dep" >/dev/null 2>&1; then
        case "$dep" in
            git) missing_pkgs+=("git") ;;
            *) missing_pkgs+=("$dep") ;;
        esac
    fi
done
if ! pacman -T base-devel >/dev/null 2>&1; then
    missing_pkgs+=("base-devel")
fi
if [ "${#missing_pkgs[@]}" -gt 0 ]; then
    mapfile -t install_pkgs < <(printf '%s\n' "${missing_pkgs[@]}" | sort -u)
    say "installing missing package dependencies: ${install_pkgs[*]}"
    authenticate_sudo || die "sudo authentication is required to install missing dependencies"
    run_privileged pacman -S --needed --noconfirm "${install_pkgs[@]}"
fi

# -- build the package WITHOUT installing it yet -----------------------------
build_root=$(mktemp -d "${TMPDIR:-/tmp}/lugwall-setup-${MODE}.XXXXXX")
cleanup() {
    if [ "$KEEP_BUILD" -eq 1 ]; then
        warn "kept build directory: $build_root"
    else
        rm -rf "$build_root"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

pkgbuild_dir="$build_root/pkgsrc"
mkdir -p "$pkgbuild_dir"
cp "$PKG_DIR/PKGBUILD" "$PKG_DIR/lugwall.install" "$pkgbuild_dir/"
say "building $PKG_NAME package from the repository PKGBUILD (not installing yet)"
(
    cd "$pkgbuild_dir"
    makepkg --noconfirm --force
)
pkgfile=$(find "$build_root" -maxdepth 1 -type f -name "$PKG_NAME-*.pkg.tar.*" | sort | head -n 1)
[ -n "$pkgfile" ] && [ -f "$pkgfile" ] || die "makepkg did not produce a $PKG_NAME package"
built_pkg=$(pacman -Qp "$pkgfile" | awk '{print $1}')
built_version=$(pacman -Qp "$pkgfile" | awk '{print $2}')
[ "$built_pkg" = "$PKG_NAME" ] || die "built package is '$built_pkg', expected '$PKG_NAME'"
say "built package: $(basename "$pkgfile") ($built_version)"

# Extract the exact candidate production binary to ./target/release/lugwall so
# the audit measures the bytes the package will install, not a stale build.
extract_dir="$build_root/extract"
mkdir -p "$extract_dir" "$ROOT/target/release"
tar --zstd -xf "$pkgfile" -C "$extract_dir" usr/bin/lugwall \
    || die "built package does not contain usr/bin/lugwall"
install -m755 "$extract_dir/usr/bin/lugwall" "$ROOT/target/release/lugwall"
[ -x "$ROOT/target/release/lugwall" ] || die "candidate binary is not executable"
candidate_version=$("$ROOT/target/release/lugwall" --version)
[ -n "$candidate_version" ] || die "candidate binary does not report a version"
say "candidate production binary: $ROOT/target/release/lugwall ($candidate_version)"

# -- production performance audit (before install and daemon restart) --------
say "running production performance audit against the real configuration"
set +e
python3 "$ROOT/scripts/audit/main.py" --binary "$ROOT/target/release/lugwall"
audit_status=$?
set -e
if [ "$audit_status" -ne 0 ]; then
    warn "production audit failed (exit $audit_status); the candidate package was NOT installed"
    warn "the previously installed package (if any) is unchanged and its daemon is stopped"
    die "setup aborted before installation: production performance audit failed"
fi
say "production performance audit PASSED"

# Stop the validated audit daemon cleanly before replacing the installed files.
daemon_pids() {
    local d pid cmd
    for d in /proc/[0-9]*; do
        [ -r "$d/cmdline" ] || continue
        pid=${d##*/}
        [ "$pid" = "$$" ] && continue
        cmd=$(tr '\0' ' ' < "$d/cmdline" 2>/dev/null || true)
        case " $cmd " in
            *"/lugwall __daemon "*|*" lugwall __daemon "*|*"lugwall __daemon --foreground"*) printf '%s\n' "$pid" ;;
        esac
    done
}
if [ -n "$(daemon_pids || true)" ]; then
    say "stopping audit daemon before package installation"
    "$ROOT/target/release/lugwall" daemon stop >/dev/null 2>&1 || true
    for _ in $(seq 1 120); do
        [ -z "$(daemon_pids || true)" ] && break
        sleep 0.1
    done
    if [ -n "$(daemon_pids || true)" ]; then
        while IFS= read -r pid; do
            [ -n "$pid" ] && kill -TERM "$pid" 2>/dev/null || true
        done <<< "$(daemon_pids || true)"
        for _ in $(seq 1 60); do
            [ -z "$(daemon_pids || true)" ] && break
            sleep 0.1
        done
    fi
    if [ -n "$(daemon_pids || true)" ]; then
        while IFS= read -r pid; do
            [ -n "$pid" ] && kill -KILL "$pid" 2>/dev/null || true
        done <<< "$(daemon_pids || true)"
        sleep 0.3
    fi
fi

# -- install the validated package ------------------------------------------
authenticate_sudo || die "sudo authentication is required to install the package"
other_name="lugwall-git"
[ "$MODE" = "git" ] && other_name="lugwall-bin"
if pacman -Q "$other_name" >/dev/null 2>&1; then
    say "removing conflicting package $other_name"
    run_privileged pacman -Rns --noconfirm "$other_name"
fi
say "installing $(basename "$pkgfile")"
run_privileged pacman -U --noconfirm "$pkgfile"

installed_line=$(pacman -Q "$PKG_NAME") || die "$PKG_NAME is not installed after pacman -U"
installed_version=$(awk '{print $2}' <<< "$installed_line")
[ "$installed_version" = "$built_version" ] \
    || die "installed version mismatch: '$installed_version' != '$built_version'"
[ -x /usr/bin/lugwall ] || die "installed binary /usr/bin/lugwall is missing or not executable"
owned_by=$(pacman -Qo /usr/bin/lugwall 2>&1 || true)
[[ "$owned_by" == *"owned by $PKG_NAME"* ]] \
    || die "/usr/bin/lugwall is not owned by $PKG_NAME: $owned_by"
candidate_sha=$(sha256sum "$ROOT/target/release/lugwall" | awk '{print $1}')
installed_sha=$(sha256sum /usr/bin/lugwall | awk '{print $1}')
[ "$candidate_sha" = "$installed_sha" ] \
    || die "installed /usr/bin/lugwall differs from the audited candidate binary"
say "installed $installed_line (verified against audited candidate)"

# -- start/restart through the detected session integration ------------------
SYSTEMD_ENABLED=0
if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    if systemctl --user is-enabled --quiet lugwall.service 2>/dev/null; then
        SYSTEMD_ENABLED=1
    fi
fi

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
[ -d "$XDG_RUNTIME_DIR" ] || die "XDG_RUNTIME_DIR does not exist: $XDG_RUNTIME_DIR"
if [ -z "${WAYLAND_DISPLAY:-}" ]; then
    for sock in "$XDG_RUNTIME_DIR"/wayland-*; do
        if [ -S "$sock" ]; then
            WAYLAND_DISPLAY=$(basename "$sock")
            export WAYLAND_DISPLAY
            break
        fi
    done
fi
if [ -z "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
    for dir in "$XDG_RUNTIME_DIR"/hypr/*; do
        if [ -d "$dir" ] && [ -S "$dir/.socket.sock" ]; then
            HYPRLAND_INSTANCE_SIGNATURE=$(basename "$dir")
            export HYPRLAND_INSTANCE_SIGNATURE
            break
        fi
    done
fi
[ -n "${WAYLAND_DISPLAY:-}" ] || die "WAYLAND_DISPLAY is not set and no Wayland socket was found in $XDG_RUNTIME_DIR"

if [ -n "$(daemon_pids || true)" ]; then
    die "a Lugwall daemon is still running before start: $(daemon_pids | tr '\n' ' ')"
fi

if [ "$SYSTEMD_ENABLED" -eq 1 ]; then
    say "starting via systemd user unit lugwall.service"
    systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE XDG_RUNTIME_DIR 2>/dev/null || true
    systemctl --user restart lugwall.service || die "failed to restart lugwall.service"
    for _ in $(seq 1 150); do
        if systemctl --user is-active --quiet lugwall.service \
            && /usr/bin/lugwall status --json >/dev/null 2>&1; then
            break
        fi
        sleep 0.1
    done
    systemctl --user is-active --quiet lugwall.service \
        || die "lugwall.service is not active after restart; check: journalctl --user -u lugwall.service -n 50"
else
    say "starting installed daemon via /usr/bin/lugwall daemon run"
    /usr/bin/lugwall daemon run || die "failed to start installed daemon"
    for _ in $(seq 1 150); do
        if /usr/bin/lugwall status --json >/dev/null 2>&1; then
            break
        fi
        sleep 0.1
    done
    /usr/bin/lugwall status --json >/dev/null \
        || die "installed daemon did not become ready; check 'lugwall status'"
fi

status_json=$(/usr/bin/lugwall status --json)
state=$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("state",""))' <<< "$status_json")
[ "$state" = "running" ] || die "installed daemon status is not running: $status_json"

pids=$(daemon_pids || true)
pid_count=$(printf '%s\n' "$pids" | grep -c '[0-9]' || true)
[ "$pid_count" -eq 1 ] || die "expected exactly one Lugwall daemon after start, found: $(echo "$pids" | tr '\n' ' ')"
pid=$(printf '%s\n' "$pids" | head -n 1)
exe_path=$(readlink -f "/proc/$pid/exe" 2>/dev/null || true)
[ "$exe_path" = "/usr/bin/lugwall" ] \
    || die "running daemon PID $pid uses '$exe_path', expected /usr/bin/lugwall"
cmdline=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)
[[ "$cmdline" == *"__daemon"* ]] || die "running PID $pid is not a Lugwall __daemon process: $cmdline"

version_output=$(/usr/bin/lugwall --version)
[ "$version_output" = "$candidate_version" ] \
    || die "installed binary version '$version_output' differs from audited '$candidate_version'"

say "setup complete"
printf 'Source mode       : %s (%s)\n' "$MODE" "$PKG_NAME"
printf 'Installed package : %s\n' "$installed_line"
printf 'Installed binary  : /usr/bin/lugwall (%s)\n' "$version_output"
printf 'Production audit  : PASS (see README.md performance audit section)\n'
printf 'Daemon            : running (PID %s) via %s\n' "$pid" "$([ "$SYSTEMD_ENABLED" -eq 1 ] && echo "systemd user unit" || echo "lugwall daemon run")"
printf 'Configuration     : %s (unchanged)\n' "$CONFIG_PATH"
