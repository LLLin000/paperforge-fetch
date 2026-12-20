#!/usr/bin/env bash
set -euo pipefail

# Install paperforge-fetch on macOS or Linux from GitHub Releases or local source.
#
# Usage:
#   ./scripts/install.sh
#   ./scripts/install.sh --from-source
#   ./scripts/install.sh --version v0.1.1 --install-dir "$HOME/.local/bin"

VERSION="latest"
REPO="LLLin000/paperforge-fetch"
INSTALL_DIR="${HOME}/.local/bin"
FROM_SOURCE=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="$2"
      shift 2
      ;;
    --repo)
      REPO="$2"
      shift 2
      ;;
    --install-dir)
      INSTALL_DIR="$2"
      shift 2
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    -h|--help)
      cat <<'EOF'
Usage: install.sh [OPTIONS]

Options:
  --version <TAG>       Release tag to install (default: latest)
  --repo <OWNER/REPO>   GitHub repository (default: LLLin000/paperforge-fetch)
  --install-dir <DIR>   Destination directory (default: ~/.local/bin)
  --from-source         Build locally with cargo instead of downloading a release
  -h, --help            Show this help message
EOF
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
mkdir -p "${INSTALL_DIR}"
DEST_BIN="${INSTALL_DIR}/paperforge-fetch"

install_from_source() {
  if [[ ! -f "${REPO_ROOT}/Cargo.toml" ]]; then
    echo "error: Cargo.toml not found in ${REPO_ROOT}" >&2
    exit 1
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found on PATH; install Rust via https://rustup.rs" >&2
    exit 1
  fi
  echo "Building paperforge-fetch (release, --features browser) from ${REPO_ROOT} ..."
  (cd "${REPO_ROOT}" && cargo build --release --features browser)
  install -m 0755 "${REPO_ROOT}/target/release/paperforge-fetch" "${DEST_BIN}"
}

install_from_release() {
  local os arch pattern api_url asset_url tmp_dir archive
  os="$(uname -s | tr '[:upper:]' '[:lower:]')"
  arch="$(uname -m)"
  case "${os}" in
    darwin) os="macos" ;;
    linux) os="linux" ;;
    *)
      echo "Unsupported OS: ${os}" >&2
      return 1
      ;;
  esac
  case "${arch}" in
    x86_64|amd64) arch="x64" ;;
    arm64|aarch64) arch="arm64" ;;
    *)
      echo "Unsupported architecture: ${arch}" >&2
      return 1
      ;;
  esac
  pattern="paperforge-fetch-${os}-${arch}"

  if [[ "${VERSION}" == "latest" ]]; then
    api_url="https://api.github.com/repos/${REPO}/releases/latest"
  else
    api_url="https://api.github.com/repos/${REPO}/releases/tags/${VERSION}"
  fi

  echo "Checking GitHub release metadata (${api_url}) ..."
  asset_url="$(curl -fsSL -H 'User-Agent: paperforge-fetch-installer' "${api_url}" \
    | grep -Eo '"browser_download_url":[[:space:]]*"[^"]+"' \
    | cut -d'"' -f4 \
    | grep -i "${pattern}" \
    | head -n 1 || true)"

  if [[ -z "${asset_url}" ]]; then
    echo "No prebuilt release asset matching '${pattern}' found in ${REPO} (${VERSION})." >&2
    return 1
  fi

  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "${tmp_dir}"' EXIT
  archive="${tmp_dir}/$(basename "${asset_url}")"
  echo "Downloading ${asset_url} ..."
  curl -fsSL -H 'User-Agent: paperforge-fetch-installer' -o "${archive}" "${asset_url}"

  case "${archive}" in
    *.tar.gz|*.tgz)
      tar -xzf "${archive}" -C "${tmp_dir}"
      local bin_found
      bin_found="$(find "${tmp_dir}" -type f -name 'paperforge-fetch' | head -n 1)"
      if [[ -z "${bin_found}" ]]; then
        echo "paperforge-fetch binary not found inside archive" >&2
        return 1
      fi
      install -m 0755 "${bin_found}" "${DEST_BIN}"
      ;;
    *.zip)
      unzip -q "${archive}" -d "${tmp_dir}/extracted"
      local bin_found
      bin_found="$(find "${tmp_dir}/extracted" -type f -name 'paperforge-fetch' | head -n 1)"
      if [[ -z "${bin_found}" ]]; then
        echo "paperforge-fetch binary not found inside zip archive" >&2
        return 1
      fi
      install -m 0755 "${bin_found}" "${DEST_BIN}"
      ;;
    *)
      install -m 0755 "${archive}" "${DEST_BIN}"
      ;;
  esac
}

if [[ "${FROM_SOURCE}" -eq 1 ]]; then
  install_from_source
else
  if ! install_from_release; then
    if [[ -f "${REPO_ROOT}/Cargo.toml" ]]; then
      echo "Falling back to local source build..."
      install_from_source
    else
      exit 1
    fi
  fi
fi

echo "Installed: ${DEST_BIN}"
"${DEST_BIN}" --version

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "Tip: add '${INSTALL_DIR}' to your PATH, e.g.:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
