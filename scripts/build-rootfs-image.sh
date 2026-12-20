#!/usr/bin/env bash
#
# build-rootfs-image.sh
#
# Build a disk image to boot naos-linux from: an ext4 file system holding the
# same busybox tree as the initramfs, written to testdata/rootfs.ext4. Boot it
# with:
#
#   just run --kernel testdata/vmlinux --drive testdata/rootfs.ext4
#
# Run build-initramfs.sh first. It leaves the tree in target/initramfs/rootfs,
# and this script only packs it.
#
# mkfs.ext4 fills the image from the directory itself (-d), so nothing is
# mounted and no root access is needed. Files in the image belong to whoever
# ran this script. The guest runs everything as root, which does not care.
#
# CI caches the result under a hash of this file and build-initramfs.sh, so
# an edit to either rebuilds it.

set -Eeuo pipefail

# Room for the tree, which is about 1 MiB, and for tests to write files.
readonly IMAGE_SIZE="16M"
# Fixed, so that the same tree gives the same image. Any UUID would do.
readonly IMAGE_UUID="6e616f73-0000-4000-8000-000000000001"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
readonly ROOTFS="${REPO_ROOT}/target/initramfs/rootfs"
readonly IMAGE="${REPO_ROOT}/testdata/rootfs.ext4"

err() {
  echo "[$(date +'%Y-%m-%dT%H:%M:%S%z')]: $*" >&2
}

die() {
  err "$*"
  exit 1
}

check_prerequisites() {
  command -v mkfs.ext4 >/dev/null 2>&1 \
    || die "Required build tool not found: mkfs.ext4 (e2fsprogs). See DEVELOPMENT.md."
  [[ -x "${ROOTFS}/sbin/init" ]] \
    || die "No root file system tree at ${ROOTFS}. Run ./scripts/build-initramfs.sh first."
}

build_image() {
  mkdir -p "$(dirname "${IMAGE}")"
  rm -f "${IMAGE}.tmp"
  # E2FSPROGS_FAKE_TIME and the fixed UUID and hash seed take out what would
  # otherwise differ between two runs.
  #   -d            fill the file system from this directory
  #   root_owner    the root directory belongs to root, not to the builder
  #   -m 0          keep no blocks back for root: the image is small
  E2FSPROGS_FAKE_TIME=1 mkfs.ext4 -q -F \
    -d "${ROOTFS}" \
    -L naos-rootfs \
    -U "${IMAGE_UUID}" \
    -E "root_owner=0:0,hash_seed=${IMAGE_UUID}" \
    -m 0 \
    "${IMAGE}.tmp" "${IMAGE_SIZE}"
  mv -f "${IMAGE}.tmp" "${IMAGE}"
}

main() {
  check_prerequisites
  build_image
  err "Built ${IMAGE} ($(du -h --apparent-size "${IMAGE}" | cut -f1))."
  err "Boot it with: just run --kernel testdata/vmlinux --drive testdata/rootfs.ext4"
}

main "$@"
