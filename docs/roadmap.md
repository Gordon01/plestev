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
- **Waveshare settings read-back.** A real 200-to-210-to-200 ms bus-idle
  change was independently checked with `show`; both valves answered before,
  during and after. Keep network settings manually managed in Vircom.

## Gateway

- **USR-DR134 bus.** The [bench measurements](dr134/README.md#observed-behaviour)
  verified multi-host mode at 200 ms with the current meters and temperature
  probe on the DR134 bus, including a two-client read test with one timeout.
  The dry-bench results do not replace wet flow checks: re-plumb valve 70
  into the hot branch before running `calibrate`'s preflight.
- **Meter 50 repair.** Gasket debris [jammed meter 50's gears](k24/README.md#bench-behaviour)
  and it read 0 while water flowed. It has been cleared and counts again.
  Once the bench is wet, check it against a bucket at about 30 % before
  calibrating valve 70. Its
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
- **Bus timing.** The current DR134 wiring in simple mode lost reads when one
  client switched directly from probe 30 to meter 50/51; 200 ms client spacing
  avoided those misses for one client. In simple mode, two independent clients
  received a reply from the wrong unit, even with client-side spacing. Gateway
  multi-host at 200 ms had substantially fewer misses in these samples. This
  does not explain the old valve-and-meter results or Modbus Poll's losses.
  The electrical cause still needs an oscilloscope or bus sniffer and an
  RS-485 termination check; Waveshare's FAQ recommends removing 120 Ω
  resistors on short buses.
- **Client-side quiet time.** The dry-bench comparison does not justify a
  production delay: keep the DR134 in multi-host mode, which queues
  independent clients safely. Client-side 200 ms spacing helped one client
  only in simple mode and did not coordinate two clients. Compare other
  gateways without bus-idle enforcement only if a real use case needs it;
  do not apply a global inter-unit delay.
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
