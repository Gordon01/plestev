# Plestev

Plestev is a local Rust service for independently regulating multiple hot/cold
water outlets. The service is **simulation-only**: it exercises actual
Modbus TCP on an ephemeral loopback socket and cannot drive physical
devices. It is not suitable for controlling plumbing. Hardware maps, suitable
independent hardware protections and a separate safety review are required
before that boundary changes. Separate [bench subcommands](docs/bench.md) can
inspect and move real devices by hand, outside the control loop.

[config.toml](config.toml) is the single-installation configuration and
physical inventory. It records the two A20-485 / K24 branches and the
shower's SBWR mixed-water temperature probe, and declares three loopback
simulation outlets. The physical devices are inventory-only: the shower
simulation uses its own mixed-water temperature reading.
A clean-water outlet has one valve and flowmeter and no temperature controls.

## Documentation

- Workspace crates: [`plestev`](src/plestev/README.md),
  [`plestev-devices`](src/plestev-devices/README.md), and
  [`plestev-sim`](src/plestev-sim/README.md)
- [Hardware inventory and logical topology](docs/hardware.md)
- [K24 flowmeter](docs/k24/README.md) and [A20-485 valve](docs/a20/README.md):
  datasheets, the registers Plestev uses, bench quirks and how the simulator
  models them
- [Waveshare gateway](docs/gateway/README.md): configuration, settings and
  observed behaviour
- [USR-DR134 gateway](docs/dr134/README.md): web interface, settings and
  observed behaviour
- [Hardware bench](docs/bench.md): subcommands for inspecting and moving real
  devices and [measuring valve flow curves](docs/bench.md#valve-calibration)
- [Roadmap](docs/roadmap.md): open work

## Simulated bus

The shared bus supports up to 63 outlets. Mixing outlets use hot and cold
meters in channel order and two valves starting at 128; a clean-water outlet
uses only the hot-branch slot for its one meter and valve. Its unused cold
meter, valve and mixed-temperature register are not polled or addressable. An
unassigned unit returns a gateway-target exception, and writes to a meter
return Illegal Function.

The shared supply and temperature map is simulation-specific: unit ID 1;
input registers 0-3 contain hot/cold inlet temperatures and pressures (signed
0.1 C and unsigned kPa), and input register `100 + 10 * channel_index` contains
mixed temperature (signed 0.1 C). Channels use zero-based indexes. The
adapter skips shared supply and probe reads when there are no mixing outlets.
The simulator binds to `127.0.0.1` on an automatically assigned port; the
control loop has no option to connect to another Modbus endpoint.

## Simulation profiles

`config.toml` defines the known physical gateways, valves, flowmeters and
branches, plus a shower and two generic simulated mixers. The shower uses the
explicitly selected measured valve-71 curve; no curve is inferred for valve 70.
Each mixer has independent start/stop, target temperature and total-flow
controls. Clean-water outlets are also supported and expose flow controls
without temperature controls. When shared capacity is limited but pressures
and sensors remain healthy, all outlets continue at reduced flow while Plestev
prioritizes temperature and reports flow shortfall.

The sample settings are **simulation design choices, not certified safety
limits**. The hand-faucet flow cap uses the basin-tap efficiency value from the
[original EU Ecolabel criteria](https://www.legislation.gov.uk/eudn/2013/250/annex/adopted).
That document is an efficiency benchmark, not a plumbing safety code.

## Home Assistant

Set up the Home Assistant MQTT integration and a private local broker. Plestev
publishes MQTT Discovery devices for the shared supply and each simulated
outlet. Mixing outlets expose temperature targets and branch-flow sensors;
clean-water outlets expose only their single valve and total flow, with no
temperature entities. Common controls include start/stop, flow target and fault
reset. Entities follow the service's availability.

The service subscribes to `homeassistant/status` by default. It blocks new
starts, targets and resets until Home Assistant is known to be online, but
continues an already active local run to its original deadline unless a fault
occurs. Home Assistant counts as online after a fresh `online` status or a
fresh, non-retained command, so a service started after Home Assistant accepts
the first command without waiting for its next announcement. An `offline`
status or an MQTT disconnect makes it unknown again. Any MQTT client allowed
to publish to the command topics can therefore prove presence; restrict them
on a shared broker. For retained online presence, configure Home Assistant
and the broker to retain **both** `online` birth and `offline` last-will
messages, then set `allow_retained_presence = true`. Retained `online` can be
stale after a broker outage or a clean Home Assistant shutdown and is not
proof Home Assistant is live.

Plestev uses MQTT 5 with retain-as-published subscriptions and a clean session.
It ignores retained start, target and reset commands, including retained
commands published while already connected; a retained `OFF` is still honored.
It never restores an active run or replays a start after reconnect. Discovery
and state are retained. For a broker outside the local machine, enable TLS
unless you explicitly opt into `allow_plaintext_remote` on a trusted, encrypted
network such as your tailnet. This setting does not verify that the connection
is routed through Tailscale. Keep credentials out of TOML and the Nix store:
configure `username_env` and `password_env` to environment variable **names**,
then supply their values with a protected systemd environment file.

## Run locally

Use `config.toml` for the single installation, changing the MQTT broker and
presence options as needed. At start the service brings the DR134 to the
settings in its gateway record, in the background; the Waveshare record is
inventory only, since gateway management is opted in per gateway. The control
loop always uses its loopback simulator. Curve paths are resolved relative to
the selected configuration file. Run:

```sh
nix develop
cargo run -p plestev -- --config ./config.toml --state-dir /tmp/plestev-state
```

Without a broker, the service keeps the local simulator/control loop running
but blocks starts. Press Ctrl-C to request closure and wait for zero-flow
verification. Faults are stored atomically in `faults.json`; a service restart
starts with configured targets and all outlets off. A latched fault requires
healthy readings, verified stopped flow, an explicit reset and a separate new
start. Normal stops close the hot valve first, then close cold after hot flow
is verified stopped. A fault commands both valves closed immediately.

### Debug on Mac with Home Assistant on WSL

Connect the Mac to the same tailnet as WSL. WSL must be serving the loopback
broker over Tailscale at `wsl:1883`, with Home Assistant connected to the
broker locally.

Copy `config.toml` to `config.mac-debug.toml` in the repository root so its
relative calibration paths still resolve. Set the top-level
`installation_id = "mac-dev"` and replace `[mqtt]` with:

```toml
[mqtt]
host = "wsl"
port = 1883
client_id = "plestev-mac-dev"
tls = false
allow_plaintext_remote = true
ha_status_topic = "homeassistant/status"
allow_retained_presence = false
```

The WSL development broker accepts anonymous MQTT clients. Omit `username_env`
and `password_env`; no environment file is needed. Tailscale encrypts the
connection; no SSH tunnel is needed. In VS Code, install CodeLLDB, open the
workspace with Cargo from `nix develop` available on `PATH` (for example, run
`code .` from that shell), and select **Plestev simulator (Mac, WSL MQTT)**.
Or run from the terminal:

```sh
nix develop -c env RUST_LOG=plestev=debug cargo run --locked -p plestev -- \
  --config config.mac-debug.toml --state-dir target/plestev-mac-debug-state
```

Run only one copy of the debug profile at a time. Its first command from Home
Assistant also proves Home Assistant is online, so no MQTT integration reload
is needed after the service starts.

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
The selected valve-71 curve path in `config.toml` is relative to that file.
When installing it as `/etc/plestev/config.toml`, also install the curve at
`/etc/plestev/docs/a20/calibrations/valve-71.toml`, or update the configured
path. Startup fails with the selected path if a configured curve is missing
or invalid.
Example secret file entries:

```text
PL_ESTEV_MQTT_USERNAME=plestev
PL_ESTEV_MQTT_PASSWORD=replace-with-a-private-password
```

Configure the TOML `username_env` and `password_env` to these names when using
broker authentication.

## Development

Enter the development shell with `nix develop`, or install Rust from
[rustup](https://rustup.rs/). For Nix-specific checks, `nix flake check` checks
formatting and `nix build --no-link` builds and tests the package.

See [AGENTS.md](AGENTS.md#tools-and-checks) for the pre-commit workflow and
contributor rules.
