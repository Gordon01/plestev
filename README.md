# Plestev

Plestev is a local Rust service for independently regulating multiple hot/cold
water outlets. By default the service controls the configured gateways and
devices; `--simulate` instead exercises actual Modbus TCP against loopback
stand-ins. Live control runs only on the isolated calibration bench, where
water does not reach people and a thermostatic mixing valve set to 55 °C
blends the outlet downstream of the probe. It is not yet suitable for a
shower. Separate [bench subcommands](docs/bench.md) can inspect and move real
devices by hand, outside the control loop.

[config.toml](config.toml) is the single-installation configuration and
physical inventory. Outlets point to their real branches and probes. The
service's explicit `--simulate` mode creates loopback stand-ins for those
configured gateways and devices; it does not use a separate simulated profile.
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

## Configured installation simulation

The simulator starts one loopback Modbus TCP endpoint per configured gateway.
It serves each valve, flowmeter and SBWR probe at the unit ID in
`config.toml`; a unit not configured behind that gateway is not addressable.
Branches connect their valve and meter even when those devices use different
gateways. Mixing outlets read their configured probe and use inlet
temperatures and pressure from `[supply]`. Valve curves are loaded from the
physical inventory and used by the simulator and controller alike.

The simulator binds endpoints on `127.0.0.1` with automatically assigned
ports. No synthetic unit-ID plan or separate simulation outlet profile is
needed. Physical operation remains disabled.

## Outlets

`config.toml` currently configures the shower using its two installed
branches and mixed-water temperature probe. Each outlet has its own start/stop,
flow target and, for mixing, temperature target. Clean-water outlets use one
branch and expose flow controls without temperature controls. With shared
capacity constrained, outlets continue at reduced flow while Plestev
prioritizes temperature and reports flow shortfall.

**Best effort, within verified limits.** Prefer a small deviation from the
requested temperature or flow to needless interruption. Report what is
unverified when a sensor fails, and preserve the protections needed to keep
serving water. The [meterless mixing experiment](docs/mixing/README.md#meterless-mixing-experiment)
shows why a working temperature probe alone does not replace cold-flow proof.

Branch flowmeters may be omitted from the inventory, but that does not enable
meterless operation: an outlet without a complete, fresh sensor sample cannot
start, and a sensor failure faults only its active outlet. Other outlets keep
running. A mixing outlet still proves cold flow before opening hot and
monitors both branch meters while regulating. A valve error faults the
outlet. A missed Modbus reading holds the valve targets and backs off the next
read (250 ms, doubling to 1 s); a third consecutive miss faults the outlet. Start and explicit fault reset require the valves to report zero
targets, closed feedback, and no errors. Recovery never restarts the outlet
automatically. On a normal mixing stop, the cold valve stays open until the
hot valve reports closed and the hot meter reports stopped flow. The outlet
does not report `off` until both valves report closed and the meters report
stopped flow. The `sensor_status` and `closure` MQTT entities distinguish
unavailable sensors and meter-reported stopped flow from verified physical
closure.

The sample settings are **simulation design choices, not certified safety
limits**. The hand-faucet flow cap uses the basin-tap efficiency value from the
[original EU Ecolabel criteria](https://www.legislation.gov.uk/eudn/2013/250/annex/adopted).
That document is an efficiency benchmark, not a plumbing safety code.

## Home Assistant

To recreate the native Shower control panel, follow the
[dashboard import procedure](docs/shower-dashboard.md).

Set up the Home Assistant MQTT integration and a private local broker. Plestev
publishes an MQTT Discovery device named after each configured outlet. Its
controls are **Run**, **Target flow**, and, for mixing outlets,
**Target temperature**. **Reset fault** is a configuration entity.
**Target flow** spans the outlet's
`min_flow_lpm` to `max_flow_lpm`; below the minimum a mixing outlet's cold
share falls under the valve's first-flow opening, the cold meter reads zero and
the outlet trips. The main sensors are **Actual flow**, **Controller state**,
**Fault reason**, and, for mixing outlets, **Mixed-water temperature**. Target
number entities step by 0.5. Branch flows, valve targets and positions (in
percent), the flow shortfall, sensor and stop checks, and the latched fault are
diagnostic entities. Home Assistant sorts each group by name, so the names keep
hot and cold entities together. Entities follow the service's availability.

Outlet topics are rooted at
`plestev/{installation_id}/{outlet_id}`. `run/set` accepts `ON` or `OFF`, and
`run/state` reports the switch state. `target_temperature/set|state` (mixing
outlets only) and `target_flow/set|state` carry their respective setpoints.
`actual_temperature` (mixing outlets) and `actual_flow` are measured values.
`state` reports `idle`, `starting`, `running`, `stopping`, or `fault`;
`fault` carries the detailed fault reason, and the momentary
`reset_fault/set` command accepts `RESET`. Accepted commands and controller
state transitions publish control state without waiting for the telemetry
timer. Commands may still wait for in-flight Modbus I/O. `starting` and
`stopping` confirm controller intent, not that flow has begun or stopped.
Diagnostic topics include
`flow_shortfall`, `sensor_status`, `closure`, `fault_latched`, branch flows,
and valve targets and feedback. If a broker still holds retained values on the
retired `start/state`, `temperature`, or `flow_total` telemetry topics, clear them
manually.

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
It ignores retained Run, target and reset commands, including retained
commands published while already connected; a retained `OFF` is still honored.
It never restores an active run or replays a start after reconnect. Discovery
and state are retained. For a broker outside the local machine, enable TLS
unless you explicitly opt into `allow_plaintext_remote` on a trusted, encrypted
network such as your tailnet. This setting does not verify that the connection
is routed through Tailscale. Keep credentials out of TOML and the Nix store:
configure `username_env` and `password_env` to environment variable **names**,
then supply their values with a protected systemd environment file.

## Run on Mac with Home Assistant on WSL

The checked-in [config.toml](config.toml) is the working configuration for
the Mac simulator. It connects to the WSL broker at `wsl:1883`. Connect the
Mac to the same Tailscale tailnet as WSL, and serve the WSL loopback broker
over that tailnet. Home Assistant connects to the broker locally on WSL.
The development broker accepts anonymous MQTT clients; Tailscale encrypts
the connection, so no SSH tunnel or MQTT credentials are needed.

From the repository root:

```sh
nix develop -c cargo run --locked -p plestev -- \
  --config ./config.toml --simulate --state-dir target/plestev-mac-debug-state
```

Pass `--trace <new-file.csv>` to collect timed outlet samples, command and retry
events, trips, and shutdown results in the same CSV format as `mix`.
`command_received_s` records when the MQTT event loop received a decoded command;
`elapsed_s` on that row records when the service handled it. `command_superseded`
marks a pending setpoint replaced by a newer setpoint of the same type for the
same outlet. A Modbus transaction already in flight is not cancelled. If a trace
write fails, the runner stops and sends emergency zero targets. Drop `--simulate`
to control the bench hardware.

`closing_edge_candidate` is an observation from a normal Stop, not a valve
command. It records the valve unit, the highest feedback sampled after the
last meter volume increase (`tail_feedback`, signed raw counts), and a
candidate with three percentage points subtracted (`candidate_per_mille`).
The event requires confirmed zero closure, a ticking meter clock, and at
least five seconds with neither volume counter increasing. A zero candidate
means the pass did not support a positive position. These readings are taken
while closing, not at a fixed opening; they do not prove a seal. The service
still writes zero and does not use these observations for control.

Or in VS Code, install CodeLLDB, open the workspace with Cargo from
`nix develop` on `PATH` (for example, run `code .` from that shell), and
select **Plestev simulator (Mac, WSL MQTT)**. Run only one copy at a time:
both use the same MQTT client ID and state directory. The first fresh
Home Assistant command also proves presence, so no MQTT integration reload
is needed after Plestev starts.

Without a broker, the service keeps the local simulator/control loop running
but blocks starts. Press Ctrl-C to request closure and wait for meter-reported
stopped flow. Faults are stored atomically in `faults.json`; a service restart
starts with configured targets and all outlets off. A latched fault requires
healthy readings, meter-reported stopped flow, an explicit reset and a
separate new start. Normal stops request both valves to close in one reaction,
writing hot first and cold second on the serial bus; the service waits for
closed feedback and meter-reported stopped flow. A new Start during Stopping
cancels the close, reopens cold and repeats the cold-flow proof before hot can
open. A fault commands both valves closed immediately; sensor readings do not
prove physical closure.

A valve with `parking = true` in its `[[valves]]` entry closes on a normal
Stop only to its learned no-flow position instead of zero, approaching from
above, and Start accepts it there. The position is learned per valve in
`parking.json` next to `faults.json`. Each normal Stop whose counters stay
flat while closing proposes a candidate, and the valve parks at the lowest
of its latest five candidates younger than 14 days, capped at 15%, once two
Stops have proposed one. Time parked with flat counters is credited to the
parked position every 10 minutes. A position with an hour of flat parked
time at or above it is trusted, and later low Stop candidates cannot pull
the valve below it; a few seconds of flat counters during a Stop are weak
evidence next to an hour parked. The valve parks only while its meter has
proven it counts in the current run; otherwise it closes to zero. If the
branch meter counts volume or flow after the valve settles at its parking
position, the service closes it to zero, records a position 3% lower and
forgets the parked time at and above the leaking position. Startup, faults,
resets and service shutdown still close to zero.

The MQTT `closure` diagnostic and `stop_evidence` trace events distinguish
valve readback at the stop target, meter-reported stopped flow, and stopped
flow supported by meter volume. The last requires each meter to have counted
during the run, fresh valve and meter replies after the closing request and
any resend, and at least four flat samples spanning 1.5 s with an advancing
meter clock. A read gap, new target write, resumed flow or counter reset
invalidates the evidence. A diagnosed meter fault cannot earn volume
support. This is diagnostic only: a jammed meter can leave its clock
running while water flows, so no level independently verifies that water
has stopped.

A parking valve must also set `installed`, the date it was fitted, as a
TOML date such as `installed = 2026-12-22`. The A20 has no serial number to
read, so the date identifies the valve: change it when the valve is
replaced, and the service forgets everything the old valve taught it.
Moving a valve to another unit or gateway keeps what it learned.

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
latches and logs to the journal. Set `[mqtt]` for the deployment's broker
(for example, `host = "127.0.0.1"` if it runs on the same host). If both
instances use the same broker, give the deployed service its own
`installation_id` and MQTT `client_id`.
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
