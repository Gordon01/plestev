# Hardware inventory and logical topology

This inventory records hardware described by the project and candidate
hardware identified so far. Items marked **TBD** need confirmation before
they can be treated as an installed bill of materials.

## Inventory

| Device | Role and current project design | Model / identification | Evidence and open details |
| --- | --- | --- | --- |
| Serial-to-Ethernet gateway | Intended bridge between the Modbus TCP client and serial field devices | Waveshare [RS232/485/422 TO POE ETH (B)](https://www.waveshare.com/wiki/RS232/485/422_TO_POE_ETH_%28B%29) | Candidate selected for the inventory; installed status, quantity, network settings, and serial bus assignments are **TBD**. This is the PoE ETH (B) variant, not the non-PoE ETH (B) variant. The bench gateway at `192.168.1.200` serves Modbus TCP on port 502 and behaves like this model's storage-mode gateway; see [bench gateway behaviour](#bench-gateway-behaviour). |
| Branch flowmeters | One on each hot and cold branch of every outlet | Agile Control Automation Technology Co., Ltd. K24 micro gear flowmeter, RS-485 | [Flowmeter datasheet](../datasheets/K24%20Micro%20Gear%20Flowmeter.pdf) and [Modbus protocol](../datasheets/K24%20Modbus%20Protocol.pdf). Datasheet states 0.1–50 L/min and ±0.5% accuracy. The bench meter is unit 51 at 9600 baud and reports flow per hour (time-unit register `0x0019` = 1). Installed count and configuration are **TBD**. |
| Inlet pressure transmitters | Shared hot and cold inlet pressure measurements | **TBD** | [Pressure/level transmitter protocol reference](../datasheets/Pressure-level-sensor.pdf) describes Modbus RTU over half-duplex RS-485. It does not identify a confirmed vendor or model; installed range and configuration are **TBD**. |
| Inlet temperature probes | Shared hot and cold inlet temperature measurements | **TBD** | Model, interface, range, and configuration are **TBD**. |
| Mixed-water temperature probes | One per outlet | **TBD** | Model, interface, range, and configuration are **TBD**. |
| Proportional valves | Hot and cold valve on each outlet | A20-485 motorised valve, Version C Modbus map, RS-485 | [Valve datasheet](../datasheets/A20-485%20Valve.pdf); the register map and bench quirks are in the [project overview](../README.md). The bench valve is unit 71 on the same RS-485 bus as the bench flowmeter. Installed count is **TBD**. |

## Intended communication topology

The field devices are expected to use Modbus RTU over RS-485, while Plestev's
network-facing Modbus client uses TCP. The Waveshare gateway provides the
intended TCP-to-RTU bridge; it does not make the simulator's register maps,
addresses, or unit IDs valid for physical devices.

```mermaid
flowchart LR
    app["Plestev Modbus TCP client"]
    net["Ethernet / IP network"]
    gateway["Waveshare RS232/485/422 TO POE ETH (B)<br/>Modbus TCP ↔ Modbus RTU gateway"]
    bus["RS-485 / Modbus RTU field bus"]
    pressure["Hot and cold inlet pressure transmitters"]
    temperature["Inlet and per-outlet temperature probes"]
    flow["Hot and cold branch K24 flowmeters"]
    valves["Per-outlet hot and cold A20-485 proportional valves"]

    app <-->|"Modbus TCP"| net
    net <-->|"Modbus TCP"| gateway
    gateway <-->|"Modbus RTU"| bus
    bus --- pressure
    bus --- temperature
    bus --- flow
    bus --- valves
```

This is a logical topology, not a wiring or plumbing schematic. It does not
specify the number of gateways or serial buses, which devices share a bus,
device addresses, wiring or pinouts, power distribution, or the physical
probe interfaces. Those details require confirmation. On the bench, one
A20-485 valve and one K24 meter share a single RS-485 bus behind one gateway.

## Bench gateway behaviour

The bench gateway runs the Modbus TCP-to-RTU conversion in Waveshare's
*storage* mode, the default when Vircom selects that protocol (sections 7.2–7.5
of the [user manual](https://files.waveshare.com/upload/4/4d/RS485-to-eth-b-user-manual-EN-v1.33.pdf)).
Measured with the A20-485 (unit 71) and K24 (unit 51) on one RS-485 bus:

- The first read of a register block goes to the bus. On a quiet bus the valve
  answered in about 30 ms and the meter in 70–110 ms. The gateway then stores
  the request and keeps polling it while the requesting TCP connection stays
  open, and it answers repeats from that cache in about 15 ms.
- A stored request expires 5 s after the last time it was asked for. Closing
  the connection appears to stop the polling, but the cached value can still
  be served: a reconnect 2 s later returned a K24 clock reading 2 s old.
- While a request for one unit is stored, requests for other units usually go
  unanswered, even on another connection. After one valve read, the meter
  stayed silent for 6 s, and the same happened the other way round. In 60
  rounds alternating both units every 250 ms, the meter missed its first 16
  replies and the valve its last 13. Different register blocks on the same
  unit work.
- Devices never answer some requests: function 06 to the A20-485, and K24
  reads of more than 25 registers. After a series of those, the gateway
  stopped answering everything for minutes, until it was rebooted.

After the storage-mode settings were reportedly disabled, the lockout still
reproduced: in 10 rounds of alternating valve and meter reads one second
apart, the valve answered all 10 times and the meter none. The meter answered
by itself in 83 ms, but timed out for 3 s when read immediately after a valve
request, even after waiting 6 s for the previous request to expire. This
confirms the configuration change has not resolved the observed behaviour;
the active gateway settings are not independently verified.

Plestev reads valves and flowmeters alternately, which storage mode cannot
serve. To switch it to non-storage mode, open Vircom's "More Advanced
Settings", clear "Enable RS485 Multi-Host" and "Enable RS485 bus conflict
detection", then apply "Modify Settings" (manual section 7.3). The bench
gateway's web page on port 80 refused connections, and the reported change
did not resolve the lockout. Until a retest confirms alternating reads work:

- query one unit at a time;
- wait at least 6 s before switching units;
- never send requests a device does not answer.

## Current software boundary

The service is simulation-only. `plestev-sim` serves simulated device
registers over Modbus TCP on loopback, and the control loop does not connect to
a physical gateway or field device. The `plestev` bench subcommands (`probe`,
`read`, `write` and `valve`) are the exception: they connect to a Modbus TCP
endpoint to inspect and move real devices. The K24 documentation describes
RTU, while the simulator uses TCP transport and models the register map only.
See the [project overview](../README.md) for the existing runtime and safety
boundary.
