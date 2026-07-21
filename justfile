# clank task runner. `just ci` is the single quality gate; CI runs exactly that.

# Show the available recipes.
default:
    @just --list

# The full quality gate (fmt is checked, not applied). Green here == green in CI.
ci: && _gate
    cargo fmt --all --check

# Dev-loop variant: auto-format, then run the same gate.
check: fmt && _gate

# Format the whole workspace.
fmt:
    cargo fmt --all

# Shared checks: clippy on every feature combo (default, none, all, so no combination
# rots), tests + docs with all features on (exercises the `server` feature's code and its
# integration test), then the e2e suite. Not run directly.
_gate:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy --workspace --all-targets --no-default-features -- -D warnings
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    RUSTFLAGS="-D warnings" cargo test --workspace --all-features
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
    just e2e

# End-to-end suite: build both bins, then drive the compiled clank via YAML scripts.
# `--workspace` is required; with `default-members` pointing at the clank package, a bare
# `cargo build --bins` would never produce `target/debug/clankster`.
e2e:
    cargo build --workspace --bins
    ./target/debug/clankster run clankster/scripts/
