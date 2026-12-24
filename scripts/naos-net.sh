#!/usr/bin/env bash
#
# naos-net.sh
#
# Make, and take away, the host's end of a guest's network link:
#
#   naos-net.sh up     a tap device, naos-tap0, with the address 10.0.15.1/30
#   naos-net.sh nat    let the guest reach the rest of the network through
#                      this host (run after "up")
#   naos-net.sh down   remove the tap, and the NAT rule if there is one
#
# The guest is the other address of the /30, 10.0.15.2. Boot one with:
#
#   just run --kernel testdata/vmlinux --drive testdata/rootfs.ext4 --tap naos-tap0
#
# This is the part of networking that needs root, kept out of naos. The tap
# is made the property of the user who ran this script, who can then attach
# to it with no privilege. Run as that user: the script calls sudo itself.
#
# "up" and "down" can be run twice. "nat" turns on IPv4 forwarding for the
# whole host, and "down" does not turn it off again: it may have been on
# before, and other things may rely on it.

set -Eeuo pipefail

readonly TAP="naos-tap0"
readonly HOST_ADDRESS="10.0.15.1/30"
readonly GUEST_NETWORK="10.0.15.0/30"
# The nftables table that holds the NAT rule, and nothing else.
readonly NFT_TABLE="naos"

err() {
  echo "[$(date +'%Y-%m-%dT%H:%M:%S%z')]: $*" >&2
}

die() {
  err "$*"
  exit 1
}

usage() {
  die "Usage: $0 up|nat|down"
}

need() {
  command -v "$1" >/dev/null 2>&1 \
    || die "Required tool not found: $1 ($2). See DEVELOPMENT.md."
}

tap_exists() {
  ip link show dev "${TAP}" >/dev/null 2>&1
}

up() {
  local owner="$1" uid
  uid="$(id -u "${owner}")"
  # A tap that is somebody else's is no use to this user: naos would be
  # refused. Make it again.
  if tap_exists && [[ "$(cat "/sys/class/net/${TAP}/owner" 2>/dev/null)" != "${uid}" ]]; then
    ip link delete dev "${TAP}"
  fi
  if ! tap_exists; then
    ip tuntap add dev "${TAP}" mode tap user "${owner}"
  fi
  # "replace" and not "add", which fails if the address is already there.
  ip addr replace "${HOST_ADDRESS}" dev "${TAP}"
  ip link set dev "${TAP}" up
  err "${TAP} is up at ${HOST_ADDRESS}, for ${owner}. The guest is 10.0.15.2."
}

nat() {
  need nft nftables
  tap_exists || die "There is no ${TAP}. Run \"$0 up\" first."
  sysctl -q -w net.ipv4.ip_forward=1
  # Start the table afresh, so that a second run does not add a second rule.
  nft add table ip "${NFT_TABLE}"
  nft flush table ip "${NFT_TABLE}"
  nft add chain ip "${NFT_TABLE}" postrouting \
    '{ type nat hook postrouting priority srcnat; }'
  # What comes from the guest and leaves by any other interface goes out
  # under this host's address.
  nft add rule ip "${NFT_TABLE}" postrouting \
    ip saddr "${GUEST_NETWORK}" oifname != "${TAP}" masquerade
  err "The guest reaches the network through this host."
  err "A firewall that drops forwarded packets must also allow ${TAP}."
}

down() {
  if command -v nft >/dev/null 2>&1 \
    && nft list table ip "${NFT_TABLE}" >/dev/null 2>&1; then
    nft delete table ip "${NFT_TABLE}"
  fi
  if tap_exists; then
    ip link delete dev "${TAP}"
  fi
  err "${TAP} is gone."
}

main() {
  [[ $# -eq 1 ]] || usage
  case "$1" in
    up | nat | down) ;;
    *) usage ;;
  esac
  need ip iproute2

  # Everything here needs root. Remember who asked: the tap is for them.
  if [[ "${EUID}" -ne 0 ]]; then
    need sudo sudo
    exec sudo NAOS_NET_OWNER="$(id -un)" "$0" "$@"
  fi
  local owner="${NAOS_NET_OWNER:-${SUDO_USER:-root}}"

  case "$1" in
    up) up "${owner}" ;;
    nat) nat ;;
    down) down ;;
  esac
}

main "$@"
