# justfile — task runner for naos.
#
# just is the only task runner in this repo; there is no Makefile. Run `just`
# with no arguments to list recipes, and `just ci` before opening a PR. See
# DEVELOPMENT.md for prerequisites and context.

set shell := ["bash", "-eu", "-o", "pipefail", "-c"]

# naos-linux needs KVM and naos-macos needs Hypervisor.framework, so neither is
# expected to build on the other's host. Recipes therefore act on the crates
# for this host instead of `--workspace`: on Linux, naos-api, naos-linux and
# naos-manager.
# Name one to narrow a recipe to it, e.g. `just crate=naos-api test`.

crate := ""
host_crates := if os() == "macos" { "-p naos-macos" } else { "-p naos -p naos-api -p naos-linux -p naos-manager" }
packages := if crate == "" { host_crates } else { "-p " + crate }

# The VMM for this host, which is what `just run` runs.

vmm := if os() == "macos" { "naos-macos" } else { "naos-linux" }

_default:
    @just --list --unsorted

# Build this host's crates; extra args (e.g. --release) are passed through
[group('build')]
build *args:
    cargo build {{ packages }} {{ args }}

# Build the docs, treating rustdoc warnings as errors
[group('build')]
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc {{ packages }} --all-features --no-deps

# Write the OpenAPI document of naosd's API, openapi/naosd.json
[group('build')]
openapi:
    cargo run --quiet -p naos-manager --bin naosd -- openapi > openapi/naosd.json

# Remove build artifacts
[group('build')]
clean:
    cargo clean

# Run this host's VMM, e.g. just run --kernel testdata/vmlinux --mem 256
[group('run')]
run *args:
    cargo run -p {{ vmm }} -- {{ args }}

# Trace the KVM ioctls of a naos-linux run (Linux only)
[group('run')]
strace kernel="testdata/vmlinux":
    strace -f -e ioctl cargo run -p naos-linux -- --kernel {{ kernel }} --mem 256

# Format all Rust and TOML
[group('format')]
fmt:
    cargo fmt --all
    RUST_LOG=warn taplo fmt

# Verify Rust and TOML formatting without modifying anything
[group('format')]
fmt-check:
    cargo fmt --all -- --check
    RUST_LOG=warn taplo fmt --check

# The second line is naos-api with no feature on, which is how nothing else
# builds it: the VMM turns on `clap`, and the first line turns on all of them.

# Lint with clippy, warnings as errors
[group('lint')]
clippy:
    cargo clippy {{ packages }} --all-features --all-targets -- -D warnings
    cargo clippy -p naos-api --all-targets -- -D warnings

# Check dependencies for advisories, licences, and sources
[group('lint')]
deny:
    cargo deny check

# Lint YAML files
[group('lint')]
lint-yaml:
    yamllint .

# Lint GitHub Actions workflows
[group('lint')]
lint-actions:
    actionlint

# Lint Markdown files
[group('lint')]
lint-md:
    markdownlint-cli2 "*.md" "docs/**/*.md"

# Run every linter
[group('lint')]
lint: clippy deny lint-yaml lint-actions lint-md

# There is no doctest recipe: naos-linux is a binary crate, and naos-api and
# naos-manager, which are libraries, have no Rust examples in their docs.
#
# The build comes first for naos-manager's tests, which run naos-linux and
# naos and fail without them. It is built anyway when every crate is tested, and not
# when the recipe is narrowed to one crate.

# Run the test suite with nextest; extra args are passed through
[group('test')]
test *args:
    cargo build {{ host_crates }}
    cargo nextest run {{ packages }} --all-features {{ args }}

# KVM-gated tests only count when /dev/kvm is accessible; see DEVELOPMENT.md.

# Generate an lcov coverage report at lcov.info
[group('test')]
coverage:
    cargo llvm-cov nextest {{ packages }} --all-features --lcov --output-path lcov.info

# Build an HTML coverage report and open it in a browser
[group('test')]
coverage-html:
    cargo llvm-cov nextest {{ packages }} --all-features --html --open

# Build the pinned x86_64 vmlinux for naos-linux tests
[group('kernel')]
kernel-linux:
    ./scripts/build-test-kernel-x86_64.sh

# Build the busybox guest image, testdata/initramfs.cpio.gz
[group('kernel')]
initramfs:
    ./scripts/build-initramfs.sh

# Build the ext4 disk image, testdata/rootfs.ext4, from the initramfs tree
[group('kernel')]
rootfs:
    ./scripts/build-rootfs-image.sh

# Make a tap device for a guest's network card (asks for sudo)
[group('network')]
net-up tap="naos-tap0" address="10.0.15.1/30":
    ./scripts/naos-net.sh up {{ tap }} {{ address }}

# Make the bridge that naosd attaches each VM's tap to (asks for sudo)
[group('network')]
net-bridge bridge="naos0" address="10.0.16.1/24":
    ./scripts/naos-net.sh bridge {{ bridge }} {{ address }}

# Let a guest on a tap reach the network through this host (asks for sudo)
[group('network')]
net-nat tap="naos-tap0":
    ./scripts/naos-net.sh nat {{ tap }}

# Test net-nat with a guest and a second network namespace (asks for sudo)
[group('network')]
test-net-nat:
    cargo build -p {{ vmm }}
    sudo ./scripts/test-net-nat.sh target/debug/{{ vmm }}

# Test dist/naosd.service: restart naosd under a running guest (needs a user systemd)
[group('test')]
test-unit:
    cargo build {{ host_crates }}
    ./scripts/test-systemd-unit.sh target/debug

# Remove a tap, and its NAT rule if there is one (asks for sudo)
[group('network')]
net-down tap="naos-tap0":
    ./scripts/naos-net.sh down {{ tap }}

# Build the aarch64 Image for naos-macos tests (placeholder until stage 2)
[group('kernel')]
kernel-macos:
    ./scripts/build-test-kernel-aarch64.sh

# Print the changelog for unreleased commits
[group('release')]
changelog:
    git-cliff --unreleased

# Pre-commit gate: formatting, clippy, and tests
[group('gate')]
check: fmt-check clippy test
    @echo "✓ Pre-commit checks passed"

# Everything CI runs, plus the repo linters
[group('gate')]
ci: fmt-check lint test doc
    @echo "✓ CI checks passed"
