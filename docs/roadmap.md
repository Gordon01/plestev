# Roadmap

Open work, in the order it is expected to happen. Each item states why it
matters and what it is waiting for.

## Gateway

1. **Configuration tool.** `plestev gateway` and the service's `[gateway]`
   section read and apply the serial and Modbus settings. A reversible name
   change was verified on the bench before writes were confirmed by reading
   the block back; that read-back path has run only against the simulator and
   as `--dry-run` on the bench, so check the next real change with
   `plestev gateway show`. Still to do: compare a Wireshark capture
   of Vircom (search, open the settings, save one harmless change) with
   Plestev's packets, and decide whether to manage network settings.
2. **Web interface.** Port 80 accepts connections but serves nothing. Download
   the 2043 web page package with Vircom, as described in the
   [gateway notes](gateway/README.md#web-interface), then confirm that
   `http://192.168.1.200/` loads.

## Bench and calibration

3. **Valve travel.** Move the bench valve while watching the meter, and
   measure travel time against the datasheet's seven seconds per 90°. Flow
   readings now work alongside the valve's; see the
   [quiet time between units](gateway/README.md#quiet-time-between-units).
   Check that the meter answers (`plestev probe --flowmeter 51`), then step
   the valve with
   `plestev valve move --unit 71 --to N --flowmeter 51 --csv FILE`, and close
   it with `--to 0` at the end. Every sample then costs two requests, so for
   finer timing also repeat a full stroke without `--flowmeter`. The measured
   travel replaces the simulator's seven seconds (`FULL_TRAVEL_SECONDS` in
   `src/plestev-devices/src/a20.rs`) and informs the `valve move` defaults
   (`--timeout 20`, `--tolerance 1`, `--stable-for 0.5`). No hardware travel
   has been timed yet.
4. **Calibration.** Add a `calibrate` command that steps a valve through its
   range and records flow from its branch meter, producing a position-to-flow
   curve. Sweep up and down to measure hysteresis, average the readings at
   each step, fit a monotone curve, and record the dead zone and maximum flow
   in a TOML file the service can load. It must close the valve when it
   finishes, on any error and on Ctrl+C. A configurable valve travel time in
   the simulator keeps its tests fast.
5. **Hardware-in-the-loop tests.** Run the bench tests against real devices
   when `PLESTEV_HIL_ENDPOINT`, `PLESTEV_HIL_VALVE` and
   `PLESTEV_HIL_FLOWMETER` are set, and skip them otherwise: decode a probe,
   move the valve to 30 % and see the feedback follow, then close it.

## Hardware and control

6. **Inventory.** Identify the pressure transmitters and the temperature
   probes, and the installed device counts (the **TBD** entries in the
   [hardware inventory](hardware.md)).
7. **Bus timing.** Find out why a device ignores requests that follow the
   other device's reply too closely, and why Modbus Poll lost more meter
   replies than valve replies, with an oscilloscope or a bus sniffer. Check the
   RS-485 termination too; Waveshare's FAQ recommends removing the 120 Ω
   resistors on short buses. A shorter quiet time would speed up every poll.
8. **Client-side quiet time.** Research whether Plestev's Modbus client should
   enforce a delay between requests to different unit IDs, rather than relying
   only on gateway conflict detection. Compare reliability and latency against
   the gateway's 200 ms bus-idle setting, including concurrent clients and
   gateways that do not provide bus-idle enforcement; use the results to decide
   whether and how to implement it.
9. **Hardware control.** The service is simulation-only. Driving plumbing
   needs hardware register maps, independent hardware protections and a
   separate safety review. Its 400 ms Modbus timeout suits the simulator only;
   through the bench gateway a request can take 450 ms, or about 700 ms with
   another client polling.
