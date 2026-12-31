#!/usr/bin/env bash

set -euo pipefail

REPO="Extra-Chill/homeboy"
TAG="v${HOMEBOY_VERSION}"
echo "Installing Homeboy ${HOMEBOY_VERSION}..."

OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m)

case "${OS}-${ARCH}" in
  linux-x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
  linux-aarch64) TARGET="aarch64-unknown-linux-gnu" ;;
  darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
  darwin-arm64) TARGET="aarch64-apple-darwin" ;;
  *)
    echo "::error::Unsupported platform: ${OS}-${ARCH}"
    exit 1
    ;;
esac

ARCHIVE="homeboy-${TARGET}.tar.xz"
URL="https://github.com/${REPO}/releases/download/${TAG}/${ARCHIVE}"

tmp_dir=$(mktemp -d)
trap 'rm -rf "${tmp_dir}"' EXIT

echo "Downloading ${URL}..."
curl -fsSL "${URL}" -o "${tmp_dir}/${ARCHIVE}"
curl -fsSL "${URL}.sha256" -o "${tmp_dir}/${ARCHIVE}.sha256"

# Compare the expected digest to this archive, regardless of the filename
# printed by the sidecar. Never extract or execute an unverified download.
read -r expected _ < "${tmp_dir}/${ARCHIVE}.sha256" || true
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum < "${tmp_dir}/${ARCHIVE}")
else
  actual=$(shasum -a 256 < "${tmp_dir}/${ARCHIVE}")
fi
if [[ ! "${expected:-}" =~ ^[a-f0-9]{64}$ || "${expected}" != "${actual%% *}" ]]; then
  echo "::error::Checksum verification failed for ${TAG}/${ARCHIVE}"
  exit 1
fi

mkdir "${tmp_dir}/extract"
tar -xJf "${tmp_dir}/${ARCHIVE}" -C "${tmp_dir}/extract"

BINARY=$(find "${tmp_dir}/extract" -name "homeboy" -type f -print -quit)
if [ -z "${BINARY}" ]; then
  echo "::error::Could not find homeboy binary in archive"
  exit 1
fi

chmod +x "${BINARY}"
identity=$("${BINARY}" --version)
installed_version=${identity#homeboy }
if [[ "${installed_version%%+*}" != "${HOMEBOY_VERSION%%+*}" ]]; then
  echo "::error::Expected Homeboy ${HOMEBOY_VERSION} from ${TAG}, got ${identity}"
  exit 1
fi
destination=${HOMEBOY_ACTION_INSTALL_PATH:-/usr/local/bin/homeboy}
if [ -n "${HOMEBOY_ACTION_INSTALL_PATH:-}" ]; then
  mv "${BINARY}" "${destination}"
else
  sudo mv "${BINARY}" "${destination}"
fi
echo "Homeboy ${identity#homeboy } installed successfully"
