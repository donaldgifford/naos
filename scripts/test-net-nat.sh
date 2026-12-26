#!/usr/bin/env bash
#
# test-net-nat.sh
#
# Test "naos-net.sh nat": a guest reaches an address beyond this host with
# the NAT rule, and not without it, and "naos-net.sh down" puts back what
# "nat" changed.
#
#   test-net-nat.sh <path to naos-linux>
#
# The network beyond the host is a second network namespace on a veth pair,
# at 192.0.2.2. It has no route to the guest's network, so an answer comes
# back only if the host sent the guest's packets on under its own address.
#
# It removes the taps naos-tap0 and naos-tap1 when it is done: make them
# again afterwards for "just test".
#
# Needs root, a kernel and an initramfs in testdata/, and nft. It changes
# the host's IPv4 forwarding while it runs and puts it back at the end. To
# run it without root, in a network namespace of its own:
#
#   unshare -Urn ./scripts/test-net-nat.sh target/debug/naos-linux

set -Eeuo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
readonly NET="${REPO_ROOT}/scripts/naos-net.sh"
readonly KERNEL="${REPO_ROOT}/testdata/vmlinux"
readonly INITRAMFS="${REPO_ROOT}/testdata/initramfs.cpio.gz"
readonly TAP="naos-tap0"
# A second tap, to check that the two do not disturb each other.
readonly TAP2="naos-tap1"
readonly HOST2="10.0.15.9"
# Two addresses for its guest. The host remembers a guest's ping as a
# connection for half a minute, and decides on NAT only for a new one. So
# the ping that must fail comes from one address, and those that must
# succeed from the other.
readonly GUEST2_BEFORE="10.0.15.10/29"
readonly GUEST2="10.0.15.11/29"
# An interface that is not a tap, which the script must refuse to touch.
readonly NOT_A_TAP="naos-dummy0"
readonly VETH="naos-test0"
readonly VETH_OUTSIDE="naos-test1"
readonly HOST_OUTSIDE="192.0.2.1/24"
readonly OUTSIDE="192.0.2.2"

outside_pid=""
forwarding_before=""

err() {
  echo "[$(date +'%Y-%m-%dT%H:%M:%S%z')]: $*" >&2
}

die() {
  err "FAILED: $*"
  # What a firewall on this host does to forwarded packets is the usual
  # reason.
  err "--- nft list ruleset (forward and nat hooks) ---"
  nft list ruleset 2>&1 | grep -E 'table|hook (forward|postrouting)|policy' >&2 || true
  iptables -w -S DOCKER-USER >&2 2>/dev/null || true
  exit 1
}

cleanup() {
  if [[ -n "${outside_pid}" ]]; then
    kill "${outside_pid}" 2>/dev/null || true
  fi
  ip link delete dev "${VETH}" 2>/dev/null || true
  ip link delete dev "${NOT_A_TAP}" 2>/dev/null || true
  "${NET}" down 2>/dev/null || true
  "${NET}" down "${TAP2}" 2>/dev/null || true
  if [[ -n "${forwarding_before}" ]]; then
    sysctl -q -w "net.ipv4.ip_forward=${forwarding_before}" || true
  fi
}

forwarding() {
  sysctl -n net.ipv4.ip_forward
}

# Boot a guest that pings the outside address, and print "yes" or "no".
# With arguments, they are the guest's network card in place of the first
# tap's.
#   guest_reaches_outside [naos flags...]
guest_reaches_outside() {
  local script="ping -c 2 -W 2 ${OUTSIDE} >/dev/null; echo ping-exit=\$?; reboot -f"
  local out
  local -a card=(--tap "${TAP}")
  if [[ $# -gt 0 ]]; then
    card=("$@")
  fi
  out="$(timeout 30 "${NAOS}" --kernel "${KERNEL}" --initramfs "${INITRAMFS}" \
    "${card[@]}" \
    --cmdline "console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"${script}\"" \
    </dev/null 2>&1)" || die "the guest did not stop cleanly: ${out}"
  case "${out}" in
    *ping-exit=0*) echo yes ;;
    *ping-exit=1*) echo no ;;
    *) die "the guest did not report its ping: ${out}" ;;
  esac
}

expect() {
  local what="$1" want="$2" got="$3"
  [[ "${got}" == "${want}" ]] || die "${what}: expected ${want}, got ${got}"
  err "ok: ${what}: ${got}"
}

main() {
  [[ $# -eq 1 ]] || {
    err "Usage: $0 <path to naos-linux>"
    exit 1
  }
  NAOS="$(realpath "$1")"
  readonly NAOS
  [[ "${EUID}" -eq 0 ]] || {
    err "This needs root. See the top of $0."
    exit 1
  }
  local tool file
  for tool in ip nft sysctl unshare nsenter timeout; do
    command -v "${tool}" >/dev/null 2>&1 || {
      err "Required tool not found: ${tool}"
      exit 1
    }
  done
  for file in "${NAOS}" "${KERNEL}" "${INITRAMFS}"; do
    [[ -e "${file}" ]] || {
      err "Missing ${file}. See DEVELOPMENT.md."
      exit 1
    }
  done

  forwarding_before="$(forwarding)"
  trap cleanup EXIT

  # The network beyond the host.
  unshare -n sleep 300 &
  outside_pid=$!
  sleep 0.5
  ip link add "${VETH}" type veth peer name "${VETH_OUTSIDE}"
  ip link set "${VETH_OUTSIDE}" netns "${outside_pid}"
  ip addr add "${HOST_OUTSIDE}" dev "${VETH}"
  ip link set "${VETH}" up
  nsenter -t "${outside_pid}" -n sh -c \
    "ip addr add ${OUTSIDE}/24 dev ${VETH_OUTSIDE} && ip link set ${VETH_OUTSIDE} up"

  # An interface of that name that is not a tap is left alone.
  ip link add "${NOT_A_TAP}" type dummy
  ip addr add 198.51.100.1/24 dev "${NOT_A_TAP}"
  local verb
  for verb in up down; do
    if "${NET}" "${verb}" "${NOT_A_TAP}" 2>/dev/null; then
      die "\"${verb}\" accepted ${NOT_A_TAP}, which is not a tap"
    fi
    expect "an interface that is not a tap, after \"${verb}\"" 1 \
      "$(ip -4 -o addr show dev "${NOT_A_TAP}" | grep -c 198.51.100.1 || true)"
  done
  ip link delete dev "${NOT_A_TAP}"

  # A tap made again with another address has only the new one.
  "${NET}" up "${TAP2}" 10.0.15.5/30
  "${NET}" up "${TAP2}" "${HOST2}/29"
  expect "addresses on a tap made twice" "${HOST2}/29" \
    "$(ip -4 -o addr show dev "${TAP2}" | awk '{ print $4 }' | paste -sd' ')"
  "${NET}" down "${TAP2}"

  "${NET}" up
  sysctl -q -w net.ipv4.ip_forward=0
  expect "the guest reaches outside with no NAT" no "$(guest_reaches_outside)"

  "${NET}" nat
  # Twice, as a user might.
  "${NET}" nat
  expect "forwarding while NAT is up" 1 "$(forwarding)"
  expect "masquerade rules after two runs" 1 \
    "$(nft list table ip naos | grep -c masquerade)"
  expect "the guest reaches outside with NAT" yes "$(guest_reaches_outside)"

  "${NET}" down
  expect "forwarding after down" 0 "$(forwarding)"
  expect "tables left after down" 0 "$(nft list tables | grep -c 'ip naos$' || true)"
  if iptables -w -n -L DOCKER-USER >/dev/null 2>&1; then
    expect "rules left in Docker's chain after down" 0 \
      "$(iptables -w -S DOCKER-USER | grep -c "${TAP}" || true)"
  fi

  # Two taps. Each has its own rule, and taking one away leaves the other,
  # and forwarding, as they were.
  local -a second=(--tap "${TAP2}" --ip "${GUEST2}" --gateway "${HOST2}")
  "${NET}" up
  "${NET}" up "${TAP2}" "${HOST2}/29"
  "${NET}" nat
  expect "the second guest reaches outside with only the first's NAT" no \
    "$(guest_reaches_outside --tap "${TAP2}" --ip "${GUEST2_BEFORE}" --gateway "${HOST2}")"
  "${NET}" nat "${TAP2}"
  "${NET}" nat "${TAP2}"
  expect "masquerade rules for two taps" 2 \
    "$(nft list table ip naos | grep -c masquerade)"
  expect "the second guest reaches outside with NAT" yes \
    "$(guest_reaches_outside "${second[@]}")"
  "${NET}" down
  expect "forwarding after the first tap is down" 1 "$(forwarding)"
  expect "masquerade rules after the first tap is down" 1 \
    "$(nft list table ip naos | grep -c masquerade)"
  expect "the second guest still reaches outside" yes \
    "$(guest_reaches_outside "${second[@]}")"
  "${NET}" down "${TAP2}"
  expect "forwarding after both are down" 0 "$(forwarding)"
  expect "tables left after both are down" 0 "$(nft list tables | grep -c 'ip naos$' || true)"
  expect "taps left after both are down" 0 "$(ip -o link show | grep -c 'naos-tap' || true)"

  # Forwarding that was on before "nat" is not turned off by "down".
  sysctl -q -w net.ipv4.ip_forward=1
  "${NET}" up
  "${NET}" nat
  "${NET}" down
  expect "forwarding that was already on, after down" 1 "$(forwarding)"

  err "net-nat works."
}

main "$@"
