#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
VERSION="${1:-}"
BINARY="${2:-}"
OUT_DIR="${3:-}"

if [[ -z "${VERSION}" ]]; then
  VERSION="$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "${ROOT}/Cargo.toml" | head -n 1)"
fi
VERSION="${VERSION#v}"
if [[ -z "${VERSION}" ]]; then
  echo "version is empty" >&2
  exit 1
fi

if [[ -z "${BINARY}" ]]; then
  BINARY="${ROOT}/target/release/pbx-server"
fi
if [[ -z "${OUT_DIR}" ]]; then
  OUT_DIR="${ROOT}/dist"
fi
if [[ ! -f "${BINARY}" ]]; then
  echo "binary not found: ${BINARY}" >&2
  exit 1
fi

ARCH="$(uname -m)"
case "${ARCH}" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
esac
OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
case "${OS}" in
  darwin) OS="macos" ;;
  linux*) OS="linux" ;;
esac
PLATFORM="${OS}-${ARCH}"

NAME="rusterisk-${VERSION}-${PLATFORM}"
STAGE="${OUT_DIR}/${NAME}"
ARCHIVE="${OUT_DIR}/${NAME}.tar.gz"

mkdir -p "${OUT_DIR}"
rm -rf "${STAGE}"
mkdir -p "${STAGE}"
cp "${BINARY}" "${STAGE}/pbx-server"
chmod +x "${STAGE}/pbx-server"
for file in config.toml.example README.md LICENSE LICENSE-MIT LICENSE-APACHE; do
  cp "${ROOT}/${file}" "${STAGE}/${file}"
done

tar -C "${STAGE}" -czf "${ARCHIVE}" .
(
  cd "${OUT_DIR}"
  sha256sum "$(basename "${ARCHIVE}")" > "$(basename "${ARCHIVE}").sha256"
)
rm -rf "${STAGE}"
echo "Created ${ARCHIVE}"
echo "Wrote ${ARCHIVE}.sha256"
