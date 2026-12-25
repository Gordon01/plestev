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
  30 % move and verified closure test on the wet bench. Meter 50 has passed its
  bucket check. Keep motion out of the
  [read-only hardware test](bench.md#read-only-hardware-test).

## Hardware and control

- **Paired-stop validation.** The simulator predicts a 2.2 mL hot-only transient
  when both valves are commanded closed together, below one K24 volume pulse.
  Measure the branch flow and valve readback on the bench at the fastest
  reliable cadence; add a closing guard only if a hot-only tail is confirmed.
- **Learned no-flow parking.** Normal Stops now emit trace-only candidates
  after the branch counters stay flat through verified zero closure. Replaying
  three live stops yielded 6.3–13.8% hot and 0–9.2% cold after the margin;
  these estimates are not proof of stopped flow at those openings. One
  [supervised cold trial](bench.md#adaptive-shut-position-rehearsal) at 5%
  had an empty 45 s catch, but every move needed a target resend. Compare
  more Stop observations, repeat the cold catch with a recorded detection
  limit, test the hot branch separately, and establish reliable target
  writes before persisting a position or enabling live parking.
- **Dashboard response.** Measure click-to-confirmed-state latency on a live
  run, separately from valve motion and probe response. The service now
  coalesces pending same-type setpoints per outlet and records MQTT receipt
  time, polls independently of the command loop, and prioritizes queued MQTT
  events without cancelling in-flight Modbus requests. Valve feedback is
  reconciled before the remaining sensor reads; stale feedback cannot confirm
  closure or trigger a resend. The probe is read every third sample, and demand
  slew follows elapsed time rather than the poll cadence. Historical traces
  cannot quantify the latency improvement or click-to-MQTT delay. Verify the
  new timings and latest-setpoint behavior live before closing this item. See the
  [live latency follow-up](mixing/README.md#shower-dashboard-latency-follow-up)
  and [setpoint trace analysis](mixing/README.md#setpoint-responsiveness-from-the-live-trace).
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
- **Regulation and shutdown.** Meet the
  [changing-supply acceptance targets](mixing/README.md#changing-supply-rehearsal-at-bench-cadence)
  at bench cadence, including the temperature limit during directional changes.
  The [live bench trial](mixing/README.md#live-bench-trial) overshot a 42 °C
  target to 45.3 °C, as the simulation predicted; fit the simulator's flow
  and probe model to its traces before tuning.
  The valve ignores corrections of about 1.1 % or less and restarts at many
  reversals. Normal stop waits for valve readback and meter-reported stopped
  flow; carry reliable measured-volume evidence into stop and fault telemetry.
- **Shower installation.** Before anyone stands under the water, add
  independent anti-scald protection that works on cold-water loss, power loss
  and lost communications, and review the installation and failure policy.
  The bench's thermostatic valve protects the bench only.
