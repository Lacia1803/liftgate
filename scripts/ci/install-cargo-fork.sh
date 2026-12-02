#!/usr/bin/env bash
# Install a pinned, SHA-256-verified release of huacnlee/cargo onto $CARGO_HOME/bin
# for GitHub Actions CI jobs without background self-updates or daemon guards.
set -euo pipefail

ver="${CARGO_FORK_VERSION:-0.103.0-2}"
cargo_bin_dir="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p "${cargo_bin_dir}"

case "${RUNNER_OS:-}-${RUNNER_ARCH:-}" in
  Linux-X64)
    asset="cargo-${ver}-x86_64-unknown-linux-gnu.tar.gz"
    sha="7a5eb5296399fb78794c70b430ebef2ada53cc88eccbb020fab42417ed7118af"
    ;;
  Linux-ARM64)
    asset="cargo-${ver}-aarch64-unknown-linux-gnu.tar.gz"
    sha="15eacd248ad92bb040f059e5f247d434c194233e2ce0fbca16d17664ae57bbbc"
    ;;
  macOS-ARM64)
    asset="cargo-${ver}-aarch64-apple-darwin.tar.gz"
    sha="70107075c534d89d22c422974c32db9b8566d6669a067800b37a9a158c24341f"
    ;;
  macOS-X64)
    asset="cargo-${ver}-x86_64-apple-darwin.tar.gz"
    sha="7d1574659a66ebf179808ff371d89bc3be8ba67734b598029deeb7b3d01bfc8a"
    ;;
  Windows-X64)
    asset="cargo-${ver}-x86_64-pc-windows-msvc.zip"
    sha="08a4ee20632364c124eba82358d3cc22d5ebe8c107050f40687987615e3f4fdf"
    ;;
  *)
    echo "Unsupported runner ${RUNNER_OS:-unknown}-${RUNNER_ARCH:-unknown}; keeping stock cargo"
    cargo -V
    exit 0
    ;;
esac

tmp_dir="$(mktemp -d)"
cleanup() {
  rm -rf "${tmp_dir}"
}
trap cleanup EXIT

curl --proto '=https' --tlsv1.2 -fsSL --retry 5 \
  "https://github.com/huacnlee/cargo/releases/download/v${ver}/${asset}" \
  -o "${tmp_dir}/${asset}"

if command -v sha256sum >/dev/null 2>&1; then
  echo "${sha}  ${tmp_dir}/${asset}" | sha256sum -c -
else
  echo "${sha}  ${tmp_dir}/${asset}" | shasum -a 256 -c -
fi

# Stage and move into place (never write through rustup's hardlink on Windows).
if [ "${RUNNER_OS:-}" = "Windows" ]; then
  7z x -y "${tmp_dir}/${asset}" -o"${tmp_dir}/out" >/dev/null
  staged="${cargo_bin_dir}/.cargo-staged-$$.exe"
  cp "${tmp_dir}/out/cargo.exe" "${staged}"
  mv -f "${staged}" "${cargo_bin_dir}/cargo.exe"
else
  tar -xzf "${tmp_dir}/${asset}" -C "${tmp_dir}"
  chmod +x "${tmp_dir}/cargo"
  staged="${cargo_bin_dir}/.cargo-staged-$$"
  cp "${tmp_dir}/cargo" "${staged}"
  mv -f "${staged}" "${cargo_bin_dir}/cargo"
fi

export PATH="${cargo_bin_dir}:${PATH}"
if [ -n "${GITHUB_PATH:-}" ]; then
  echo "${cargo_bin_dir}" >> "${GITHUB_PATH}"
fi
cargo -V
