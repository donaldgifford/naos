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
# All three can be run twice. "nat" turns on IPv4 forwarding, which is a
# setting of the whole host: while it is on, the host passes packets on
# between all its interfaces, not only for the guest. "down" turns it off
# again if "nat" was what turned it on, and leaves it alone if it was on
# before.

set -Eeuo pipefail

readonly TAP="naos-tap0"
readonly HOST_ADDRESS="10.0.15.1/30"
readonly GUEST_NETWORK="10.0.15.0/30"
# The nftables table that holds the NAT rule, and nothing else.
readonly NFT_TABLE="naos"
# An empty chain in that table, there only to say that forwarding was off
# before "nat" ran. In the table, so that it lasts exactly as long as the
# setting does: both are gone after a reboot.
readonly FORWARDING_WAS_OFF="forwarding-was-off"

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

# Docker makes the host drop every forwarded packet it has no rule for, and
# gives its users one chain to put their own rules in. A rule in a table of
# ours could not let a packet through: a drop anywhere is final.
has_docker_chain() {
  command -v iptables >/dev/null 2>&1 \
    && iptables -w -n -L DOCKER-USER >/dev/null 2>&1
}

# Add (-I) or remove (-D) one rule of Docker's chain: add only what is not
# there, and remove only what is.
#   docker_rule -I|-D <rule...>
docker_rule() {
  local action="$1" present=yes
  shift
  iptables -w -C DOCKER-USER "$@" 2>/dev/null || present=no
  if [[ "${action}" == "-I" && "${present}" == "no" ]] \
    || [[ "${action}" == "-D" && "${present}" == "yes" ]]; then
    iptables -w "${action}" DOCKER-USER "$@"
  fi
}

# The two rules that let the guest's packets through Docker's filter: what
# the guest sends, and the answers to it.
#   docker_rules -I|-D
docker_rules() {
  docker_rule "$1" -i "${TAP}" -j ACCEPT
  docker_rule "$1" -o "${TAP}" -m conntrack --ctstate "RELATED,ESTABLISHED" -j ACCEPT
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
  # Start the table afresh, so that a second run does not add a second rule.
  # Flushing empties the chains and keeps them, the note below among them.
  nft add table ip "${NFT_TABLE}"
  nft flush table ip "${NFT_TABLE}"
  if [[ "$(sysctl -n net.ipv4.ip_forward)" == "0" ]]; then
    nft add chain ip "${NFT_TABLE}" "${FORWARDING_WAS_OFF}"
    sysctl -q -w net.ipv4.ip_forward=1
  fi
  nft add chain ip "${NFT_TABLE}" postrouting \
    '{ type nat hook postrouting priority srcnat; }'
  # What comes from the guest and leaves by any other interface goes out
  # under this host's address.
  nft add rule ip "${NFT_TABLE}" postrouting \
    ip saddr "${GUEST_NETWORK}" oifname != "${TAP}" masquerade
  if has_docker_chain; then
    docker_rules -I
    err "Docker's filter now lets ${TAP} through."
  fi
  err "The guest reaches the network through this host."
  err "IPv4 forwarding is on for the whole host until \"$0 down\"."
  err "Any other firewall that drops forwarded packets must also allow ${TAP}."
}

down() {
  if command -v nft >/dev/null 2>&1 \
    && nft list table ip "${NFT_TABLE}" >/dev/null 2>&1; then
    if nft list chain ip "${NFT_TABLE}" "${FORWARDING_WAS_OFF}" >/dev/null 2>&1; then
      sysctl -q -w net.ipv4.ip_forward=0
      err "IPv4 forwarding is off again."
    fi
    nft delete table ip "${NFT_TABLE}"
  fi
  if has_docker_chain; then
    docker_rules -D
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
