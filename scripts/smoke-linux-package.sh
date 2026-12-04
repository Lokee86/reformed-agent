#!/usr/bin/env bash
# Installs one release .deb or .rpm in a clean container, then checks the
# installed command, file list, licence files and package metadata, and removes
# the package again. Run as root inside the container:
#   scripts/smoke-linux-package.sh <package-file> <version-without-v>
set -euo pipefail

pkg="${1:?usage: smoke-linux-package.sh <package-file> <version>}"
version="${2:?usage: smoke-linux-package.sh <package-file> <version>}"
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
    dpkg -s "${name}" | grep -qx "Version: ${version}-1" || fail "deb version is not ${version}-1"
    licences=(copyright NOTICE UPSTREAM_ATTRIBUTION.md)
    [ "$(readlink /usr/bin/hermes-ultra)" = "${name}" ] || fail "/usr/bin/hermes-ultra does not point at ${name}"
    /usr/bin/hermes-ultra --version >/dev/null
    ;;
  *.rpm)
    rpm -i "${pkg}"
    files="$(rpm -ql "${name}")"
    arch="$(rpm -q --qf '%{ARCH}' "${name}")"
    [ "${arch}" = "$(uname -m)" ] || fail "rpm architecture ${arch}"
    [ "$(rpm -q --qf '%{VERSION}' "${name}")" = "${version}" ] || fail "rpm version is not ${version}"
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
