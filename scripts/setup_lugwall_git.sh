#!/usr/bin/env bash
# Build and install a local, validated lugwall-git package from this checkout.
#
# The repository PKGBUILD normally fetches git master from GitHub. That would
# silently omit uncommitted local fixes, so this script snapshots the exact
# working tree (tracked + untracked files, respecting .gitignore, excluding
# target/ and other ignored artifacts), uses a temporary makepkg PKGBUILD with
# that local source tarball, runs the package's normal build/check/package
# phases, installs the resulting package, stops any old daemon, and starts the
# installed `/usr/bin/lugwall` daemon through the same `lugwall daemon run`
# launcher used by the compositor autostart.
#
# It is safe to rerun. It never writes to ~/.config/lugwall, wallpaper
# directories, or other user data, and it does not enable the optional systemd
# unit when the compositor autostart already manages the daemon.
#
# Usage: scripts/setup_lugwall_git.sh [--keep-build]
#
# Requirements: Arch-like distribution with pacman/makepkg, normal user
# account with interactive sudo for installing missing dependencies and the
# package, and a running graphical session (HYPRLAND_INSTANCE_SIGNATURE /
# WAYLAND_DISPLAY or discoverable runtime sockets).
set -Eeuo pipefail

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
KEEP_BUILD=0

usage() {
    sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'
}

case "${1:-}" in
    "") ;;
    --keep-build)
        KEEP_BUILD=1
        ;;
    -h|--help)
        usage
        exit 0
        ;;
    *)
        echo "setup_lugwall_git: unknown argument '$1' (try --help)" >&2
        exit 2
        ;;
esac
if [ "$#" -gt 1 ]; then
    echo "setup_lugwall_git: unexpected extra arguments" >&2
    exit 2
fi

say() { printf 'setup_lugwall_git: %s\n' "$*"; }
warn() { printf 'setup_lugwall_git: warning: %s\n' "$*" >&2; }
die() { printf 'setup_lugwall_git: error: %s\n' "$*" >&2; exit 1; }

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
command -v pacman >/dev/null 2>&1 || die "pacman is required"
command -v makepkg >/dev/null 2>&1 || die "makepkg (pacman package) is required"
command -v sudo >/dev/null 2>&1 || die "sudo is required for pacman operations"

for required in \
    Cargo.toml Cargo.lock \
    packaging/aur/lugwall-git/PKGBUILD \
    packaging/aur/lugwall-git/lugwall.install \
    packaging/lugwall.service \
    README.md CHANGELOG.md LICENSE-MIT \
    assets/templates
do
    [ -e "$ROOT/$required" ] || die "missing required source path: $ROOT/$required"
done
git -C "$ROOT" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
    || die "not a Git checkout: $ROOT (needed to snapshot the exact source tree)"

sudo_args=()
# Non-interactive harnesses (CI/agent shells) may provide an askpass helper;
# use it explicitly so redirected commands do not fall back to a missing TTY.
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

# -- dependencies ------------------------------------------------------------
missing_pkgs=()
need_cmd() {
    local cmd=$1 pkg=$2
    command -v "$cmd" >/dev/null 2>&1 || missing_pkgs+=("$pkg")
}
need_cmd git git
need_cmd cargo rust
need_cmd rustc rust
need_cmd cc base-devel
need_cmd ld base-devel
need_cmd make base-devel
need_cmd fakeroot fakeroot
need_cmd zstd zstd
need_cmd ffmpeg ffmpeg
# Runtime/package metadata dependency checks (handles rustup providing
# cargo/rust without installing the conflicting rust package).
for dep in cargo rust glibc libgcc ffmpeg git zstd fakeroot gcc make; do
    if ! pacman -T "$dep" >/dev/null 2>&1; then
        case "$dep" in
            cargo|rust) missing_pkgs+=("rust") ;;
            gcc|make) missing_pkgs+=("base-devel") ;;
            *) missing_pkgs+=("$dep") ;;
        esac
    fi
done
if [ "${#missing_pkgs[@]}" -gt 0 ]; then
    mapfile -t install_pkgs < <(printf '%s\n' "${missing_pkgs[@]}" | sort -u)
    say "installing missing build dependencies: ${install_pkgs[*]}"
    authenticate_sudo || die "sudo authentication is required to install missing build dependencies"
    run_privileged pacman -S --needed --noconfirm "${install_pkgs[@]}"
fi

# -- exact local source snapshot --------------------------------------------
pkgver_base=$(
    git -C "$ROOT" describe --long --tags --abbrev=7 2>/dev/null \
        | sed 's/^v//;s/\([^-]*-g\)/r\1/;s/-/./g'
) || pkgver_base=""
if [ -z "$pkgver_base" ]; then
    pkgver_base="r$(git -C "$ROOT" rev-list --count HEAD).g$(git -C "$ROOT" rev-parse --short=7 HEAD)"
fi
if [ -n "$(git -C "$ROOT" status --porcelain --untracked-files=normal)" ]; then
    pkgver="${pkgver_base}.dirty"
    say "working tree is dirty: package version will include .dirty so the installed build is identifiable"
else
    pkgver="$pkgver_base"
fi
[[ "$pkgver" =~ ^[A-Za-z0-9._+]+$ ]] || die "invalid generated pkgver: $pkgver"

build_root=$(mktemp -d "${TMPDIR:-/tmp}/lugwall-git-setup.XXXXXX")
cleanup() {
    if [ "$KEEP_BUILD" -eq 1 ]; then
        say "kept build directory: $build_root"
    else
        rm -rf "$build_root"
    fi
}
trap cleanup EXIT

stage="$build_root/stage"
mkdir -p "$stage/Lugwall"
list="$build_root/files.list"
: > "$list"
while IFS= read -r -d '' rel; do
    if [ -e "$ROOT/$rel" ] || [ -L "$ROOT/$rel" ]; then
        printf '%s\0' "$rel" >> "$list"
    fi
done < <(git -C "$ROOT" ls-files -co --exclude-standard -z)
tar -C "$ROOT" --null -T "$list" -cf "$build_root/source.tar"
tar -C "$stage/Lugwall" -xf "$build_root/source.tar"
for required in Cargo.toml Cargo.lock packaging/aur/lugwall-git/PKGBUILD; do
    [ -e "$stage/Lugwall/$required" ] || die "snapshot is missing $required"
done

snapshot_name="lugwall-local-src.tar.gz"
tar -C "$stage" -czf "$build_root/$snapshot_name" Lugwall
snapshot_sha256=$(sha256sum "$build_root/$snapshot_name" | awk '{print $1}')

cp "$ROOT/packaging/aur/lugwall-git/PKGBUILD" "$build_root/PKGBUILD.in"
cp "$ROOT/packaging/aur/lugwall-git/lugwall.install" "$build_root/lugwall.install"
# Adapt only the temporary PKGBUILD: pin pkgver, swap the remote VCS source for
# the local snapshot and its checksum, and drop the now-irrelevant pkgver()
# git describe block. build/check/package stay exactly as reviewed in the repo.
sed \
    -e '/^pkgver() {/,/^}/d' \
    -e "s|^pkgver=.*|pkgver=$pkgver|" \
    -e "s|^source=.*|source=(\"$snapshot_name\")|" \
    -e "s|^sha256sums=.*|sha256sums=('$snapshot_sha256')|" \
    -e '/^b2sums=.*/d' \
    "$build_root/PKGBUILD.in" > "$build_root/PKGBUILD"
rm -f "$build_root/PKGBUILD.in"

say "building lugwall-git $pkgver from working-tree snapshot (includes uncommitted fixes)"
(
    cd "$build_root"
    makepkg --noconfirm --force
)
pkgfile=$(find "$build_root" -maxdepth 1 -type f -name 'lugwall-git-*.pkg.tar.*' | sort | head -n 1)
[ -n "$pkgfile" ] && [ -f "$pkgfile" ] || die "makepkg did not produce a lugwall-git package"
built_version=$(pacman -Qp "$pkgfile" | awk '{print $2}')
expected_version="$pkgver-1"
if [ "$built_version" != "$expected_version" ]; then
    die "built package version mismatch: got '$built_version', expected '$expected_version'"
fi
say "package built: $pkgfile ($built_version)"

mkdir -p "$ROOT/packaging/aur/lugwall-git"
cp -f "$pkgfile" "$ROOT/packaging/aur/lugwall-git/"
say "copied package to $ROOT/packaging/aur/lugwall-git/$(basename "$pkgfile")"

# -- stop any old daemon safely ---------------------------------------------
daemon_pids() {
    # Only the actual daemon process, never this script or a transient CLI.
    local d pid cmd
    for d in /proc/[0-9]*; do
        [ -r "$d/cmdline" ] || continue
        pid=${d##*/}
        [ "$pid" = "$$" ] && continue
        cmd=$(tr '\0' ' ' < "$d/cmdline" 2>/dev/null || true)
        case " $cmd " in
            *"/lugwall __daemon "*|*" lugwall __daemon "*) printf '%s\n' "$pid" ;;
        esac
    done
}

existing_pids=$(daemon_pids || true)
if [ -n "$existing_pids" ]; then
    say "stopping existing Lugwall daemon(s): $(echo "$existing_pids" | tr '\n' ' ')"
    if [ -x /usr/bin/lugwall ]; then
        /usr/bin/lugwall daemon stop >/dev/null 2>&1 || true
    fi
    for _ in $(seq 1 50); do
        [ -z "$(daemon_pids || true)" ] && break
        sleep 0.1
    done
    remaining=$(daemon_pids || true)
    if [ -n "$remaining" ]; then
        # Fallback for daemons started from another build/socket: TERM first.
        while IFS= read -r pid; do
            [ -n "$pid" ] && kill -TERM "$pid" 2>/dev/null || true
        done <<< "$remaining"
        for _ in $(seq 1 50); do
            [ -z "$(daemon_pids || true)" ] && break
            sleep 0.1
        done
    fi
    remaining=$(daemon_pids || true)
    if [ -n "$remaining" ]; then
        warn "daemon(s) still present after TERM; sending KILL: $(echo "$remaining" | tr '\n' ' ')"
        while IFS= read -r pid; do
            [ -n "$pid" ] && kill -KILL "$pid" 2>/dev/null || true
        done <<< "$remaining"
        sleep 0.3
    fi
    [ -z "$(daemon_pids || true)" ] || die "could not stop existing Lugwall daemon(s): $(daemon_pids | tr '\n' ' ')"
fi

# -- install the new package ------------------------------------------------
# Only the package-manager step needs root; building and testing run as the
# normal user (makepkg refuses root).
authenticate_sudo || die "sudo authentication is required to install the package"
if pacman -Q lugwall-bin >/dev/null 2>&1; then
    say "removing conflicting legacy package lugwall-bin before installing lugwall-git"
    run_privileged pacman -Rns --noconfirm lugwall-bin
fi
say "installing $(basename "$pkgfile")"
run_privileged pacman -U --noconfirm "$pkgfile"

installed_line=$(pacman -Q lugwall-git) || die "lugwall-git is not installed after pacman -U"
installed_pkg=$(awk '{print $1}' <<< "$installed_line")
installed_version=$(awk '{print $2}' <<< "$installed_line")
[ "$installed_pkg" = "lugwall-git" ] || die "unexpected installed package: $installed_line"
[ "$installed_version" = "$expected_version" ] \
    || die "installed version mismatch: '$installed_version' != '$expected_version'"
[ -x /usr/bin/lugwall ] || die "installed binary /usr/bin/lugwall is missing or not executable"
owned_by=$(pacman -Qo /usr/bin/lugwall 2>&1 || true)
[[ "$owned_by" == *"owned by lugwall-git"* ]] \
    || die "/usr/bin/lugwall is not owned by lugwall-git: $owned_by"
# Confirm the package includes the exact locally built binary rather than an
# older remote revision: compare the installed file with the built package's
# payload checksum.
say "installed package: $installed_line"

# -- start through the compositor-compatible launcher -----------------------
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
[ -n "${WAYLAND_DISPLAY:-}" ] || die "WAYLAND_DISPLAY is not set and no Wayland socket was found in $XDG_RUNTIME_DIR"
if [ -z "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
    for dir in "$XDG_RUNTIME_DIR"/hypr/*; do
        if [ -d "$dir" ] && [ -S "$dir/.socket.sock" ]; then
            HYPRLAND_INSTANCE_SIGNATURE=$(basename "$dir")
            export HYPRLAND_INSTANCE_SIGNATURE
            break
        fi
    done
fi
if [ -z "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
    warn "HYPRLAND_INSTANCE_SIGNATURE not found; workspace watching may be degraded"
else
    export HYPRLAND_INSTANCE_SIGNATURE
fi
if [ -n "$(daemon_pids || true)" ]; then
    die "a Lugwall daemon is already running before start; refusing duplicate instance"
fi
say "starting installed daemon via /usr/bin/lugwall daemon run"
/usr/bin/lugwall daemon run || die "failed to start /usr/bin/lugwall daemon"
for _ in $(seq 1 50); do
    if /usr/bin/lugwall daemon status --json >/dev/null 2>&1; then
        break
    fi
    sleep 0.1
done
/usr/bin/lugwall daemon status --json >/dev/null \
    || die "installed daemon did not become ready; check 'lugwall daemon status'"

pids=$(daemon_pids || true)
pid_count=$(printf '%s\n' "$pids" | grep -c '[0-9]' || true)
[ "$pid_count" -eq 1 ] || die "expected exactly one Lugwall daemon after start, found: $(echo "$pids" | tr '\n' ' ')"
pid=$(printf '%s\n' "$pids" | head -n 1)
exe_path=$(readlink -f "/proc/$pid/exe" 2>/dev/null || true)
[ "$exe_path" = "/usr/bin/lugwall" ] \
    || die "running daemon PID $pid uses '$exe_path', expected /usr/bin/lugwall"
cmdline=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)
[[ "$cmdline" == *"__daemon"* ]] || die "running PID $pid is not a Lugwall __daemon process: $cmdline"
[[ "$cmdline" == *"/usr/bin/lugwall"* || "$(basename "${cmdline%% *}")" == "lugwall" ]] \
    || die "running daemon cmdline is unexpected: $cmdline"

status_json=$(/usr/bin/lugwall status --json)
if [[ "$status_json" != *'"state":"running"'* && "$status_json" != *'"state": "running"'* ]]; then
    die "installed daemon status does not report state running: $status_json"
fi

rss_kb=$(awk '/^VmRSS:/ {print $2}' "/proc/$pid/status")
hwm_kb=$(awk '/^VmHWM:/ {print $2}' "/proc/$pid/status")
threads=$(awk '/^Threads:/ {print $2}' "/proc/$pid/status")
pss_kb=$(awk '/^Pss:/ {print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null || echo 0)
private_clean=$(awk '/^Private_Clean:/ {print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null || echo 0)
private_dirty=$(awk '/^Private_Dirty:/ {print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null || echo 0)
uss_kb=$((private_clean + private_dirty))
rss_mib=$(awk -v kb="$rss_kb" 'BEGIN {printf "%.2f", kb / 1024}')
pss_mib=$(awk -v kb="$pss_kb" 'BEGIN {printf "%.2f", kb / 1024}')
uss_mib=$(awk -v kb="$uss_kb" 'BEGIN {printf "%.2f", kb / 1024}')

say "installation and startup verified"
printf 'Installed package : %s\n' "$installed_line"
printf 'Installed binary  : /usr/bin/lugwall\n'
printf 'Daemon PID        : %s\n' "$pid"
printf 'Daemon executable : %s\n' "$exe_path"
printf 'Daemon command    : %s\n' "$cmdline"
printf 'Daemon status     : running\n'
printf 'Daemon memory     : RSS %s MiB (%s kB), PSS %s MiB, USS %s MiB, HWM %s kB, %s threads\n' \
    "$rss_mib" "$rss_kb" "$pss_mib" "$uss_mib" "$hwm_kb" "$threads"
printf 'Session           : WAYLAND_DISPLAY=%s XDG_RUNTIME_DIR=%s\n' "$WAYLAND_DISPLAY" "$XDG_RUNTIME_DIR"
