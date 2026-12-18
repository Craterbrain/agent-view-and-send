#!/bin/sh
# The `avs` command: the Rust binary built by `cargo build --manifest-path native/Cargo.toml --release`.
here="$(dirname "$(readlink -f "$0")")"
exec "$here/native/target/release/avs" "$@"
