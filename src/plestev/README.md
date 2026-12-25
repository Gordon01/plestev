# plestev

The application crate runs mixing and clean-water outlet controllers against
loopback stand-ins generated from the same installation inventory used for
hardware bench commands. Run the service with `--simulate`; without it, the
service refuses to start while physical control remains disabled. See
[Run locally](../../README.md#run-locally) for setup.

The `probe`, `read`, `write`, `valve`, `calibrate`, and `gateway` subcommands
are separate from the control loop and can operate on real devices. See the
[bench guide](../../docs/bench.md) for gateway selection and simulation
options before using them on hardware.
