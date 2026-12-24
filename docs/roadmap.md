# Roadmap

Open work, in the order it is expected to happen. Each item states why it
matters and what it is waiting for.

## Completed

- **Single-installation configuration.** [config.toml](../config.toml) now
  records gateways, known devices, physical branches and simulation profiles.
  Mixing and clean-water outlets have distinct schemas. Gateway management is
  independently opt-in; the physical branches remain inventory-only until a
  real mixed-water probe is identified.
- **Calibration model loading.** The service validates explicitly selected
  calibration files and their valve/meter provenance, resolves relative paths
  from the configuration file and uses directional fits in simulation.

## Gateway

- **Waveshare configuration.** Verify the next real settings change with
  `plestev gateway waveshare show`; the read-back path has only been exercised
  in simulation and as `--dry-run` on the bench. Decide whether to manage
  network settings.
- **USR-DR134 bus.** The [bench measurements](dr134/README.md#observed-behaviour)
  verified multi-host mode with a 200 ms poll interval for valve 70 and meter
  50\. Valve 70 is plumbed into the hot branch and closed, ready for
  `calibrate`'s preflight. Check its flow against meter 50, then calibrate it.
- **Meter 50 failure.** Meter 50 [no longer senses flow](k24/README.md#bench-behaviour):
  gasket debris jammed its gears. Clean it and fit a new gasket, or replace
  it, then check it against a bucket before calibrating valve 70. Its
  occasional unanswered reads, also seen once
  on meter 51, point separately at the DR134 side of the bus. Calibration
  measures outliers again and tolerates two unanswered meter reads in a row.
  If the meter stays unreliable, the emergency close reports the flow as
  unverified.

## Bench and calibration

- **Wet calibration.** The [bench command](bench.md#valve-calibration) saves
  traces and directional fits. The ninth run found the plateau at 12.26 L/min
  from about 68 %, with 0.66 L/min maximum hysteresis, but both passes read
  about 0.35 L/min above the plateau near 60 %. Investigate that difference
  before using another calibration as a physical-control model.
- **Valve restarts.** Both valves' controllers
  [restart](a20/README.md#restarts) at most double reversals while plumbed,
  and neither did off the plumbing. Isolating the meters behind the
  [isolated hub](e810/README.md) did not help. Find the path through the
  pipework, for example by isolating a valve's body from the pipes or
  measuring between the pipes and the valves' supply ground.
- **Hardware-in-the-loop tests.** When
  `PLESTEV_HIL_ENDPOINT`, `PLESTEV_HIL_VALVE` and `PLESTEV_HIL_FLOWMETER` are
  set, test a read, a move to 30 % and verified closure. Skip these tests when
  the variables are unset.

## Hardware and control

- **Sensor inventory.** Identify the pressure transmitters, inlet temperature
  probes and a mixed-water probe before any physical mixing outlet can be
  configured. One [SBWR](sbwr/README.md) temperature probe is modelled,
  decoded by `probe` and in the inventory, with no role assigned yet. Known
  device geometry and branch assignments are recorded in
  [config.toml](../config.toml); no physical mixed-water probe has been
  identified.
- **Bus timing.** Find out why a device ignores requests that follow the other
  device's reply too closely, and why Modbus Poll lost more meter replies than
  valve replies. Use an oscilloscope or bus sniffer and check RS-485
  termination; Waveshare's FAQ recommends removing the 120 Ω resistors on
  short buses.
- **Client-side quiet time.** Determine whether the Modbus client should delay
  requests between unit IDs instead of relying only on gateway conflict
  detection. Compare reliability and latency against the gateway's 200 ms
  bus-idle setting, including concurrent clients and gateways without
  bus-idle enforcement.
- **Hardware control.** The service remains simulation-only. Physical
  operation needs accurate register maps, independent hardware protections
  and a separate safety review. Its 400 ms Modbus timeout suits the simulator
  only; through the bench gateway a request can take 450 ms, or about 700 ms
  with another client polling. Cold-flow proof now waits for fresh K24
  measured-volume growth, requires two pulse increments, and monitors for
  stopped or falling volume during regulation. The mixing simulations run
  again and allow for measured meter settling, but these checks are not
  validated safety thresholds for physical operation. The valve ignores
  corrections of about 1.1 % or less and restarts at many reversals; the
  control loop does not read targets back or detect a restart. Keep physical
  control blocked pending the hardware-specific safety design.
