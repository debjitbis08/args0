#!/usr/bin/env bash
# Safe self-hosting helper for dogfooding args0 on args0 (see DESIGN.md "Safe Self-Hosting
# Rules" and SECURITY.md SEC-7).
#
#   install  (default)  Build the release binary from a clean checkout of `main` (never from an
#                       unmerged thread worktree) and atomically install it to ~/.local/bin/args0
#                       (temp file + `install -m 755` + rename), so a running host is never
#                       corrupted in place.
#   fixture             Create a disposable git repo at ${DATA_DIR}/preview-fixture (outside any
#                       parent code folder, so future project auto-discovery never picks it up)
#                       for exercising `[[services]]` previews without touching the live
#                       `state.db` or worktrees.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
FIXTURE_MARKER=".args0-preview-fixture"

usage() {
  cat <<'EOF'
Usage:
  scripts/rebuild-host.sh [install] [OPTIONS]
  scripts/rebuild-host.sh fixture [OPTIONS]

install (default):
  --repo <path>      Repository to build from (default: main checkout of this repo)
  --ref <ref>        Git ref to build (default: main). Built from a temporary detached
                     checkout, so local/unmerged worktree edits never reach the host binary.
  --bin <path>       Install path (default: $HOME/.local/bin/args0)
  --debug            Build the debug profile instead of --release
  --skip-web         Skip the PWA build (binary serves API only unless web/dist is embedded)
  --no-notify        Don't tell a running daemon about the new binary (`args0 reload`).
                     By default a daemon started from --bin validates the new binary and
                     re-execs itself (same serve args) once idle; see [self_update] below.
                     Build cache: $ARGS0_REBUILD_TARGET_DIR (default ~/.cache/args0/rebuild-host-target)

fixture:
  --repo <path>      Host project whose ${DATA_DIR} holds the fixture (default: this repo)
  --data-dir <path>  Explicit ${DATA_DIR} (overrides --repo)
  --reset            Recreate an existing fixture (only if it carries the fixture marker)

  -h, --help         Show this help

Self-update ($XDG_CONFIG_HOME/args0/config.toml, machine-local, never in the repo):
  [self_update]
  mode = "auto"          # auto: restart once idle | manual: only on `args0 reload` | off
  poll_secs = 30         # also notice installs without a notification (0 = notify only)
  idle_grace_secs = 30   # how long the daemon must stay idle before restarting
  `args0 reload --status` shows what it is waiting for; `args0 reload --now` skips the wait.

Examples:
  scripts/rebuild-host.sh                      # build main, install, running daemon reloads when idle
  scripts/rebuild-host.sh fixture              # create ${DATA_DIR}/preview-fixture
  ~/.local/bin/args0 serve --project "<fixture>" --bind 127.0.0.1:7430 --preview-bind 127.0.0.1:7432
EOF
}

die() {
  echo "rebuild-host: $*" >&2
  exit 1
}

log() {
  echo "==> $*" >&2
}

# The main checkout (not a linked worktree) of the repository containing this script.
default_repo() {
  local common
  common="$(git -C "$SCRIPT_DIR" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" ||
    die "not inside a git repository; pass --repo"
  dirname -- "$common"
}

# Mirrors args0_core::config::external_data_dir: <data>/args0/projects/<name>-<sha256[:12]>.
external_data_dir() {
  local root name hash base
  root="$(realpath -- "$1")"
  name="$(basename -- "$root")"
  hash="$(printf '%s' "$root" | sha256sum | cut -c1-12)"
  base="${XDG_DATA_HOME:-${HOME:?HOME must be set}/.local/share}"
  printf '%s/args0/projects/%s-%s\n' "$base" "$name" "$hash"
}

cmd_install() {
  local repo="" ref="main" bin="${HOME:?HOME must be set}/.local/bin/args0" profile="release" skip_web=0 notify=1
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --repo) repo="${2:?--repo needs a value}"; shift 2 ;;
      --ref) ref="${2:?--ref needs a value}"; shift 2 ;;
      --bin) bin="${2:?--bin needs a value}"; shift 2 ;;
      --debug) profile="debug"; shift ;;
      --skip-web) skip_web=1; shift ;;
      --no-notify) notify=0; shift ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown install option: $1" ;;
    esac
  done
  [[ -n "$repo" ]] || repo="$(default_repo)"
  repo="$(realpath -- "$repo")"
  command -v cargo >/dev/null || die "cargo not found"

  local commit
  commit="$(git -C "$repo" rev-parse --verify --quiet "${ref}^{commit}")" ||
    die "ref \`$ref\` not found in $repo"

  local build_dir
  build_dir="$(mktemp -d "${TMPDIR:-/tmp}/args0-rebuild-host.XXXXXX")"
  # shellcheck disable=SC2064
  trap "git -C '$repo' worktree remove --force '$build_dir/src' >/dev/null 2>&1 || true; rm -rf '$build_dir'" EXIT

  log "Checking out $ref ($commit) into a temporary detached worktree"
  git -C "$repo" worktree add --quiet --detach "$build_dir/src" "$commit"
  local src="$build_dir/src"

  if [[ "$skip_web" -eq 0 ]]; then
    command -v pnpm >/dev/null || die "pnpm not found (install it or pass --skip-web)"
    log "Building PWA (web/dist is embedded into the binary)"
    pnpm --dir "$src/web" install --frozen-lockfile >&2
    pnpm --dir "$src/web" build >&2
  else
    log "Skipping PWA build (--skip-web)"
  fi

  # Dedicated persistent build cache. Deliberately ignores an inherited CARGO_TARGET_DIR (e.g.
  # a worktree's shared cache): path-dependency artifacts aren't keyed by source path, so
  # building `main` there would clobber a dev worktree's freshly built crates (and the repo's
  # own target/ may hold a running host binary).
  export CARGO_TARGET_DIR="${ARGS0_REBUILD_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/args0/rebuild-host-target}"
  local cargo_flags=(--locked)
  [[ -f "$src/Cargo.lock" ]] || cargo_flags=()
  if [[ ! -f "$src/Cargo.lock" && -f "$repo/Cargo.lock" ]]; then
    cp -- "$repo/Cargo.lock" "$src/Cargo.lock"
    cargo_flags=(--locked)
  fi
  log "Building args0 ($profile) with CARGO_TARGET_DIR=$CARGO_TARGET_DIR"
  if [[ "$profile" == "release" ]]; then
    cargo build --manifest-path "$src/Cargo.toml" -p args0-server --bin args0 --release "${cargo_flags[@]}" >&2
  else
    cargo build --manifest-path "$src/Cargo.toml" -p args0-server --bin args0 "${cargo_flags[@]}" >&2
  fi
  local built="$CARGO_TARGET_DIR/$profile/args0"
  [[ -x "$built" ]] || die "build did not produce $built"
  "$built" --version >/dev/null || die "built binary failed to run"

  # Atomic install: stage next to the destination (same filesystem), then rename over it.
  # A running `args0 serve` keeps executing its old inode; the next start picks up the new one.
  local dest_dir stage
  dest_dir="$(dirname -- "$bin")"
  mkdir -p -- "$dest_dir"
  stage="$(mktemp "$dest_dir/.args0.install.XXXXXX")"
  install -m 755 -- "$built" "$stage"
  mv -f -- "$stage" "$bin"
  log "Installed $("$bin" --version) from $ref@${commit:0:12} -> $bin"
  notify_daemon "$bin" "$notify"
}

# Asks a running daemon to pick up the new binary. The daemon decides: it only re-execs its
# own startup path after validating the file, and waits until no work is in flight.
notify_daemon() {
  local bin="$1" notify="$2"
  local addr_file="${XDG_DATA_HOME:-$HOME/.local/share}/args0/daemon.addr"
  if [[ ! -f "$addr_file" ]]; then
    log "No running daemon found; start it with \`$bin serve ...\` as usual."
    return 0
  fi
  if [[ "$notify" -eq 0 ]]; then
    log "Not notifying the running daemon (--no-notify); it may still pick up the binary via [self_update] polling."
    return 0
  fi
  log "Notifying running daemon ($(cat -- "$addr_file"))"
  if ! "$bin" reload >&2; then
    log "Daemon did not accept the reload; check \`$bin reload --status\` (it only reloads a binary at its own path)."
  fi
}

cmd_fixture() {
  local repo="" data_dir="" reset=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --repo) repo="${2:?--repo needs a value}"; shift 2 ;;
      --data-dir) data_dir="${2:?--data-dir needs a value}"; shift 2 ;;
      --reset) reset=1; shift ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown fixture option: $1" ;;
    esac
  done
  if [[ -z "$data_dir" ]]; then
    [[ -n "$repo" ]] || repo="$(default_repo)"
    data_dir="$(external_data_dir "$repo")"
  fi
  local fixture="$data_dir/preview-fixture"

  if [[ -e "$fixture" ]]; then
    [[ -f "$fixture/$FIXTURE_MARKER" ]] ||
      die "$fixture exists but is not a preview fixture (missing $FIXTURE_MARKER); refusing to touch it"
    if [[ "$reset" -eq 0 ]]; then
      log "Fixture already exists: $fixture (pass --reset to recreate)"
      print_fixture_usage "$fixture"
      return 0
    fi
    log "Removing existing fixture $fixture"
    rm -rf -- "$fixture"
  fi

  mkdir -p -- "$fixture/.args0" "$fixture/site"
  : >"$fixture/$FIXTURE_MARKER"
  cat >"$fixture/site/index.html" <<'EOF'
<!doctype html>
<html lang="en">
  <head><meta charset="utf-8" /><title>args0 preview fixture</title></head>
  <body><h1>args0 preview fixture</h1><p>Served through the isolated preview origin.</p></body>
</html>
EOF
  cat >"$fixture/.args0/config.toml" <<'EOF'
project_name = "preview-fixture"
profile = "dev"

# Disposable fixture for exercising `[[services]]` previews (M8). Services listen on an
# OS-assigned loopback ${PORT} and are reachable only via the preview origin.
[[services]]
name = "static"
description = "Static site served by python3 -m http.server"
cmd = "python3 -m http.server \"$PORT\" --bind 127.0.0.1 --directory site"
health_path = "/"
ready_timeout_secs = 30
EOF
  printf '%s\n' "$FIXTURE_MARKER" >"$fixture/.gitignore"
  git -C "$fixture" init --quiet -b main
  git -C "$fixture" add -A
  git -C "$fixture" -c user.name=args0 -c user.email=args0@localhost commit --quiet -m "preview fixture"
  log "Created disposable preview fixture: $fixture"
  print_fixture_usage "$fixture"
}

print_fixture_usage() {
  cat >&2 <<EOF
Run an isolated preview instance (its own state lives under the fixture's data dir, never the
host's state.db):
  ~/.local/bin/args0 serve --project "$1" --bind 127.0.0.1:7430 --preview-bind 127.0.0.1:7432
EOF
}

sub="install"
if [[ $# -gt 0 && "$1" != -* ]]; then
  sub="$1"
  shift
fi
case "$sub" in
  install) cmd_install "$@" ;;
  fixture) cmd_fixture "$@" ;;
  help) usage ;;
  *) usage >&2; die "unknown command: $sub" ;;
esac
