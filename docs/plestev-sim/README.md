# plestev-sim

The [simulator crate](../../src/plestev-sim) builds on
[`plestev-devices`](../plestev-devices/README.md) to model a shared supply,
K24 flowmeters, and A20-485 valves for multiple outlets. It serves the
[simulated bus](../../README.md#simulated-bus) over loopback Modbus TCP
and also provides a loopback [gateway](../gateway/README.md) management
simulator.
