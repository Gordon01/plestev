# plestev-sim

The simulator builds on
[`plestev-devices`](../plestev-devices/README.md) and serves a configured
installation over loopback Modbus TCP. Each configured gateway gets its own
endpoint; only devices configured behind that gateway answer, at their
configured unit IDs. Branches join the configured A20-485 valves and K24
flowmeters, and mixing outlets update their configured SBWR temperature
probe.

One shared plant models valve curves, flowmeter lag, mixed-water temperature,
nominal supply pressure and shared capacity. The service and bench commands
build this installation from the same real-system configuration. This crate
also provides loopback stand-ins for the Waveshare gateway's management port
and the USR-DR134 web interface.
