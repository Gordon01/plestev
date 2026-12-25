# Roadmap

Open work, in the order it is expected to happen. Each item states why it
matters and what it is waiting for.

## Bench and calibration

- **Wet calibration.** Check whether the [valve 71 flow bump](a20/README.md#valve-71-flow-bump)
  repeats with longer holds near 58–63 % in both directions, against a
  reference hold above 70 %. Valve 70 scattered in the same range while
  closing. Compare both meter estimates with independently timed collected
  volume before treating the bump as a valve characteristic.
- **Valve restarts.** Both valves' controllers
  [restart](a20/README.md#restarts) at most double reversals while plumbed,
  and neither did off the plumbing. With water flowing, they also restarted
  at a third of moves that did not reverse. Isolating the meters behind the
  [isolated hub](e810/README.md) did not help. Find the path through the
  pipework, for example by isolating a valve's body from the pipes or
  measuring between the pipes and the valves' supply ground.
- **Wet hardware-in-the-loop test.** Add a separate, explicitly armed
  30 % move and verified closure test once the bench is wet and meter 50
  passes its bucket check. Keep motion out of the
  [read-only hardware test](bench.md#read-only-hardware-test).

## Hardware and control

- **Graceful degradation.** Complete the supply side by identifying the
  separate upstream hot and cold meters; their readings are supply totals,
  not branch proof when other consumers may be drawing water. Branch-meter
  failures already fault only the affected outlet, with explicit recovery;
  the [meterless mixing experiment](mixing/README.md#meterless-mixing-experiment)
  shows why the probe trip cannot replace cold-flow proof. Keep the future
  instant water heater out of control until its plumbing and protections are
  defined. Valve feedback and target status are now sampled and exposed in
  Home Assistant, and the service re-sends targets after a detected restart.
- **Inlet sensor inventory.** Identify the hot and cold inlet pressure and
  temperature probes. Confirm their models, interfaces and measurement scales
  before replacing the `[supply]` values in the
  [installation config](../config.toml) with sensor references. Those values
  were [measured at the mixed-water probe](mixing/README.md#results), but the
  hot supply varied between 50.5 and 53.3 °C from run to run and crept up
  during a hold, which a fixed value cannot follow.
- **Bus timing.** Use an oscilloscope or bus sniffer to find why the
  [DR134 in simple mode](dr134/README.md#dry-bench-multi-unit-timing)
  lost replies when switching from probe 30 to meter 50 or 51 (multi-host
  mode needs a [poll interval of at least 25 ms](dr134/README.md#poll-interval)
  there), and why
  [Modbus Poll lost more meter replies](gateway/README.md#quiet-time-between-units)
  in the earlier valve-and-meter setup.
  Check RS-485 termination; Waveshare's FAQ recommends removing 120 Ω
  resistors on short buses.
- **Hardware control.** The service remains simulation-only and requires the
  explicit `--simulate` flag. Physical
  operation needs accurate register maps, independent hardware protections
  and a separate safety review. Cold-flow proof now waits for fresh K24
  measured-volume growth, requires two pulse increments, and monitors for
  stopped or falling volume during regulation. The mixing simulations run
  again and allow for measured meter settling, but these checks are not
  validated safety thresholds for physical operation. The valve ignores
  corrections of about 1.1 % or less and restarts at many reversals; the
  service does not yet use the mix command's shared closure check, which
  refuses to verify stopped flow without observed meter progress. Its
  control thresholds have not been validated on live hardware. Keep physical
  control blocked pending the hardware-specific safety design.
