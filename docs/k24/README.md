# K24 micro gear flowmeter

Agile Control Automation Technology Co., Ltd. K24 micro gear flowmeter with
an RS-485 Modbus RTU interface. Each outlet has one meter on its hot branch
and one on its cold branch.

- [K24 Micro Gear Flowmeter datasheet](./K24%20Micro%20Gear%20Flowmeter.pdf):
  0.1–50 L/min range, ±0.5% accuracy.
- [K24 Modbus Protocol](./K24%20Modbus%20Protocol.pdf): the holding-register
  map.

## Registers used by Plestev

Instantaneous flow is read with function 03 from registers `0x0017-0x0018` as
an unsigned big-endian 32-bit value in 0.01 L per time unit. Register `0x0019`
selects the unit: 0 means per minute and 1 means per hour. The client converts
to L/min.

The meters are read-only to Plestev. `plestev-devices` models the read side of
the map, and the simulated meter rejects writes with Illegal Function. Real
meters accept writes on the R/W registers.

## Bench behaviour

The bench meter is unit 51 at 9600 baud and reports flow per hour (`0x0019` =
1).

The meter does not answer reads of more than 25 registers, so the client reads
`0x0000-0x0016` and `0x0017-0x0019` separately. An unanswered request can stall
the bench gateway, so never send one (see
[gateway behaviour](../gateway/README.md#observed-behaviour)).

The clock at `0x0015` is an unsigned 32-bit count of seconds since 1970. The
bench meter's clock runs about six months behind real time. Because it ticks,
it shows whether a gateway served a fresh or a cached reading.

## Simulation

The simulator follows the holding-register map and encodings over Modbus TCP;
it does not emulate serial wiring or RTU CRC framing. Like the bench meter, it
reports flow per hour and stays silent on reads of more than 25 registers. It
provides:

- instantaneous and one-minute average flow;
- cumulative volume (shift accumulation and the measured value equal the total,
  because no shift reset is simulated);
- the timestamp, unit and identification registers.

It models ideal readings and does not inject sensor error.
