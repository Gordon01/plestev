# Hardware inventory and logical topology

This inventory records hardware described by the project and candidate
hardware identified so far. Items marked **TBD** need confirmation before
they can be treated as an installed bill of materials.

## Inventory

| Device | Role and current project design | Model / identification | Evidence and open details |
| --- | --- | --- | --- |
| Serial-to-Ethernet gateway | Intended bridge between the Modbus TCP client and serial field devices | Waveshare [RS232/485/422 TO POE ETH (B)](https://www.waveshare.com/wiki/RS232/485/422_TO_POE_ETH_%28B%29) | Candidate selected for the inventory; installed status, quantity, network settings, and serial bus assignments are **TBD**. This is the PoE ETH (B) variant, not the non-PoE ETH (B) variant. The bench gateway at `192.168.1.200` serves Modbus TCP on port 502; its settings, observed behaviour and configuration are in the [gateway notes](gateway/README.md). |
| Second serial-to-Ethernet gateway | Bridge between Modbus TCP clients and a second RS-485 bus | PUSR [USR-DR134](https://www.pusr.com/products/Lipstick-Size-Serial-Device-Server.html) | [Device notes](dr134/README.md) with links to the [user manual](https://www.pusr.com/uploads/20250124/57fbba66ef75af78cf72c900bc464d8d.pdf) and [specification](https://www.pusr.com/uploads/20240416/7ac1d1cf166f027f4001075ae117e270.pdf). The unit at `192.168.1.112` (MAC `d4-ad-20-e2-f8-71`, firmware V2.0.07) serves Modbus TCP on port 502 and runs its bus at 9600 baud, 8N1. Its bus is separate from the Waveshare's and carries A20-485 valve 70 and K24 meter 50; it needs multi-host mode with a 200 ms poll interval (see [observed behaviour](dr134/README.md#observed-behaviour)). |
| Branch flowmeters | One on each hot and cold branch of every outlet | Agile Control Automation Technology Co., Ltd. K24 micro gear flowmeter, RS-485 | [Device notes](k24/README.md), [flowmeter datasheet](k24/K24%20Micro%20Gear%20Flowmeter.pdf) and [Modbus protocol](k24/K24%20Modbus%20Protocol.pdf). Datasheet states 0.1–50 L/min and ±0.5% accuracy. The bench meter is unit 51 at 9600 baud. Its time-unit register `0x0019` reads 1, which the protocol calls hours, yet it counts flow in 0.01 L/min and its total in 0.01 L, not the documented 0.001 L. Installed count and configuration are **TBD**. |
| Inlet pressure transmitters | Shared hot and cold inlet pressure measurements | **TBD** | [Pressure/level transmitter protocol reference](pressure/Pressure-level-sensor.pdf) describes Modbus RTU over half-duplex RS-485. It does not identify a confirmed vendor or model; installed range and configuration are **TBD**. |
| Inlet temperature probes | Shared hot and cold inlet temperature measurements | **TBD** | Model, interface, range, and configuration are **TBD**. |
| Mixed-water temperature probes | One per outlet | **TBD** | Model, interface, range, and configuration are **TBD**. |
| Proportional valves | Hot and cold valve on each outlet | A20-485 motorised valve, Version C Modbus map, RS-485 | [Device notes](a20/README.md) with the register map and bench quirks, and the [valve datasheet](a20/A20-485%20Valve.pdf). The bench valve is unit 71 on the same RS-485 bus as the bench flowmeter. Installed count is **TBD**. |

## Intended communication topology

The field devices are expected to use Modbus RTU over RS-485, while Plestev's
network-facing Modbus client uses TCP. The Waveshare and USR-DR134 gateways
provide TCP-to-RTU bridges; they do not make the simulator's register maps,
addresses, or unit IDs valid for physical devices.

```mermaid
flowchart LR
    app["Plestev Modbus TCP client"]
    net["Ethernet / IP network"]
    gateway["Serial gateways: Waveshare RS232/485/422 TO POE ETH (B), PUSR USR-DR134<br/>Modbus TCP ↔ Modbus RTU"]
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
A20-485 valve and one K24 meter share a single RS-485 bus behind the Waveshare
gateway, and a 24 V DC supply separate from the gateway's. A second bus behind
the USR-DR134 carries units 50 and 70, whose device types are not confirmed.

## Bench gateway behaviour

A device on the bench bus ignores a request that arrives within about 150 ms
of the other device's reply. The bench gateway therefore runs in multi-host
mode with a 200 ms bus idle time, which makes it wait for a quiet bus before
every request. Alternating requests to the valve and the meter then work. The
measurements, the gateway modes tried and the rules for bench use are in the
[gateway notes](gateway/README.md#observed-behaviour).

## Current software boundary

The service is simulation-only. `plestev-sim` serves simulated device
registers over Modbus TCP on loopback, and the control loop does not connect to
a physical field device. There are two exceptions:

- The [bench subcommands](bench.md) connect to a Modbus TCP endpoint to inspect
  and move real devices.
- With a `[gateway]` section in the configuration, the service sets up the
  serial gateway in the background at startup, through its management
  interface (see the [Waveshare](gateway/README.md#at-service-start) and
  [USR-DR134](dr134/README.md#at-service-start) notes).

The K24 documentation describes RTU, while the simulator uses TCP transport and
models the register map only. See the [project overview](../README.md) for the
existing runtime and safety boundary.
