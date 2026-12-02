#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${REPO_ROOT:-$(cd "${SCRIPT_DIR}/.." && pwd)}"
ENV_FILE="${UPSTREAM_SYNC_ENV_FILE:-$HOME/.hermes-agent-ultra/upstream-webhook-sync.env}"

if [[ -f "${ENV_FILE}" ]]; then
  set -a
  # shellcheck disable=SC1090
  source "${ENV_FILE}"
  set +a
fi

is_true() {
  case "${1:-}" in
    1|true|TRUE|yes|YES|on|ON) return 0 ;;
    *) return 1 ;;
  esac
}

host_matches() {
  local allowed="$1"
  local short="${2:-}"
  local full="${3:-}"
  local allowed_short="${allowed%%.*}"
  [[ "${allowed}" == "${short}" || "${allowed}" == "${full}" || "${allowed_short}" == "${short}" ]]
}

ROLE="${UPSTREAM_SYNC_RUNTIME_ROLE:-dev}"
ALLOWED_HOSTNAME="${UPSTREAM_SYNC_ALLOWED_HOSTNAME:-}"
GUARD_BYPASS="${UPSTREAM_SYNC_DISABLE_DEV_GUARD:-0}"
CURRENT_HOST_SHORT="$(hostname -s 2>/dev/null || hostname)"
CURRENT_HOST_FULL="$(hostname 2>/dev/null || echo "${CURRENT_HOST_SHORT}")"

if ! is_true "${GUARD_BYPASS}"; then
  if [[ "${ROLE}" != "dev" ]]; then
    echo "Refusing to start listener: UPSTREAM_SYNC_RUNTIME_ROLE='${ROLE}' (dev required)." >&2
    exit 3
  fi
  if [[ -n "${ALLOWED_HOSTNAME}" ]] && ! host_matches "${ALLOWED_HOSTNAME}" "${CURRENT_HOST_SHORT}" "${CURRENT_HOST_FULL}"; then
    echo "Refusing to start listener on host '${CURRENT_HOST_FULL}'. Allowed host is '${ALLOWED_HOSTNAME}'." >&2
    exit 3
  fi
fi

BACKEND="${UPSTREAM_SYNC_BACKEND:-sqlite}"
HOST="${UPSTREAM_SYNC_HOST:-127.0.0.1}"
PORT="${UPSTREAM_SYNC_PORT:-8099}"
PATH_ROUTE="${UPSTREAM_SYNC_PATH:-/github/upstream-sync}"
EXPECTED_REPO="${UPSTREAM_SYNC_EXPECTED_REPO:-NousResearch/hermes-agent}"
EXPECTED_REF="${UPSTREAM_SYNC_EXPECTED_REF:-refs/heads/main}"

SQLITE_PATH="${UPSTREAM_SYNC_SQLITE_PATH:-${REPO_ROOT}/.sync-queue/upstream-events.db}"

ARGS=(
  listen
  --host "${HOST}"
  --port "${PORT}"
  --path "${PATH_ROUTE}"
  --expected-repo "${EXPECTED_REPO}"
  --expected-ref "${EXPECTED_REF}"
  --backend "${BACKEND}"
)

if [[ "${BACKEND}" != "sqlite" ]]; then
  echo "Unsupported UPSTREAM_SYNC_BACKEND='${BACKEND}' (expected sqlite)" >&2
  exit 2
fi
ARGS+=(--sqlite-path "${SQLITE_PATH}")
if [[ -z "${GITHUB_WEBHOOK_SECRET:-}" ]]; then
  ARGS+=(--allow-unsigned)
fi

cd "${REPO_ROOT}"
CARGO_COMMAND="${UPSTREAM_SYNC_CARGO:-}"
if [[ ! -x "${CARGO_COMMAND}" ]]; then
  CARGO_COMMAND="$(type -P cargo || true)"
fi
if [[ -z "${CARGO_COMMAND}" ]]; then
  DEFAULT_CARGO_HOME=~/.cargo
  CARGO_COMMAND="${CARGO_HOME:-${DEFAULT_CARGO_HOME}}/bin/cargo"
fi
if [[ ! -x "${CARGO_COMMAND}" ]]; then
  echo "Cargo is unavailable at '${CARGO_COMMAND}'. Install Rust and rerun the launchd setup." >&2
  exit 127
fi
CARGO_BIN_DIR="$(dirname "${CARGO_COMMAND}")"
if [[ "${CARGO_COMMAND}" == /* && "${PATH%%:*}" != "${CARGO_BIN_DIR}" ]]; then
  export PATH="${CARGO_BIN_DIR}${PATH:+:${PATH}}"
fi
exec "${CARGO_COMMAND}" run --locked -q -p hermes-upstream-sync -- "${ARGS[@]}"
