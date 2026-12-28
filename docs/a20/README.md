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

The bench valves are units 70 and 71 at 9600 baud. Since 24 December 2026
they have the Waveshare bus to themselves; before that, each shared a bus
with its branch's meter.

- The valve never answers function 06, so use function 16
  (`Bus::write_registers`) even for a single register. An unanswered request
  can stall the bench gateway (see [gateway behaviour](../gateway/README.md#observed-behaviour)).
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
  calibration TOML was produced. The unset target was a
  [controller restart](#restarts).
- It acknowledges writes to `0x0010` and `0x0011`, alone or together, but both
  keep reading 0, even after writing 1,500 to `0x0011`. With a 5 s delay and a
  closing action written, a valve left silent for 12 s, and again for 15 s,
  held 30 %. There is no communication-loss fallback to rely on.
- After one valve acknowledges a function 16 write, the other ignores
  requests for up to about 200 ms, most of all after a write to `0x0010-0x0011`.
  Reads need no such gap. See [valves alone](../gateway/README.md#valves-alone).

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
  2.29–2.59 s. The pause follows the drive's last motion, not the
  controller's: after a [restart](#restarts), a close that reversed the drive
  paused, and an opening that continued it did not. It is probably slack in
  the gearing.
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

### Restarts

The controller sometimes restarts during a move. The target then reads
`0x8000` and the error status stays 0, the drive stops and holds where it
is, and re-sending the target moves the valve on. Restarts are most likely
when a move reverses both the drive's last motion and the controller's last
move, so avoid needless reversals. The restarted controller acts as if it
had last closed, while the drive keeps its last direction, so after a
restart the two can disagree. Later on 23 December
2026, with the water shut and the valve and meter on their own 24 V supply,
142 moves of at least 120 counts gave:

| Move | Controller | Drive | Restarts |
| --- | --- | --- | --- |
| Opening | reverses | reverses | 36 of 50 |
| Closing | reverses | reverses | 18 of 35 |
| Opening after a restart | reverses | continues | 1 of 21 |
| Closing after a restart | continues | reverses | 0 of 14 |
| Either | continues | continues | 0 of 22 |

Double reversals restarted it anywhere from 0 to 100 %, after steps of 5–20 %
and rests of 2–15 s, mid-stroke (5 of 9), and with no other bus traffic for
2.5 s (6 of 8). Writes within the dead band never did (0 of 11).

Of the 54 restarts seen, 32 came before any motion; when polled, the first
read, about 0.45 s after the write was sent, usually showed them. Another 17
came after 17–74 counts of motion from rest, all but one on openings, and
most showed by 0.87–1.23 s. The drive then ran on by up to about 160 counts
(median about 80) with the target already unset. Five came during a
mid-stroke reversal and stopped within about 66 counts.

At 4 of the 55 restarts, a read sent 0.22–0.73 s after the write went
unanswered for 1.5 s. The next read was answered and the gateway did not
stall. `valve move` and `calibrate` therefore read again after an unanswered
valve read, but stop at the third in a row, since a run of unanswered
requests can stall the gateway. They re-send a lost target as often as the
valve loses it and never count a read with an unset target as settled.
Away from the closed end, 18 of 50 restarts showed one read of feedback 0,
never two in a row; the next read, 0.06–0.33 s later, showed the real
position. Reads came about 0.23 s apart, which suggests the zero lasts
about 0.1 s.

Dry travel tests on the night of 22 to 23 December 2026, before water was
connected, saw no restart in 33 reversals. They used the same 12 V 1 A USB-C
to DC-jack cable that fed the valve, the meter and the gateway in the first
wet runs on 23 December. There, 3 of 7 motor starts restarted the controller
behind a 100 W charger, and 8 of 55 behind a 45 W one, about half of the
reversals among them. The valve and meter's own 24 V 2 A supply did not lower
the rate. A full stroke took 9.12 s on it, as on 12 V, so the drive regulates
its speed.

Later still, the operator fitted a 440 µF 50 V capacitor across the valve's
supply and moved the meter ahead of the valve. In 16 moves after that, 7 of 9
double reversals still restarted the controller, and so did 1 of 7 other
moves, a re-sent close after a restart while closing. One read went
unanswered again. No condensation showed on the valve, and to the ear a
restart sounds like a normal start that gives up after a moment.

That evening, a dry `calibrate` rehearsal with the water shut lost its target
once at its first opening and twice in its emergency close from 20 %, so a
re-sent close restarted the controller again. Re-sending the target each
time completed both moves, and the close was verified.

In the fifth and sixth wet calibration runs, later that evening, and the
eighth and ninth the next day, the controller restarted at all 8 double
reversals: the four first openings, the turns at 100 % and the fifth
run's emergency close. None of the other 146 moves restarted it. One
re-send recovered each lost target, except at the ninth run's turn, where
the target still read unset 1 s after the first re-send and a second held.

On 24 December 2026, the valve was taken off the plumbing and tested dry on
a table, with meter 51 still polled. It read target 100 %,
normal status and feedback 100.2–100.36 %. It then made 31 `valve move`
steps of 5–100 %, each one reversing the last, so all were double reversals,
with 3 s rests. Then came five mid-stroke reversals at 9–14 % opening, made
by stopping `valve move` about 2 s into each move. None restarted the
controller, lost its target or left a read unanswered. Reversals paused
0.75–1.25 s, and full strokes took 9.09 s, as before. Off the plumbing, the
restarts have stopped.

The cause is not known, but the supply alone is unlikely: the same cable ran
cleanly before the valve met water, and neither the 24 V supply nor the
capacitor helped. The restarts go on with the water shut and standing in the
valve, and stop once the valve is off the plumbing. The leading suspect is a
ground or leakage path through the water and pipework into the valve's
electronics. That path would join the valve's supply and RS-485 to the meter,
the gateway and their shared isolated supply. Moisture inside the sealed
actuator is less likely, because the valve ran cleanly on the table straight
after coming off the plumbing. Other candidates are a transient as the motor
driver reverses, the shock as the drive takes up its slack, and a firmware
fault on the reversal path. The
datasheet asks for 12–24 V DC, gives a 500 mA locked-rotor current and
forbids hot-plugging, so change supplies with the power off.

To test the ground path, the bench was rewired that evening: the valves
have the Waveshare bus to themselves, and the meters and probe sit on the
DR134 behind an [isolated hub](../e810/README.md). With both valves plumbed
and the water shut, each made 10 `valve move` steps between 0 and 100 %,
every one a double reversal, with 3 s rests. Valve 70 lost its target at 7
of 10 and valve 71 at all 10; re-sends lost it again 2 and 6 times. The
first unset read came 0.43–1.62 s after the write, and no read went
unanswered. Isolating the meters did not help, and valve 70, clean in 106
dry moves before it was plumbed, now restarts like valve 71. The plumbing
itself, rather than the meters' bus, is now the suspect.

On 25 December 2026, the four [mixing runs](../mixing/README.md#results)
moved both valves with water flowing through them. The controllers restarted
at 27 of 58 moves: 18 of 31 that reversed the last commanded move and 9 of
27 that continued it. Earlier, with the water shut, moves that continued
restarted almost never. These counts follow commanded directions only, since
a restart can leave the controller and drive disagreeing. Each restart showed
1.5–3.3 s after the step began, with reads about 1.4 s apart. Valve 70 always
took its target at the first re-send. Valve 71 lost it again at 8 moves and
needed two or three re-sends.

Later that day, under closed-loop control in the
[live bench trial](../mixing/README.md#live-bench-trial), the service re-sent
54 targets in 22 minutes. 14 came within 1.5 s of an
earlier re-send to the same valve; once, valve 71 needed five in a row.

The opt-in wet simulator draws once per effective target change, at the
start of motion rather than at an inferred point in the recorded poll
interval. It uses 18/31 for a reversal of the previous commanded direction
and 9/27 otherwise (also for the first move). It treats a resend separately:
valve 70 accepts it, and valve 71 has a roughly one-in-three chance of
losing it again, at most four times after the initial loss. This is a stress
profile for a water-connected run, including start and closure, not a
prediction of which write will be lost. It does not suppress bus replies.

### Valve 70

Unit 70 is a new DN20 valve for the hot branch with meter 50. These tests
ran with it on the [DR134 bus](../dr134/README.md). On 24 December 2026 it was not yet plumbed. It first
read an unset target, normal status and feedback of 10.16–10.24 %. It then made
106 dry moves with `valve move`, 26 of 5–100 % with about 20 double
reversals and two sweeps from 0 to 100 % and back in 5 % steps. It never
restarted, lost its target or left a read unanswered.

- **Speed.** It cruises at 1,120–1,170 counts per second, about a tenth
  slower than valve 71, and a full stroke takes 10.8–11.4 s to come within
  1 %. A 5 % step comes within 1 % in about 1.0–1.7 s.
- **Start.** Motion showed 0.27–0.81 s after the write was sent in
  same-direction moves (median 0.51 s), and 0.28–1.28 s in reversals (median
  0.6 s). Polling every 0.2–0.25 s does not resolve the pause.
- **Landing.** It stops short. In 5 % steps held for 2 s, openings stopped
  −120 to +16 counts from the target (median about −70) and closings −28 to
  +72 (median about +40). Three of 20 opening steps, and two of the earlier
  moves, stayed more than 100 counts short. This is within the dead band, so
  they never corrected. `calibrate` therefore accepts 150 counts.
- **Feedback.** At rest it holds within one 8-count step. While the valve
  moves, a reading sometimes jumps back by up to about 270 counts and the
  next one is back on course. 17 of the 26 moves showed one.

The opt-in simulator has separate dry and wet valve 70 landing profiles.
The dry profile uses representative opening/closing offsets (−70/+40 counts)
within the observed −120 to +72 range. Wet mixing holds landed nearer their
targets, so the wet profile uses smaller offsets. Both represent occasional
backward feedback jumps, without changing the actuator position for that
reading. Valve 71 uses its own smaller directional offsets. These approximations
are not a model of every landing or the exact timing of a feedback jump.

A dry `calibrate` rehearsal with the hot
branch's limits from [config.toml](../../config.toml) passed preflight and settled at 5–20 %,
including 14.25 % for 15 %. It then stopped at the 20 % proof point for lack of
flow and verified the close. It had no restart or unanswered read.

Once plumbed into the hot branch, on the Waveshare bus, it
[restarts](#restarts) at most double reversals, as valve 71 does.

On 25 December 2026 it was calibrated wet, with meter 50
([`valve-70.toml`](calibrations/valve-70.toml)). Opening, flow starts
between 14.9 % and 20.0 %; closing, it stops between 14.2 % and 17.1 %.
From 20 % to 41 % the closing curve runs 0.7–1.2 L/min above the opening
one, which is the same flow about 2 % further closed. Valve 71 shifts about
1 %. The flow levels at about 12.95 L/min from 50 % to 55 % in both
directions, rises to about 13.7 L/min by 65 %, and stays there to 100 %.
Closing through 53–62 %, the timed volume scattered by ±0.45 L/min, as
valve 71's did near 60 % (see [below](#valve-71-flow-bump)).

### Flow

Measured on 23 December 2026 on the bench branch, with cold mains running
through the valve, then the K24 meter, to an open drain. Closing in 2 % steps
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

The sixth calibration run swept the same branch from 0 to 100 % and back.
Opening, the flow was 0 at 9.9 % feedback and 0.69 L/min at 14.9 %; closing,
0.35 L/min at 12.9 % and 0 at 10.3 %. From 15 % to 35 % it rose by 0.5–0.6
L/min per 1 % of opening, to 11 L/min, then only slowly to 12.3 L/min, 98 %
of which came by 66 % opening. In the steep range, closing reached each flow
0.83–1.03 % lower in feedback than opening, and there the meter's
instantaneous and measured-value flows agreed within 0.15 L/min, so the
shift is the valve's own, probably slack in its gears. A run earlier that
day agreed with it within 0.1 L/min at 15 %, 20 % and 90–100 %, and within
0.35 L/min elsewhere.

The [eighth run](#calibration-runs), the next morning, timed
the measured value. Opening, it agreed with the sixth run within 0.18 L/min
from 15 % to 32 %, but read
10.24 L/min at 35 % against 11.02, both from steady windows; the cause is
not known. Closing in 3 % steps, it put the closing onset between 11.1 %
(no flow) and 14.1 % (0.77 L/min). It shifted 0.66–1.08 % between
directions from 1 to 8 L/min, and the largest gap between its fits,
0.79 L/min, came at 23 %, in the steep range.

The ninth run, that afternoon, agreed with the eighth within 0.15 L/min
opening from 15 % to 35 %, where it read 10.34 L/min, so the sixth run's
11.02 was the outlier. Closing, it agreed within 0.3 L/min. Its onsets fell
between 10.1 % and 15.0 % opening and between 11.0 % and 14.2 % closing, and
the largest gap between its fits, 0.66 L/min, again came at 23 %. Both
passes read 12.5–12.7 L/min near 60 %, two minutes apart, against a plateau
of 12.16 L/min. The eighth run did not show this bump.
Because the fit cannot fall with opening, it holds the opening curve at
12.27 L/min from 55 %.

#### Valve 71 flow bump

Replaying the ninth run's trace (`valve-71-1798109790-77376-0.csv`) separates
the two flow estimates. In the ten accepted windows at targets of 70 % or
more, timed volume averaged 12.13 L/min and the indicated flow averaged
12.17 L/min. Near the bump, these are the same estimates and the value
the calibration kept, all in L/min:

| Pass | Target | Timed volume | Mean indicated flow | Accepted flow |
| --- | ---: | ---: | ---: | ---: |
| Opening | 58 % | 12.69 | 12.26 | 12.69 |
| Opening | 63 % | 12.21 | 12.50 | 12.50 |
| Closing | 62 % | 12.53 | 12.40 | 12.53 |
| Closing | 59 % | 12.07 | 12.51 | 12.51 |

On the 58 % opening and 62 % closing steps, fitting a straight line to
all eight measured-volume samples in each window gives 12.66 and
12.64 L/min respectively. The excess is therefore not just a result of
which estimator was selected or which two samples were used. But the
indicated flow was still rising in both windows, and both volume estimates
use Modbus reply times. The trace cannot tell whether the excess is a
repeatable feature of the valve. On the wet bench, repeat longer holds near
58–63 % in both directions and above 70 %, and compare with independently
timed collected volume. The saved fit is unchanged.

On 26 December 2026, three live `mix` runs held valve 71 for 60 s at
each target, with hot at zero and the meters trusted rather than checked
against collected volume. The supply was stronger than in the ninth run.
Over each hold's last 40 s, in L/min:

| Pass | Target | Mean indicated flow | Timed volume |
| --- | ---: | ---: | ---: |
| Opening | 58 % | 14.45–14.47 | 14.41–14.47 |
| Opening | 60 % | 14.50–14.52 | 14.49–14.52 |
| Opening | 63 % | 14.57–14.62 | 14.57–14.69 |
| Reference | 71 % | 14.66 | 14.67 |
| Closing | 63 % | 14.57 | 14.54 |

Flow rose steadily with opening, and the two estimates agreed within
0.06 L/min except where the supply drifted during a hold. The first two
runs stopped at the then 15 L/min limit: once at a 75 % reference, and
once at 63 % as flow drifted from 14.73 to 15.04 L/min with the valve
still. The third was interrupted before the 60 % and 58 % closing holds.
No bump appeared on 60 s holds, which points to the ninth run's short,
still-rising windows rather than the valve. In the third run the
controller lost its target once on the move to 50 % and twice in a row
on the reversal from 71 % to 63 %, each re-sent.

### Calibration runs

Wet `calibrate` runs on the bench, cold mains through each valve and its
K24 to an open drain. Restarts at double reversals and the K24's lagging
instantaneous flow shaped the tool; see [Restarts](#restarts) and the
[K24 notes](../k24/README.md#bench-behaviour).

| Valve | Run | Date | Outcome |
| --- | --- | --- | --- |
| 71 | 1–3 | 23 Dec 2026 | Stopped on controller restarts: twice at the first 5 % step, once at the first closing step after a full opening. Each closed with no flow and no TOML. Their flow limits compared readings 60 times too low ([K24 scale](../k24/README.md#registers-used-by-plestev)). |
| 71 | dry | 23 Dec 2026 | Water shut. Re-sent three lost targets, two in its emergency close, stopped at the 20 % proof point for lack of flow and verified the close. |
| 71 | 4 | 23 Dec 2026 | Recovered a lost target at 5 %, then timed out at 20 % closing: flow held at 4.05–4.10 L/min, but every window's feedback spread (17–25 counts) exceeded the then 16-count limit. Its emergency zero write got meter 51's read reply (transaction 1107, `[0, 410, 1]`) as its acknowledgement; the close was not verified. |
| 71 | 5 | 23 Dec 2026 | Stopped at the 20 % proof point. The measured value rose a steady 3.2 L/min while the instantaneous flow crept from 2.17 to 3.30 L/min over 19 s and never settled. |
| 71 | 6 | 23 Dec 2026 | First complete sweep: 332 s, 43 L, 47 points. Averaging the lagging instantaneous flow put 0.98 L/min of hysteresis at 43 %; its TOML was not kept. |
| 71 | 7 | 24 Dec 2026 | Stopped in preflight without a write: target unset, feedback 70.5 %. |
| 71 | 8 | 24 Dec 2026 | Timed the measured value with 3 % closing steps: 483 s, 70 L, 51 points ([archived TOML](https://github.com/Gordon01/plestev/blob/9a3c0f481e23906f171cffaf9523cf682863cf1e/docs/a20/calibrations/valve-71.toml)). Plateau points scattered by ±0.3 L/min, so no plateau was found. |
| 71 | 9 | 24 Dec 2026 | Took the steady mean reading where the measured value confirmed it (25 of 51 points): 443 s, 62 L. Plateau at 12.26 L/min; 100 % demand commands 6797 counts. Largest hysteresis 0.66 L/min at 23 %. Kept as [`valve-71.toml`](calibrations/valve-71.toml). |
| 70 | 1 | 25 Dec 2026 | Upstream shutoff partly open: flow levelled near 4.65 L/min, jumped to 12.9 when it was opened mid-run; interrupted at 87 % and closed cleanly. |
| 70 | 2 | 25 Dec 2026 | 379 s, 55 L, 50 points, one unanswered meter read; restarts only at the two double reversals. Plateau at 13.66 L/min; 100 % demand commands 6612 counts. Largest hysteresis 1.17 L/min, from its [2 % direction shift](#valve-70). Kept as [`valve-70.toml`](calibrations/valve-70.toml). |

### Shut position

The wet sweeps found volume growth near 17 % hot and 14 % cold on the way
down, and none at the next closing holds near 14 % hot and 11 % cold.

On 26 December 2026, a supervised cold-only trial held valve 71 at a 5 %
target, approached from 20 %, with hot at zero. Over a 45 s catch its
feedback read 4.59–5.00 %, meter 51 read 0.00 L/min on all 82 samples with
unchanged volume, and the operator's container stayed empty; its detection
limit was not recorded. The meter counted 59 mL on the opening check before
the hold and 43 mL on the reopening check after it. Every move of the
retry (20 %, 5 %, 20 %, zero) lost its target once and needed a re-send;
none was lost during the hold.

Replaying three normal service Stops gave hot/cold closing-edge candidates
of 13.8 % / 9.2 %, 9.2 % / 0 % and 6.3 % / 2.9 % after the 3 % margin. The
service learns its parking positions from such candidates; see the
[README](../../README.md#run-on-mac-with-home-assistant-on-wsl).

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

`Simulator::restart_valve_on_reversals` makes a valve's controller restart at
each of its next moves that reverse both the drive's last motion and the
controller's last move. A restart comes as the reversal pause ends, before
any motion: the drive stops, the target reads `0x8000`, and the feedback
reads 0 for 0.1 s. The restarted controller, like one just started, acts as
if it last closed, while the drive keeps its direction. A re-sent opening can
therefore restart it again, and a re-sent close cannot, but still pauses.
Restarts after motion has started and the drive running on are not modelled.
`Simulator::leave_valve_reads_unanswered` leaves a valve's next reads
unanswered, independently of restarts.

Address writes take effect after the reply. The controller client keeps using
the default addresses, so readdressing is intended for direct simulator
testing.
