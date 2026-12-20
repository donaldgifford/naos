#!/usr/bin/env bash
#
# build-initramfs.sh
#
# Build the guest root filesystem used to try naos-linux interactively: a
# static busybox and an /init script, packed as testdata/initramfs.cpio.gz.
# Boot it with:
#
#   just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz
#
# The busybox version and its checksum are pinned below. The source is
# downloaded to target/initramfs/. See DEVELOPMENT.md for the build
# dependencies.
#
# busybox is linked statically with the host's C library. To use another
# compiler, set CROSS_COMPILE to its prefix: busybox's Makefile reads it.
#
# The root filesystem tree is left in target/initramfs/rootfs.
# build-rootfs-image.sh makes a disk image from the same tree.
#
# CI caches the result under a hash of this file, so any edit here rebuilds it.

set -Eeuo pipefail

# To upgrade: change both values. The checksum comes from
# https://busybox.net/downloads/busybox-<version>.tar.bz2.sha256
readonly BUSYBOX_VERSION="1.38.0"
readonly BUSYBOX_SHA256="34f9ea6ff8636f2c9241153b9114eefa9e65674a45318ae1ef95bb5f31c53bb2"
readonly BUSYBOX_URL="https://busybox.net/downloads/busybox-${BUSYBOX_VERSION}.tar.bz2"

# On top of allnoconfig, which builds a busybox with no applets at all.
readonly BUSYBOX_OPTIONS=(
  STATIC # no shared libraries: the image holds nothing but busybox
  LFS    # 64-bit file offsets; other options depend on it
  ASH    # the shell, and its features below
  ASH_JOB_CONTROL
  ASH_ECHO
  ASH_PRINTF
  ASH_TEST
  SH_IS_ASH
  FEATURE_EDITING # line editing and history at the prompt
  FEATURE_SH_STANDALONE
  FEATURE_PREFER_APPLETS
  CTTYHACK # give the shell a controlling terminal, so job control works
  SETSID
  MOUNT # /init mounts /proc, /sys and /dev
  UMOUNT
  MKDIR
  SYNC   # write cached data to the disk, when the root is one
  DD     # copy raw blocks of a disk; the disk tests use it
  FEATURE_DD_IBS_OBS # for dd's conv=fsync
  REBOOT # how a guest stops the VM
  POWEROFF
  HALT
  LS
  CAT
  UNAME
  PS
  DMESG
  FREE
)

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
readonly WORK_DIR="${REPO_ROOT}/target/initramfs"
readonly BUSYBOX_SRC="${WORK_DIR}/busybox-${BUSYBOX_VERSION}"
readonly ROOTFS="${WORK_DIR}/rootfs"
readonly IMAGE="${REPO_ROOT}/testdata/initramfs.cpio.gz"

err() {
  echo "[$(date +'%Y-%m-%dT%H:%M:%S%z')]: $*" >&2
}

die() {
  err "$*"
  exit 1
}

check_prerequisites() {
  local cmd
  for cmd in make gcc curl tar bzip2 sha256sum cpio gzip; do
    command -v "${cmd}" >/dev/null 2>&1 \
      || die "Required build tool not found: ${cmd}. See DEVELOPMENT.md for the full list."
  done
}

# Download and unpack the pinned busybox, unless it is already there.
fetch_busybox() {
  if [[ -d "${BUSYBOX_SRC}" ]]; then
    return
  fi

  local archive="${WORK_DIR}/busybox-${BUSYBOX_VERSION}.tar.bz2"
  mkdir -p "${WORK_DIR}"
  err "Downloading ${BUSYBOX_URL}"
  curl -fsSL --retry 3 -o "${archive}" "${BUSYBOX_URL}"
  echo "${BUSYBOX_SHA256}  ${archive}" | sha256sum --check --quiet \
    || die "Checksum mismatch for ${archive}."

  # Unpack beside the final path, so an interrupted run leaves no partial tree
  # that a later run would mistake for a complete one.
  local unpack_dir
  unpack_dir="$(mktemp -d "${WORK_DIR}/unpack.XXXXXX")"
  tar -xjf "${archive}" -C "${unpack_dir}"
  mv "${unpack_dir}/busybox-${BUSYBOX_VERSION}" "${BUSYBOX_SRC}"
  rmdir "${unpack_dir}"
  rm -f "${archive}"
}

configure_busybox() {
  local option
  make -C "${BUSYBOX_SRC}" allnoconfig >/dev/null
  for option in "${BUSYBOX_OPTIONS[@]}"; do
    sed -i "s/^# CONFIG_${option} is not set$/CONFIG_${option}=y/" "${BUSYBOX_SRC}/.config"
  done
  # Take the default for anything the options above made newly visible.
  # `yes` exits on SIGPIPE when make is done, which is not a failure.
  (yes "" || true) | make -C "${BUSYBOX_SRC}" oldconfig >/dev/null

  # oldconfig silently drops an option whose dependencies are not met.
  for option in "${BUSYBOX_OPTIONS[@]}"; do
    grep -qx "CONFIG_${option}=y" "${BUSYBOX_SRC}/.config" \
      || die "CONFIG_${option} is not set in the busybox config."
  done
}

build_busybox() {
  # busybox prints its build time in the shell banner. Pin it, so that two
  # builds of the same source give the same binary.
  export SOURCE_DATE_EPOCH=0
  local jobs
  jobs="$(nproc 2>/dev/null || echo 4)"
  err "Building busybox (jobs=${jobs})..."
  make -C "${BUSYBOX_SRC}" -j"${jobs}" busybox >/dev/null
}

# Lay out the root filesystem: busybox, a link per applet, and /init.
build_rootfs() {
  rm -rf "${ROOTFS}"
  mkdir -p "${ROOTFS}"/{bin,sbin,proc,sys,dev,root}
  make -C "${BUSYBOX_SRC}" CONFIG_PREFIX="${ROOTFS}" install >/dev/null
  # The kernel runs /init from an initramfs and /sbin/init from a disk. One
  # script serves both.
  ln -s ../init "${ROOTFS}/sbin/init"

  # /init is the first program the kernel runs. /dev/console already exists
  # in the kernel's built-in root, and devtmpfs replaces it with the full set.
  cat >"${ROOTFS}/init" <<'INIT'
#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev

# On a disk root there was no /dev/console when the kernel started this
# script, so it has no input or output yet. In an initramfs this changes
# nothing.
exec </dev/console >/dev/console 2>&1

echo
echo "naos guest: busybox shell on ttyS0."
echo "Stop the VM with Ctrl-a x, with 'reboot -f', or by leaving the shell."

# cttyhack makes the serial console the shell's controlling terminal.
setsid cttyhack /bin/sh

# The shell exited. PID 1 must not, so ask the kernel to reset: naos treats
# that as a clean stop.
reboot -f
INIT
  chmod 0755 "${ROOTFS}/init"
}

pack_image() {
  mkdir -p "$(dirname "${IMAGE}")"
  # The same tree must pack to the same bytes, so fix everything cpio records
  # that varies between runs: timestamps, name order, owner, inode numbers.
  find "${ROOTFS}" -exec touch --no-dereference --date=@0 {} +
  # --owner: every file belongs to root in the guest, whoever ran this script.
  (cd "${ROOTFS}" && find . -print0 | LC_ALL=C sort -z \
    | cpio --null --create --format=newc --owner=+0:+0 --reproducible --quiet) \
    | gzip -9 -n >"${IMAGE}.tmp"
  mv -f "${IMAGE}.tmp" "${IMAGE}"
}

main() {
  check_prerequisites
  fetch_busybox
  configure_busybox
  build_busybox
  build_rootfs
  pack_image
  err "Built ${IMAGE} ($(du -h "${IMAGE}" | cut -f1))."
  err "Boot it with: just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz"
}

main "$@"
