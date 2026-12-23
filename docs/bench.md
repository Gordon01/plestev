# Hardware bench

The `plestev` subcommands talk to real A20-485 valves and K24 meters through a
Modbus TCP gateway, outside the control loop. Use `--endpoint HOST[:PORT]` or
`PLESTEV_ENDPOINT`; the port defaults to 502, and an IPv6 address with a port
needs brackets (`[::1]:502`). To try them without hardware, use `--simulate`
instead.

```sh
export PLESTEV_ENDPOINT=192.168.1.200
plestev probe --valve 71                       # decode every known register
plestev probe --flowmeter 51
plestev read --unit 51 --address 0x17 --count 3
plestev valve watch --unit 71 --samples 10     # sample without writing
plestev valve move --unit 71 --to 25 --csv move.csv
plestev write --unit 71 --address 0x10 --multiple 0
```

The `gateway` subcommands find, show and set up the serial gateway; see the
[gateway notes](gateway/README.md#configuration).

`valve move` writes the target, then samples until the feedback settles. It
leaves the valve at that target. If the valve's controller restarts and
forgets the target (see the [A20 notes](a20/README.md#restarts)), it
re-sends the target as often as the valve loses it and starts settling
again; its last line says how many re-sends it took. `--timeout` counts from
the last send. A valve read that goes unanswered is skipped, without a CSV
row, and read again; a third in a row stops the move. In its CSV,
`elapsed_s` counts from sending the target to the valve reading; the flow is
read straight after it. `write` uses function 06 for a single value unless
`--multiple` is given, and the A20-485 needs `--multiple`.

The bench gateway serves alternating requests to the valve and the meter once
it enforces a quiet time on the bus (multi-host mode, 200 ms bus idle time).
Each request then takes 150–450 ms, so keep the default 1 s `--io-timeout-ms`.
`plestev probe --valve 71 --flowmeter 51` and
`plestev valve watch --unit 71 --flowmeter 51` check both units together.
If replies stop, the gateway's byte counters in `plestev gateway show` tell a
silent device from a lost request. See the
[rules for bench use](gateway/README.md#rules-for-bench-use).

## Valve calibration

`calibrate` measures indicated flow versus **actual feedback** on one branch.
It does not check the meter's absolute accuracy or configure the service.
Try the simulated cold branch first, using new file names for each run:

```sh
plestev calibrate --simulate --valve 129 --flowmeter 3 \
  --csv cold.csv --output cold.toml
```

The simulator sweeps from 0 to 100 % and back in 5 percentage point steps.
It visits the turn once and measures zero separately at each end. The
simulator's ideal branch gives 5 L/min at 50 % and 10 L/min at 100 %.
These are **not** estimates of real flow.

### Before a live run

No live run has completed yet. The
[bench valve](a20/README.md#bench-behaviour) has no working communication-loss
fallback. Stay at an independent upstream shutoff, with cold water routed to
a safe visible drain. Verify the valve and meter are on the same branch,
that Modbus readings have tracked visible flow and returned to zero, and
that no other client is driving the valve. Zero alone is not proof. Check
both units with `probe` and `valve watch` first.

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
confirmed. Before another wet run, replay the trace to check the settling
criteria and reproduce the mismatched-reply case in simulation to verify
bounded recovery and close read-back.

Unlike other bench commands, calibration ignores `PLESTEV_ENDPOINT`. A live
run requires `--live` to confirm these conditions, an explicit `--endpoint`,
both unit IDs, both output paths and all four limits. No live limits are
chosen by the tool:

- `--max-percent` caps the requested position. `--prove-by-percent` must
  be at or below this cap. Both are positive multiples of 5 up to 100.
  From the proof point up, every opening step must show at least 0.1 L/min.
- `--max-flow-lpm` (above 0.1, at most 50) trips on reaching the indicated
  flow. `--max-seconds` bounds the entire run, including preflight but not
  emergency closure, which has its own 60 s limit. These are abort
  conditions, not physical limits. Water can continue flowing while a
  reading is in transit or the valve closes.

The command starts without writing. It checks addresses, valve status,
zero or unset target, feedback within 1 % of closed, zero indicated flow,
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

Each step has a 20 s deadline, counted from the last time its target was
sent. Feedback must stay within 1 percentage point of target for 0.5 s. The last five consecutive settled readings must span
a meter clock tick, at most 16 feedback counts and a flow spread of at most
5 % of the lowest reading or 0.02 L/min, whichever is larger. The total must
increase for positive flow. These are sampling criteria, not safety limits.
A reading with the target unset means the controller restarted. Its CSV
phase is `restart`, it never counts as settled, and the target is re-sent
each time, the closing steps included. Once a target has been sent, a valve
read that goes unanswered has phase `unanswered` and breaks the settled
readings, and a third in a row stops the run. In preflight, one stops it.

- `--csv` records each pair of readings, flushed per row, including transit
  readings and the normal close. It identifies the simulation flag, units,
  direction, phase, requested percent, raw valve target, signed feedback,
  status, L/min, total litres and meter timestamp. `valve_s` and `flow_s`
  are separate elapsed reply times. An unanswered valve read leaves
  `valve_s`, `target`, `feedback` and `error` empty. On abort the partial
  trace remains; emergency closure does not depend on recording.
- `--output` receives version 1 TOML only after a complete, verified run.
  It includes settings, maximum observed step mean and separate `opening`
  and `closing` points ordered by feedback. Each has the requested percent,
  mean feedback percent, mean L/min and nondecreasing fit (isotonic
  regression). Maximum hysteresis is the largest gap between the linearly
  interpolated fits over their shared range. Each direction brackets flow
  onset at 0.1 L/min between adjacent measured positions. Do not extrapolate
  beyond a capped sweep or interpret the bracket as an exact dead zone.
