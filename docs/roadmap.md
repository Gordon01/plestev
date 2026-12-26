# Roadmap

Open work, in the order it is expected to happen. Each item states why it
matters and what it is waiting for.

The calibration bench was dismantled after 26 December 2026. Until there is
new hardware, the simulator is the only plant, and the traces it can be fitted
to are the local CSVs listed in the [trace review](mixing/README.md#trace-review).

## Simulator from recorded traces

- **Keep the traces.** Every bench and live CSV is git-ignored and exists
  only in one working tree: `docs/mixing/runs/`, `docs/a20/calibrations/`
  and `target/shower-live-20261225-230249.csv`. Archive them somewhere
  durable, such as a release asset or a separate data repository, before
  fitting anything to them.
- **Trace replay test.** Replay each recorded run's targets, or the live
  traces' commands, through the simulator and compare branch flows from
  measured volume and probe temperature with the recording. Report RMS
  errors per run, so that each change below can show its effect. The four
  mixing runs already fit within 0.3–1.1 °C RMS, given each run's supply
  temperatures.
- **Supply strength.** The bench's flow at the same opening varied from day
  to day by about 15 % at the top of the curve, and drifted 0.3 L/min within
  a minute. The simulator's pressure scale cannot raise flow above the
  calibration, and nothing varies it. Add a per-run supply strength, and a
  slow drift, fitted to the 24–26 December runs. The traces lack strong-supply
  data at low openings, so whether the scale applies across the curve or
  only to the plateau has to be assumed.
- **Supply temperatures.** The hot supply reached its plateau within about
  0.5 L of draw, then crept about 2 °C over the next 8 L; its plateau and
  the cold supply varied by about 2 °C from run to run. Model a hot supply
  that warms with use and cools at rest, and per-run supply temperatures,
  fitted to the `streams`, `fronts` and `grid` traces. This likely
  contributes to the live trial's overshoot.
- **Shared capacity.** No coupling between branches was measured up to
  13.6 L/min combined, so independent branches are right. The simulator's
  16 L/min shared cap has no measurement behind it. Remove it, or keep it
  documented as an assumption.
- **Restarts under flow.** The simulator restarts a controller only at
  double reversals, on request. With water flowing, the bench restarted at
  18 of 31 reversing moves and 9 of 27 continuing moves, and valve 71 often
  lost its target again on the re-send. Add a seeded, probabilistic restart
  model with these rates so regulation and Stop see realistic re-sends.
- **Imperfect bus.** Add seeded reply latency and lost replies to the
  simulated gateways, fitted to the traces: 0.69–1.41 s median sample
  intervals by topology, tails up to 4 s, and 11–18 failed reads per live
  run.
- **Valve feedback and meter lag.** Copy the valve's landing error (−120 to
  +72 counts), end offsets and mid-move feedback jumps of up to 270 counts,
  and the K24's slower lag above 43 % and its catch-up steps
  ([K24 notes](k24/README.md)).
- **Regulation.** Once replay errors are small, tune the controller against
  the fitted simulator to meet the
  [changing-supply acceptance targets](mixing/README.md#changing-supply-rehearsal-at-bench-cadence),
  including the temperature limit during directional changes. The
  [live bench trial](mixing/README.md#live-bench-trial) overshot a 42 °C
  target to 45.3 °C, as the simulation predicted. The valve ignores
  corrections of about 1.1 % or less and restarts at many reversals.
- **Shutdown evidence.** Normal stop waits for valve readback and
  meter-reported stopped flow; carry reliable measured-volume evidence into
  stop and fault telemetry.

## Waiting for hardware

Everything below needs a wet bench or the installation.

- **Wet calibration.** The [valve 71 flow bump](a20/README.md#valve-71-flow-bump)
  did not repeat on 60 s opening holds at 58–63 % or a 71 % reference. The
  60 % and 58 % closing holds were never run. Hold valve 70, which scattered
  in the same range while closing, alone on hot water. A hot-only run exceeds the
  outlet's 50 °C probe trip, so it needs a run-specific config with a higher
  trip; the operator accepted this for the bench.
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
- **Paired-stop validation.** The simulator predicts a 2.2 mL hot-only transient
  when both valves are commanded closed together, below one K24 volume pulse.
  Measure the branch flow and valve readback on the bench at the fastest
  reliable cadence; add a closing guard only if a hot-only tail is confirmed.
- **Learned no-flow parking.** The service persists Stop candidates and
  parks valves that opt in, lowering a position when a parked valve passes
  water. Only valve 71 opts in. Before trusting it live: diagnose and reset
  the latched unit 71 target-write timeout (every move in the cold trial
  needed a resend), supervise the first parked cold Stop, and run a hot
  container catch before enabling valve 70. An hour of flat parked counters
  makes a position trusted; a jammed meter remains the residual risk. The
  `installed` date for valve 71 is the repository's first date, not a
  recorded fitting date; correct it if known.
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
- **Shower installation.** Before anyone stands under the water, add
  independent anti-scald protection that works on cold-water loss, power loss
  and lost communications, and review the installation and failure policy.
  The bench's thermostatic valve protects the bench only.
