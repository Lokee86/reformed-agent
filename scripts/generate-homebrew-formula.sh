#!/usr/bin/env bash
set -euo pipefail

STAGED_DRY_RUN=false
if [[ "${1:-}" == "--staged-dry-run" ]]; then
  STAGED_DRY_RUN=true
  shift
fi

VERSION="${1:?pass the tag of a release built with reformed-agent archives}"
if [[ "${VERSION}" == v0.22.0 && "${STAGED_DRY_RUN}" != "true" ]]; then
  echo "v0.22.0 uses the existing pinned formula and its original archive names." >&2
  exit 2
fi
REPO="https://github.com/yungSNAT/reformed-agent"
FORMULA_DIR="Formula"
FORMULA_FILE="${FORMULA_DIR}/reformed-agent.rb"

sha256_file() {
  sha256sum "$1" | awk '{print $1}'
}

MACOS_AARCH64_SHA="$(sha256_file dist/reformed-agent-macos-aarch64.tar.gz)"
MACOS_X86_64_SHA="$(sha256_file dist/reformed-agent-macos-x86_64.tar.gz)"
LINUX_AARCH64_SHA="$(sha256_file dist/reformed-agent-linux-aarch64.tar.gz)"
LINUX_X86_64_SHA="$(sha256_file dist/reformed-agent-linux-x86_64.tar.gz)"

mkdir -p "${FORMULA_DIR}"

cat > "${FORMULA_FILE}" <<EOF
class ReformedAgent < Formula
  desc "Reformed Agent autonomous AI agent"
  homepage "${REPO}"
  version "${VERSION#v}"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "${REPO}/releases/download/${VERSION}/reformed-agent-macos-aarch64.tar.gz"
      sha256 "${MACOS_AARCH64_SHA}"
    else
      url "${REPO}/releases/download/${VERSION}/reformed-agent-macos-x86_64.tar.gz"
      sha256 "${MACOS_X86_64_SHA}"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "${REPO}/releases/download/${VERSION}/reformed-agent-linux-aarch64.tar.gz"
      sha256 "${LINUX_AARCH64_SHA}"
    else
      url "${REPO}/releases/download/${VERSION}/reformed-agent-linux-x86_64.tar.gz"
      sha256 "${LINUX_X86_64_SHA}"
    end
  end

  def install
    bin.install "reformed"
  end

  test do
    system "#{bin}/reformed", "--version"
  end
end
EOF

echo "Generated ${FORMULA_FILE} for ${VERSION}"
