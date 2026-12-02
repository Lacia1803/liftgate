#!/usr/bin/env bash
# Configure fast native linkers or extract self-contained GHCR cross-toolchains
# without running apt-get update/upgrade on release runners.
set -euo pipefail

target="${1:?target triple required}"
kind="${2:?cross_kind required}"
target_upper="$(printf '%s' "${target}" | tr '[:lower:]-.' '[:upper:]__')"

ensure_llvm_symlinks() {
  for tool in clang ld.lld; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
      for cand in /usr/bin/${tool}-*; do
        if [ -x "${cand}" ]; then
          sudo ln -sf "${cand}" "/usr/local/bin/${tool}"
          break
        fi
      done
    fi
  done
}

case "${kind}" in
  none)
    if [ "${RUNNER_OS:-}" = "Windows" ]; then
      echo "CARGO_TARGET_${target_upper}_LINKER=rust-lld" >> "${GITHUB_ENV}"
    elif [ "${RUNNER_OS:-}" = "Linux" ]; then
      ensure_llvm_symlinks
      if command -v ld.lld >/dev/null 2>&1; then
        echo "CARGO_TARGET_${target_upper}_RUSTFLAGS=-C link-arg=-fuse-ld=lld" >> "${GITHUB_ENV}"
      fi
    fi
    ;;
  ghcr)
    case "${RUNNER_ARCH:-}" in
      X64) arch="amd64" ;;
      ARM64) arch="arm64v8" ;;
      *) echo "::error::Unsupported RUNNER_ARCH ${RUNNER_ARCH:-unknown}"; exit 1 ;;
    esac
    img_suffix=""
    case "${target}" in
      *-freebsd*) img_suffix="12" ;;
    esac
    image="ghcr.io/taiki-e/rust-cross-toolchain:${target}${img_suffix}-dev-${arch}"
    cid="$(docker create "${image}")"
    tmp_tc="$(mktemp -d)"
    cleanup() {
      docker rm -f "${cid}" >/dev/null 2>&1 || true
      rm -rf "${tmp_tc}"
    }
    trap cleanup EXIT

    ensure_llvm_symlinks
    docker cp "${cid}:/${target}/." "${tmp_tc}/"

    case "${target}" in
      *-linux-gnu*)
        sudo rm -rf "/${target}"
        sudo cp -a "${tmp_tc}" "/${target}"
        sudo cp -rn "${tmp_tc}/." /usr/
        for d in "/${target}"/*-linux-gnu*; do
          if [ -d "${d}" ] && [ ! -e "/${target}/${target}" ]; then
            sudo ln -s "${d}" "/${target}/${target}"
          fi
        done
        if [ -d "/${target}/lib/gcc-cross" ]; then
          for g in "/${target}/lib/gcc-cross"/*; do
            if [ -d "${g}" ] && [ ! -e "/${target}/lib/gcc-cross/${target}" ]; then
              sudo ln -s "${g}" "/${target}/lib/gcc-cross/${target}"
            fi
          done
        fi
        printf '%s\n' \
          '#!/usr/bin/env bash' \
          "export LD_LIBRARY_PATH=\"/${target}/lib/x86_64-linux-gnu:/${target}/lib/aarch64-linux-gnu:/${target}/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}\"" \
          "exec \"/${target}/bin/${target}-clang\" \"\$@\"" \
          | sudo tee "/usr/local/bin/${target}-linker" >/dev/null
        sudo chmod +x "/usr/local/bin/${target}-linker"
        echo "CARGO_TARGET_${target_upper}_LINKER=/usr/local/bin/${target}-linker" >> "${GITHUB_ENV}"
        ;;
      *)
        sudo cp -r "${tmp_tc}/." /usr/local/
        if [ -x "/usr/local/bin/${target}-gcc" ]; then
          echo "CARGO_TARGET_${target_upper}_LINKER=${target}-gcc" >> "${GITHUB_ENV}"
        elif [ -x "/usr/local/bin/${target}-clang" ]; then
          echo "CARGO_TARGET_${target_upper}_LINKER=${target}-clang" >> "${GITHUB_ENV}"
        else
          echo "::error::No cross linker found under /usr/local/bin for ${target}"
          exit 1
        fi
        ;;
    esac
    ;;
  *)
    echo "::error::Unknown cross_kind '${kind}'"
    exit 1
    ;;
esac
