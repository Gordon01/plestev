# plestev

The [application crate](../../src/plestev) runs the outlet controller against
a local simulator. See [Run locally](../../README.md#run-locally) for setup.

The `probe`, `read`, `write`, `valve`, `calibrate`, and `gateway` subcommands
are separate from the control loop and can operate on real devices. See the
[bench guide](../bench.md) before using them on hardware.
