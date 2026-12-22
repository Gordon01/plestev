# Roadmap

Open work, in the order it is expected to happen. Each item states why it
matters and what it is waiting for.

## Gateway

1. **Configuration tool.** `plestev gateway` and the service's `[gateway]`
   section read and apply the serial and Modbus settings; a reversible name
   change was verified on the bench. Still to do: compare a Wireshark capture
   of Vircom (search, open the settings, save one harmless change) with
   Plestev's packets, and decide whether to manage network settings.
2. **Web interface.** Port 80 accepts connections but serves nothing. Download
   the 2043 web page package with Vircom, as described in the
   [gateway notes](gateway/README.md#web-interface), then confirm that
   `http://192.168.1.200/` loads.
3. **Alternating units.** The gateway serves one unit at a time, while Modbus
   Poll mostly manages both. Compare request timing with Modbus Poll, then try
   the multi-host modes with a wait of at least 262 ms, Vircom's minimum for
   9600 baud. Check the RS-485 termination too; Waveshare's FAQ recommends
   removing the 120 Ω resistors on short buses. Everything below that needs
   flow readings waits on this.

## Bench and calibration

4. **Valve travel.** Move the bench valve while watching the meter, and
   measure travel time against the datasheet's seven seconds per 90°. Do not
   move the valve until flow readings are reliable.
5. **Calibration.** Add a `calibrate` command that steps a valve through its
   range and records flow from its branch meter, producing a position-to-flow
   curve. Sweep up and down to measure hysteresis, average the readings at
   each step, fit a monotone curve, and record the dead zone and maximum flow
   in a TOML file the service can load. It must close the valve when it
   finishes, on any error and on Ctrl+C. A configurable valve travel time in
   the simulator keeps its tests fast.
6. **Hardware-in-the-loop tests.** Run the bench tests against real devices
   when `PLESTEV_HIL_ENDPOINT`, `PLESTEV_HIL_VALVE` and
   `PLESTEV_HIL_FLOWMETER` are set, and skip them otherwise: decode a probe,
   move the valve to 30 % and see the feedback follow, then close it.

## Hardware and control

7. **Inventory.** Identify the pressure transmitters and the temperature
   probes, and the installed device counts (the **TBD** entries in the
   [hardware inventory](hardware.md)).
8. **Hardware control.** The service is simulation-only. Driving plumbing
   needs hardware register maps, independent hardware protections and a
   separate safety review.
