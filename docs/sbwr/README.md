# SBWR temperature and pressure transmitter

An integrated temperature and pressure transmitter, sold on
[AliExpress](https://aliexpress.ru/item/1005010337271457.html?sku_id=12000052028317845)
as SBWR, with an RS-485 Modbus RTU interface. Its only document is a short
protocol sheet, titled 温压一体式变送器RS485通讯协议 ("integrated temperature
and pressure transmitter RS485 communication protocol"). The sheet does not
give the pressure range, accuracy, process connection or wiring. This page
summarises it and records where the bench probe disagrees with it. Where they
disagree, follow the probe.

## Serial interface

- Modbus RTU over half-duplex RS-485, 8 data bits, no parity, 1 stop bit.
- Baud rates 1200, 2400, 4800, 9600, 19,200 and 38,400.
- Addresses 1–247.
- Function 03 reads and function 06 writes single registers. Every value is
  a signed 16-bit integer. A decimal-point register says where its value's
  decimal point goes.
- The sheet lists exception codes 01 (invalid instruction) and 02 (invalid
  address).

## Registers

| Register | Protocol sheet | Bench probe |
| --- | --- | --- |
| `0x0000` | Address, 1–247 | 30 |
| `0x0001` | Baud code: 0 = 1200, 1 = 2400, 2 = 4800, 3 = 9600, 4 = 19,200, 5 = 38,400 | 3 (9600) |
| `0x0002` | Pressure unit (see below) | 0 |
| `0x0003` | Pressure decimal places, 0–4 | 1 |
| `0x0004` | Pressure | Temperature in 0.1 °C |
| `0x0005` | Pressure (listed twice); temperature in the sheet's example | 0, with no pressure applied |
| `0x0006` | Temperature unit: 11 = °C, 12 = °F | 1000, constant |
| `0x0007` | Temperature decimal places, 0–4 | 1099–1123, rises with temperature |
| `0x0008` | Not listed | 0 |
| `0x0009` | Not listed | 5414–5532, rises with temperature |
| `0x000a` | Not listed | 4923, constant |
| `0x000b` | Not listed | 6816, constant |
| `0x000c-0x000f` | Not listed | 0 |
| `0x0025` | Parity: 0 = none, 1 = odd, 2 = even | Not served |

Pressure unit codes: 0 = Pa, 1 = kPa, 2 = MPa, 3 = mmH₂O, 4 = mH₂O, 5 = bar,
6 = psi, 7 = atm, 8 = kgf/cm², 9 = mm, 10 = m, 13 = kN. Codes 9 and 10 are
level units, for the sheet's liquid-level variant.

The sheet's worked example reads two registers from `0x0004` on a level and
temperature unit. It returns `0x2710`, a level of 10,000 mm, then `0x00f0`,
24.0 °C, so its own example puts temperature at `0x0005`.

Only the address and the baud rate are writable. The reply to a write comes
at the old address and the old baud rate, and the new value takes effect
after it.

## Bench behaviour

The bench probe is unit 30 at 9600 baud on the
[DR134](../dr134/README.md) bus, behind the [E810-R18 hub](../e810/README.md).
It was checked dry on 24 December 2026, with nothing connected to its
pressure port:

- It answers function 03 on `0x0000-0x000f` only. A read that reaches
  `0x0010` or beyond, including the parity register `0x0025`, gets exception
  03 (illegal data value), not the sheet's 02. Function 04 gets exception 01
  (illegal function).
- `0x0004` is the temperature, not the pressure. It read 25.6–26.5 °C at
  rest. Holding the tip in a hand raised it from 25.8 °C to 31.8 °C within
  about a minute, and `0x0007` and `0x0009` rose with it. `0x0003`'s single
  decimal place matches it.
- `0x0005` read 0 throughout, consistent with gauge pressure and nothing
  applied. Which register carries pressure, and its unit and scale, remain
  unconfirmed until the probe sees water pressure.
- `0x0006` and `0x0007` do not hold the unit and decimal codes the sheet
  lists.

Plestev does not support this probe yet. Treat it as read-only, and do not
use any register as a pressure reading until it has been checked under
pressure.
