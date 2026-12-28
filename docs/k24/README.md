# K24 micro gear flowmeter

Agile Control Automation Technology Co., Ltd. K24 micro gear flowmeter with
an RS-485 Modbus RTU interface. Each outlet has one meter on its hot branch
and one on its cold branch. The meters run on internal batteries, so they
cannot be power-cycled.

- [K24 Micro Gear Flowmeter datasheet](./K24%20Micro%20Gear%20Flowmeter.pdf):
  0.1–50 L/min range, ±0.5% accuracy.
- [K24 Modbus Protocol](./K24%20Modbus%20Protocol.pdf): the holding-register
  map.

## Registers used by Plestev

Plestev reads with function 03. Two-register values are unsigned big-endian
32-bit numbers. Where the bench meter disagrees with the protocol document,
Plestev follows the meter:

| Registers | Value | Bench meter | Protocol document |
| --- | --- | --- | --- |
| `0x0009-0x000a` | Measured value, the display's resettable single count | 0.001 L | 0.001 L |
| `0x000b-0x000c` | Shift total | Stays 0 | 0.001 L |
| `0x000d-0x000e` | Total | 0.01 L | 0.001 L |
| `0x000f-0x0010` | Average flow over one minute | Unknown, read only at rest | 0.01 per time unit |
| `0x0015-0x0016` | Clock | Seconds since 1970 | Seconds since 1970 |
| `0x0017-0x0018` | Instantaneous flow | 0.01 L/min | 0.01 per time unit |
| `0x0019` | Time unit | 1, with the display in L/min | 0 = minute, 1 = hour |

Plestev decodes flow only under time-unit code 1, as L/min. It rejects any
other code until that code has been checked on a meter, and it reports the
shift total and the average flow raw.

The meters are read-only to Plestev. `plestev-devices` models the read side of
the map, and the simulated meter rejects writes with Illegal Function. Real
meters accept writes on the R/W registers.

## Bench behaviour

The bench meter is unit 51 at 9600 baud, set to litres (unit code 3),
coefficient 1000 and correction pulse 10000. It shared the Waveshare's bus
with valve 71 for these measurements. Since 24 December 2026, meters 50 and
51 are on the DR134 behind an [isolated hub](../e810/README.md).

Three registers and a bucket agree on the scales above. During a 172 s hold at
30 % valve opening, the instantaneous flow read 9.45–9.57 L/min, the measured
value rose at 9.51 L/min and the total at 9.51 L/min. A bucket filled for 60 s
at that opening held about 10 L. The shift total stayed 0 while about 73 L
flowed.

The instantaneous flow lags the measured value, by an amount that varies
from step to step. Over 10 s after the valve closed in from 16 % to 14 %, it
fell from 1.80 to 1.36 L/min while the measured value rose at 1.02 L/min; at
12 % it fell from 1.13 to 0.55 L/min against 0.24 L/min. In the fifth
calibration run, just after the bench had stood idle, it crept up like a
first-order lag with a time constant of about 6 s: at 20 % opening it rose
from 2.17 to 3.30 L/min over 19 s, while the measured value rose at a steady
3.2 L/min from the first reading. In the sixth run the same steps, from 15 %
to 29 %, caught up within a poll, but above 43 % it fell behind again, as if
with a 10 s time constant. By that run's turn the reading's integral was
0.43 L behind the measured value, and it gave 0.31 L back while closing, so
it reads low while flow rises and high while it falls. Over the whole run
the two agreed to 0.3 %, 43.01 L against 43.13 L, so their scales match.
When the flow stops the reading drops to 0 within a poll.

Time the measured value instead, as `calibrate` does at every flow. It
advances in steps of about 3.1 mL. Over the sixth run's 332 s, the meter's
replies kept within 0.04 s of its own clock on average, but single replies
are not that steady. In the eighth run, at a steady 12.2 L/min, the measured
value rose 0.163 L between polls with a spread of 0.0025 L, less than a
pulse, while the time between the meter's replies ranged from 0.69 to
0.92 s. Timed by replies, 5.6 s windows on the plateau scattered with a
standard deviation of 0.18 L/min, against 0.06 L/min for the mean
instantaneous flow over the same samples; a least-squares slope over each
window's samples brought it to 0.13 L/min. So at steady high flow the
instantaneous flow is the quieter reading, and the measured value is the
unbiased one while flow changes. Single reply times strayed up to 0.08 s
from a straight-line fit of the measured value against them. A lagging
reading is still moving: across the eighth run's windows the late half's
mean reading differed from the early half's by at most 0.025 L/min where the
flow was steady, and by 0.066–0.26 L/min where the reading lagged the
measured value. `calibrate` therefore reports the mean instantaneous flow
when it moved at most 0.05 L/min between halves and the measured value's
rate confirms it within one pulse and 0.1 s at each end. Replayed on the
eighth run, 38 of its 55 windows qualify, the plateau scatter falls to
0.06 L/min and both passes find a plateau.

Meter 50, on the hot branch, sometimes stops counting while water flows. In
a `calibrate` run on 24 December 2026 it measured 12.7 L/min at 50 %
opening. One poll after the valve reached 55 %, it read 0 L/min and its
total and measured value stopped, while water still ran visibly through the
branch. Its clock kept ticking and it answered every read. It counted one
more pulse while the valve closed. In the next run, one read of its
registers went unanswered at 15 %, before any flow. Afterwards, with the
valves closed, 20 polls each of meters 50 and 51 all came back.

It then stopped counting altogether. A later `calibrate` run read no flow at
5–20 % and stopped at the 20 % proof point, where earlier runs had measured
0.73 L/min. Held at 30 % for a minute, with a steady stream at the drain, the
meter read 0 L/min on its own display and over Modbus, and its total stayed
at 27.57 L. Its clock kept ticking. Once, a read went unanswered, its clock
skipped 6 s and its measured value fell from 16.863 L to 0 with the total
unchanged, as if it had restarted. Meter 51, idle on the same hub, also left
one read unanswered. So the meter itself no longer senses flow; the bus has
a separate, rarer fault.

Opened, the meter showed why: pieces of its gasket had fallen into the gears
and jammed them. They turned only when forced with a screwdriver. Water
still passed the stalled gears, so a jammed K24 reads 0 under flow instead
of blocking it, and the first dropout at 55 % was most likely the first
piece arriving.

The meter was taken apart, the debris removed and the gears freed. It passed a
bucket check after the repair and is trusted for bench work. The bench was
taken off the water on the evening of 24 December and is now functional again.

The meter does not answer reads of more than 25 registers, so the client reads
`0x0000-0x0016` and `0x0017-0x0019` separately. An unanswered request can stall
the bench gateway, so never send one (see
[gateway behaviour](../gateway/README.md#observed-behaviour)).

The clock at `0x0015` is an unsigned 32-bit count of seconds since 1970. The
bench meter's clock runs about six months behind real time. Because it ticks,
it shows whether a gateway served a fresh or a cached reading.

### Baud rate

The meter keeps to the protocol document's 1200–9600 baud range. On 25
December 2026, meter 51 was sent function 16 writes of its baud rate at
`0x0001-0x0002` through the DR134, dry:

| Value written | Reply | Afterwards |
| --- | --- | --- |
| 9600, its current rate | From unit 1, not 51 | Still answers at 9600 |
| 19,200 | None | Still answers at 9600; register reads 9600 |
| 38,400 | None | Still answers at 9600; register reads 9600 |
| 4800 | None at 9600 | Answers only at 4800; register reads 4800 |
| 9600, from 4800 | None at 4800 | Answers at 9600 again |

So a valid rate applies at once, and no reply comes at the old rate. A rate
above 9600 is dropped without a reply. The meters run on batteries and cannot
be power-cycled, so a rate the meter refuses can never take effect at a
restart. The acknowledgement of a write that keeps the rate carries slave
address 1, as in the protocol document's example, so `plestev write` reports
a header mismatch even though the write succeeded. Function 16 to the unit
price at `0x0011` went unanswered, while function 06 there was acknowledged
from unit 51.

Because both meters share the DR134 bus with the SBWR probe, that bus stays
at 9600. A faster bus would only shorten the wire time anyway: at 9600 and a
200 ms poll interval, a two-register read of meter 51 took a median 269 ms
and at least 76 ms, most of it the interval. Shortening the
[DR134 poll interval](../dr134/README.md#poll-interval) to 50 ms brought the
median to about 117 ms.

## Simulation

The simulator follows the holding-register map over Modbus TCP, with the bench
meter's encodings and configuration; it does not emulate serial wiring or RTU
CRC framing. Like the bench meter, it reads time unit 1, keeps the shift total
at 0 and stays silent on reads of more than 25 registers. It provides:

- instantaneous flow;
- a one-minute average flow, encoded like the instantaneous flow, as the
  protocol document suggests; the bench meter has not confirmed it;
- the measured value and the total, which stay equal because no reset is
  simulated and count whole 3.1 mL pulses;
- the timestamp, unit and identification registers.

Its instantaneous flow follows the real flow with a 6 s time constant, as the
bench meter's did after the bench stood idle, and reads 0 as soon as the flow
stops. The opt-in cold-meter calibration profile uses a 10 s time constant
above 11.3 L/min (about 43 % on valve 71 at calibration strength). Below
that flow it starts at 6 s and can catch up within a poll after sustained
flow. The 12 s transition to a fast response is an approximation, not an
identified firmware state. Neither regime alters the pulse volume or the
time at which zero flow is reported. The simulator can also copy meter
50's faults: a dropout (flow reads 0 and volumes stop while the clock
ticks and reads are answered) and unanswered reads.
