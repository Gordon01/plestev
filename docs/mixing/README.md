# Mixing experiments

The `mix` bench command drives both configured valves in an outlet, records
their feedback and K24 meters alongside the SBWR temperature probe, then
closes both valves and verifies stopped flow. The runs are intended to
characterize the installation, not to calibrate or control the physical
system.

Run the plans in order. `streams` estimates the supply temperatures at the
probe and the transport/thermal response. Use those estimates to choose hold
times for `grid`, `dynamics` and `fronts`; a later step should hold for at
least three fitted probe time constants plus the estimated pipe-volume delay.
The checked-in durations are starting points, not experimentally validated
settling times.

```sh
plestev --config ./config.toml mix --outlet shower \
    --plan docs/mixing/plans/streams.toml --simulate
```

Only run live after rehearsing the exact plan in simulation. The shower's hot
tap has reached about 60 °C, and the water is routed to a drain. Use an
attended, safe visible drain, stay at the independent upstream shutoff, keep
people clear of hot discharge, and ensure no other client is driving either
valve. Check both valve branches with the read-only `probe` and `valve watch`
commands immediately before each run. The live preflight sends no writes if configured unit IDs do not match,
either valve is not at closed, either meter does not report litres and
stopped/stationary volume with an advancing clock, or the probe does not
answer.

```sh
plestev --config ./config.toml mix --outlet shower \
    --plan docs/mixing/plans/streams.toml --live
```

Press Ctrl+C to stop the plan and begin closure. The command also closes on
the plan deadline, valve error, combined flow above the limit, meter volume
that stops advancing at or above the 25% flow-by opening, or a failed device
read. During sampling, a device that does not answer is retried twice;
other read errors and any failed preflight read stop immediately. There is
deliberately no temperature abort; keep hot
discharge directed safely into the drain. The close is bounded at 60 seconds.
If the command reports **CLOSURE UNVERIFIED** or that flow is unverified,
isolate the supply manually and check the drain; a write acknowledgement
alone is not proof of closure.

Plan files contain repeated `[[step]]` tables. `hot` and `cold` are target
openings in whole percent, and `hold_s` is a positive integer duration:

```toml
[[step]]
label = "cold only"
hot = 0
cold = 25
hold_s = 30
```

`--max-flow-lpm` and `--max-seconds` can only lower the configured branch
limits. Every plan step must also fit both branches' configured opening cap,
and the sum of step holds plus a 5 s per-step execution margin must fit the
run-time limit. Valve writes are separated by 200 ms because the A20
controllers can ignore a write too soon after the other valve's reply.

Each run gets a unique CSV in `docs/mixing/runs/`. One row per sample includes
valve target, feedback and error; each meter's flow, total, measured volume
and clock; probe temperature and raw registers `0x0007` and `0x0009`; and
elapsed time for each device reply. Event rows record settings, step starts,
target re-sends, changes in other probe registers, aborts and closure. Rows
are flushed as written so an interrupted run retains its trace. CSVs are
local experimental data and are not committed.

Use `hot_meter_s` and `cold_meter_s` to time the rise of the measured
litres, not the lagging instantaneous L/min readings. Align those flow
estimates with `probe_s` and use feedback, not requested openings, to
compare repeated steps. Mark target re-sends when fitting transients.

## Plans

- [`streams.toml`](plans/streams.toml): alternating one-stream runs and
  standing rests; start here to estimate effective hot/cold temperatures and
  first-arrival delay.
- [`grid.toml`](plans/grid.toml): repeatable opening pairs and approach
  directions for the mixing law, valve coupling and opening-to-temperature
  gain.
- [`dynamics.toml`](plans/dynamics.toml): ratio changes and proportional
  flow steps for flow-dependent lag.
- [`fronts.toml`](plans/fronts.toml): hot/cold starts after long and short
  rests to expose pipe water and standing-water drift.

The simulator currently provides an ideal flow-weighted mix with a fixed
probe lag. It is not a prediction of the physical response. Replace that
model only after analyzing measured runs; keep raw traces and document the
fitted parameters with their provenance.

## Analysis after the first live run

- Use the single-stream plateaus to estimate the effective hot and cold
  temperatures. Note any hot tap warm-up before using its plateau as a
  reference for a mixed step.
- Compare mixed plateaus against the flow-weighted prediction. For valve
  coupling, compare each branch's measured flow at similar feedback with
  and without the other stream running.
- Use starts after a rest to estimate the volume delivered before the first
  sustained temperature change, then fit the response after arrival.
  Compare starts at different flows and rest durations before attributing
  the response to pipe transport or to the probe itself.
- Compare the two changing raw registers with the Pt1000 hypothesis. The
  dry observations suggest truncated resistance in `0x0007` and resistance
  multiplied by 4.923 and rounded in `0x0009`; wet measurements are needed
  to test that across the operating range.
