#!/bin/sh
set -eu

# Cross passes the target triple and runs as root inside the build image.
case "${1-}" in
    i686-pc-windows-gnu|x86_64-pc-windows-gnu) set -- nasm ;;
    mold) set -- mold clang ;;
    *) echo "Unknown build dependency set" >&2; exit 2 ;;
esac

apt_get() {
    set -- apt-get -o Acquire::http::Timeout=30 "$@"
    if [ "$(id -u)" != 0 ]; then set -- sudo "$@"; fi
    "$@"
}

# A mirror can change between the index and package downloads. Refresh both.
for delay in 0 5 10; do
    if [ "$delay" -gt 0 ]; then sleep "$delay"; fi
    if apt_get -o APT::Update::Error-Mode=any update -qq &&
        apt_get install -y -qq --no-install-recommends "$@"; then
        exit 0
    fi
done
exit 1
