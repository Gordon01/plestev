# A20-485 proportional valve

Motorised valve with an RS-485 Modbus RTU interface, Version C register map.
Each outlet has a hot and a cold valve.

- [A20-485 datasheet](./A20-485%20Valve.pdf): up to seven seconds for 90°
  travel. The bench valve takes about nine; see [Travel](#travel).

## Version C holding registers

| Address | Access | Value |
| --- | --- | --- |
| `0x0000` | R/W | Unit ID (1–254; must not already be in use) |
| `0x0001` | R/W | Target position (0–10,000 for 0–100%; reads `0x8000` until first written) |
| `0x0002` | R/W | Error status (0 normal, 1 stalled; stalls hold position) |
| `0x0003` | R | Actual position (same scale as target, signed: a closed valve reads slightly below zero) |
| `0x0010` | R/W | Communication-loss delay in seconds (0 disables, the default) |
| `0x0011` | R/W | Target position after communication loss (same scale as target) |

The map says successful requests reset a communication-loss timer, and on
expiry the valve moves toward the preset target. The bench valve does not do
this; see below.

## Bench behaviour

The bench valve is unit 71 at 9600 baud, on the same RS-485 bus as the bench
flowmeter.

- The valve never answers function 06, so the client writes with function 16,
  even for a single register. An unanswered request can stall the bench gateway
  (see [gateway behaviour](../gateway/README.md#observed-behaviour)).
- The target reads `0x8000` until it is first written. This was seen at first
  contact and again after gateway restarts, which likely power-cycled the
  valve too. A written target survived 4 min 42 s of bus silence without a
  gateway restart.
- Feedback is signed and moves in steps of about 8 counts (0.08 %). At rest it
  flickers by one step.
- With cold water connected through the valve and K24 to a visible drain,
  a read-only check on 23 December 2026 found an unset target, normal status
  and feedback alternating between 459 and 467 counts (4.59–4.67 %). The
  operator saw no flow. All 20 paired samples displayed 0.00 L/min, a raw
  flow read was zero, and the total stayed at 12.50 L while the meter clock
  advanced 17 s between probes. No target was written. This does not establish
  the closed position, the flow onset or a leak-tight seal.
- Later that day, a close-only write to 0 succeeded: feedback reached 8
  counts and flow remained zero. A supervised calibration pilot was then
  explicitly limited to 100 %, proof of at least 0.1 L/min by 25 %, a
  40 L/min abort threshold and a 300 s deadline. Its first 5 % target write
  was followed by a target-register read of `0x8000` (unset), rather than 500.
  The command stopped and attempted a recovery write to 0. A follow-up probe
  read target 0, normal status, feedback 32 counts and 0.00 L/min; five more
  samples stayed at 0.00 L/min with feedback between 32 and 49 counts. No
  calibration TOML was produced. The unset target was a controller restart,
  described next.
- The controller sometimes restarts as the motor starts. The target then reads
  `0x8000`, the error status stays 0, and the drive stops after 0–140 counts
  and holds there. No read went unanswered. Twice, the first read after the
  write showed feedback 0; the one read that followed, 0.5 s later, showed
  the real position. Re-sending the target moves the valve on. On 23 December
  2026 the valve, the meter and the gateway shared one 12 V USB-C to DC-jack
  cable. With a 100 W charger behind it, 3 of 7 motor starts restarted the
  controller; with a 45 W one, 8 of 55 did, 7 of them among the 20 starts
  from 11.5 % or less. From about 11 %, three starts in a row restarted it
  before the fourth moved. The likely cause is the supply dipping as the
  motor starts; the datasheet asks for 12–24 V DC and gives a 500 mA
  locked-rotor current. The valve and the meter now have their own 24 V
  supply, not yet tried with water. The datasheet forbids hot-plugging, so
  change supplies with the power off.
- It acknowledges writes to `0x0010` and `0x0011`, alone or together, but both
  keep reading 0, even after writing 1,500 to `0x0011`. With a 5 s delay and a
  closing action written, a valve left silent for 12 s, and again for 15 s,
  held 30 %. There is no communication-loss fallback to rely on.

### Travel

Measured dry (no water, so no flow load) in December 2026 with `valve move`
and `valve watch`. Timestamps are reply arrivals, which lag the valve by about
0.1–0.2 s.

- **Direction.** A move in the same direction as the last one starts almost
  at once, even after a 15 s rest. In one run, the first reply (0.26–0.28 s
  after the write was sent) already showed 30–60 counts of motion. In
  another, motion showed by the second reply (0.49–0.50 s). A move that
  reverses the last one pauses first. In most reversals the feedback was
  still unchanged 0.4–0.8 s after the write and first moved at 0.64–0.99 s;
  in two, it had moved by 0.54 s. For 20 % steps, reversals took
  2.75–2.81 s to come within 1 %, and moves in the same direction
  2.29–2.59 s.
- **Speed.** The drive speeds up over about a second, then runs at about
  1,275–1,300 counts per second (13 % per second) and stops at the target
  without slowing down. Average speed therefore depends on the step: about
  800 counts per second for a 10 % step, 1,000 for 25 %, 1,200 for 50 %.
- **Full stroke.** 0 to 100 % and back takes 9.06–9.21 s to come within 1 %,
  in both directions, against the datasheet's seven seconds per 90°. Typical
  step times are 1.6 s for 10 %, 2.3–3.0 s for 20–25 %, and 5 s for 50 %.
- **Dead band.** At rest, the valve never moved for a target within 100
  counts (1 %) of its feedback, in 10 s of waiting, and did not start at once
  at 110. Between 105 and 114 counts it sometimes started 1–5 s later,
  probably when feedback flicker pushed the error past its threshold, and
  sometimes not at all. From 120 counts it always started at once.
- **Landing.** Long moves stop within about −50 to +35 counts of the target.
  Short moves of 1–2 % usually stop short, by up to 60 counts (0.6 %).
  Approaching from above lands about 25 counts lower than approaching from
  below, which is within the landing spread.
- **Ends.** 0 and 10,000 get no special treatment. A full close settles at 0
  to −24 counts and a full open at +20 to +28, but a short move to either end
  stops short of it: 2 % → 0 ended at +16 to +24, and 98 % → 100 % at
  9,987–9,995. Re-sending the same target does nothing, because of the dead band.
- **Retargeting.** A new target in the same direction takes over without a
  pause: heading for 8,000, a write of 4,000 stopped it at 4,009–4,018 with
  no overshoot. A reversal mid-stroke keeps going the old way during the
  pause, overrunning by a few hundred counts, then turns and speeds up again.

### Flow

Measured on 23 December 2026 on the bench branch, with cold mains running
through the valve and the K24 meter to an open drain. Closing in 2 % steps
from 30 %, with each step held for 10 s, gave these flows, timed from the
meter's [measured value](../k24/README.md#bench-behaviour):

| Requested | Feedback | L/min |
| --- | --- | --- |
| 28 % | 27.76 % | 8.81 |
| 26 % | 26.17 % | 8.23 |
| 24 % | 24.08 % | 7.24 |
| 22 % | 22.35 % | 5.95 |
| 20 % | 20.18 % | 4.89 |
| 18 % | 18.06 % | 3.30 |
| 16 % | 16.02 % | 1.96 |
| 14 % | 14.21 % | 1.02 |
| 12 % | 12.12 % | 0.24 |
| 11.5 % | 11.51 % | 0.03 |
| 11 % | 10.92 % | 0 |
| 10 % | 10.20 % | 0 |
| 8 % | 8.04 % | 0 |

The 11.5 % and 11 % rows are 20 s holds, each approached from 13.85 %.
Closing, the flow stops between 10.9 % and 11.5 %. Opening in `calibrate`'s
5 % steps, with about 3 s of settled readings each, the flow was 0 at 10 %,
0.7–0.9 L/min at 15 %, 4 at 20 %, 7 at 25 %, 9.5 at 30 %, 11–11.5 at 40 % and
about 12.5 from 60 % to 100 %, where the rest of the branch limits it. A
single move from 9.84 % to 13.85 % also started the flow, so opening, it
starts between 10 % and 14 %. Between 15 % and 25 %, closing gives the same
flow at about 1 % less opening. Nine tenths of the maximum comes by about
40–45 %, which leaves roughly 11–45 % for control; 25 % already passes more
than half.

## Simulation

The simulator copies the measured travel. A target in the drive's last
direction of travel takes effect at once. A reversal, and the first move
after start-up, waits 0.3 s while the drive keeps moving the old way. Speed
then rises toward 1,275 counts per second with a 0.85 s time constant and
stops exactly at the target. A full stroke takes about 9.0 s. Fitted to the
bench traces, this predicts the time to come within 1 % with an RMS error of
0.1 s. A write during the pause is acted on when the pause ends. At rest, the
simulator ignores targets within 110 counts. It acknowledges
communication-loss writes and reads them back as 0. It does not model
feedback noise, landing error or the offsets at the ends. Like the bench
valve, it stays silent on function 06 and holds its position until a target
is first written.

`Simulator::restart_valve_on_starts` makes a valve's next motor starts
restart its controller, as the bench valve's did on the USB-C supply. A start
is the first move, a move from rest or the turn after a reversal pause.
0.3 s into it, about 60 counts, the drive stops, the target reads `0x8000`
and the feedback reads 0 for 0.2 s. The next move pauses as after start-up.

Address writes take effect after the reply. The controller client keeps using
the default addresses, so readdressing is intended for direct simulator
testing.
