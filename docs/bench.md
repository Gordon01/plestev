# Hardware bench

Bench commands are separate from the service. They use configured devices
and gateways by default; `--simulate` starts loopback stand-ins for the
complete configured installation. The raw commands `probe`, `read` and
`write` select a gateway with `--gateway ID`:

```sh
plestev --config ./config.toml probe --gateway waveshare --valve 70 --valve 71
plestev --config ./config.toml write --gateway waveshare --unit 71 --address 0x10 --multiple 0
plestev --config ./config.toml probe --gateway dr134 --flowmeter 50 --flowmeter 51 --temperature 30
plestev --config ./config.toml read --gateway dr134 --unit 51 --address 0x17 --count 3
plestev --config ./config.toml probe --gateway dr134 --simulate --temperature 30
plestev --config ./config.toml valve move --simulate --branch shower-cold --to 25
```

`valve move` takes its devices from the
[configuration](../config.toml), which is `/etc/plestev/config.toml` unless
`--config` selects another file. `--branch` picks a branch's valve, and
samples its meter through the meter's own gateway. `--valve` picks a valve
alone. Add `--simulate` to use the configured loopback installation instead
of touching hardware.

The `gateway waveshare` and `gateway dr134` subcommands show and set up the
serial gateways; see the [Waveshare](gateway/README.md#configuration) and
[USR-DR134](dr134/README.md#configuration) notes.

`valve move` writes the target, then samples until the feedback settles. It
leaves the valve at that target. If the valve's controller restarts and
forgets the target (see the [A20 notes](a20/README.md#restarts)), it
re-sends the target as often as the valve loses it and starts settling
again; its last line says how many re-sends it took. `--timeout` counts from
the last send. A valve read that goes unanswered is skipped and read again;
a third in a row stops the move. The displayed time counts from sending the
target to the valve reading; flow is read straight after it, from the
branch's meter. `write` uses function 06 for a single value unless
`--multiple` is given, and the A20-485 needs `--multiple`.

When a valve and a meter shared the Waveshare's bus, the gateway served
alternating requests to them once it enforced a quiet time on the bus
(multi-host mode, 200 ms bus idle time). Each request then took 150–450 ms,
so keep the default 1 s `--io-timeout-ms`. The valves alone still need that
quiet time around writes, and a valve request takes about 225 ms. Plestev
bench commands also wait at least 200 ms before the next request on the same
bus after a function 16 write. Keep the gateway's quiet time for other clients.
The read-only test below checks every configured branch's valve and meter.
If replies stop, the gateway's byte counters in `plestev gateway waveshare show` tell a
silent device from a lost request. See the
[rules for bench use](gateway/README.md#rules-for-bench-use).

### Read-only hardware test

From the repository root, point this opt-in test at the bench configuration:

```sh
PLESTEV_HIL_CONFIG="$PWD/config.toml" nix develop -c cargo test -p plestev --lib \
    bench::tests::hardware_branch_reads -- --ignored --exact --nocapture
```

It reads each configured branch's valve status and K24 registers through
their configured gateways and checks that both register addresses match the
configured unit IDs. Ordinary test runs skip it, even if the environment
variable is set. It works dry: there are no register writes, and a pass
does not verify physical pairing, meter accuracy, or closure.

## Valve calibration

`calibrate` measures indicated flow versus **actual feedback** on one branch.
It does not check the meter's absolute accuracy or configure the service.
Try the simulated cold branch first:

```sh
plestev --config ./config.toml calibrate --simulate --branch shower-cold
```

The simulator sweeps the configured valve and meter through their configured
gateway stand-ins. It uses the configured valve curve (or a linear model when
no curve is recorded); simulated flow is not an estimate of real flow.

### Adaptive shut-position rehearsal

```sh
plestev --config ./config.toml calibrate --simulate --learn-shut --branch shower-hot
plestev --config ./config.toml calibrate --simulate --learn-shut --branch shower-cold
```

This simulation-only experiment starts by proving volume growth, then closes
in three-percentage-point steps. It looks for a settled seven-second hold
with unchanged measured and total volume and a zero indicated flow throughout.
It holds again three percentage points below the lesser of the no-growth
target and its measured position, reopens to confirm the meter still counts,
then returns to verified zero. Each run learns from its own readings and
saves only a `sim-shut-*.csv` trace. It does not change service behavior.

The retained wet sweeps found volume growth near 17% hot and 14% cold, but
none on the next closing holds near 14% hot and 11% cold. Use those holds to
plan measurements, not as parking settings. For a supervised repeat, collect
and measure drain water independently, one isolated branch at a time, with
the other valve at zero and an operator at the upstream shutoff. Compare
settled holds reached from above, including a known-flow hold before and after
each candidate. Record the collection interval, measured volume and the
collection method's detection limit; return to verified zero after each
trial. A stationary K24 is not an independent leak check.

On 26 December 2026, a supervised cold-only trial held valve 71 at a 5%
target after approaching from 20%. During the 45 s catch, feedback was
4.59–5.00%, meter 51 reported 0.00 L/min on all 82 samples, and its measured
and total volume were unchanged. The operator reported an empty container;
its detection limit was not recorded. The meter counted 59 mL on the
opening check before the hold and 43 mL on the reopening check afterwards.
The final readback confirmed both targets at zero.

The first attempt lost the 20% target and returned to zero before the
hold. In the successful retry, every move (20%, 5%, 20%, zero) lost its
target once and had to be resent. There were no target losses during the
settled hold. This supports 5% as a cold-branch test candidate under these
conditions, not an operating setting. Repeat the catch with a recorded
detection limit, and verify the hot branch separately.

Replaying three normal Stops from live service traces gave hot/cold
`closing_edge_candidate` pairs of 13.8% / 9.2%, 9.2% / 0%, and 6.3% / 2.9%
after the margin. Each had at least five seconds of flat counters while
closing to zero or once closed. These moving observations do not verify
stopped flow at the candidate positions. The service now persists them and
parks valves that opt in; see the [README](../README.md#run-on-mac-with-home-assistant-on-wsl)
for the rules. Only valve 71 opts in. Hot needs its own container catch first.

### Before a live run

The [bench valve](a20/README.md#bench-behaviour) has no working communication-loss
fallback. Stay at an independent upstream shutoff, with cold water routed to
a safe visible drain. Verify the valve and meter are on the same branch,
that Modbus readings have tracked visible flow and returned to zero, and
that no other client is driving the valve. Zero alone is not proof. Check
both units with `probe` and the read-only branch test first.

On 23 December 2026, three live runs stopped when the valve's controller
restarted and lost its target. Each ended with the valve closed again and no
flow, and none published a TOML. The pilot and the second run stopped at
their first 5 % step. The third finished the opening half, 0 to 100 %, and
stopped at its first closing step. `calibrate` now re-sends a lost target
as often as the valve loses it and reads again after an unanswered read. A
dry rehearsal with the water shut then re-sent three lost targets, two of
them in its emergency close, stopped at the 20 % proof point for lack of
flow and verified the close. The three live runs also compared their flow
limits with readings 60 times too low;
see the [K24 notes](k24/README.md#registers-used-by-plestev). See the A20
notes for the [restarts](a20/README.md#restarts) and the
measured [flow](a20/README.md#flow). The bench branch passes about 12.5 L/min
fully open, so a full sweep there needs a `--max-flow-lpm` above that, such
as 15.

The fourth wet run (`wet-cold-4.csv`, kept locally) used the corrected
meter scale and recovered one lost target at 5 % opening. It timed out
at 20 % on the way down. Flow held at 4.05–4.10 L/min, but the 18
five-reading windows marked `settled` had feedback spreads of 17–25
counts, all above the 16-count limit. Here `settled` marks position
tolerance, not a window that passed all sampling checks.

The emergency zero write to valve 71 (transaction 0) got a holding-register
read reply from meter 51 (transaction 1107, values `[0, 410, 1]`) instead.
Neither the origin of the mismatched reply nor delivery of the close
command was verified. The last CSV row still showed 4.10 L/min before the
close attempt. Keep the upstream supply isolated until closure is
confirmed. The settling and mismatched-reply cases have offline regression
tests.

The fifth wet run stopped at its 20 % proof point. Feedback held still and
the meter's measured value rose a steady 0.27 L every 5 s, about 3.2 L/min,
but the instantaneous flow, which the windows then averaged, crept from 2.17
to 3.30 L/min over 19 s and never steadied before the step deadline (see the
[K24 notes](k24/README.md#bench-behaviour)). The emergency close lost its
target once and was verified after one re-send.

The sixth wet run was the first to complete: 0 to 100 % and back in 332 s
of its 900 s budget, with 43 L to the drain, 47 accepted points, no skipped
step or unanswered read, and a verified close. The controller restarted at
both double reversals, the first opening and the turn, and one re-send
recovered each. Its windows still averaged the instantaneous flow, which
read low while the flow rose and high while it fell, and was 0.43 L behind
the measured value by the turn. With the closing pass's 8 % steps across the
shoulder, that put `max_hysteresis_lpm` at 0.98 L/min, at 43 %. Calibration
now times the measured value and refines the closing pass wherever the
opening flow changed, so the run's TOML was not kept. The branch it measured
is in the [A20 notes](a20/README.md#flow).

The seventh run, on 24 December 2026, stopped in preflight without a write:
the valve's target was unset and its feedback read 70.5 %. The eighth, with
the volume windows and the finer closing pass, completed in 483 s with 70 L
to the drain, 51 accepted points, no skipped step or unanswered read, and a
verified close, and wrote
[the archived calibration](https://github.com/Gordon01/plestev/blob/9a3c0f481e23906f171cffaf9523cf682863cf1e/docs/a20/calibrations/valve-71.toml).
The controller again restarted at both double reversals and nowhere else. Its largest
hysteresis, 0.79 L/min, now sits in the steep range at 23 %, where the
valve's 1 % direction shift meets a slope of 0.7 L/min per 1 %. On the
plateau, though, its points scatter by about ±0.3 L/min, from timing the
measured value with reply times (see the
[K24 notes](k24/README.md#bench-behaviour)). No three points agreed within
2 % of the turn's, so no plateau was found: `plateau_limited` is false and
100 % demand commands a full open, where the sixth run's table stopped at
66 %.

The ninth run, that afternoon, took each point's flow from the meter's mean
reading where it held still and the measured value confirmed it, and from
the measured value elsewhere; 25 of its 51 points used the reading. It
completed in 443 s with 62 L to the drain, no skipped step or unanswered
read, and a verified close, and wrote
[`valve-71.toml`](a20/calibrations/valve-71.toml). An attempt just before
it was interrupted at its first step and closed cleanly. Plateau points
away from 58–65 % scattered with a standard deviation of 0.03 L/min, against
0.11 L/min for the measured value alone, and both passes found a plateau:
`plateau_limited` is true, full scale is 12.26 L/min and 100 % demand
commands 6797 counts, about 68 %. Its largest hysteresis, 0.66 L/min, again
sits at 23 %.

Valve 70 on the hot branch was calibrated on 25 December 2026. The first
run went with the upstream shutoff only partly open: its flow levelled at
about 4.65 L/min, jumped to 12.9 L/min when the shutoff was opened during
the closing pass, and the run was interrupted at 87 % and closed cleanly.
The second completed in 379 s with 55 L to the drain, 50 accepted points,
no skipped step or remeasure, one unanswered meter read and a verified
close, and wrote [`valve-70.toml`](a20/calibrations/valve-70.toml). The
controller restarted only at the two double reversals, the first opening
and the turn, which took two and three re-sends. Both passes found a
plateau: full scale is 13.66 L/min, and 100 % demand commands 6612
counts, about 66 %. Its largest hysteresis, 1.17 L/min, comes from the
valve's [2 % direction shift](a20/README.md#valve-70). Meter 50's total
and measured value agreed over the run, but they share a counter, so this
does not check its accuracy.

Calibration requires a `--branch` from the installation
[configuration](../config.toml). The branch's valve and meter are reached
through their own gateways. Use exactly one of `--live` and `--simulate`;
`--live` confirms the safety conditions below and applies the branch's limits:

```sh
plestev --config ./config.toml calibrate --live --branch shower-cold
```

The usual `/etc/plestev/config.toml` is used unless `--config` selects
another file. Supply any limits the branch lacks explicitly. Flags may
tighten configured limits but cannot raise them.

- `--max-percent` caps the requested opening. `--flow-by` is the opening
  at which the meter must show at least 0.1 L/min. It defaults to 20 % or
  the opening cap, whichever is lower. Both values are positive multiples
  of 5, and `--flow-by` cannot exceed the cap. Accepted opening readings
  beyond that point must also show at least 0.1 L/min.
- `--max-flow-lpm` (above 0.1, at most 50) trips when either the
  instantaneous flow or a window's measured flow reaches it.
  `--max-seconds` bounds the entire run, including preflight but not
  emergency closure, which has its own 60 s limit. These are abort
  conditions, not physical limits. Water can continue flowing while a
  reading is in transit or the valve closes.

The command starts without writing. It checks addresses, valve status,
zero or unset target, feedback within 1.5 % of closed, zero indicated flow,
litre units, a ticking K24 clock and an unchanged total. For example, the
bench's observed 4.59–4.67 % feedback fails this check even at zero flow.
Failed preflight sends **no** target, not even zero.

Once a target write is attempted, an error or Ctrl+C triggers a separate
close attempt even if the write was not acknowledged. It re-sends a lost
target like any step, and gives up after 60 s. Both normal
and emergency closure require healthy near-zero feedback, sustained zero
flow and a stationary total. **If closure is unverified, communication
fails or water continues to run, isolate the supply manually.** A process
kill or power loss can prevent any close attempt. Check the drain yourself.

### Measurements and files

The terminal explains preflight, opening, closing, and closure verification as
they happen. During the sweep, it reports each settled measurement, for example:

```text
  Opening | target  15% | measured  15.04% | 0.76 L/min
```

A skipped point is shown because it reduces coverage. Recovered retries stay
in the CSV rather than interrupting the transcript. Set
`RUST_LOG=plestev=info` to also see diagnostic logs, including retry
details and unrounded settled readings. On an abort after motion was
attempted, watch for the closure outcome; do not assume flow has stopped.

The sweep uses fewer stops and shorter dwells in the no-flow and sustained
plateau regions, and measures more densely where flow is changing. On the
way back it takes 3 % steps wherever the opening pass saw the flow change
across a step, looking 2 % beyond each end for the valve's direction shift.
This changes targets and dwells, not the valve's drive speed.

Each step has a 20 s deadline, counted from the last time its target was
sent. Feedback must stay within 1.5 percentage points of target for 0.5 s,
because valve 70 can stop up to 1.2 % short of an opening target (see the
[A20 notes](a20/README.md#valve-70)).
A window's volume flow is the rise of the meter's measured value across
settled readings, divided by the time between the meter's replies. A point
takes the window's mean instantaneous flow when that reading moved less than
0.05 L/min between the window's halves and lies within the volume flow's
resolution, because it scatters less than reply times, and the volume flow
otherwise, because the instantaneous flow can lag by seconds (see the
[K24 notes](k24/README.md#bench-behaviour)). Windows last 4 s for flat or
stopped flow, 5 s in changing regions and 7 s on steep transitions, and a
4 s window that finds a new flow grows to 7 s. A window counts when its
feedback spread is at most 40 raw counts, the K24 clock ticked, and the
flows over its two halves agree within 5 % of the lower or 0.02 L/min,
whichever is larger, plus, for each half, one 3.1 mL pulse and 0.1 s of
jitter at each of its two replies, which is also the volume flow's resolution. At 0 % the measured value must not rise and the
instantaneous flow must read 0. An unstable window can be skipped if the
valve position and meter are trustworthy, but not at preflight, the
opening proof point, the turn or closure. A falling total or measured value,
unconfirmed valve position, over-limit flow, Ctrl+C or run deadline still
stops the sweep.

Calibration is best-effort against meter faults, because bench meter 50 has
both stopped counting under flow and left a read unanswered (see the
[K24 notes](k24/README.md#bench-behaviour)). From the flow-by opening on, an
opening point is an outlier when it reads under half the previous point's
flow or no flow at all. The valve then holds its target and the point is
measured again, up to 5 times, each recorded as a `remeasure` event. If it
is still an outlier, the sweep stops with a flow drop. The flow-by proof
point with no earlier flow still stops at once as `NoFlow`, since a wrong
branch or a closed supply looks the same.

A stuck meter reads 0 just like stopped water. Emergency closure uses the
shared check: send zero even if the sweep or CSV writer failed, then confirm
the valve target and feedback and watch for stationary volume with an
advancing meter clock. A verified stop also requires prior measured-volume
growth during motion. A flow drop, stale clock, falling count, or terminal
meter read failure invalidates that evidence. If the valve is confirmed
closed but the meter cannot prove stopped flow, the trace records
`closure_flow_unverified`. Check the drain yourself.

A reading with the target unset means the controller restarted. Its CSV
phase is `restart`, it never counts as settled, and the target is re-sent
each time, the closing steps included. Once a target has been sent, a valve
read that goes unanswered has phase `unanswered`, a meter read phase
`meter_unanswered`. Either breaks the settled readings, and a third in a row
from the same device stops the run. In preflight, one stops it.
If a zero write acknowledgement is lost or mismatched, calibration
retries on a fresh connection, then verifies against valve and meter
readings. A write acknowledgement by itself does not verify closure.

- The CSV records each pair of readings, flushed per row, including transit
  readings and the normal close. It identifies the simulation flag, units,
  direction, phase, requested percent, raw valve target, signed feedback,
  status, instantaneous L/min, total litres, measured litres
  (`measured_liters`) and meter timestamp. `valve_s` and `flow_s`
  are separate elapsed reply times. An unanswered valve read leaves
  `valve_s`, `target`, `feedback` and `error` empty. If a meter read fails,
  the valve reply can still be recorded. The `event` and `detail` fields
  also record settings, planned windows, writes, retries, skips, abort and
  closure outcomes, and fit or publication errors. An accepted point
  records its window length, sample count, feedback span, half flows and
  mean flow. On abort
  the trace remains; emergency closure does not depend on recording.
- The TOML is published only after verified closure and sufficient measured
  coverage. It retains directional `opening` and
  `closing` points, their requested targets, mean feedback, mean flow,
  nondecreasing fits and 0.1 L/min onset brackets. Maximum hysteresis
  compares the linearly interpolated fits over their shared measured range.
  `linear_flow.target_counts_by_percent` holds 101 commands indexed by
  whole-percent flow demand. The inverse uses the equal average of the two
  fitted flows at each feedback position and converts the resulting
  position to the nearest raw target count on the A20 scale. Index zero
  commands closure; 100 uses the first sustained plateau supported in both
  directions, or the configured cap if no plateau is established.
  `linear_flow.full_scale_lpm` is the fitted flow at that endpoint. The table
  is a static compromise, not a guarantee of linearity in either direction
  or under changed supply conditions. When explicitly selected for simulation,
  Plestev uses the directional fits and current valve travel direction. The
  physical inventory does not make the control loop use that branch. If
  coverage is inadequate, retain the CSV but do not publish TOML.

`calibrate` creates `docs/a20/calibrations` under the working directory,
writes a new CSV for each run, and saves the live calibration as
`valve-<id>.toml`. Run from the repository root to keep live calibrations
with the bench docs. Simulation uses `sim-valve-<id>.toml` and separate
traces in the same directory. Git ignores CSVs and simulated calibrations.
If a TOML already exists, pass `--replace` to replace it atomically on
success. A run that fails before publication leaves the old TOML in place.
Use separate working directories for benches that reuse valve IDs on
different Modbus endpoints: the live filename is keyed by valve ID alone.

For a branch without configured limits, pass the opening cap, flow trip and
runtime cutoff yourself:

```sh
plestev --config ./config.toml calibrate --live --branch shower-cold \
  --max-percent 100 --max-flow-lpm 15 --max-seconds 900
```

With the volume windows and the finer closing pass, the eighth run took
483 s and the ninth 443 s, against the sixth's 332 s.

## Mixing experiments

`mix` runs a scripted plan on both valves of a configured mixing outlet and
records valve feedback, both K24 meters, and the mixed-water probe on one
timeline. Rehearse regulation in simulation:

```sh
plestev --config ./config.toml mix --outlet shower \
    --plan docs/mixing/plans/regulation.toml --simulate
```

Live mixing stays disabled pending the hot-water safety review. See
[the mixing protocol](mixing/README.md) for plan formats and trace details.

The plans are [`streams.toml`](mixing/plans/streams.toml) for the supply
temperatures at the probe and the transport and probe response, then
[`grid.toml`](mixing/plans/grid.toml),
[`dynamics.toml`](mixing/plans/dynamics.toml) and
[`fronts.toml`](mixing/plans/fronts.toml). Traces go to
`docs/mixing/runs/` and are kept local. The simulator's mixing and probe
response follow the [measured results](mixing/README.md#results); refit them
only from analysed bench data.
