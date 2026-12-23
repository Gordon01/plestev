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
  valve too. A written target survives at least five minutes of bus silence.
- Feedback is signed and moves in steps of about 8 counts (0.08 %). At rest it
  flickers by one step.
- It acknowledges writes to `0x0010` and `0x0011`, alone or together, but both
  keep reading 0, and a valve left silent for 12 s held its position. There is
  no communication-loss fallback to rely on.

### Travel

Measured dry (no water, so no flow load) in December 2026 with `valve move`
and `valve watch`. Timestamps are reply arrivals, which lag the valve by about
0.1–0.2 s.

- **Response delay.** The feedback starts to move about 0.5 s after the
  target is written.
- **Speed.** The drive speeds up over about a second, then runs at about
  1,300 counts per second (13 % per second) and stops at the target without
  slowing down. Average speed therefore depends on the step: about 800 counts
  per second for a 10 % step, 1,000 for 25 %, 1,200 for 50 %.
- **Full stroke.** 0 to 100 % and back takes 9.06–9.21 s to come within 1 %,
  in both directions, against the datasheet's seven seconds per 90°. Typical
  step times are 1.6 s for 10 %, 3.0 s for 25 %, and 5 s for 50 %.
- **Dead band.** At rest, the valve ignores a target within 1 % (100 counts)
  of its feedback, however long it waits. Near 105 counts it sometimes starts
  after 1–4 s, once feedback noise pushes the error past the threshold. From
  110 counts it always moves.
- **Landing.** A move stops within about ±40 counts (0.4 %) of the target,
  once 60. Approaching from above lands about 25 counts lower than approaching
  from below, which is within the landing spread.
- **Ends.** 0 and 10,000 get no special treatment. A full close settles at 0
  to −24 counts and a full open at +20 to +28, but a short move to either end
  stops short of it: 2 % → 0 ended at +16 to +24, and 98 % → 100 % at
  9,987–9,995. Re-sending the same target does nothing, because of the dead band.
- **Retargeting.** A new target in the same direction takes over without a
  pause. A reversal keeps going the old way for about 0.4 s, covering 300–400
  counts, then turns and speeds up again.

## Simulation

The simulator copies the measured travel: a 0.5 s response delay, then speed
rising toward 1,300 counts per second with a 0.65 s time constant, stopping
exactly at the target. A full stroke takes about 8.8 s. A write during the
delay replaces the pending target without restarting the delay. At rest, it
ignores targets within 100 counts. It acknowledges communication-loss writes
and reads them back as 0. It does not model feedback noise, landing error or
the offsets at the ends. Like the bench valve, it stays silent on function 06
and holds its position until a target is first written.

Address writes take effect after the reply. The controller client keeps using
the default addresses, so readdressing is intended for direct simulator
testing.
