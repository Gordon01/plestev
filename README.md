# Plestev

Plestev is a local Rust service for independently regulating multiple hot/cold
water outlets. The service is **simulation-only**: it exercises actual
Modbus TCP on an ephemeral loopback socket and cannot drive physical
devices. It is not suitable for controlling plumbing. Hardware maps, suitable
independent hardware protections and a separate safety review are required
before that boundary changes. Separate [bench subcommands](docs/bench.md) can
inspect and move real devices by hand, outside the control loop.

Each configured outlet has a hot and cold A20-485 proportional valve, a K24
flowmeter on each branch and a mixed-water temperature probe. All channels
share two inlet temperature and two inlet pressure sensors. `plestev-sim`
models a multi-channel supply, K24 meters and A20-485 valves over a loopback
Modbus TCP connection. The `plestev-devices` crate holds the
transport-independent device layer shared by the simulator and the
controller's client: the K24 and A20-485 register maps and encodings, the
serial gateway's management packets, the `Device` trait the simulator serves,
and the unit-ID plan.

## Documentation

- [Hardware inventory and logical topology](docs/hardware.md)
- [K24 flowmeter](docs/k24/README.md) and [A20-485 valve](docs/a20/README.md):
  datasheets, the registers Plestev uses, bench quirks and how the simulator
  models them
- [Waveshare gateway](docs/gateway/README.md): configuration, settings and
  observed behaviour
- [Hardware bench](docs/bench.md): subcommands for inspecting and moving real
  devices and [measuring valve flow curves](docs/bench.md#valve-calibration)
- [Roadmap](docs/roadmap.md): open work

## Simulated bus

The shared bus supports up to 63 outlets. Hot and cold meters use separate
unit IDs starting at 2 in channel order (hot, then cold), and valves are
assigned from 128 in the same order. An unassigned unit returns a
gateway-target exception, and writes to a meter return Illegal Function.

The shared supply and temperature map is simulation-specific: unit ID 1;
input registers 0-3 contain hot/cold inlet temperatures and pressures (signed
0.1 C and unsigned kPa), and input register `100 + 10 * channel_index` contains
mixed temperature (signed 0.1 C). Channels use zero-based indexes. The
simulator binds to `127.0.0.1` on an automatically assigned port; the service
has no option to connect to another Modbus endpoint.

## Simulation profiles

`config.example.toml` defines a shower, bathroom hand faucet and kitchen faucet.
Each has independent start/stop, target temperature and total-flow controls.
When shared capacity is limited but pressures and sensors remain healthy, all
outlets continue at reduced flow while Plestev prioritizes temperature and
reports flow shortfall. No outlet is preferred or stopped merely because it
started later. Restoring capacity clears the shortfall without extending run
deadlines.

The sample settings are **simulation design choices, not certified safety
limits**. The hand-faucet flow cap uses the basin-tap efficiency value from the
[original EU Ecolabel criteria](https://www.legislation.gov.uk/eudn/2013/250/annex/adopted).
That document is an efficiency benchmark, not a plumbing safety code.

## Home Assistant

Set up the Home Assistant MQTT integration and a private local broker. Plestev
publishes MQTT Discovery devices for the shared supply and each simulated
outlet. Controls include start/stop, temperature target, flow target and fault
reset. Sensors include inlet readings, mixed temperature, branch/total flow,
valve commands, operating state, closure verification and flow shortfall.
Entities require both the service and Home Assistant to be available.

The service subscribes to `homeassistant/status` by default. It blocks new
starts if Home Assistant is offline or presence is unknown, but continues an
already active local run to its original deadline unless a fault occurs. For
retained online presence, configure Home Assistant and the broker to retain
**both** `online` birth and `offline` last-will messages, then set
`allow_retained_presence = true`. Retained `online` can be stale after a broker
outage and is not proof Home Assistant is live. Otherwise leave the option
`false` and trigger a fresh Home Assistant online message after service
reconnects.

Plestev uses MQTT 5 with retain-as-published subscriptions and a clean session.
It ignores retained start, target and reset commands, including retained
commands published while already connected; a retained `OFF` is still honored.
It never restores an active run or replays a start after reconnect. Discovery
and state are retained. For a broker outside the local machine, enable TLS.
Keep credentials out of TOML and the Nix store: configure `username_env` and
`password_env` to environment variable **names**, then supply their values
with a protected systemd environment file.

## Run locally

Copy `config.example.toml` to a private working location, set the MQTT broker
and presence options, then run:

```sh
nix develop
cargo run -p plestev -- --config ./config.example.toml --state-dir /tmp/plestev-state
```

Without a broker, the service keeps the local simulator/control loop running
but blocks starts. Press Ctrl-C to request closure and wait for zero-flow
verification. Faults are stored atomically in `faults.json`; a service restart
starts with configured targets and all outlets off. A latched fault requires
healthy readings, verified stopped flow, an explicit reset and a separate new
start. Normal stops close the hot valve first, then close cold after hot flow
is verified stopped. A fault commands both valves closed immediately.

## NixOS service

Add the Plestev flake as an input in the NixOS configuration and import its
module:

```nix
{
  imports = [ plestev.nixosModules.plestev ];

  services.plestev = {
    enable = true;
    configFile = "/etc/plestev/config.toml";
    environmentFile = "/run/secrets/plestev-mqtt.env";
  };
}
```

`environmentFile` is optional and should be root-owned with mode `0600`. The
systemd service runs unprivileged, uses `/var/lib/plestev` for persistent fault
latches and logs to the journal. Install a broker and configuration separately.
Example secret file entries:

```text
PL_ESTEV_MQTT_USERNAME=plestev
PL_ESTEV_MQTT_PASSWORD=replace-with-a-private-password
```

Configure the TOML `username_env` and `password_env` to these names when using
broker authentication.

## Development

Enter the development shell with `nix develop`, or install Rust from
[rustup](https://rustup.rs/). Run `cargo test --workspace`,
`cargo fmt --all --check` and
`cargo clippy --workspace --all-targets -- -D warnings`. `nix fmt` formats the
repository and `nix flake check` builds the service package and runs
configured checks.

[AGENTS.md](AGENTS.md) holds the working rules for contributors and coding
agents: the checks to run before each commit, the hardware rules learned on
the bench, the code quality bar and the error-handling conventions.
