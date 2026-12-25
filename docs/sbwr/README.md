# SBWR temperature probe

A temperature-only probe, sold on
[AliExpress](https://aliexpress.ru/item/1005010337271457.html?sku_id=12000052028317845)
as SBWR, with an RS-485 Modbus RTU interface. Its only document is a protocol
sheet for the vendor's combined temperature and pressure transmitter, titled
温压一体式变送器RS485通讯协议 ("integrated temperature and pressure
transmitter RS485 communication protocol"). The sheet does not give the
range, accuracy, process connection or wiring, and its register map does not
match this probe. This page summarises the sheet and records what the bench
probe actually does. Where they disagree, follow the probe.

## Serial interface

- Modbus RTU over half-duplex RS-485, 8 data bits, no parity, 1 stop bit.
- Baud rates 1200, 2400, 4800, 9600, 19,200 and 38,400.
- Addresses 1–247.
- Function 03 reads and function 06 writes single registers. Every value is
  a signed 16-bit integer, with a separate register for its decimal places.
- The sheet lists exception codes 01 (invalid instruction) and 02 (invalid
  address).

## Registers

| Register | Protocol sheet | Bench probe |
| --- | --- | --- |
| `0x0000` | Address, 1–247 | 30 |
| `0x0001` | Baud code: 0 = 1200, 1 = 2400, 2 = 4800, 3 = 9600, 4 = 19,200, 5 = 38,400 | 3 (9600) |
| `0x0002` | Pressure unit | 0 |
| `0x0003` | Pressure decimal places, 0–4 | 1, matching `0x0004` |
| `0x0004` | Pressure | Temperature in 0.1 °C |
| `0x0005` | Pressure (listed twice); temperature in the sheet's example | 0 |
| `0x0006` | Temperature unit: 11 = °C, 12 = °F | 1000, constant: the element's resistance in ohms at 0 °C |
| `0x0007` | Temperature decimal places, 0–4 | The element's resistance in whole ohms, truncated |
| `0x0008` | Not listed | 0 |
| `0x0009` | Not listed | The element's resistance times `0x000a` / 1000, rounded |
| `0x000a` | Not listed | 4923, constant: counts of `0x0009` per kilohm |
| `0x000b` | Not listed | 6816, constant |
| `0x000c-0x000f` | Not listed | 0 |
| `0x0025` | Parity: 0 = none, 1 = odd, 2 = even | Not served |

The sheet's own worked example, from a level and temperature unit, reads
two registers from `0x0004` and gets `0x2710`, a level of 10,000 mm, then
`0x00f0`, 24.0 °C. So even the sheet places temperature at `0x0005`, not in
its listed temperature registers.

According to the sheet, only the address and the baud rate are writable. The
reply to a write comes at the old address and the old baud rate, and the new
value takes effect after it. Neither write has been tried on the probe.

## Bench behaviour

The bench probe is unit 30 at 9600 baud on the
[DR134](../dr134/README.md) bus, behind the [E810-R18 hub](../e810/README.md).
It was checked dry, in air, on 24 December 2026:

- It answers function 03 on `0x0000-0x000f` only. A read that reaches
  `0x0010` or beyond, including the parity register `0x0025`, gets exception
  03 (illegal data value), not the sheet's 02. Function 04 gets exception 01
  (illegal function).
- `0x0004` is the temperature. It read 25.6–26.5 °C at rest. Holding the tip
  in a hand raised it from 25.8 °C to 31.8 °C in about a minute. After the tip
  was released, it cooled to 29.3 °C over the next two minutes. `0x0007` and
  `0x0009` followed it, and the other registers did not change.
- `0x0006` and `0x0007` do not hold the unit and decimal codes the sheet
  lists. The wet runs below showed what they and `0x0009` hold. The meaning
  of `0x000b` is unknown.

## Wet behaviour

The [mixing runs](../mixing/README.md#results) of 25 December 2026 read the
probe 1,224 times between 19 and 53 °C, with water flowing past it and
standing:

- The sensor is a Pt1000 element. `0x0006` reads its resistance at 0 °C,
  1000 Ω. `0x0007` is its resistance in whole ohms, truncated, and `0x0009`
  is its resistance times 4.923, the constant in `0x000a` divided by 1000,
  rounded. The temperature in `0x0004` follows from the resistance by the
  IEC 60751 curve, R = 1000 (1 + 3.9083 × 10⁻³ T − 5.775 × 10⁻⁷ T²),
  within one 0.1 °C step. Only `0x0004`, `0x0007` and `0x0009` changed.
- The probe follows the water as a first-order lag with a time constant of
  about 11 s, whatever the flow from 2.7 to 12 L/min. It reaches 95 % of a
  step after about 33 s.

## Plestev support

`plestev-devices` models the probe in `sbwr`: the register map as the bench
probe serves it, a decoder that reads the temperature only under one decimal
place, and a simulated probe with the bench probe's exceptions and
resistance registers. The simulator serves the configured probe and gives it
the measured [mixing and lag](../mixing/README.md#results).
`plestev probe --temperature 30` decodes every register, naming the known
ones and printing the rest raw. The
[installation inventory](../../config.toml) records unit 30 as
`shower-mixed-temperature`, the shower's mixed-water probe. The service
still reads mixed-water temperature from the loopback simulator.

The model accepts the sheet's address and baud writes through function 06,
but they have not been tried on the probe. Treat it as read-only.
