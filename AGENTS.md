# Working on Plestev

Notes for coding agents and contributors. Read them before changing code, and keep them current
when a rule here changes. Open work, and what each item is waiting for, is in
[docs/roadmap.md](docs/roadmap.md); update it when an item moves.

## Workspace

- `src/plestev-devices`: transport-independent device models: register maps, encodings, unit
  IDs and the gateway's management packets. No I/O.
- `src/plestev-sim`: loopback Modbus TCP and gateway management simulators built on those
  models.
- `src/plestev`: the service, plus the bench subcommands (`probe`, `read`, `write`, `valve`,
  `calibrate`, `gateway`) for real devices.
- `docs/`: one directory per device (`docs/<device>/README.md` next to its datasheets), plus
  `hardware.md`, `bench.md` and `roadmap.md`. Every document lives under `docs/`.

## Tools and checks

Run tools from the Nix dev shell, for example `nix develop -c cargo test --workspace`. Before
each commit, run:

```sh
nix develop -c cargo clippy --workspace --all-targets -- -D warnings
nix develop -c cargo test --workspace
git add -A && nix fmt   # treefmt; stage new files first, untracked files are invisible to the flake
nix build --no-link     # builds from the git-tracked tree with Cargo.lock
```

Commit as you go, in logical chunks, and do not push; the owner pushes.

## Hardware rules

- The hardware wins. Behaviour seen on the bench overrides datasheets and the simulator, and the
  simulator must copy it, not idealise it.
- Never move a valve unless flow readings are reliable. Watching is always safe.
- Never send a request a device does not answer: an unanswered request can stall the gateway
  until it reboots. A20-485 valves answer function 16 only, so write them with
  `Bus::write_registers` even for one register. K24 meters do not answer reads of more than 25
  registers.
- An A20-485 controller can restart and forget its target, which then reads `0x8000`. The bench
  valve's did at more than half of the moves that reversed both its drive and its controller,
  and almost never otherwise, and a read at that moment can go unanswered. Re-send the target as
  often as the valve loses it, read again after an unanswered read but stop after a few in a
  row, never count a read with an unset target as settled, and avoid needless reversals. See
  `docs/a20/README.md`.
- A K24's instantaneous flow lags the real flow by seconds, unpredictably, though it reads 0 as
  soon as the flow stops. To measure a flow, time the rise of the measured value (0.001 L, in
  pulses of about 3.1 mL). The mean reading is quieter, but only once it holds still and that
  rate confirms it. See `docs/k24/README.md`.
- The bench gateway runs in multi-host mode (wait 512 ms, bus idle 200 ms). Bench devices ignore
  a request that arrives within about 150 ms of another unit's reply, so keep client timeouts at
  1 s or more. See `docs/gateway/README.md`.
- The gateway never replies to a management write. It restarts for about 2.6 s, and reading the
  block back is the only confirmation. Leave network settings to Vircom.

## Code quality bar

Review changes against the
[thermo-nuclear code quality review](https://github.com/cursor/plugins/blob/main/cursor-team-kit/skills/thermo-nuclear-code-quality-review/SKILL.md).
In short: no fixtures or display tables driving logic, no machinery for cases that cannot happen,
one way to do each thing, no module cycles, and tests that pin observable behaviour.

## Error handling

Follow [Rust error handling](https://mmapped.blog/posts/12-rust-error-handling). Here that means:

- **Libraries use specific error types, applications use `anyhow`.** `plestev-devices` returns
  error types that implement `std::error::Error` via `thiserror` and are scoped to the operation:
  a function's error lists only the failures it can produce, not a crate-wide enum. The
  `plestev` crate and the simulator's setup code use `anyhow` with `.context(...)` that says
  what was being attempted. When a caller or test must tell a failure apart, give it a
  `thiserror` type (`GatewayError`, `SettingsError`) and carry it inside the `anyhow::Error`.
- **Parse, don't validate.** Turn input into types that cannot hold invalid values (`Name`,
  `Baud`, `MultiHostWait`, `NonZeroU16`, ...) at the boundary: clap value parsers and serde
  `deserialize_with`. Code past the boundary does not re-check, and setters taking these types
  are infallible. Checks that depend on device state happen against a fresh read, never against
  a fixture.
- **Errors describe the problem, not the implementation.** Do not leak a dependency's error type
  through a library API; embed the cases that matter (`UnverifiedTimeUnit(0)`, not "decode
  failed").
- **Prefer `Result` over `Option` when absence has more than one cause**, so callers can report
  why. `Option` is fine when there is exactly one obvious reason.
- **Panics are for bugs only.** `expect` and `unreachable!` are fine for invariants the code
  itself guarantees; never for input from a device, a file or a user.
- **Tests match error variants** (`assert_eq!(x, Err(InvalidDataBits(9)))` or
  `downcast_ref::<GatewayError>()`) rather than substrings of messages.
- **Show the whole chain.** `{}` on an `anyhow::Error` prints only the outermost context. Log
  with `error = format_args!("{error:#}")` and build messages with `{error:#}`.
- No `String` errors in library code.
