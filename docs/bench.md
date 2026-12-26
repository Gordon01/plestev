# Hardware bench

Bench commands are operator tools, separate from the service. They reach
the devices in the [configuration](../config.toml) through their configured
gateways; `--config` selects the file, which defaults to
`/etc/plestev/config.toml`. `--simulate` runs the same command against
loopback stand-ins for the whole configured installation. Run from the
repository root so calibrations and traces land next to these docs.

## The bench today

| Branch | Valve | Meter | Notes |
| --- | --- | --- | --- |
| `shower-hot` | 70 | 50 | Calibrated ([`valve-70.toml`](a20/calibrations/valve-70.toml)); closes to zero on Stop. |
| `shower-cold` | 71 | 51 | Calibrated ([`valve-71.toml`](a20/calibrations/valve-71.toml)); parks at its learned no-flow position on Stop. |

The two A20 valves have the Waveshare bus to themselves at 9600 baud. Both
K24 meters and the SBWR mixed-water probe (unit 30) sit on the DR134 behind
the isolated hub. Hot comes from a tap that reaches about 60 °C, and the two
branches meet about 3 m downstream of the valves, just before the probe.
Both meters are proven on the bench, and the service regulates the shower
live from the [Home Assistant dashboard](shower-dashboard.md). See the
[hardware inventory](hardware.md) and the device notes for
[A20](a20/README.md), [K24](k24/README.md), [SBWR](sbwr/README.md) and the
[gateways](gateway/README.md).

## Before a live run

- **Water.** Keep the independent upstream shutoff in reach and route the
  outlet to a safe, visible drain. No one contacts the bench water; a
  thermostatic mixing valve set to 55 °C blends the outlet downstream of the
  probe.
- **One client per valve.** Stop the service before a bench command moves a
  valve. Its shutdown closes every valve to zero, including a parked one.
- **No communication-loss fallback.** The bench valves ignore their
  communication-loss registers (see the [A20 notes](a20/README.md#bench-behaviour)),
  so a killed process or lost power leaves a valve where it is. Stop bench
  commands with Ctrl+C, which closes the valves; never with `kill` or
  `timeout`, which also leaves a stale reply in the Waveshare for the next
  client (see the [gateway notes](gateway/README.md#rules-for-bench-use)).
- **Check first.** Confirm addresses and pairing with `probe` and the
  [read-only hardware test](#read-only-hardware-test).
- **Trust the drain last.** A jammed K24 reads 0 L/min while water still
  flows (see the [K24 notes](k24/README.md#bench-behaviour)). If a command
  reports closure or flow unverified, isolate the supply and check the
  drain yourself.

## Inspecting devices

`probe`, `read` and `write` take a gateway with `--gateway ID`:

```sh
plestev --config ./config.toml probe --gateway waveshare --valve 70 --valve 71
plestev --config ./config.toml probe --gateway dr134 --flowmeter 50 --flowmeter 51 --temperature 30
plestev --config ./config.toml read --gateway dr134 --unit 51 --address 0x17 --count 3
plestev --config ./config.toml write --gateway waveshare --unit 71 --address 0x10 --multiple 0
```

`write` uses function 06 for a single value unless `--multiple` is given;
the A20 answers only function 16, so it always needs `--multiple`. The
`gateway waveshare` and `gateway dr134` subcommands show and set up the
gateways; see the [Waveshare](gateway/README.md#configuration) and
[DR134](dr134/README.md#configuration) notes. If replies stop, the byte
counters in `plestev gateway waveshare show` tell a silent device from a
lost request.

Keep the default 1 s `--io-timeout-ms`. The Waveshare keeps a 200 ms bus
idle time because a valve ignores requests that follow the other valve's
write too closely, and bench commands also wait 200 ms after each function
16 write.

### Read-only hardware test

```sh
PLESTEV_HIL_CONFIG="$PWD/config.toml" nix develop -c cargo test -p plestev --lib \
    bench::tests::hardware_branch_reads -- --ignored --exact --nocapture
```

This opt-in test reads each configured branch's valve status and K24
registers through their gateways and checks that both answer at their
configured unit IDs. Ordinary test runs skip it. It writes nothing, and a
pass does not verify plumbing, meter accuracy or closure.

## Moving a valve

```sh
plestev --config ./config.toml valve move --branch shower-cold --to 25
```

`--branch` picks a branch's valve and samples its meter; `--valve` picks a
valve alone. The command writes the target, samples until the feedback
settles and leaves the valve there. If the controller restarts and forgets
the target (see [Restarts](a20/README.md#restarts)), it re-sends it and
settles again, and its last line counts the re-sends. `--timeout` counts
from the last send. One or two unanswered valve reads are retried; a third
in a row stops the move.

## Valve calibration

`calibrate` measures a branch's indicated flow against the valve's
**actual feedback** and writes the curve the service uses. Rehearse in
simulation, then run live with exactly one of the two modes:

```sh
plestev --config ./config.toml calibrate --simulate --branch shower-cold
plestev --config ./config.toml calibrate --live --branch shower-cold
```

Simulation sweeps the configured stand-ins using the recorded curve, or a
linear model without one; its flow is not an estimate of real flow.

### Limits

`--live` applies the branch's `calibration_limits` from the configuration.
Flags may tighten them but never raise them, and a branch without limits
needs all three flags:

- `--max-percent` caps the opening. `--flow-by` is the opening at which the
  meter must show at least 0.1 L/min, 20 % or the cap if lower. Both are
  positive multiples of 5.
- `--max-flow-lpm` (above 0.1, at most 50) trips when the instantaneous or
  a window's measured flow reaches it. The bench branches pass about
  12.3–13.7 L/min fully open in their calibrations, but valve 71 passed
  15 L/min at 63 % on a stronger supply, so they use 18.
- `--max-seconds` bounds the run, including preflight but not emergency
  closure, which has its own 60 s limit.

These are abort conditions, not physical limits: water keeps flowing while
a reading is in transit or the valve closes.

### Preflight and closure

The command writes nothing until preflight passes: matching addresses,
healthy valve status, a zero or unset target, feedback within 1.5 % of
closed, zero indicated flow, litre units, a ticking K24 clock and an
unchanged total. A valve parked by the service fails it, so stop the
service first. A failed preflight sends **no** target, not even zero.

Once a target write is attempted, an error or Ctrl+C starts a separate
close that re-sends a lost target and gives up after 60 s. Normal and
emergency closure both require near-zero feedback, sustained zero flow, a
stationary total with an advancing meter clock, and measured volume growth
earlier in the run. If the valve reads closed but the meter cannot prove
stopped flow, the trace records `closure_flow_unverified`.

### The sweep

The terminal reports preflight, each settled point, and closure:

```text
  Opening | target  15% | measured  15.04% | 0.76 L/min
```

Set `RUST_LOG=plestev=info` for retry details and unrounded readings.

- **Steps.** Coarse in the no-flow and plateau regions, dense where flow
  changes. Closing takes 3 % steps wherever the opening pass saw flow
  change, extending 2 % past each end for the valve's direction shift.
- **Settling.** Feedback must stay within 1.5 % of target for 0.5 s, since
  valve 70 can stop 1.2 % short of an opening target. Each step has 20 s
  from its last send.
- **Windows.** 4 s for flat or stopped flow, 5 s where it changes and 7 s
  on steep transitions; a 4 s window that finds new flow grows to 7 s. A
  window counts when feedback spans at most 40 counts, the K24 clock ticked,
  and its two halves agree within 5 % or 0.02 L/min, plus one 3.1 mL pulse
  and 0.1 s of reply jitter. At 0 % the measured value must not rise and
  the flow must read 0.
- **Flow.** A point takes the window's mean instantaneous flow when it held
  still and agrees with the measured volume's rise, and that volume flow
  otherwise, because the instantaneous flow lags changes by seconds (see
  the [K24 notes](k24/README.md#bench-behaviour)).
- **Outliers.** From flow-by on, an opening point under half the previous
  flow is measured again, up to 5 times, before the sweep stops on a flow
  drop. No flow at the flow-by point stops at once (`NoFlow`): a wrong
  branch and a closed supply look the same.
- **Faults.** A target read unset (`restart`) is re-sent, closing steps
  included. An unanswered valve or meter read breaks the window, and a third
  in a row stops the run; in preflight, one does. An unstable window may be
  skipped, except at preflight, the flow-by point, the turn and closure.
  Falling totals, an unconfirmed position, over-limit flow, Ctrl+C and the
  deadline always stop the sweep.

### Files

`calibrate` writes to `docs/a20/calibrations` under the working directory.
Every run keeps a new CSV of each reading pair, with events for settings,
windows, writes, retries, skips, aborts and closure. A live run publishes
`valve-<id>.toml` only after verified closure and enough coverage; pass
`--replace` to replace an existing one, which happens atomically on
success. Simulation writes `sim-valve-<id>.toml`. Git ignores the CSVs and
simulated calibrations.

The TOML keeps the `opening` and `closing` points with their fits and
0.1 L/min onset brackets, and `linear_flow.target_counts_by_percent`: 101
targets indexed by percent of flow demand, from the average of the two fits.
Index 100 is the first plateau seen in both directions, or the cap, and
`linear_flow.full_scale_lpm` is the flow there. The table is a static
compromise, not a guarantee of linearity under changed supply.

The run history behind both curves is in the
[A20 notes](a20/README.md#calibration-runs).

## Shut position

On a normal Stop the service closes a valve with `parking = true` only to
its learned no-flow position, and keeps learning it while parked; the rules
are in the [README](../README.md#run-on-mac-with-home-assistant-on-wsl).
Valve 71 parks. Valve 70 closes to zero until the hot branch passes its own
container catch.

For a catch, isolate one branch with the other valve at zero and an
operator at the shutoff. Approach the candidate from above, confirm the
meter counts on a known-flow hold before and after, collect the drain for
a recorded interval, and note the collection method's detection limit.
Return to verified zero after each trial. The cold branch's catch is in the
[A20 notes](a20/README.md#shut-position).

`calibrate --simulate --learn-shut --branch ID` rehearses the search in
simulation only: it closes in 3 % steps until a 7 s hold shows no volume
growth, holds 3 % lower, reopens to confirm the meter counts, and saves a
`sim-shut-*.csv` trace.

## Mixing experiments

`mix` runs a scripted plan on both valves of a mixing outlet and records
valve feedback, both meters and the probe on one timeline. Rehearse, then
run live:

```sh
plestev --config ./config.toml mix --outlet shower \
    --plan docs/mixing/plans/regulation.toml --simulate
plestev --config ./config.toml mix --outlet shower \
    --plan docs/mixing/plans/regulation.toml --live
```

A live run passes the outlet preflight before any write. The plans are
[`streams.toml`](mixing/plans/streams.toml) for supply temperatures and
probe response, [`grid.toml`](mixing/plans/grid.toml),
[`dynamics.toml`](mixing/plans/dynamics.toml),
[`fronts.toml`](mixing/plans/fronts.toml) and the controller plan
[`regulation.toml`](mixing/plans/regulation.toml). Traces go to
`docs/mixing/runs/` and stay local. Plan formats, results and the safety
rehearsals are in [the mixing protocol](mixing/README.md).
