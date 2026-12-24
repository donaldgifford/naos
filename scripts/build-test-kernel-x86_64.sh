#!/usr/bin/env bash
#
# build-test-kernel-x86_64.sh
#
# Build the x86_64 test kernel used by naos-linux and copy it to
# testdata/vmlinux. The kernel version and its checksum are pinned below, so
# every machine (including CI) boots the same kernel. See DEVELOPMENT.md for
# the build dependencies and the reason for each config option.
#
# The source is downloaded to target/test-kernel/. Set NAOS_KERNEL_SRC to build
# an existing kernel tree instead; its .config is overwritten.
#
# CI caches the result under a hash of this file, so any edit here rebuilds it.

set -Eeuo pipefail

# To upgrade: change both values. The checksum comes from
# https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc
readonly KERNEL_VERSION="6.12.122"
readonly KERNEL_SHA256="9996dbb27157f37ead16b49d64fef540a5a49e87165aeb129dd088d1dfc18f3a"
readonly KERNEL_URL="https://cdn.kernel.org/pub/linux/kernel/v${KERNEL_VERSION%%.*}.x/linux-${KERNEL_VERSION}.tar.xz"

# Enough to boot under naos-linux, print to serial, run an init from an
# initramfs, find virtio-mmio devices, drive a virtio disk, mount an ext4 root
# filesystem from it, drive a virtio network card, take an IP address from the
# command line, and give an SSH session a terminal, on top of tinyconfig.
readonly KERNEL_OPTIONS=(
  64BIT
  PRINTK
  EARLY_PRINTK
  TTY
  SERIAL_8250
  SERIAL_8250_CONSOLE
  BINFMT_ELF
  BLK_DEV_INITRD
  RD_GZIP
  BINFMT_SCRIPT
  PROC_FS
  SYSFS
  DEVTMPFS
  HYPERVISOR_GUEST
  PARAVIRT
  KVM_GUEST
  VIRTIO_MENU
  VIRTIO_MMIO
  VIRTIO_MMIO_CMDLINE_DEVICES
  BLOCK
  VIRTIO_BLK
  EXT4_FS
  POSIX_TIMERS
  MULTIUSER
  FUTEX
  NET
  UNIX
  INET
  NETDEVICES
  VIRTIO_NET
  IP_PNP
  UNIX98_PTYS
)

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
readonly WORK_DIR="${REPO_ROOT}/target/test-kernel"
readonly KERNEL_SRC="${NAOS_KERNEL_SRC:-${WORK_DIR}/linux-${KERNEL_VERSION}}"
readonly VMLINUX="${REPO_ROOT}/testdata/vmlinux"

err() {
  echo "[$(date +'%Y-%m-%dT%H:%M:%S%z')]: $*" >&2
}

die() {
  err "$*"
  exit 1
}

check_prerequisites() {
  local cmd
  for cmd in make gcc flex bison bc curl tar xz sha256sum; do
    command -v "${cmd}" >/dev/null 2>&1 \
      || die "Required build tool not found: ${cmd}. See DEVELOPMENT.md for the full list."
  done
}

# Download and unpack the pinned kernel, unless it is already there.
fetch_kernel() {
  if [[ -n "${NAOS_KERNEL_SRC:-}" ]]; then
    [[ -f "${KERNEL_SRC}/Makefile" ]] \
      || die "NAOS_KERNEL_SRC=${KERNEL_SRC} is not a kernel source tree (no Makefile)."
    err "Using ${KERNEL_SRC} instead of the pinned ${KERNEL_VERSION}."
    return
  fi
  if [[ -d "${KERNEL_SRC}" ]]; then
    return
  fi

  local archive="${WORK_DIR}/linux-${KERNEL_VERSION}.tar.xz"
  mkdir -p "${WORK_DIR}"
  err "Downloading ${KERNEL_URL}"
  curl -fsSL --retry 3 -o "${archive}" "${KERNEL_URL}"
  echo "${KERNEL_SHA256}  ${archive}" | sha256sum --check --quiet \
    || die "Checksum mismatch for ${archive}."

  # Unpack beside the final path, so an interrupted run leaves no partial tree
  # that a later run would mistake for a complete one.
  local unpack_dir
  unpack_dir="$(mktemp -d "${WORK_DIR}/unpack.XXXXXX")"
  tar -xJf "${archive}" -C "${unpack_dir}"
  mv "${unpack_dir}/linux-${KERNEL_VERSION}" "${KERNEL_SRC}"
  rmdir "${unpack_dir}"
  rm -f "${archive}"
}

configure_kernel() {
  local option
  make -C "${KERNEL_SRC}" tinyconfig >/dev/null
  for option in "${KERNEL_OPTIONS[@]}"; do
    "${KERNEL_SRC}/scripts/config" --file "${KERNEL_SRC}/.config" --enable "${option}"
  done
  # Resolve any new dependencies tinyconfig did not pull in.
  make -C "${KERNEL_SRC}" olddefconfig >/dev/null

  # olddefconfig silently drops an option whose dependencies are not met.
  for option in "${KERNEL_OPTIONS[@]}"; do
    grep -qx "CONFIG_${option}=y" "${KERNEL_SRC}/.config" \
      || die "CONFIG_${option} was dropped by olddefconfig."
  done
}

build_kernel() {
  local jobs
  jobs="$(nproc 2>/dev/null || echo 4)"
  err "Building vmlinux (jobs=${jobs})..."
  make -C "${KERNEL_SRC}" -j"${jobs}" vmlinux
}

install_kernel() {
  mkdir -p "$(dirname "${VMLINUX}")"
  # Rename into place. This also replaces the symlink older versions of this
  # script made, instead of writing through it.
  cp "${KERNEL_SRC}/vmlinux" "${VMLINUX}.tmp"
  mv -f "${VMLINUX}.tmp" "${VMLINUX}"
}

main() {
  check_prerequisites
  fetch_kernel
  configure_kernel
  build_kernel
  install_kernel
  err "Built ${VMLINUX}. Boot it with: just run --kernel testdata/vmlinux"
}

main "$@"
