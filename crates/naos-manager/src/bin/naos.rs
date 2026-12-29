//! `naos`, the command-line client of `naosd`.

fn main() -> anyhow::Result<()> {
    naos_manager::cli::main()
}
