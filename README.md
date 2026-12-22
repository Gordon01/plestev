# Plestev

Plestev is a local Rust service for independently regulating multiple hot/cold
water outlets. The first release is **simulation-only**: it exercises actual
Modbus TCP on an ephemeral loopback socket and cannot connect to physical
devices. It is not suitable for controlling plumbing. Hardware maps, suitable
independent hardware protections and a separate safety review are required
before that boundary changes.

Each configured outlet has a hot and cold A20-485 proportional valve, a K24 flowmeter
on each branch and a mixed-water temperature probe. All channels share two
inlet temperature and two inlet pressure sensors. `plestev-sim` models a
multi-channel supply, K24 meters, and A20-485 valves over a loopback Modbus TCP connection.
See the [hardware inventory and logical topology](docs/hardware.md) for the
documented device models and intended TCP-to-RTU gateway boundary.

The K24 datasheet specifies Modbus RTU over RS-485. The simulator uses Modbus
TCP transport, but follows the K24 holding-register map and encodings; it does
not emulate serial wiring or RTU CRC framing. The `plestev-devices` crate holds
the transport-independent device layer shared by the simulator and the
controller's client: the K24 and A20-485 register maps and encodings, the
`Device` trait the simulator serves, and the unit-ID plan. The shared bus supports up to 63
outlets. Hot and cold meters use separate unit IDs starting at 2 in channel
order (hot, then cold). An unassigned unit returns a gateway-target exception,
and writes to a meter return Illegal Function.
Instantaneous flow is read with function 03 from registers `0x0017-0x0018` as
an unsigned big-endian 32-bit value in 0.01 L/min units. The simulator also
provides the K24 cumulative-volume (shift accumulation and measured value equal
the total, as no shift reset is simulated), one-minute average flow, timestamp,
unit and identification registers described
in the [K24 Modbus Protocol](./datasheets/K24%20Modbus%20Protocol.pdf). The
meter's stated 0.1-50 L/min range and ±0.5% accuracy are in the
[K24 Flowmeter datasheet](./datasheets/K24%20Micro%20Gear%20Flowmeter.pdf);
the simulator models ideal readings and does not inject sensor error.

Each outlet also has two A20-485 valve units, assigned from 128 (hot, then cold).
The [A20-485 datasheet](./datasheets/A20-485%20Valve.pdf) specifies up to seven
seconds for 90° travel; the simulator uses seven seconds from fully closed to
fully open. The Version C holding registers are:

| Address | Access | Value |
| --- | --- | --- |
| `0x0000` | R/W | Unit ID (1–254; must not already be in use) |
| `0x0001` | R/W | Target position (0–10,000 for 0–100%) |
| `0x0002` | R/W | Error status (0 normal, 1 stalled; stalls hold position) |
| `0x0003` | R | Actual position (same scale as target) |
| `0x0010` | R/W | Communication-loss delay in seconds (0 disables, the default) |
| `0x0011` | R/W | Target position after communication loss (same scale as target) |

Successful requests to a valve reset its communication-loss timer. On expiry,
the valve moves toward the preset target. Address writes take effect after the
reply; the controller client continues to use the default addresses, so
readdressing is intended for direct simulator testing.

The shared supply and temperature map is simulation-specific: unit ID 1;
input registers 0-3 contain hot/cold inlet temperatures and pressures (signed
0.1 C and unsigned kPa), and input register `100 + 10 * channel_index` contains
mixed temperature (signed 0.1 C). Channels use zero-based indexes. The
simulator binds to `127.0.0.1` on an automatically assigned port; Plestev has
no option to connect to another Modbus endpoint.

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
[rustup](https://rustup.rs/). Run `cargo test --workspace`, `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings`.
`nix fmt` formats the repository and `nix flake check` builds the service
package and runs configured checks.
