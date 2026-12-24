# Working on Plestev

Update the [roadmap](docs/roadmap.md) when an item moves. Keep only open work there.

## Tools and checks

While iterating, run focused tests in the Nix dev shell, for example
`nix develop -c cargo test -p plestev bench::calibrate`.

Format changed files first with treefmt, for example `nix fmt -- AGENTS.md README.md`.
Stage new files by path before a Nix command needs them as inputs. Git-backed flakes use
tracked working-tree contents, including unstaged edits, not an exact copy of the index.

After formatting and before committing code, Nix changes, or inputs used by builds or tests
(including manifests, lockfiles, and test fixtures), run:

```sh
nix develop -c cargo clippy --workspace --all-targets -- -D warnings
nix develop -c cargo test --workspace
nix develop -c cargo build --workspace --locked
```

For prose-only changes, formatting and diff review are enough. Stage the final contents
by path with `git add --`, then review `git diff --cached` before committing.

Commit as you go, in logical chunks, and do not push; the owner pushes.

Write commit subjects as `type(scope): Summary`, in the style of
[Conventional Commits](https://www.conventionalcommits.org/) but with Plestev's own types
instead of `feat`:

- `hw`: a bench finding, what the hardware did (`hw(a20): Restarts persist with meters isolated`).
- `model`: device behaviour encoded in `plestev-devices`: register maps, scales, decoders, quirks.
- `sim`: the simulator copying observed hardware.
- `bench`: operator tooling such as `probe`, `valve` and `calibrate`.
- `ctl`: the running service: controller, MQTT, configuration.
- `cal`: a kept calibration result.
- `fix`, `refactor`, `test`, `build`, `docs` and `chore` as usual; `docs` is for prose that
  is not a hardware finding.

The scope names the device or module touched (`a20`, `k24`, `sbwr`, `gateway`, `calibrate`,
`mqtt`, `nix`), so the summary need not repeat it.

## Hardware rules

- The hardware wins. Behaviour seen on the bench overrides datasheets and the simulator, and the
  simulator must copy it, not idealise it.
- Before working with a device, read its notes from the [hardware inventory](docs/hardware.md),
  confirm its gateway, device and branch in [config.toml](config.toml), and follow the
  [bench guide](docs/bench.md). Prefer read-only checks when observing hardware. Never move a
  valve unless flow readings are reliable.

## Code quality bar

Review changes against the
[thermo-nuclear code quality review](https://github.com/cursor/plugins/blob/main/cursor-team-kit/skills/thermo-nuclear-code-quality-review/SKILL.md).

Rust code should be reviewed against:

- https://rust-lang.github.io/api-guidelines/checklist.html
- https://google.github.io/styleguide/rustguide.html

Prefer the simplest clear implementation. Reduce duplication and unnecessary abstractions,
but do not trade readability for fewer lines.

Plestev is early-stage and does not promise backwards compatibility yet. Prefer a breaking
change when it makes the design clearer, simpler, or smaller. Do not add aliases, migration
paths, or compatibility shims just to preserve the old interface. Update affected callers,
tests, and docs together.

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
