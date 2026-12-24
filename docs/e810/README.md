# CDEBYTE E810-R18 RS-485 hub

The E810-R18 from Chengdu Ebyte (CDEBYTE) is an isolated RS-485 repeater
with one master port and eight slave ports. On the bench it sits between the
[DR134 gateway](../dr134/README.md) and the meters and the
[SBWR temperature probe](../sbwr/README.md). The [Waveshare gateway](../gateway/README.md) bus
carries only the valves.

- [User manual](E810-R1x-User-Manual-EN-v1.0.pdf), v1.0, covers the
  E810-R12, R14 and R18 (2, 4 and 8 slave ports)

## From the manual

- **Isolation.** Power and signal are fully isolated between the master
  port and the slave ports. Isolation is photoelectric and rated 1.5 kV. ESD
  protection is 4 kV contact and 8 kV air. Surge protection is 1 kV
  differential mode and 2 kV common mode. The manual does not say whether
  the slave ports are isolated from one another.
- **Power.** 9–40 V DC, with over-current and reverse-polarity protection,
  through a terminal block or a 5.5/2.0 mm DC jack.
- **Serial.** 300–230,400 baud, including custom rates, with no
  configuration. Every channel and the master port must use the same rate.
- **Data path.** The hub is transparent. Master data goes to every slave
  port at once, and slave replies go back to the master one at a time. It
  does not arbitrate, so slaves must not transmit together. The Modbus
  gateway's polling keeps that true.
- **Load.** Up to 32 nodes per slave port.
- **Terminals.** 3.81 mm plug-in terminal blocks: `IN-485A/B/GND` for the
  master port, `CHn-485A/B` with shared `GND` for the slave ports, `PE` for
  earth, and the power input. Power ground does not connect to signal
  ground.
- **Wiring.** Daisy-chain the devices on each channel rather than wiring a
  star. Use shielded twisted pair, with stubs no longer than 10 m. Fit a
  120 Ω terminator across A and B at the farthest device. Connect cable
  shields to earth, not to the supply's negative.

## Bench use

The hub puts an isolation barrier between the DR134 and its devices, which
the valve bus lacks. It was fitted to test whether the valves'
[restarts](../a20/README.md#restarts) come through the meters' wiring; with
it in place both plumbed valves still restart at most double reversals.
Record which
device is on which channel, and how the hub is powered, once the bench is
rewired.
