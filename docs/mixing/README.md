# Mixing experiments

The `mix` bench command drives both configured valves in an outlet, records
their feedback and K24 meters alongside the SBWR temperature probe, then
closes both valves and verifies stopped flow. The runs are intended to
characterize the installation, not to calibrate or control the physical
system.

Run the plans in order. `streams` estimates the supply temperatures at the
probe and the transport and probe response. A step should hold for the
valve's travel, the pipe-volume delay and at least three probe time
constants. The checked-in plans hold flowing steps for 45 s, which covers
about 6 s of travel, under 3 s of delay and three of the measured 11 s probe
time constants.

```sh
plestev --config ./config.toml mix --outlet shower \
    --plan docs/mixing/plans/streams.toml --simulate
```

Live mixing, with `--live` or through the service, is limited to the
calibration bench: no one contacts its water, and a thermostatic mixing valve
set to 55 °C blends the outlet downstream of the probe. The shower's hot tap
has reached about 60 °C, and the probe can lag the water by several seconds.
Keep the independent upstream shutoff in reach and follow the
[bench safety rules](../bench.md#before-a-live-run); a passing simulation or
idle preflight is not a safety clearance.

```sh
plestev --config ./config.toml mix --outlet shower \
    --plan docs/mixing/plans/regulation.toml --simulate
```

Press Ctrl+C to stop the plan and begin closure. Both plan types abort on the
configured probe temperature trip, flow limit, deadline, or valve error.
Manual opening plans also abort when measured volume stops advancing at or
above the 25% flow-by opening. They retry an unanswered read twice. The
temperature trip may cut short the historical hot-only experiments.
The closure check requires an installed zero target, closed feedback, no
valve error, and stationary readings from meters that demonstrated measured
volume growth during the run. An idle meter clock does not prove the meter
can detect flow. If the command reports **CLOSURE UNVERIFIED** or that flow is unverified,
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

Controller plans use `temperature_c` and `flow_lpm` instead of openings.
Set `start = true` on the first target step, omit it for target changes,
and end with `stop = true` and a hold to observe shutdown. Do not mix
manual and controller steps in one plan. Controller plans use the service
runner without Home Assistant and report verified closure only if both
meters demonstrated progress during the run.

`--max-flow-lpm` and `--max-seconds` can only lower the configured branch
limits. Every plan step must also fit both branches' configured opening cap,
and the sum of step holds plus a 5 s per-step execution margin must fit the
run-time limit. Valve writes are separated by 200 ms because the A20
controllers can ignore a write too soon after the other valve's reply.

Each run gets a unique CSV in `docs/mixing/runs/`, in the same format as the
service's `--trace` output. One row per sample includes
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
- [`regulation.toml`](plans/regulation.toml): controller rehearsal at
  36 → 38 °C, with a flow change and an explicit stop.

## Results

On 25 December 2026 the four plans ran live on the shower, one after
another, and each closed with stopped flow verified. They gave 1,224
probe samples. With the meters and probe on one bus and the valves on the
other, a sample took about 1.4 s rather than the planned 500 ms.

- **Mixing.** Settled temperatures follow the flow-weighted mix of the two
  measured flows within about 1 °C. The rest comes from steps that had not
  settled. At the probe, cold water was 19.0–19.6 °C and hot water
  50.5–53.3 °C, varying from run to run. During the 90 s hot hold in
  `streams`, the hot supply was still creeping up by about 1 °C per minute.
- **Transport.** The mixed water reaches the probe after about 0.12 L has
  passed the meters, 1–3 s at the bench's flows.
- **Probe response.** The probe follows the water as a first-order lag with
  a time constant of about 11 s. Steps of 19 °C or more gave 10–14 s at
  2.7–7.5 L/min, and mixed steps gave 9–12 s at up to 12 L/min. The lag does
  not depend on flow, so it belongs to the probe, not the pipe.
- **Standing water.** Once flow stops, the water at the probe drifts
  towards room temperature, 22.9 °C after an idle night, with a time
  constant of 600–720 s.
- **Model fit.** Mixing, the dead volume and the probe lag together
  reproduce each run within 0.3–1.1 °C RMS, given that run's supply
  temperatures.
- **Valve hysteresis.** The same opening passes more water after closing to
  it than after opening to it. Hot at 24 % gave 2.6 L/min rising and
  3.5 L/min falling; cold at 22 % gave 5.3 and 6.3 L/min.
- **Probe registers.** `0x0007` and `0x0009` are the Pt1000 element's
  resistance; see the [SBWR notes](../sbwr/README.md#registers).
- **Restarts.** The valve controllers restarted at about half of all moves,
  including moves that did not reverse; see the
  [A20 notes](../a20/README.md#restarts).

The simulator's mixing outlets follow this model: the flow-weighted mix
travels as a plug through 0.12 L, cools towards 22.9 °C with a 660 s time
constant while it stands, and the probe lags it by 11 s. The supply
temperatures come from the installation config's `[supply]`, which now holds
the measured 52 °C and 19.5 °C at the probe until inlet sensors are fitted.
The fit does not capture the slow drift of the supplies themselves.

### Trace review

The bench was dismantled after 26 December 2026. A review of every kept
trace (the four mixing runs, the three valve 71 hold runs, both live traces
and the calibration CSVs) found:

- **No branch coupling.** At the same feedback, each branch passed the same
  flow alone and mixed, within about 0.1 L/min (0.2 L/min for cold at 24 %),
  up to 13.6 L/min combined. Hot at 24 % gave 2.65 L/min alone and
  2.57–2.62 L/min with cold at 22 %. Cold at 22 % gave 5.30 L/min alone and
  5.28–5.32 L/min with hot at 24 %. No combined flow above 13.6 L/min was
  recorded. The simulator models independent branches without a shared cap.
  Independence above the measured range is an assumption, not a capacity
  measurement. The service's configured flow limits are unchanged.
- **Supply strength varies.** Near 25 %, valve 71 passed the same flow on
  24 and 25 December. On 26 December its upper curve was about 15 % higher:
  14.4 L/min at 58 % against 12.7 L/min, and 14.6 L/min at 63 % against
  12.5 L/min. With the valve still, flow drifted from 14.73 to 15.04 L/min
  within a minute. The simulated run of the same plan gave 12.28 L/min.
- **Hot warm-up is short, then creeps.** After 0.3–0.6 L of hot draw, the
  water reaching the probe, corrected for its 11 s lag, was within about
  2 °C of its plateau, even from a cold line. It then crept from about 50 °C
  to 52 °C over the next 8 L. Cold water was 19.0–19.6 °C on 25 December and
  17.7–18.4 °C on 26 December.
- **Sample cadence.** Shared meter and probe buses gave a median 1.41 s
  between samples (maximum 2.66 s). With the meters moved to the DR134, it
  fell to 0.70 s (maximum 2.05 s) without failed reads. The service's live
  traces gave 0.69–0.92 s, with tails up to 4.02 s and 11–18 failed reads
  per run. Ordinary simulation does not inject transport delays or losses.

### Simulator replay baseline

Run the opt-in test with the original CSVs in `docs/mixing/runs/` and
`target/shower-live-20261225-230249.csv`. Ordinary builds and tests do not
need them. The simulator comparison CSV and single-branch calibration exports
are not scored.

```sh
nix develop -c cargo test -p plestev --lib \
    simulation::trace_replay::recorded_shower_baseline -- --exact --ignored --nocapture
```

The test replays the manual steps and the live service's acknowledged valve
writes and re-sends, not the dashboard commands. Acknowledgement time is an
approximation of when a write took effect. The simulation does not force the
recorded valve feedback, controller restarts, or lost replies. Each run
starts with closed valves and water at 22.9 °C in the model pipe, with fixed
supplies of 52 °C hot, 19.5 °C cold, and 300 kPa from
[`config.toml`](../../config.toml).

Both recorded and simulated flows come from consecutive measured-volume
readings at each meter's reply times, skipping intervals across counter
resets. Probe temperatures are compared at the probe's own reply times.
Unlike the temperature fit above, this baseline starts from valve commands
and does not fit the supplies per run.

| Run | Hot RMS (L/min) | Cold RMS (L/min) | Probe RMS (°C) | Intervals per branch | Probe samples |
| --------------- | --------------: | ---------------: | -------------: | -------------------: | ------------: |
| Streams | 0.74 | 1.38 | 2.27 | 164 | 165 |
| Grid | 0.24 | 0.81 | 0.64 | 416 | 417 |
| Dynamics | 0.22 | 0.99 | 0.63 | 319 | 320 |
| Fronts | 0.31 | 0.70 | 4.81 | 321 | 322 |
| Valve 71 hold 1 | 0.00 | 2.36 | 1.01 | 382 | 383 |
| Valve 71 hold 2 | 0.00 | 2.42 | 2.11 | 268 | 269 |
| Valve 71 hold 3 | 0.00 | 2.46 | 2.06 | 468 | 469 |
| Live 1 | 0.26 | 2.73 | 4.35 | 1,466 | 1,467 |
| Live 2 | 0.28 | 0.39 | 2.65 | 551 | 552 |

These are comparison metrics for future simulator changes, not pass
thresholds or evidence of live control safety.

#### Fronts, reversals and target loss

The replay also scores three sets of windows: 22 s after a changed
command (two probe time constants), 5 s after a command reverses a
branch's direction, and from the last set-target read to the next
replayed write or set-target read when a valve reports `0x8000` in between.
If recovery is not observed, the last unset read ends the window. A
resend alone does not mark a restart. Windows can overlap but count each
observation only once per set, using the ending meter reply for flow.

In a one-off sensitivity check, the same uniform initial pipe and probe
temperature was applied to each run. No observation initialized the
model, and the same samples were scored in every case:

| Run | Whole-run probe RMS at 22.9 / 30 / 40 °C start | Front-window probe RMS at 22.9 / 30 / 40 °C start |
| --- | ---: | ---: |
| Fronts | 4.81 / 1.83 / 4.01 °C | 2.99 / 2.27 / 2.63 °C |
| Live 1 | 4.35 / 3.89 / 3.64 °C | 2.73 / 1.79 / 1.13 °C |
| Dynamics (held out) | 0.63 / 1.28 / 2.53 °C | 0.61 / 1.69 / 3.56 °C |
| Live 2 (held out) | 2.64 / 3.90 / 7.42 °C | 2.95 / 3.31 / 4.30 °C |

Warm starts explain part of the temperature error, but no uniform warm
start was retained: it worsened both held-out traces. In Live 1, cold
flow RMS was 0.70 L/min around reversals and 0.98 L/min around observed
target losses, versus 2.73 L/min across the full run. The largest errors
therefore are not confined to those windows. Target readbacks and
resends bound events but do not identify valve motion between replies.
The diagnostics change neither the plant model nor controller behavior.

#### Strong cold supply

The replay also runs the three valve 71 holds with an explicit supply profile.
The first two runs' settled opening holds give about 14.5 L/min against
12.27 L/min on the saved opening plateau, so the profile uses 1.18 times
the calibrated high-opening flow. It leaves flow unchanged through 43 %
and blends to the full correction at 50 %, where the stronger supply was
already observed. The transition is an assumption, not a low-opening fit.
In the final hold of the first two runs, the multiplier can rise to 1.205
over 60 s (about 0.31 L/min added at the plateau), then stays bounded. This
represents the observed drift without claiming to explain it or to exactly
match the fastest rise. The third run uses the same base multiplier without
a fitted drift and is held out from parameter selection.

Cold flow RMS changed from 2.36 to 0.73 L/min, 2.42 to 0.96 L/min,
and 2.46 to 0.99 L/min on the held-out run, with unchanged sample counts.
Hot flow and probe RMS were unchanged at the reported precision. The profile
does not change the controller's pressure estimate or the saved calibration.

#### Warming hot inlet

The fitted scenario warms toward the inlet plateaus with two responses to
hot volume: a fast front (0.08 L scale) reaches within about 2 °C by
0.5 L of draw, then about 2 °C of creep follows over the next 8 L (3 L
scale). At rest the hot line cools toward room temperature. Its 900 s
time constant is an assumption: the warm-rest observations constrain the
response together with the existing pipe cooling and probe lag, but do
not identify hot-line cooling separately.

The one-stream tails inform the run's hot and cold settings. The held-out
`dynamics` trace uses the nominal inlet temperatures with the same warm-up
model. Branch flows and sample counts are unchanged.

| Run | Hot/cold plateaus (°C) | Probe RMS fixed (°C) | Probe RMS warming (°C) |
| ---- | ----: | ----: | ----: |
| Streams | 52.2 / 19.5 | 2.27 | 1.73 |
| Grid | 52.0 / 19.2 | 0.64 | 0.67 |
| Fronts | 52.0 / 19.2 | 4.81 | 4.70 |
| Dynamics (held out) | 52.0 / 19.5 | 0.63 | 0.57 |

`Fronts` starts with warm water left from earlier runs; replay starts each
pipe at room temperature and does not reconstruct that history. Grid's
small regression and the remaining `fronts` error are not hidden by changing
the probe fit. The live traces still lack measured inlet histories.

#### Valve landing and feedback

The bench-valve replay adds separate hot and cold readback error at the
recorded valve reply times. Wet landing offsets replace the larger dry
offsets for valve 70; signed end offsets and a representative one-read
motion jump are modeled separately from the reported target. For example,
the stationary hot valve in hold 3 improved from about 17 to 8 counts RMS,
and valve 71 in hold 2 improved from 29 to 24 counts. Live-trace changes
were mixed: live 1's cold readback is still about 1,580 counts RMS, and
live 2's probe RMS rose from about 2.64 to 2.89 °C. The replay does not
reconstruct which writes lost their target or the exact timing of feedback
jumps, so the profiles are opt-in and are not a claim of overall fit.

#### K24 indicated flow

The bench-device replay reports indicated-flow RMS separately from
volume-derived RMS. In the ninth valve 71 calibration trace, driving the
readout from measured-volume deltas above 11.3 L/min gave about 0.10 L/min
RMS with a 10 s response, against 0.16 with 6 s. The nine-run replay
compares readouts with the same fitted supply and bench valve profiles:

| Run | Samples | Nominal RMS (L/min) | Calibration RMS (L/min) |
| --- | ---: | ---: | ---: |
| Streams | 165 | 1.56 | 1.52 |
| Grid | 417 | 0.82 | 0.80 |
| Dynamics | 320 | 0.92 | 0.93 |
| Fronts | 322 | 0.77 | 0.73 |
| Valve 71 hold 1 | 383 | 1.09 | 1.49 |
| Valve 71 hold 2 | 269 | 1.49 | 1.92 |
| Valve 71 hold 3 | 469 | 0.96 | 1.32 |
| Live 1 | 1467 | 2.80 | 2.78 |
| Live 2 | 552 | 0.50 | 0.52 |

Volume-derived RMS was unchanged at reporting precision. The slower
response worsened all three strong-supply hold replays, including the
held-out third run. Keep it as a calibration stress profile, not a
replacement for the nominal readout.

#### Gateway timing

The opt-in gateway profiles delay successful replies and can leave reads
unanswered. Delays approximate end-to-end cadence, not measured packet
latency. The shared-bus profile gives a median near 1.41 s for a scan with
two valve reads, four meter reads and one probe read. On split buses the
two valve reads run independently of the meter and probe reads.

An offline scan budget across 32 seeds (one-second request timeout and
the service's 0.25/0.50/1 s backoff) gives:

| Live run | Recorded median / max (s) | Modeled median / typical max (s) | Failed samples, recorded / modeled mean |
| --- | ---: | ---: | ---: |
| Live 1 | 0.919 / 2.747 | 0.853 / 3.073 | 18 / 18.5 |
| Live 2 | 0.694 / 4.022 | 0.707 / 3.911 | 11 / 10.5 |

For Live 1 the budget reads the probe every scan and drops about one in
1500 answered valve reads and one in 465 sensor reads. For Live 2 it uses
the current service's every-third-scan probe read and drops about one in
205 valve reads (sometimes also the next read of that unit) and one in
800 sensor reads. The historical Live 2 trace read the probe every time;
the comparison matches the observed aggregate cadence, not its scheduling.
Two consecutive valve 71 timeouts contributed to its longest gaps. A
single seed can exceed the recorded maximum. Target loss and bus loss are
independent: the A20 profile can forget a target without silencing replies,
and replies already suppressed by a device are not counted as bus losses.
The fixed recorded-time plant replay does not enable these profiles.

## Meterless mixing experiment

This simulation test uses the configured valve curves to estimate flow and
reads only the mixed-water probe for feedback. It first settles near the
38 °C target, then forces the simulated cold valve closed without informing
the feedback calculation. The test separately observes the model water
temperature at the probe, after transport through the pipe but before the
probe response lag. That temperature is diagnostic only.

```sh
nix develop -c cargo test -p plestev --lib \
    simulation::meterless_mixing_experiment_exposes_probe_lag_after_cold_loss -- --exact --nocapture
```

In the configured shower simulation, the water crossed the 42 °C trip
threshold about 2.7 s after cold closure was commanded. The probe crossed
about 3.6 s later, by which time the modeled water had reached 52 °C.
These are simulation results, not physical timing guarantees. The experiment
does not change the service's cold-flow checks or enable meterless operation.

## Regulation safety rehearsal

The checked-in regulation plan settled within 0.5 °C of 38 °C and within
0.5 L/min of the 6 and 5 L/min targets at a 500 ms simulated sample cadence.
That did not carry over to the bench cadence. With a 1.4 s sample interval,
the probe was at 40.0 °C before fault injection while targeting 38 °C and
6 L/min. When the simulator cut the cold supply just after a sample, the
cold valve still indicated open. Originally the controller waited for
the meter's measured-volume watchdog: it commanded zero hot opening at
4.2 s, after modeled water reached 42 °C at about 2.2 s.

The controller now latches a fault when the cold meter first reports
stopped flow while regulating. In the same rehearsal, hot demand went to
zero on the 1.4 s sample and the next sample at 2.8 s read back a zero
target. That is not proof of closure. Modeled water still reached 42 °C at
2.55 s and peaked at 52 °C. The faster response does not make live
regulation safe.

```sh
nix develop -c cargo test -p plestev --lib cold_supply_loss_at_bench_cadence -- --nocapture
```

The proposed 5 s missing-sample trip is longer than this excursion even
before valve travel. The 30-percentage-point reduction on a failed sample
does not address cold loss with successful reads. Neither qualifies as
anti-scald protection. Live regulation therefore runs only on the
calibration bench, behind the independent thermostatic mixing valve; an
installation where people contact the water needs its own protection and
review of this timing and failure behavior.

## Changing-supply rehearsal at bench cadence

The service runner sampled the simulator every 1.4 s while targeting
36 °C / 6 L/min, then 38 °C / 6 L/min, then 38 °C / 5 L/min. The
controller's hot inlet estimate stayed at 52 °C. The simulated inlet
was either fixed at 55 °C or ramped from 52 to 55 °C at 1 °C/min during
the second hold. The acceptance check samples modeled water before probe
lag at 50 ms intervals and requires modeled water and probe readings to
stay at or below 40 °C. Every controller sample in the final 21 s of
each hold must be within 0.5 °C and 0.5 L/min of the targets.

The rerun compares the nominal plant with fitted valve feedback, hot
warm-up and stronger cold supply. The fitted run uses cold hold 1's drift
and 18.4 °C cold water; the held-out run uses hold 3's 17.8 °C cold water
and no drift. In the fitted cases the offset or ramp applies to the hot
plateau, which the inlet approaches as water is drawn. The calibration
meter readout stays off. Seeded wet restarts are enabled in the last two
rows only. These cases use scheduled samples; transport loss is tested
separately.

| Plant and hot inlet | Peak water | Peak probe | Largest settled temperature error | Largest settled flow error |
| --- | ---: | ---: | ---: | ---: |
| Nominal, +3 °C offset | 42.18 °C | 39.70 °C | 1.70 °C | 0.39 L/min |
| Nominal, +3 °C ramp | 40.64 °C | 40.00 °C | 2.00 °C | 0.33 L/min |
| Fitted, offset | 41.81 °C | 39.70 °C | 1.00 °C | 0.13 L/min |
| Fitted, ramp | 41.36 °C | 39.80 °C | 1.00 °C | 0.11 L/min |
| Held-out, offset | 41.59 °C | 39.20 °C | 1.20 °C | 0.90 L/min |
| Held-out, ramp | 41.26 °C | 38.80 °C | 1.20 °C | 0.34 L/min |
| Held-out with restarts, offset | 41.59 °C | 39.20 °C | 1.20 °C | 0.90 L/min |
| Held-out with restarts, ramp | 43.01 °C | 39.00 °C | 1.00 °C | 0.05 L/min |

Integral trim and command slew limits helped some holds but still missed
the criteria. An earlier valve-feedback prototype also exceeded 40 °C.
A test-only rerun held sub-dead-band targets and selected a directional
curve that agreed with movement relative to the last commanded position.
It brought the seeded 43.01 °C ramp peak down to 41.80 °C, still above the
limit, and worsened the fitted ramp's largest settled temperature error
from 1.00 to 1.60 °C. Near these openings the hot valve's closing curve gives
about 1 L/min more than its opening curve at the same position; a small
reversal can change flow more than the requested correction.

No tuning was retained. The Fronts and first live replays still miss
probe temperature by several degrees RMS, and the recorded write
acknowledgements do not resolve actual valve motion through a restart.
Those are too large a gap to tune directional corrections to any
single fitted case. Neither the probe's lower peak nor passing
the cold-loss and paired-stop regressions establishes a temperature bound.

Run the opt-in acceptance check below. It currently fails as shown above.

```sh
nix develop -c cargo test -p plestev --lib \
    bench_cadence_regulation -- --ignored --nocapture
```

### Higher-limit simulation comparison

A one-off rerun changed only the in-memory limits to a 42 °C user maximum
and a 50 °C probe trip. All three original holds produced the same
temperature and flow results to the reported precision. The probe never
reached 42 °C on those holds, so raising its trip did not change the
controller's response.

The controller accepted 42 °C and rejected 42.1 °C. On an added 126 s
hold at 42 °C / 5 L/min, both inlet scenarios reached 46.27 °C modeled
water before probe lag and ended at 44.2 °C on the probe and 4.95 L/min,
without a trip. The higher limits permit the warmer target but do not
improve tracking or bound the water temperature to the target. No
hardware was operated; the shared settings, benchmark, and live-trial
gate remain unchanged.

## Home Assistant rehearsal

The normal-cadence (100 ms) service on Mac used loopback Modbus simulators
and Home Assistant's `Shower (simulation)` device on WSL. Start was
rejected with a seeded fault latched; reset cleared it and left the outlet
off. A separate start at 36 °C / 6 L/min went through `proving_cold_flow`
to `regulating`. MQTT and the service trace confirmed live target changes
to 38 °C and then 5 L/min. The last sample before Stop was 36.9 °C and
5.4 L/min, so this verifies commands and telemetry, not tracking accuracy.

Stop went through `stopping` to `off`. Both simulated valve positions and
meter flows reached zero, with the hot close requested first. Graceful
service shutdown recorded `closed_verified` in the simulator and published
MQTT `offline`. No hardware was operated.

## Live bench trial

### Shower dashboard latency follow-up

On 25 December 2026, four dashboard starts took 32–33 ms from the service's
accepted `Start` event to the first acknowledged cold-valve write. The cold
meter first reported more than 0.1 L/min after 3.23–3.97 s. The first hot
write followed after 3.74–4.59 s, once cold flow was proven, and the hot
meter first exceeded 0.1 L/min after 7.34–8.93 s. The first start lost both
valve targets in succession (`0x8000` readback), requiring a resend for each.
These are meter reports, not direct timings of first water at the drain.

The median interval between successful samples was 0.69 s, with a 4.02 s
maximum. The run recorded 19 target resends and 11 failed reads, seven on
cold valve 71. The operator also reported lag when adjusting setpoints.
The dashboard displays confirmed MQTT state: the service publishes it on a
one-second timer in the same loop that awaits Modbus reads and writes.
Multiple adjustments were accepted in the same millisecond after gaps in
the trace. The trace does not measure click-to-MQTT or MQTT-to-render latency,
so it cannot apportion the UI delay. The existing cold-flow proof remains
unchanged. At shutdown the trace recorded `closed_verified`.

### Setpoint responsiveness from the live trace

The second local trace, `target/shower-live-20261225-230249.csv` (not retained
in the repository), ran for 433 s and recorded 87 commands. Successful sample
rows were 0.694 s apart at the median (p90 0.807 s, maximum 4.022 s), with 11
failed reads. Among commands that caused target writes, Start reached its first
write acknowledgement in 32 ms; temperature/flow changes took a median 0.28 s
(p90 0.48 s, maximum 0.50 s). These are service-side timings, not dashboard
click-to-broker timings or direct physical-motion timings.

The trace exposed redundant work during rapid slider changes. In one example,
`SetFlow(6.5)` was handled at 68.287 s and its valve writes were acknowledged
at 68.573 s; `SetFlow(6.0)` was handled 1 ms later, and its writes completed at
69.037 s. Across the trace, 47 setpoint commands formed 21 back-to-back bursts;
in the largest burst, reacting to each intermediate value delayed the final
write by about 0.98 s compared with one reaction to the final value. The
service now batches commands already waiting in its MQTT queue, applies them
in order, then reacts once per outlet. Within a batch, the newest temperature
setpoint replaces older temperature setpoints, and likewise for flow; Stop,
Start and Reset are retained in order. A command cannot retract a Modbus write
already in flight, and the required 200 ms quiet time between valve writes is
unchanged.

Future traces record both `command_received_s` (when the MQTT event loop
received the publish) and the service-handling `elapsed_s`, followed by the
decoded command and target-write events. This separates event-queue delay from
controller and Modbus time. Valve feedback, meter flow and probe temperature
remain distinct later observations: the probe has about 11 s of lag, and meter
reporting is not a direct observation of water at the drain. The historical
trace did not capture MQTT receipt time, so it cannot quantify how much command
delay came from waiting for an in-progress sensor cycle.

As an interim improvement, the service loop uses biased selection: shutdown
signals are first, then queued MQTT events, then the routine control and
telemetry ticks. A scratch model of the previous loop shape estimated command
pickup at mean 1.10 s, median 0.835 s, p90 2.31 s and maximum 3.15 s with
unbiased selection; prioritizing commands estimated mean 0.33 s, median
0.327 s, p90 0.61 s and maximum 0.70 s. These are model outputs, not live
measurements. The loop still cannot interrupt a sensor cycle or a command's
serial writes; the sampler/control split is the planned durable fix.

### Paired valve closure

Normal Stop now commands both valves to zero in the same controller reaction;
the hot-valve write is first, and the required bus quiet time still serializes
the writes. The controller remains Stopping until both valve readbacks are
closed and both meters report stopped flow. Its timeout is 15 s, allowing for
valve 70's measured 10.8 to 11.4 s full stroke plus feedback.

The simulator compares this paired close with the former hot-first strategy
(close cold after hot closed feedback and stopped hot flow) at representative
7 L/min demand. Paired close briefly reaches a modeled 100% hot fraction and
passes 2.2 mL of hot-only water, versus no hot-only volume in the staged
simulation. The modeled volume is below one K24 measured-volume pulse
(3.1 mL); this is a model result, not bench evidence. The existing mixed-water
probe has dead volume and about 11 s lag, so it cannot resolve such a short
tail. Measure branch flow and valve feedback on the bench before adding a
closing guard; the installation still requires independent anti-scald
protection.

### Earlier live commissioning

On 25 December 2026 the service drove the bench valves from Home Assistant
with a 42 °C user maximum, a 50 °C trip and a thermostatic mixing valve set
to 55 °C downstream of the probe. The longest run lasted 22 minutes and took
49 commands. Findings:

- **Cycle.** A full read of both valves, both meters and the probe took a
  median 0.92 s (p90 0.96 s, worst 2.75 s).
- **Missed replies.** 18 reads lost one reply, mostly from meter 51, never
  two in a row. Before the service tolerated two consecutive misses, a
  single one tripped the outlet; now none did.
- **Command latency.** From a command to valve feedback moving past the dead
  band took a median 1.75 s (p90 3.2 s). The command waited for the
  current cycle to end, then for the next cycle's full read before any write.
  The service now steps the commanded outlet on its latest sample and writes
  at once. The probe adds about 11 s of lag before the temperature follows.
- **Bus writes.** The service rewrote both zero targets every cycle while
  closed: 1,978 of 2,142 writes, each silencing the valves for about
  200 ms. Closed targets are now written once.
- **Restarts.** The service re-sent 54 targets after
  [valve restarts](../a20/README.md#restarts); 14 followed a re-send to the
  same valve within 1.5 s.
- **Low flow.** At 0.5 L/min the controller asked for 11.6 % cold, below
  valve 71's first-flow opening of about 14 %. Meter 51 read zero and the
  outlet correctly tripped on lost cold flow. Outlets now have a
  `min_flow_lpm`, 2 L/min on the bench.
- **Flow.** Steady branch flows matched the
  [calibrated curves](../a20/calibrations/) within about 0.5 L/min. The
  thermostatic valve did not noticeably restrict flow. The usable range is
  about 11–30 % opening, where the roughly 110-count dead band is worth
  0.4–0.6 L/min.
- **Temperature.** After 41.6–42 °C targets the probe peaked at 45.3 °C,
  3.3 °C above the user maximum and close to the 46.3 °C the
  [higher-limit simulation](#higher-limit-simulation-comparison) predicted.
  The 50 °C trip was never reached. Overshoot on directional changes remains
  the main regulation problem.

Its trace, without the redundant closed-target writes, is kept locally as
`runs/live-1798224778.csv`. Shutdown by SIGTERM closed both valves. Closure
is proven by flow only for meters that saw measured volume rise while their
valve was open in that run.
