# plestev-devices

The [device crate](../../src/plestev-devices) defines the register maps and
encodings for the [K24 flowmeter](../k24/README.md) and
[A20-485 valve](../a20/README.md), the unit-ID plan, and the
serial gateways' management interfaces ([Waveshare](../gateway/README.md),
[USR-DR134](../dr134/README.md)). It has no I/O
and does not handle transport framing.

The [application](../plestev/README.md) uses its register definitions and
decoders. The [simulator](../plestev-sim/README.md) serves its device models
through the shared `Device` trait.
