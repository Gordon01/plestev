# plestev-sim

The [simulator crate](../../src/plestev-sim) builds on
[`plestev-devices`](../plestev-devices/README.md) to model a shared supply,
K24 flowmeters, and A20-485 valves for multiple outlets. It serves the
[simulated bus](../../README.md#simulated-bus) over loopback Modbus TCP
and also provides loopback stand-ins for the
[Waveshare gateway](../gateway/README.md)'s management port and the
[USR-DR134](../dr134/README.md)'s web interface.
