#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

usage() {
  cat <<'EOF'
Usage:
  scripts/deploy-remote.sh [OPTIONS] <ssh-host>

Builds the SolidJS PWA + single-binary args0 server locally, uploads it atomically
to a remote Linux host (without requiring Rust or Node on the remote host), verifies
glibc/binary execution before swapping, and optionally restarts `args0 serve`.

Arguments:
  <ssh-host>                 SSH host or ~/.ssh/config alias (or ARGS0_REMOTE_HOST)

Options:
  --project <remote-path>    Remote project root to serve (or ARGS0_REMOTE_PROJECT)
                             If set (and --no-restart is omitted), starts/restarts `args0 serve`
  --bind <addr>              Bind address on remote host (default: 127.0.0.1:7420)
  --allow-host <host>        Extra allowed Host header value (repeatable, e.g. '*.ts.net')
  --allow-origin <origin>    Extra allowed CORS/Origin value (repeatable, e.g. 'https://host.ts.net')
  --local-port <port>        Local SSH tunnel port for --tunnel (default: remote bind port)
  --bin <remote-bin>         Remote install path (default: $HOME/.local/bin/args0)
  --tmux-session <name>      Remote tmux session name (default: args0)
  --target <triple>          Rust target triple (e.g. x86_64-unknown-linux-musl)
  --debug                    Build debug Rust binary instead of --release
  --skip-web                 Skip `pnpm --dir web build`
  --skip-build               Skip both web and cargo builds (upload existing binary)
  --no-restart               Upload & verify binary only; do not start/restart server
  --tunnel                   Keep foreground SSH port-forward open after deploying
  -h, --help                 Show this help message

Environment overrides:
  ARGS0_REMOTE_HOST, ARGS0_REMOTE_PROJECT, ARGS0_REMOTE_BIND,
  ARGS0_REMOTE_BIN, ARGS0_TMUX_SESSION, ARGS0_TARGET

Examples:
  # Build, deploy single binary, start args0 against ~/code/sri, and print tunnel info:
  scripts/deploy-remote.sh my-popos-box --project '~/code/sri'

  # Deploy and immediately open foreground SSH tunnel (then open http://127.0.0.1:7420):
  scripts/deploy-remote.sh my-popos-box --project '~/code/sri' --tunnel

  # Fast debug rebuild skipping web bundle (Rust changes only):
  scripts/deploy-remote.sh my-popos-box --project '~/code/sri' --debug --skip-web

  # Static musl build if remote Pop!_OS has an older glibc:
  scripts/deploy-remote.sh my-popos-box --project '~/code/sri' --target x86_64-unknown-linux-musl
EOF
}

HOST="${ARGS0_REMOTE_HOST:-}"
REMOTE_PROJECT="${ARGS0_REMOTE_PROJECT:-}"
REMOTE_BIND="${ARGS0_REMOTE_BIND:-127.0.0.1:7420}"
LOCAL_PORT=""
REMOTE_BIN="${ARGS0_REMOTE_BIN:-\$HOME/.local/bin/args0}"
TMUX_SESSION="${ARGS0_TMUX_SESSION:-args0}"
TARGET="${ARGS0_TARGET:-}"
PROFILE="release"
ALLOW_HOSTS=()
ALLOW_ORIGINS=()
SKIP_WEB=0
SKIP_BUILD=0
NO_RESTART=0
OPEN_TUNNEL=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --project)
      [[ $# -ge 2 ]] || { echo "error: --project requires a value" >&2; exit 2; }
      REMOTE_PROJECT="$2"
      shift 2
      ;;
    --bind)
      [[ $# -ge 2 ]] || { echo "error: --bind requires a value" >&2; exit 2; }
      REMOTE_BIND="$2"
      shift 2
      ;;
    --allow-host)
      [[ $# -ge 2 ]] || { echo "error: --allow-host requires a value" >&2; exit 2; }
      ALLOW_HOSTS+=("$2")
      shift 2
      ;;
    --allow-origin)
      [[ $# -ge 2 ]] || { echo "error: --allow-origin requires a value" >&2; exit 2; }
      ALLOW_ORIGINS+=("$2")
      shift 2
      ;;
    --local-port)
      [[ $# -ge 2 ]] || { echo "error: --local-port requires a value" >&2; exit 2; }
      LOCAL_PORT="$2"
      shift 2
      ;;
    --bin)
      [[ $# -ge 2 ]] || { echo "error: --bin requires a value" >&2; exit 2; }
      REMOTE_BIN="$2"
      shift 2
      ;;
    --tmux-session)
      [[ $# -ge 2 ]] || { echo "error: --tmux-session requires a value" >&2; exit 2; }
      TMUX_SESSION="$2"
      shift 2
      ;;
    --target)
      [[ $# -ge 2 ]] || { echo "error: --target requires a value" >&2; exit 2; }
      TARGET="$2"
      shift 2
      ;;
    --debug)
      PROFILE="debug"
      shift
      ;;
    --skip-web)
      SKIP_WEB=1
      shift
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --no-restart)
      NO_RESTART=1
      shift
      ;;
    --tunnel)
      OPEN_TUNNEL=1
      shift
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [[ -z "$HOST" ]]; then
        HOST="$1"
        shift
      else
        echo "error: unexpected positional argument: $1" >&2
        usage >&2
        exit 2
      fi
      ;;
  esac
done

if [[ $# -gt 0 ]]; then
  if [[ -z "$HOST" && $# -eq 1 ]]; then
    HOST="$1"
  else
    echo "error: unexpected arguments: $*" >&2
    usage >&2
    exit 2
  fi
fi

if [[ -z "$HOST" ]]; then
  echo "error: missing required <ssh-host> argument (or ARGS0_REMOTE_HOST)" >&2
  usage >&2
  exit 2
fi

if [[ "$REMOTE_BIND" != *:* ]]; then
  echo "error: --bind must be <ip>:<port>, got: $REMOTE_BIND" >&2
  exit 2
fi

REMOTE_PORT="${REMOTE_BIND##*:}"
if [[ -z "$LOCAL_PORT" ]]; then
  LOCAL_PORT="$REMOTE_PORT"
fi

if [[ "$REMOTE_BIND" == 0.0.0.0:* || "$REMOTE_BIND" == "[::]:"* ]]; then
  TUNNEL_TARGET="127.0.0.1:${REMOTE_PORT}"
else
  TUNNEL_TARGET="$REMOTE_BIND"
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  if [[ "$SKIP_WEB" -eq 0 ]]; then
    echo "==> Building frontend bundle (web/dist)..."
    pnpm --dir "$REPO_ROOT/web" build
  fi

  CARGO_ARGS=(build -p args0-server)
  if [[ "$PROFILE" == "release" ]]; then
    CARGO_ARGS+=(--release)
  fi
  if [[ -n "$TARGET" ]]; then
    CARGO_ARGS+=(--target "$TARGET")
  fi

  echo "==> Building args0-server ($PROFILE${TARGET:+, target=$TARGET})..."
  (cd "$REPO_ROOT" && cargo "${CARGO_ARGS[@]}")
fi

if [[ -n "$TARGET" ]]; then
  LOCAL_BIN="$REPO_ROOT/target/$TARGET/$PROFILE/args0"
else
  LOCAL_BIN="$REPO_ROOT/target/$PROFILE/args0"
fi

if [[ ! -x "$LOCAL_BIN" ]]; then
  echo "error: built binary not found or not executable: $LOCAL_BIN" >&2
  exit 1
fi

BIN_SIZE="$(du -h "$LOCAL_BIN" | cut -f1)"
BIN_SHA="$(sha256sum "$LOCAL_BIN" | cut -d' ' -f1)"
echo "==> Local binary: $LOCAL_BIN ($BIN_SIZE, sha256=${BIN_SHA:0:12}...)"

echo "==> Resolving remote home on $HOST..."
REMOTE_HOME="$(ssh "$HOST" 'printf %s "$HOME"')"
if [[ -z "$REMOTE_HOME" ]]; then
  echo "error: failed to resolve remote \$HOME on $HOST" >&2
  exit 1
fi

expand_remote_path() {
  local p="$1"
  case "$p" in
    "~") printf '%s' "$REMOTE_HOME" ;;
    "~/"*) printf '%s/%s' "$REMOTE_HOME" "${p#~/}" ;;
    '$HOME') printf '%s' "$REMOTE_HOME" ;;
    '$HOME/'*) printf '%s/%s' "$REMOTE_HOME" "${p#\$HOME/}" ;;
    '${HOME}') printf '%s' "$REMOTE_HOME" ;;
    '${HOME}/'*) printf '%s/%s' "$REMOTE_HOME" "${p#\$\{HOME\}/}" ;;
    *) printf '%s' "$p" ;;
  esac
}

REMOTE_BIN_EXPANDED="$(expand_remote_path "$REMOTE_BIN")"
REMOTE_BIN_DIR="$(dirname "$REMOTE_BIN_EXPANDED")"

echo "==> Uploading binary to $HOST:$REMOTE_BIN_EXPANDED.new..."
ssh "$HOST" bash -s -- "$REMOTE_BIN_DIR" <<'EOF'
set -euo pipefail
mkdir -p "$1"
EOF

rsync -az --progress "$LOCAL_BIN" "$HOST:$REMOTE_BIN_EXPANDED.new"

echo "==> Verifying binary on $HOST before swapping..."
ssh "$HOST" bash -s -- "$REMOTE_BIN_EXPANDED" <<'EOF'
set -euo pipefail
TARGET_BIN="$1"
STAGE_BIN="${TARGET_BIN}.new"
chmod +x "$STAGE_BIN"

ERR_FILE="$(mktemp)"
cleanup() { rm -f "$ERR_FILE"; }
trap cleanup EXIT

if ! VER_OUT="$("$STAGE_BIN" --version 2>"$ERR_FILE")"; then
  ERR_MSG="$(cat "$ERR_FILE")"
  rm -f "$STAGE_BIN"
  echo "error: uploaded binary failed remote pre-flight check (--version):" >&2
  echo "$ERR_MSG" >&2
  if [[ "$ERR_MSG" == *"GLIBC_"* ]]; then
    cat >&2 <<'HINT'

Hint: Your build machine has a newer glibc than the remote Pop!_OS machine.
Build a statically linked musl binary locally and re-run:
  rustup target add x86_64-unknown-linux-musl
  sudo apt install musl-tools
  scripts/deploy-remote.sh <host> --project <path> --target x86_64-unknown-linux-musl
HINT
  fi
  exit 1
fi

mv -f "$STAGE_BIN" "$TARGET_BIN"
REMOTE_SHA="$(sha256sum "$TARGET_BIN" | cut -d' ' -f1)"
echo "Installed $VER_OUT at $TARGET_BIN (sha256=${REMOTE_SHA:0:12}...)"
EOF

if [[ -n "$REMOTE_PROJECT" && "$NO_RESTART" -eq 0 ]]; then
  REMOTE_PROJECT_EXPANDED="$(expand_remote_path "$REMOTE_PROJECT")"
  EXTRA_SERVE_ARGS=()
  for h in ${ALLOW_HOSTS[@]+"${ALLOW_HOSTS[@]}"}; do
    EXTRA_SERVE_ARGS+=(--allow-host "$h")
  done
  for o in ${ALLOW_ORIGINS[@]+"${ALLOW_ORIGINS[@]}"}; do
    EXTRA_SERVE_ARGS+=(--allow-origin "$o")
  done
  echo "==> Restarting args0 on $HOST for project $REMOTE_PROJECT_EXPANDED ($REMOTE_BIND)..."
  ssh "$HOST" bash -s -- "$REMOTE_BIN_EXPANDED" "$REMOTE_PROJECT_EXPANDED" "$REMOTE_BIND" "$TMUX_SESSION" "$TUNNEL_TARGET" ${EXTRA_SERVE_ARGS[@]+"${EXTRA_SERVE_ARGS[@]}"} <<'EOF'
set -euo pipefail
BIN_PATH="$1"
PROJECT_DIR="$2"
BIND_ADDR="$3"
SESSION="$4"
HEALTH_HOST="$5"
shift 5
SERVE_ARGS=(serve --project "$PROJECT_DIR" --bind "$BIND_ADDR" "$@")

if [[ ! -d "$PROJECT_DIR" ]]; then
  echo "error: remote project directory does not exist: $PROJECT_DIR" >&2
  exit 1
fi

if command -v tmux >/dev/null 2>&1; then
  if tmux has-session -t "$SESSION" 2>/dev/null; then
    tmux send-keys -t "$SESSION" C-c || true
    for _ in $(seq 1 15); do
      CMD_NOW="$(tmux list-panes -t "$SESSION" -F '#{pane_current_command}' 2>/dev/null | head -n 1 || true)"
      if [[ "$CMD_NOW" != "args0" ]]; then
        break
      fi
      sleep 0.1
    done
    tmux kill-session -t "$SESSION" 2>/dev/null || true
  fi

  printf -v RUN_CMD '%q ' "$BIN_PATH" "${SERVE_ARGS[@]}"
  RUN_CMD="${RUN_CMD% }"
  tmux new-session -d -s "$SESSION"
  tmux send-keys -t "$SESSION" -l "$RUN_CMD"
  tmux send-keys -t "$SESSION" Enter
  MODE="tmux:$SESSION"
else
  STATE_DIR="$HOME/.local/state/args0"
  PID_FILE="$STATE_DIR/server.pid"
  LOG_FILE="$STATE_DIR/server.log"
  mkdir -p "$STATE_DIR"

  if [[ -f "$PID_FILE" ]]; then
    OLD_PID="$(cat "$PID_FILE" 2>/dev/null || true)"
    if [[ -n "$OLD_PID" ]] && kill -0 "$OLD_PID" 2>/dev/null; then
      kill "$OLD_PID" 2>/dev/null || true
      for _ in $(seq 1 15); do
        if ! kill -0 "$OLD_PID" 2>/dev/null; then
          break
        fi
        sleep 0.1
      done
      if kill -0 "$OLD_PID" 2>/dev/null; then
        kill -9 "$OLD_PID" 2>/dev/null || true
      fi
    fi
  fi

  nohup "$BIN_PATH" "${SERVE_ARGS[@]}" >"$LOG_FILE" 2>&1 </dev/null &
  echo $! >"$PID_FILE"
  MODE="nohup:$LOG_FILE"
fi

HEALTH_URL="http://${HEALTH_HOST}/api/health"
HEALTH_JSON=""
for _ in $(seq 1 40); do
  if command -v curl >/dev/null 2>&1; then
    if HEALTH_JSON="$(curl -sf "$HEALTH_URL" 2>/dev/null)"; then
      break
    fi
  elif command -v python3 >/dev/null 2>&1; then
    if HEALTH_JSON="$(python3 -c 'import sys, urllib.request; print(urllib.request.urlopen(sys.argv[1], timeout=1).read().decode())' "$HEALTH_URL" 2>/dev/null)"; then
      break
    fi
  fi
  sleep 0.2
done

if [[ -z "$HEALTH_JSON" ]]; then
  echo "error: args0 failed health check at $HEALTH_URL ($MODE)" >&2
  if [[ "$MODE" == tmux:* ]]; then
    echo "--- recent tmux output ---" >&2
    tmux capture-pane -t "$SESSION" -p -S -30 >&2 || true
  elif [[ -f "$HOME/.local/state/args0/server.log" ]]; then
    echo "--- recent server.log ---" >&2
    tail -n 30 "$HOME/.local/state/args0/server.log" >&2 || true
  fi
  exit 1
fi

echo "Server healthy ($MODE): $HEALTH_JSON"
EOF
fi

echo
echo "==> Done."
if [[ "$OPEN_TUNNEL" -eq 1 ]]; then
  echo "Opening SSH tunnel: http://127.0.0.1:${LOCAL_PORT} -> ${HOST} (${TUNNEL_TARGET})"
  echo "Press Ctrl+C to close the tunnel (remote tmux session stays running)."
  exec ssh -N -L "${LOCAL_PORT}:${TUNNEL_TARGET}" "$HOST"
else
  echo "Next steps:"
  echo "  1. Open SSH tunnel:  ssh -N -L ${LOCAL_PORT}:${TUNNEL_TARGET} ${HOST}"
  echo "  2. Open UI locally:  http://127.0.0.1:${LOCAL_PORT}"
  if [[ -n "$REMOTE_PROJECT" && "$NO_RESTART" -eq 0 ]]; then
    echo "  3. Inspect logs:     ssh -t ${HOST} 'tmux attach -t ${TMUX_SESSION}'"
  fi
fi
