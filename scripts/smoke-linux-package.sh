#!/usr/bin/env bash
# Installs one release .deb or .rpm in a clean container, then checks the
# installed command, file list, licence files and package metadata, and removes
# the package again. Run as root inside the container:
#   scripts/smoke-linux-package.sh <package-file> <version-without-v>
# Other modes need no container: --self-test checks the version mapping and
# --print-version <version> prints the package version.
set -euo pipefail

# The one package version both formats carry for a workspace version: the first
# '-' becomes '~', so a prerelease sorts before its release in dpkg and rpm
# (0.23.0-rc.1 gives 0.23.0~rc.1). The release workflow passes it to cargo-deb
# as '<version>-1' (--deb-version) and to cargo-generate-rpm as the 'version'
# metadata (--set-metadata); this script expects the same.
package_version() { echo "${1/-/"~"}"; }

case "${1:-}" in
  --print-version)
    package_version "${2:?usage: smoke-linux-package.sh --print-version <version>}"
    exit 0
    ;;
  --self-test)
    status=0
    while read -r input want; do
      [ "$(package_version "${input}")" = "${want}" ] || { echo "${input}: want ${want}, got $(package_version "${input}")"; status=1; }
    done <<'TABLE'
0.23.0 0.23.0
0.23.0-rc.1 0.23.0~rc.1
0.23.0-beta.2 0.23.0~beta.2
1.0.0-alpha 1.0.0~alpha
TABLE
    [ "${status}" -eq 0 ] && echo "Version mapping self-test passed."
    exit "${status}"
    ;;
esac

pkg="${1:?usage: smoke-linux-package.sh <package-file> <version>}"
version="${2:?usage: smoke-linux-package.sh <package-file> <version>}"
rpm_version="$(package_version "${version}")"
deb_version="${rpm_version}-1"
name=hermes-agent-ultra
bin="/usr/bin/${name}"
docs="/usr/share/doc/${name}"
export HERMES_HOME="$(mktemp -d)"

fail() {
  echo "::error::$*"
  exit 1
}

case "${pkg}" in
  *.deb)
    # Container images exclude /usr/share/doc from dpkg; a real system does not.
    rm -f /etc/dpkg/dpkg.cfg.d/excludes
    dpkg -i "${pkg}"
    files="$(dpkg -L "${name}")"
    arch="$(dpkg -s "${name}" | sed -n 's/^Architecture: //p')"
    [ "${arch}" = "$(dpkg --print-architecture)" ] || fail "deb architecture ${arch}"
    dpkg -s "${name}" | grep -qx "Version: ${deb_version}" || fail "deb version is not ${deb_version}"
    licences=(copyright NOTICE UPSTREAM_ATTRIBUTION.md)
    [ "$(readlink /usr/bin/hermes-ultra)" = "${name}" ] || fail "/usr/bin/hermes-ultra does not point at ${name}"
    /usr/bin/hermes-ultra --version >/dev/null
    ;;
  *.rpm)
    rpm -i "${pkg}"
    files="$(rpm -ql "${name}")"
    arch="$(rpm -q --qf '%{ARCH}' "${name}")"
    [ "${arch}" = "$(uname -m)" ] || fail "rpm architecture ${arch}"
    [ "$(rpm -q --qf '%{VERSION}' "${name}")" = "${rpm_version}" ] || fail "rpm version is not ${rpm_version}"
    licences=(LICENSE NOTICE UPSTREAM_ATTRIBUTION.md)
    ;;
  *)
    fail "unknown package type: ${pkg}"
    ;;
esac

echo "${files}"
grep -qx "${bin}" <<<"${files}" || fail "${bin} is not in the package"
for licence in "${licences[@]}"; do
  grep -qx "${docs}/${licence}" <<<"${files}" || fail "${docs}/${licence} is not in the package"
  [ -s "${docs}/${licence}" ] || fail "${docs}/${licence} is missing or empty"
done
[ -x "${bin}" ] || fail "${bin} is not executable"
"${bin}" --version | tee "${HERMES_HOME}/version.txt"
grep -F "${version}" "${HERMES_HOME}/version.txt" || fail "--version does not report ${version}"

case "${pkg}" in
  *.deb) dpkg --purge "${name}" ;;
  *.rpm) rpm -e "${name}" ;;
esac
[ ! -e "${bin}" ] || fail "${bin} remains after removal"
[ ! -L /usr/bin/hermes-ultra ] || fail "/usr/bin/hermes-ultra remains after removal"
# rpm leaves the empty documentation folder (the package lists files, not folders).
[ -z "$(find "${docs}" -type f 2>/dev/null)" ] || fail "files remain in ${docs} after removal"
echo "Package ${pkg} installed, ran and uninstalled cleanly."
