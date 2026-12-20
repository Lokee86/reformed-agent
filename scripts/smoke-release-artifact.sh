#!/usr/bin/env bash
set -euo pipefail

REPO="${REPO:-yungSNAT/reformed-agent}"
VERSION="${VERSION:-v0.22.0}"
KEEP_TMP="${KEEP_TMP:-false}"
RUN_SETUP_HELP="${RUN_SETUP_HELP:-true}"
HERMES_SMOKE_COMMAND_TIMEOUT_SECONDS="${HERMES_SMOKE_COMMAND_TIMEOUT_SECONDS:-30}"
OUTPUT_JSON="${OUTPUT_JSON:-}"
ASSET_DIR="${ASSET_DIR:-}"

usage() {
  cat <<'USAGE'
Usage: scripts/smoke-release-artifact.sh [--version TAG] [--repo OWNER/REPO] [--output-json PATH] [--asset-dir DIR] [--keep-tmp]

Install Reformed Agent from published GitHub release artifacts into a
throwaway directory, then verify the released binary surfaces without touching
user/global installs.

Checks:
  - downloads the release install.sh from GitHub Releases, not the local tree,
    or from --asset-dir, a folder of staged release assets, before publication
  - the installer checks the archive against SHA256SUMS (and its signature
    when HERMES_REQUIRE_SIGNATURE=true)
  - fails if the installer falls back to building from source
  - installs reformed into a temporary bin directory
  - leaves an existing hermes command untouched unless legacy alias is opted in
  - verifies version, setup help, auth status, memory status, route health,
    systems release/status, and one-true-harness tool registry entries

Environment:
  HERMES_SMOKE_COMMAND_TIMEOUT_SECONDS
                         Per-command probe timeout in seconds (default: 30;
                         0 disables)
  OUTPUT_JSON            Optional path for a machine-readable smoke report.
USAGE
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="${2:?--version requires a tag}"
      shift 2
      ;;
    --repo)
      REPO="${2:?--repo requires owner/repo}"
      shift 2
      ;;
    --output-json)
      OUTPUT_JSON="${2:?--output-json requires a path}"
      shift 2
      ;;
    --asset-dir)
      ASSET_DIR="${2:?--asset-dir requires a folder}"
      shift 2
      ;;
    --keep-tmp)
      KEEP_TMP=true
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "Missing required command: $1" >&2
    exit 1
  }
}

print_local_probe_output() {
  local file="$1"
  if [[ "${CI:-false}" != "true" ]]; then
    echo "--- ${file} ---" >&2
    sed -n '1,220p' "$file" >&2 || true
  fi
}

assert_contains() {
  local file="$1"
  local expected="$2"
  if ! grep -Fq -- "$expected" "$file"; then
    echo "Expected ${file} to contain: ${expected}" >&2
    print_local_probe_output "$file"
    exit 1
  fi
}

assert_not_contains() {
  local file="$1"
  local unexpected="$2"
  if grep -Fqi -- "$unexpected" "$file"; then
    echo "Unexpected ${file} content: ${unexpected}" >&2
    print_local_probe_output "$file"
    exit 1
  fi
}

run_capture() (
  local label="$1"
  shift
  local out="${TMP_ROOT}/${label}.out"
  echo "[release-smoke] ${label}: $*" >&2

  if [[ "${HERMES_SMOKE_COMMAND_TIMEOUT_SECONDS}" == "0" ]]; then
    HERMES_HOME="${HERMES_HOME_SMOKE}" "$@" >"${out}" 2>&1
    echo "${out}"
    return
  fi

  # Give this command and its foreground descendants their own process group.
  set -m
  HERMES_HOME="${HERMES_HOME_SMOKE}" "$@" >"${out}" 2>&1 &
  local pid="$!"
  local elapsed=0
  local status=0
  while kill -0 "${pid}" >/dev/null 2>&1; do
    if (( elapsed >= HERMES_SMOKE_COMMAND_TIMEOUT_SECONDS )); then
      {
        echo ""
        echo "Command timed out after ${HERMES_SMOKE_COMMAND_TIMEOUT_SECONDS}s: $*"
      } >>"${out}"
      kill -- "-${pid}" >/dev/null 2>&1 || true
      sleep 1
      kill -KILL -- "-${pid}" >/dev/null 2>&1 || true
      wait "${pid}" >/dev/null 2>&1 || true
      echo "Release smoke probe '${label}' timed out." >&2
      print_local_probe_output "${out}"
      exit 124
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done
  wait "${pid}" || status="$?"
  if [[ "${status}" -ne 0 ]]; then
    echo "Release smoke probe '${label}' failed with status ${status}." >&2
    print_local_probe_output "${out}"
    exit "${status}"
  fi
  echo "${out}"
)

staged_asset_url() (
  # Encode bytes, including curl glob characters, whilst keeping path separators.
  local LC_ALL=C CDPATH='' i byte
  cd -P -- "$1" >/dev/null || exit 1
  printf 'file://'
  for ((i = 0; i < ${#PWD}; i++)); do
    byte=${PWD:i:1}
    case "$byte" in
      [a-zA-Z0-9._~/-]) printf '%s' "$byte" ;;
      *) printf '%%%02X' "'$byte" ;;
    esac
  done
)

sha256_file() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    echo "Missing required command: shasum or sha256sum" >&2
    exit 1
  fi
}

finish_smoke() {
  local status=$?
  trap - EXIT
  if (( status != 0 )) && [[ -n "${OUTPUT_JSON}" ]]; then
    if ! { mkdir -p "$(dirname -- "${OUTPUT_JSON}")" &&
      printf '{"schema_version":1,"status":"FAIL","phase":"%s","exit_status":%d}\n' \
        "${SMOKE_PHASE}" "${status}" >"${OUTPUT_JSON}"; }; then
      echo "Could not write release smoke diagnostics." >&2
    fi
  fi
  if [[ "${KEEP_TMP}" != "true" && -n "${TMP_ROOT:-}" ]]; then
    rm -rf -- "${TMP_ROOT}" || true
  fi
  exit "${status}"
}

SMOKE_PHASE=setup
TMP_ROOT=""
trap finish_smoke EXIT

need_cmd curl
need_cmd grep
need_cmd mktemp
need_cmd sed

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/hermes-release-smoke.XXXXXX")"
if [[ "${KEEP_TMP}" == "true" ]]; then
  echo "[release-smoke] keeping temp dir: ${TMP_ROOT}"
fi

BIN_DIR="${TMP_ROOT}/bin"
HERMES_HOME_SMOKE="${TMP_ROOT}/home"
INSTALLER="${TMP_ROOT}/install.sh"
mkdir -p "${BIN_DIR}" "${HERMES_HOME_SMOKE}"

# Sentinel for upstream NousResearch Hermes coexistence. The installer must not
# replace this unless INSTALL_LEGACY_ALIAS is explicitly true.
cat > "${BIN_DIR}/hermes" <<'SENTINEL'
#!/usr/bin/env bash
echo upstream-hermes-sentinel
SENTINEL
chmod +x "${BIN_DIR}/hermes"

if [[ -n "${ASSET_DIR}" ]]; then
  # Staged assets, before any release exists: the installer reads them as file:// URLs.
  ASSET_BASE_URL="$(staged_asset_url "${ASSET_DIR}")"
  export HERMES_RELEASE_BASE_URL="${ASSET_BASE_URL}"
  INSTALLER_URL="${ASSET_BASE_URL}/install.sh"
else
  ASSET_BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
  INSTALLER_URL="https://github.com/${REPO}/releases/download/${VERSION}/install.sh"
fi
SMOKE_PHASE=installer-download
echo "[release-smoke] downloading installer: ${INSTALLER_URL}"
curl --connect-timeout 15 --max-time 120 -fsSL "${INSTALLER_URL}" -o "${INSTALLER}"
chmod +x "${INSTALLER}"

SMOKE_PHASE=install
installer_env=()
if [[ -z "$ASSET_DIR" && "$REPO" == "yungSNAT/reformed-agent" && "$VERSION" == "v0.22.0" ]]; then
  # The installer on this release already supported choosing its installed command name.
  installer_env=(CANONICAL_BIN_NAME=reformed PRIMARY_BIN_NAME=reformed)
fi
INSTALL_LOG="$(
  HERMES_SMOKE_COMMAND_TIMEOUT_SECONDS=480 run_capture install env \
    "PATH=${BIN_DIR}:${PATH}" \
    ${installer_env[@]+"${installer_env[@]}"} \
    INSTALL_LEGACY_ALIAS=false \
    RUN_SETUP_MODE=never \
    HERMES_INSTALL_PROBE_TIMEOUT_SECONDS=15 \
    "${INSTALLER}" "${VERSION}" --dir "${BIN_DIR}" --hermes-home "${HERMES_HOME_SMOKE}" --skip-setup
)"

SMOKE_PHASE=installer-checks
assert_contains "${INSTALL_LOG}" " from ${ASSET_BASE_URL}/"
assert_contains "${INSTALL_LOG}" "against SHA256SUMS."
if [[ "${HERMES_REQUIRE_SIGNATURE:-false}" == "true" ]]; then
  assert_contains "${INSTALL_LOG}" "Verified the signature on SHA256SUMS."
fi
assert_contains "${INSTALL_LOG}" "Legacy hermes alias not installed by default"
assert_contains "${INSTALL_LOG}" "Installed to ${BIN_DIR}/reformed"
assert_not_contains "${INSTALL_LOG}" "building from source"
assert_not_contains "${INSTALL_LOG}" "Release asset not available"

test -x "${BIN_DIR}/reformed"
test ! -L "${BIN_DIR}/reformed"
SMOKE_PHASE=legacy-hermes
LEGACY_OUT="$(run_capture legacy-hermes "${BIN_DIR}/hermes")"
LEGACY_HERMES="$(<"${LEGACY_OUT}")"
if [[ "${LEGACY_HERMES}" != "upstream-hermes-sentinel" ]]; then
  echo "Installer clobbered existing hermes command" >&2
  exit 1
fi

SMOKE_PHASE=version
VERSION_OUT="$(run_capture version "${BIN_DIR}/reformed" --version)"
assert_contains "${VERSION_OUT}" "${VERSION#v}"

if [[ "${RUN_SETUP_HELP}" == "true" ]]; then
  SMOKE_PHASE=setup-help
  SETUP_HELP_OUT="$(run_capture setup-help "${BIN_DIR}/reformed" setup --help)"
  assert_contains "${SETUP_HELP_OUT}" "Run the interactive setup wizard"
fi

SMOKE_PHASE=auth-status
AUTH_OUT="$(run_capture auth-status "${BIN_DIR}/reformed" auth status openai)"
assert_contains "${AUTH_OUT}" "Auth status"
assert_contains "${AUTH_OUT}" "provider='openai'"

SMOKE_PHASE=memory-status
MEMORY_OUT="$(run_capture memory-status "${BIN_DIR}/reformed" memory status)"
assert_contains "${MEMORY_OUT}" "Memory provider"

SMOKE_PHASE=route-health
ROUTE_HEALTH_OUT="$(run_capture route-health "${BIN_DIR}/reformed" route-health show --json)"
assert_contains "${ROUTE_HEALTH_OUT}" '"summary"'
assert_contains "${ROUTE_HEALTH_OUT}" '"overall"'

SMOKE_PHASE=systems-status
SYSTEMS_OUT="$(run_capture systems-status "${BIN_DIR}/reformed" systems status --json)"
assert_contains "${SYSTEMS_OUT}" '"kind": "hermes.systems.status"'
assert_contains "${SYSTEMS_OUT}" "Provider capability registry"
assert_contains "${SYSTEMS_OUT}" "Release gate"

SMOKE_PHASE=systems-release
RELEASE_OUT="$(run_capture systems-release "${BIN_DIR}/reformed" systems release --json)"
assert_contains "${RELEASE_OUT}" '"kind": "hermes.systems.release_gate"'
assert_contains "${RELEASE_OUT}" '"passed": true'

SMOKE_PHASE=tools-list
TOOLS_OUT="$(run_capture tools-list "${BIN_DIR}/reformed" tools list)"
for surface in harness_cockpit tool_policy_simulate objective_snapshot ops_snapshot integrations_snapshot auth_snapshot skills_list skill_view; do
  assert_contains "${TOOLS_OUT}" "${surface}"
done

SMOKE_PHASE=report
INSTALL_SHA="$(sha256_file "${INSTALLER}")"
BIN_SHA="$(sha256_file "${BIN_DIR}/reformed")"
if [[ -n "${OUTPUT_JSON}" ]]; then
  mkdir -p "$(dirname "${OUTPUT_JSON}")"
  cat >"${OUTPUT_JSON}" <<JSON
{
  "schema_version": 1,
  "status": "PASS",
  "version": "${VERSION}",
  "repo": "${REPO}",
  "installer_sha256": "${INSTALL_SHA}",
  "binary_sha256": "${BIN_SHA}",
  "canonical_bin": "${BIN_DIR}/reformed",
  "primary_bin": "${BIN_DIR}/reformed",
  "legacy_hermes": "${LEGACY_HERMES}"
}
JSON
fi
cat <<REPORT
[release-smoke] PASS
version=${VERSION}
repo=${REPO}
temp_dir=${TMP_ROOT}
installer_sha256=${INSTALL_SHA}
binary_sha256=${BIN_SHA}
canonical_bin=${BIN_DIR}/reformed
primary_bin=${BIN_DIR}/reformed
legacy_hermes=${LEGACY_HERMES}
report_json=${OUTPUT_JSON:-none}
REPORT
