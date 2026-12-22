# A20-485 proportional valve

Motorised valve with an RS-485 Modbus RTU interface, Version C register map.
Each outlet has a hot and a cold valve.

- [A20-485 datasheet](./A20-485%20Valve.pdf): up to seven seconds for 90°
  travel.

## Version C holding registers

| Address | Access | Value |
| --- | --- | --- |
| `0x0000` | R/W | Unit ID (1–254; must not already be in use) |
| `0x0001` | R/W | Target position (0–10,000 for 0–100%; reads `0x8000` until first written) |
| `0x0002` | R/W | Error status (0 normal, 1 stalled; stalls hold position) |
| `0x0003` | R | Actual position (same scale as target, signed: a closed valve reads slightly below zero) |
| `0x0010` | R/W | Communication-loss delay in seconds (0 disables, the default) |
| `0x0011` | R/W | Target position after communication loss (same scale as target) |

Successful requests to a valve reset its communication-loss timer. On expiry,
the valve moves toward the preset target.

## Bench behaviour

The bench valve is unit 71 at 9600 baud, on the same RS-485 bus as the bench
flowmeter.

- The valve never answers function 06, so the client writes with function 16,
  even for a single register. An unanswered request can stall the bench gateway
  (see [gateway behaviour](../gateway/README.md#observed-behaviour)).
- The target reads `0x8000` until it is first written. This was seen at first
  contact and again after a gateway reboot.
- Feedback is signed. A closed valve reads a few counts below zero, between
  about −8 and −24.
- Travel time has not been measured on the bench yet.

## Simulation

The simulator takes seven seconds to go from fully closed to fully open. Like
the bench valve, it stays silent on function 06 and holds its position until a
target is first written.

Address writes take effect after the reply. The controller client keeps using
the default addresses, so readdressing is intended for direct simulator
testing.
