#!/usr/bin/env bash
#
# test-systemd-unit.sh
#
# Test what dist/naosd.service promises: restarting or stopping the unit
# leaves every guest running, and the next naosd finds each one again.
#
#   test-systemd-unit.sh <directory with naosd, naos and naos-linux>
#
# naosd is run as a transient unit of the user's own systemd, with the
# settings of dist/naosd.service that the promise rests on, read from that
# file: KillMode and RuntimeDirectoryPreserve. What the user's systemd
# cannot do (another user, capabilities) is left out, and the state and
# runtime directories get names of their own, so that a naosd the user
# runs for themselves is not touched.
#
# Needs a user systemd (systemctl --user), KVM, and a kernel and an
# initramfs in testdata/.

set -Eeuo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
readonly UNIT_FILE="${REPO_ROOT}/dist/naosd.service"
readonly KERNEL="${REPO_ROOT}/testdata/vmlinux"
readonly INITRAMFS="${REPO_ROOT}/testdata/initramfs.cpio.gz"
readonly NAME="naosd-unit-test-$$"
readonly UNIT="${NAME}.service"
# A guest that prints its uptime as fast as its console takes it. One that
# was started again would show it: the uptime would start over. The dollars
# are the guest's shell's.
# shellcheck disable=SC2016
readonly GUEST='console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c "mount -t proc proc /proc; while true; do read up idle < /proc/uptime; echo tick=$up; done"'

bin_dir=""
state_dir=""
runtime_dir=""
vmm_pid=""

err() {
  echo "[$(date +'%Y-%m-%dT%H:%M:%S%z')]: $*" >&2
}

die() {
  err "FAILED: $*"
  err "--- systemctl --user status ${UNIT} ---"
  systemctl --user status "${UNIT}" --no-pager >&2 || true
  err "--- journal ---"
  journalctl --user --unit "${UNIT}" --no-pager --lines 40 >&2 || true
  exit 1
}

cleanup() {
  systemctl --user stop "${UNIT}" 2>/dev/null || true
  if [[ -n "${vmm_pid}" ]]; then
    kill -KILL "${vmm_pid}" 2>/dev/null || true
  fi
  systemctl --user reset-failed "${UNIT}" 2>/dev/null || true
  if [[ -n "${state_dir}" ]]; then
    rm -rf "${state_dir}" "${runtime_dir}"
  fi
}

naos() {
  "${bin_dir}/naos" --socket "${runtime_dir}/naosd.sock" "$@"
}

# The value of a setting in the unit file.
setting() {
  local value
  value="$(sed -n "s/^$1=//p" "${UNIT_FILE}")"
  [[ -n "${value}" ]] || die "dist/naosd.service has no $1"
  echo "${value}"
}

# Wait until naosd answers, as a process other than $1.
wait_for_naosd() {
  local not_pid="$1" pid
  for _ in $(seq 1 300); do
    pid="$(systemctl --user show --property MainPID --value "${UNIT}")"
    if [[ "${pid}" != "0" && "${pid}" != "${not_pid}" ]] \
      && naos host >/dev/null 2>&1; then
      echo "${pid}"
      return
    fi
    sleep 0.1
  done
  die "naosd did not answer"
}

ticks() {
  grep -c '^tick=' "${state_dir}/vms/web/console.log" || true
}

# The guest is running now, and is the one that was started first: it has
# printed more than $1 lines, and its uptime never went back.
guest_went_on() {
  local before="$1" why="$2"
  kill -0 "${vmm_pid}" 2>/dev/null || die "${why}: the VMM is gone"
  for _ in $(seq 1 100); do
    if (( $(ticks) > before + 50 )); then
      break
    fi
    sleep 0.1
  done
  (( $(ticks) > before + 50 )) || die "${why}: the guest stopped printing"
  # Whole lines only: the last may be one the guest is still printing.
  sed '$d' "${state_dir}/vms/web/console.log" | tr -d '\r' \
    | awk -F= '/^tick=/ { if ($2 + 0 < last) exit 1; last = $2 + 0 }' \
    || die "${why}: the guest was started again"
}

main() {
  [[ $# -eq 1 ]] || { err "usage: $0 <directory with naosd, naos and naos-linux>"; exit 2; }
  bin_dir="$(cd "$1" && pwd)"
  for binary in naosd naos naos-linux; do
    [[ -x "${bin_dir}/${binary}" ]] || { err "no ${binary} in ${bin_dir}"; exit 2; }
  done
  [[ -f "${KERNEL}" && -f "${INITRAMFS}" ]] || { err "no kernel or initramfs in testdata/"; exit 2; }
  systemctl --user show-environment >/dev/null 2>&1 \
    || { err "no user systemd to run the unit in"; exit 2; }

  state_dir="${XDG_STATE_HOME:-${HOME}/.local/state}/${NAME}"
  runtime_dir="${XDG_RUNTIME_DIR}/${NAME}"
  trap cleanup EXIT

  err "Starting naosd as ${UNIT}..."
  systemd-run --user --quiet --unit "${UNIT}" --service-type=exec \
    --property "KillMode=$(setting KillMode)" \
    --property "RuntimeDirectoryPreserve=$(setting RuntimeDirectoryPreserve)" \
    --property "StateDirectory=${NAME}" \
    --property "RuntimeDirectory=${NAME}" \
    --setenv "NAOS_VMM=${bin_dir}/naos-linux" \
    "${bin_dir}/naosd"
  local first
  first="$(wait_for_naosd 0)"

  naos create web --kernel "${KERNEL}" --initramfs "${INITRAMFS}" --mem 128 --cmdline "${GUEST}" >/dev/null
  naos start web >/dev/null
  vmm_pid="$(pgrep --full "naos-linux .*${state_dir}/vms/web/definition.json")"
  [[ -n "${vmm_pid}" ]] || die "no VMM was started"
  guest_went_on 0 "after the start"

  err "Restarting the unit..."
  local before second
  before="$(ticks)"
  systemctl --user restart "${UNIT}"
  second="$(wait_for_naosd "${first}")"
  guest_went_on "${before}" "after a restart"
  [[ "$(naos ls)" == *"web   running  128 MiB" ]] || die "after a restart naos ls says: $(naos ls)"
  [[ "$(naos info web --json)" == *'"status": "none"'* ]] || die "after a restart: $(naos info web)"

  err "Stopping the unit..."
  before="$(ticks)"
  systemctl --user stop "${UNIT}"
  [[ -S "${runtime_dir}/vms/web/vmm.sock" ]] || die "after a stop the VMM's socket is gone"
  guest_went_on "${before}" "after a stop"

  err "Starting it again..."
  before="$(ticks)"
  systemctl --user start "${UNIT}"
  wait_for_naosd "${second}" >/dev/null
  guest_went_on "${before}" "after a stop and a start"
  [[ "$(naos ls)" == *"web   running  128 MiB" ]] || die "after a start naos ls says: $(naos ls)"

  # And the VM is the manager's to stop.
  [[ "$(naos stop --all)" == "web: stopped" ]] || die "naos stop --all did not stop it"
  if kill -0 "${vmm_pid}" 2>/dev/null; then
    die "the VMM is still running after naos stop --all"
  fi
  vmm_pid=""
  err "OK: the guest ran through a restart and a stop of the unit."
}

main "$@"
