#!/usr/bin/env bash
#
# naos-net.sh
#
# Make, and take away, the host's end of a guest's network link:
#
#   naos-net.sh up [TAP] [HOST-ADDRESS]
#                      a tap device with the host's address on it
#   naos-net.sh nat [TAP]
#                      let the guest on that tap reach the rest of the
#                      network through this host (run after "up")
#   naos-net.sh down [TAP]
#                      remove the tap, and its NAT rule if there is one
#   naos-net.sh bridge [BRIDGE] [HOST-ADDRESS]
#                      a bridge with the host's address on it, for naosd
#
# TAP is naos-tap0 unless given, and HOST-ADDRESS is 10.0.15.1/30. The guest
# is then the other address of the /30, 10.0.15.2, which is also what naos
# gives a guest unless told otherwise. Boot one with:
#
#   just run --kernel testdata/vmlinux --drive testdata/rootfs.ext4 --tap naos-tap0
#
# A tap carries one guest. For a second guest make a second tap, on a
# network of its own, and tell naos the guest's address on it:
#
#   naos-net.sh up naos-tap1 10.0.15.5/30
#   just run ... --tap naos-tap1 --ip 10.0.15.6/30 --gateway 10.0.15.5
#
# "bridge" is for the manager, which gives each VM a tap of its own and
# attaches it to one bridge. BRIDGE is naos0 unless given, and HOST-ADDRESS
# is 10.0.16.1/24: the guests' gateway. Tell naosd of it in naosd.toml:
#
#   [network]
#   kind = "bridge"
#   bridge = "naos0"
#   subnet = "10.0.16.0/24"
#   gateway = "10.0.16.1"
#
# "nat" and "down" take a bridge's name as they take a tap's. "down" removes
# a bridge only when nothing is attached to it.
#
# This is the part of networking that needs root, kept out of naos. The tap
# is made the property of the user who ran this script, who can then attach
# to it with no privilege. Run as that user: the script calls sudo itself,
# unless it already has what it needs (CAP_NET_ADMIN), as it has in a
# network namespace of the user's own.
#
# All of them can be run twice. "nat" turns on IPv4 forwarding, which is a
# setting of the whole host: while it is on, the host passes packets on
# between all its interfaces, not only for the guest. "down" turns it off
# again if "nat" was what turned it on, and leaves it alone if it was on
# before.

set -Eeuo pipefail

readonly DEFAULT_TAP="naos-tap0"
readonly DEFAULT_HOST_ADDRESS="10.0.15.1/30"
readonly DEFAULT_BRIDGE="naos0"
readonly DEFAULT_BRIDGE_ADDRESS="10.0.16.1/24"
# The tap and the host's address on it. Set once, in main.
TAP=""
HOST_ADDRESS=""
# The nftables table that holds the NAT rules, and nothing else. Each tap
# has a chain of its own in it, so that one tap's rule can be made again or
# taken away without touching another's.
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
  die "Usage: $0 up [TAP] [HOST-ADDRESS] | nat [TAP] | down [TAP] | bridge [BRIDGE] [HOST-ADDRESS]"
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

# Stop unless the interface with the tap's name, if there is one, is a
# tap. The name comes from the command line, and this script deletes the
# interface it names: it must never be a bridge or a card that happens to
# have that name. Asked of ip and not read from /sys, which may show
# another network namespace's interfaces.
tap_details() {
  ip -details link show dev "${TAP}" 2>/dev/null
}

is_a_tap() {
  [[ "$(tap_details)" == *"tun type tap"* ]]
}

# ip prints an interface that is asked for by type only if it is of it.
is_a_bridge() {
  [[ -n "$(ip link show dev "${TAP}" type bridge 2>/dev/null)" ]]
}

# What "up" makes, and may make again, is a tap and nothing else.
must_be_a_tap() {
  if tap_exists && ! is_a_tap; then
    die "${TAP} exists and is not a tap. Choose another name."
  fi
}

must_be_a_bridge() {
  if tap_exists && ! is_a_bridge; then
    die "${TAP} exists and is not a bridge. Choose another name."
  fi
}

must_be_a_tap_or_a_bridge() {
  if tap_exists && ! is_a_tap && ! is_a_bridge; then
    die "${TAP} exists and is neither a tap nor a bridge. Choose another name."
  fi
}

# Whether this process may change the network as it is: root may, and so
# may whoever holds CAP_NET_ADMIN, which is bit 12 of the capabilities in
# effect.
has_net_admin() {
  local held
  held="$(awk '/^CapEff:/ { print $2 }' /proc/self/status)"
  ((EUID == 0 || ((16#${held:-0} >> 12) & 1) == 1))
}

# The name of this tap's chain in the table.
nat_chain() {
  echo "nat-${TAP}"
}

# The network the tap's address is on, like 10.0.15.0/30: what the kernel
# made a route for when the address was added.
guest_network() {
  ip -4 route show dev "${TAP}" proto kernel scope link | awk 'NR == 1 { print $1 }'
}

up() {
  local owner="$1" uid
  uid="$(id -u "${owner}")"
  # A tap that is somebody else's is no use to this user: naos would be
  # refused. Make it again.
  # ip shows the owner by name where it can, and by number where not.
  local details
  # Empty when there is no such interface, which is not a failure.
  details="$(tap_details || true)"
  if tap_exists && [[ "${details}" != *" user ${owner} "* && "${details}" != *" user ${uid} "* ]]; then
    ip link delete dev "${TAP}"
  fi
  if ! tap_exists; then
    ip tuntap add dev "${TAP}" mode tap user "${owner}"
  fi
  # Take away what a run with another address left, so that the tap has
  # one address and "nat" one network to work from.
  ip -4 addr flush dev "${TAP}"
  ip addr add "${HOST_ADDRESS}" dev "${TAP}"
  ip link set dev "${TAP}" up
  err "${TAP} is up at ${HOST_ADDRESS}, for ${owner}."
  if [[ "${HOST_ADDRESS}" == "${DEFAULT_HOST_ADDRESS}" ]]; then
    err "The guest is 10.0.15.2."
  else
    err "Give the guest another address of that network with --ip,"
    err "and --gateway ${HOST_ADDRESS%/*}."
  fi
}

bridge() {
  if ! tap_exists; then
    ip link add name "${TAP}" type bridge
    # A bridge that was given no address of its own takes the lowest of
    # its ports', and so changes it as taps come and go, under guests
    # that know their gateway by it. Giving it the one it has keeps it.
    local mac
    mac="$(ip -oneline link show dev "${TAP}" | sed -n 's|.*link/ether \([0-9a-f:]*\).*|\1|p')"
    ip link set dev "${TAP}" address "${mac}"
  fi
  # As in "up": one address, so that "nat" has one network to work from.
  ip -4 addr flush dev "${TAP}"
  ip addr add "${HOST_ADDRESS}" dev "${TAP}"
  ip link set dev "${TAP}" up
  err "${TAP} is up at ${HOST_ADDRESS}."
  err "Tell naosd of it under [network] in naosd.toml:"
  err "bridge = \"${TAP}\", subnet = \"$(guest_network)\", gateway = \"${HOST_ADDRESS%/*}\"."
}

nat() {
  need nft nftables
  tap_exists || die "There is no ${TAP}. Run \"$0 up ${TAP}\" first."
  local network
  network="$(guest_network)"
  [[ -n "${network}" ]] || die "${TAP} has no address. Run \"$0 up ${TAP}\" first."
  nft add table ip "${NFT_TABLE}"
  if [[ "$(sysctl -n net.ipv4.ip_forward)" == "0" ]]; then
    nft add chain ip "${NFT_TABLE}" "${FORWARDING_WAS_OFF}"
    sysctl -q -w net.ipv4.ip_forward=1
  fi
  # Adding a chain that is there does nothing. Empty it then, so that a
  # second run does not add a second rule.
  nft add chain ip "${NFT_TABLE}" "$(nat_chain)" \
    '{ type nat hook postrouting priority srcnat; }'
  nft flush chain ip "${NFT_TABLE}" "$(nat_chain)"
  # What comes from the guest and leaves by any other interface goes out
  # under this host's address.
  nft add rule ip "${NFT_TABLE}" "$(nat_chain)" \
    ip saddr "${network}" oifname != "${TAP}" masquerade
  if has_docker_chain; then
    docker_rules -I
    err "Docker's filter now lets ${TAP} through."
  fi
  err "The guest on ${TAP} (${network}) reaches the network through this host."
  err "IPv4 forwarding is on for the whole host until \"$0 down\"."
  err "Any other firewall that drops forwarded packets must also allow ${TAP}."
}

down() {
  if command -v nft >/dev/null 2>&1 \
    && nft list table ip "${NFT_TABLE}" >/dev/null 2>&1; then
    if nft list chain ip "${NFT_TABLE}" "$(nat_chain)" >/dev/null 2>&1; then
      nft delete chain ip "${NFT_TABLE}" "$(nat_chain)"
    fi
    # Forwarding and the table last until the last tap's rule is gone:
    # another guest may still be using them.
    # Listed first and searched after: a search that stops at its first
    # match would end the listing early and look like a failure.
    local table
    table="$(nft list table ip "${NFT_TABLE}")"
    if [[ "${table}" != *"chain nat-"* ]]; then
      if nft list chain ip "${NFT_TABLE}" "${FORWARDING_WAS_OFF}" >/dev/null 2>&1; then
        sysctl -q -w net.ipv4.ip_forward=0
        err "IPv4 forwarding is off again."
      fi
      nft delete table ip "${NFT_TABLE}"
    fi
  fi
  if has_docker_chain; then
    docker_rules -D
  fi
  if tap_exists; then
    # A bridge with something attached to it is in use: a VM's tap, or a
    # card somebody put there.
    if is_a_bridge && [[ -n "$(ip link show master "${TAP}")" ]]; then
      die "The bridge ${TAP} has interfaces attached to it, and is left alone."
    fi
    ip link delete dev "${TAP}"
  fi
  err "${TAP} is gone."
}

main() {
  case "${1:-}" in
    up | bridge) [[ $# -le 3 ]] || usage ;;
    nat | down) [[ $# -le 2 ]] || usage ;;
    *) usage ;;
  esac
  if [[ "$1" == "bridge" ]]; then
    TAP="${2:-${DEFAULT_BRIDGE}}"
    HOST_ADDRESS="${3:-${DEFAULT_BRIDGE_ADDRESS}}"
  else
    TAP="${2:-${DEFAULT_TAP}}"
    HOST_ADDRESS="${3:-${DEFAULT_HOST_ADDRESS}}"
  fi
  readonly TAP HOST_ADDRESS
  # The kernel allows a name of 15 bytes, and these are the ones that are
  # safe in a path and in a chain's name.
  [[ "${TAP}" =~ ^[A-Za-z0-9_.-]{1,15}$ ]] \
    || die "Not a tap's name: \"${TAP}\" (up to 15 letters, digits, \"_\", \".\" and \"-\")"
  [[ "${HOST_ADDRESS}" =~ ^[0-9]+(\.[0-9]+){3}/[0-9]+$ ]] \
    || die "Not an address with a prefix length, like 10.0.15.5/30: \"${HOST_ADDRESS}\""
  need ip iproute2
  case "$1" in
    up) must_be_a_tap ;;
    bridge) must_be_a_bridge ;;
    *) must_be_a_tap_or_a_bridge ;;
  esac

  # Everything here needs root, or its say over the network. Remember who
  # asked: the tap is for them.
  if ! has_net_admin; then
    need sudo sudo
    exec sudo NAOS_NET_OWNER="$(id -un)" "$0" "$@"
  fi
  local owner="${NAOS_NET_OWNER:-${SUDO_USER:-$(id -un)}}"

  case "$1" in
    up) up "${owner}" ;;
    nat) nat ;;
    down) down ;;
    bridge) bridge ;;
  esac
}

main "$@"
