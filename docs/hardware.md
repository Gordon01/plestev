# Hardware inventory and logical topology

This inventory records hardware described by the project and candidate
hardware identified so far. Items marked **TBD** need confirmation before
they can be treated as an installed bill of materials.

## Inventory

| Device | Role and current project design | Model / identification | Evidence and open details |
| --- | --- | --- | --- |
| Serial-to-Ethernet gateway | Intended bridge between the Modbus TCP client and serial field devices | Waveshare [RS232/485/422 TO POE ETH (B)](https://www.waveshare.com/wiki/RS232/485/422_TO_POE_ETH_%28B%29) | Candidate selected for the inventory; installed status, quantity, network settings, and serial bus assignments are **TBD**. This is the PoE ETH (B) variant, not the non-PoE ETH (B) variant. |
| Branch flowmeters | One on each hot and cold branch of every outlet | Agile Control Automation Technology Co., Ltd. K24 micro gear flowmeter, RS-485 | [Flowmeter datasheet](../datasheets/K24%20Micro%20Gear%20Flowmeter.pdf) and [Modbus protocol](../datasheets/K24%20Modbus%20Protocol.pdf). Datasheet states 0.1–50 L/min and ±0.5% accuracy. Installed count and configuration are **TBD**. |
| Inlet pressure transmitters | Shared hot and cold inlet pressure measurements | **TBD** | [Pressure/level transmitter protocol reference](../datasheets/Pressure-level-sensor.pdf) describes Modbus RTU over half-duplex RS-485. It does not identify a confirmed vendor or model; installed range and configuration are **TBD**. |
| Inlet temperature probes | Shared hot and cold inlet temperature measurements | **TBD** | Model, interface, range, and configuration are **TBD**. |
| Mixed-water temperature probes | One per outlet | **TBD** | Model, interface, range, and configuration are **TBD**. |
| Proportional valves | Hot and cold valve on each outlet | **TBD** | Valve model, actuator/interface, control signal, and installed count are **TBD**. |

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
    valves["Per-outlet hot and cold proportional valves<br/>interface to confirm"]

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
valve/probe interfaces. Those details require confirmation.

## Current software boundary

The current release is simulation-only. `plestev-sim` serves simulated device
registers over Modbus TCP on loopback; the application does not connect to a
physical gateway or field device. The K24 documentation describes RTU, while
the simulator uses TCP transport and models the register map only. See the
[project overview](../README.md) for the existing runtime and safety boundary.
