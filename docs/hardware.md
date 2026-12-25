# Hardware notes

The installed gateways, physical device IDs, valve geometry, branch and
probe assignments, and available calibration data live in the
single-installation [config.toml](../config.toml). Keep that file as the
source of truth instead of duplicating inventory tables here. The selected
calibration path is relative to the configuration file.

## Device notes

- [Waveshare serial gateway](gateway/README.md): settings, observed bus
  behaviour and management. Its quiet-time rules are important when making
  bench reads and writes.
- [USR-DR134 serial gateway](dr134/README.md): web management and observed
  behaviour.
- [E810-R18 RS-485 hub](e810/README.md): the isolated hub between the DR134
  and the meters and probes.
- [A20-485 valves](a20/README.md): register map, bench quirks, calibration and
  simulator behaviour.
- [K24 flowmeters](k24/README.md): register map, bench quirks and simulator
  behaviour.
- [SBWR temperature probe](sbwr/README.md): its protocol sheet, the bench
  probe's actual register map, which differs from it, and Plestev's model.
- [Mixing experiments](mixing/README.md): scripted two-valve runs and probe
  response measurements for the shower outlet.
- [Pressure transmitter protocol reference](pressure/Pressure-level-sensor.pdf):
  a protocol document only; a matching installed model has not been identified.

The [SBWR temperature probe](sbwr/README.md) is assigned to the shower's
mixed-water outlet. The hot and cold inlet pressure and temperature probes
still need to be identified; `[supply]` in the configuration holds the
supply temperatures [measured at the mixed-water probe](mixing/README.md#results)
and a nominal pressure.

## Communication topology

Field devices use Modbus RTU over RS-485 behind serial-to-Ethernet gateways.
The inventory and branch-to-gateway assignments are in [config.toml](../config.toml);
simulation uses those same gateways and unit IDs, not a separate unit plan.

```mermaid
flowchart LR
    app["Plestev control loop"]
    simulator["Loopback Modbus simulator"]
    bench["Separate bench commands"]
    gateways["Serial gateways"]
    bus["RS-485 / Modbus RTU"]
    valves["A20-485 valves"]
    flow["K24 flowmeters"]
    sensors["SBWR mixed-water probe"]

    app -->|"--simulate: configured gateway stand-ins"| simulator
    bench -->|"manual, configured gateway"| gateways
    bench -. "--simulate" .-> simulator
    gateways <-->|"Modbus TCP / RTU"| bus
    bus --- valves
    bus --- flow
    bus --- sensors
```

This is a logical topology, not a wiring or plumbing schematic. It does not
specify pinouts, power distribution, probe interfaces, or unrecorded hardware.
Read the relevant device notes and follow the [bench guide](bench.md) before
working with hardware.

## Bench gateway behaviour

Since 24 December 2026 the valves have the Waveshare bus to themselves. The
meters and the probe are on the DR134 behind the isolated hub. Each branch
spans both gateways, and the bench commands reach each device through its
own gateway. The notes below come from the earlier layout, with a valve and
a meter on each bus.

A device on the Waveshare bench bus ignores a request that arrives within
about 150 ms of the other device's reply. Its multi-host mode with a 200 ms
bus idle time lets clients alternate requests. Measurements, gateway modes
tried and bench rules are in the [gateway notes](gateway/README.md#observed-behaviour).
The two valves need no such gap between reads, but one ignores requests soon
after the other's write, so the Waveshare keeps its
[200 ms bus idle time](gateway/README.md#valves-alone).

On the separate DR134 bus, meter 50 can miss a request immediately after
valve 70's reply. Multi-host mode with a 200 ms poll interval resolved that
in the [DR134 bench tests](dr134/README.md#observed-behaviour). On the current
sensor bus, the meters need 16–25 ms of quiet after probe 30's reply, and
the DR134 now uses a [50 ms poll interval](dr134/README.md#poll-interval).

## Software boundary

The service controls the configured gateways by default. `--simulate` starts
a loopback gateway stand-in for each configured gateway and serves the
configured devices at their physical unit IDs. The separate
[bench subcommands](bench.md) access real devices through configured gateways
after explicit operator commands. Live service runs are limited to the
calibration bench: no one contacts its water, and a thermostatic mixing valve
set to 55 °C blends the outlet downstream of the SBWR probe, so the probe still
reads the raw mix. See the [project overview](../README.md) for the full
runtime boundary.
