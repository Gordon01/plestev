# Plestev

Plestev is a local Rust service for independently regulating multiple hot/cold
water outlets. The first release is **simulation-only**: it exercises actual
Modbus TCP on an ephemeral loopback socket and cannot connect to physical
devices. Hardware maps and a separate safety review are required before that
boundary changes.

The workspace includes `plestev-sim`, a simulated shared water supply with two
proportional valves, two flowmeters and a mixed-water temperature probe per
channel. Its example Modbus map is fictional and version 1:

| Register space | Address | Values | Encoding |
| --- | ---: | --- | --- |
| Input | 0-3 | Hot inlet temperature, cold inlet temperature, hot pressure, cold pressure | Signed 0.1 C; unsigned kPa |
| Input | `100 + 10 * channel_index` through `+2` | Hot flow, cold flow, mixed temperature | Unsigned 0.1 L/min; signed 0.1 C |
| Holding | `100 + 10 * channel_index` through `+1` | Hot and cold valve demand | 0-1000 per mille |

Channels use zero-based indexes and Modbus unit ID 1. Only the listed address
ranges are implemented. The simulator binds to `127.0.0.1` on an automatically
assigned port.

## Development

Enter the development shell with `nix develop`, or install Rust from
[rustup](https://rustup.rs/). Run `cargo test --workspace`, `cargo fmt --all
--check` and `cargo clippy --workspace --all-targets -- -D warnings`.
`nix fmt` formats the repository and `nix flake check` runs the configured
checks.
