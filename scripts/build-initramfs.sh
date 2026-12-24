#!/usr/bin/env bash
#
# build-initramfs.sh
#
# Build the guest root filesystem used to try naos-linux interactively: a
# static busybox, an SSH server (dropbear) and an /init script, packed as
# testdata/initramfs.cpio.gz. Boot it with:
#
#   just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz
#
# The busybox and dropbear versions and their checksums are pinned below.
# The sources are downloaded to target/initramfs/. See DEVELOPMENT.md for the
# build dependencies.
#
# Both are linked statically with the host's C library. To use another
# compiler, set CROSS_COMPILE to its prefix, as for a kernel build.
#
# Logging in
# ----------
# The image lets one key log in as root over SSH: the public half of
# testdata/ssh-test-key, which this script makes if it is not there. The
# key is for tests. It is as secret as this checkout is, the image is the
# same from build to build only for a given key, and a guest built this way
# belongs on the link `just net-up` makes and nowhere else.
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
  IP # set the network card up by hand, and look at it
  FEATURE_IP_ADDRESS
  FEATURE_IP_LINK
  FEATURE_IP_ROUTE
  PING # the network tests use it
  CHOWN # /init gives root's files to root on a disk image
  FEATURE_FANCY_PING # -c, -s and -W, and a line per reply
)

# To upgrade: change both values. The checksum is in
# https://matt.ucc.asn.au/dropbear/releases/SHA256SUM.asc
readonly DROPBEAR_VERSION="2026.95"
readonly DROPBEAR_SHA256="931b8ed5e8f5493951af656bf0e52164e7cc49a073f8942fabb580472680ad36"
readonly DROPBEAR_URL="https://matt.ucc.asn.au/dropbear/releases/dropbear-${DROPBEAR_VERSION}.tar.bz2"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
readonly WORK_DIR="${REPO_ROOT}/target/initramfs"
readonly BUSYBOX_SRC="${WORK_DIR}/busybox-${BUSYBOX_VERSION}"
readonly DROPBEAR_SRC="${WORK_DIR}/dropbear-${DROPBEAR_VERSION}"
readonly ROOTFS="${WORK_DIR}/rootfs"
readonly TEST_KEY="${REPO_ROOT}/testdata/ssh-test-key"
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
  for cmd in make curl tar bzip2 sha256sum cpio gzip ssh-keygen; do
    command -v "${cmd}" >/dev/null 2>&1 \
      || die "Required build tool not found: ${cmd}. See DEVELOPMENT.md for the full list."
  done
  command -v "${CROSS_COMPILE:-}gcc" >/dev/null 2>&1 \
    || die "Required build tool not found: ${CROSS_COMPILE:-}gcc. See DEVELOPMENT.md."
}

# Download and unpack a pinned source archive, unless it is already there.
#   fetch <name-version> <url> <sha256>
fetch() {
  local name="$1" url="$2" sha256="$3"
  if [[ -d "${WORK_DIR}/${name}" ]]; then
    return
  fi

  local archive="${WORK_DIR}/${name}.tar.bz2"
  mkdir -p "${WORK_DIR}"
  err "Downloading ${url}"
  curl -fsSL --retry 3 -o "${archive}" "${url}"
  echo "${sha256}  ${archive}" | sha256sum --check --quiet \
    || die "Checksum mismatch for ${archive}."

  # Unpack beside the final path, so an interrupted run leaves no partial tree
  # that a later run would mistake for a complete one.
  local unpack_dir
  unpack_dir="$(mktemp -d "${WORK_DIR}/unpack.XXXXXX")"
  tar -xjf "${archive}" -C "${unpack_dir}"
  mv "${unpack_dir}/${name}" "${WORK_DIR}/${name}"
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

# Build dropbear as one program, dropbearmulti, that is the server or the
# key tool depending on the name it is run by.
build_dropbear() {
  local jobs host=()
  jobs="$(nproc 2>/dev/null || echo 4)"
  if [[ -n "${CROSS_COMPILE:-}" ]]; then
    host=("--host=${CROSS_COMPILE%-}")
  fi
  # Logging in is by key only, so nothing here needs the C library's
  # password hashing, which a static build may not have.
  cat >"${DROPBEAR_SRC}/localoptions.h" <<'OPTIONS'
#define DROPBEAR_SVR_PASSWORD_AUTH 0
OPTIONS
  err "Building dropbear (jobs=${jobs})..."
  # No compression library, and none of the login records a busybox system
  # does not keep.
  (cd "${DROPBEAR_SRC}" && ./configure "${host[@]}" \
    CC="${CROSS_COMPILE:-}gcc" \
    --enable-static --disable-zlib --disable-pam --disable-syslog \
    --disable-lastlog --disable-utmp --disable-utmpx --disable-wtmp \
    --disable-wtmpx --disable-pututline --disable-pututxline >/dev/null)
  make -C "${DROPBEAR_SRC}" -j"${jobs}" \
    PROGRAMS="dropbear dropbearkey" MULTI=1 STATIC=1 >/dev/null
}

# Make the key pair the tests log in with, unless there is one.
make_test_key() {
  if [[ -f "${TEST_KEY}" && -f "${TEST_KEY}.pub" ]]; then
    return
  fi
  mkdir -p "$(dirname "${TEST_KEY}")"
  rm -f "${TEST_KEY}" "${TEST_KEY}.pub"
  ssh-keygen -q -t ed25519 -N "" -C "naos-test-key" -f "${TEST_KEY}"
  err "Made the test key ${TEST_KEY}."
}

# Lay out the root filesystem: busybox, a link per applet, dropbear, and
# /init.
build_rootfs() {
  rm -rf "${ROOTFS}"
  mkdir -p "${ROOTFS}"/{bin,sbin,proc,sys,dev,root/.ssh,etc/dropbear,var/log}
  make -C "${BUSYBOX_SRC}" CONFIG_PREFIX="${ROOTFS}" install >/dev/null

  install -m 0755 "${DROPBEAR_SRC}/dropbearmulti" "${ROOTFS}/bin/dropbearmulti"
  ln -s ../bin/dropbearmulti "${ROOTFS}/sbin/dropbear"
  ln -s dropbearmulti "${ROOTFS}/bin/dropbearkey"
  # dropbear looks the user up, and lets in only one whose shell is listed.
  echo "root:x:0:0:root:/root:/bin/sh" >"${ROOTFS}/etc/passwd"
  echo "root:x:0:" >"${ROOTFS}/etc/group"
  echo "/bin/sh" >"${ROOTFS}/etc/shells"
  # It also refuses a key file that others could have written.
  chmod 0700 "${ROOTFS}/root" "${ROOTFS}/root/.ssh"
  install -m 0600 "${TEST_KEY}.pub" "${ROOTFS}/root/.ssh/authorized_keys"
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
# Terminals for SSH sessions.
mkdir -p /dev/pts
mount -t devpts devpts /dev/pts

# On a disk root there was no /dev/console when the kernel started this
# script, so it has no input or output yet. In an initramfs this changes
# nothing.
exec </dev/console >/dev/console 2>&1

# With a network card, serve SSH. The host keys are made at the first
# connection (-R), so the image carries none.
if [ -e /sys/class/net/eth0 ]; then
  # A disk image is filled by whoever built it, and its files are theirs.
  # dropbear wants root's key file to be root's. In an initramfs it is, and
  # on a read-only root this fails and changes nothing.
  chown -R 0:0 /root 2>/dev/null
  # Its log goes to a file, not into the middle of the console.
  dropbear -R 2>>/var/log/dropbear.log
fi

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
  fetch "busybox-${BUSYBOX_VERSION}" "${BUSYBOX_URL}" "${BUSYBOX_SHA256}"
  fetch "dropbear-${DROPBEAR_VERSION}" "${DROPBEAR_URL}" "${DROPBEAR_SHA256}"
  configure_busybox
  build_busybox
  build_dropbear
  make_test_key
  build_rootfs
  pack_image
  err "Built ${IMAGE} ($(du -h "${IMAGE}" | cut -f1))."
  err "Boot it with: just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz"
}

main "$@"
