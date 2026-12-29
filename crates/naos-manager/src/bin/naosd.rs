//! `naosd`, the manager of a host's naos VMs.

fn main() -> anyhow::Result<()> {
    naos_manager::daemon::main()
}
