# Roadmap

Open work, in the order it is expected to happen. Each item states why it
matters and what it is waiting for.

## Gateway

1. **Configuration tool.** `plestev gateway waveshare` and the service's `[gateway]`
   section read and apply the serial and Modbus settings. A reversible name
   change was verified on the bench before writes were confirmed by reading
   the block back; that read-back path has run only against the simulator and
   as `--dry-run` on the bench, so check the next real change with
   `plestev gateway waveshare show`. A [capture of Vircom](gateway/README.md#configuration)
   showed nothing Plestev's packets need to copy. Still to do: decide whether
   to manage network settings.
1. **USR-DR134 bus.** `plestev gateway dr134` and `model = "dr134"` read and
   set the [USR-DR134](dr134/README.md) over its web interface; a reversible
   poll interval change ran on the bench unit, through its restart. Valve 70
   and meter 50 are identified on its bus, which, like the Waveshare's, needs
   a quiet time: multi-host mode with a 200 ms poll interval. Still to do:
   check valve 70's travel and flow before calibrating it.

## Bench and calibration

3. **Wet calibration.** The [bench command](bench.md#valve-calibration)
   produces a CSV trace, directional fits and a compromise inverse lookup
   in simulation. On the
   bench, three live runs [stopped](bench.md#before-a-live-run) when the
   valve's controller restarted and lost its target, and they compared their
   flow limits with readings 60 times too low. Scripted moves measured the
   [flow curve](a20/README.md#flow) instead: the closed valve seals, since
   flow stops at about 11 %. `valve move` and `calibrate` now re-send a lost
   target as often as the valve loses it, and read again after up to two
   unanswered valve reads in a row. A dry rehearsal on the bench re-sent
   three lost targets, two of them in its emergency close, and verified the
   close. The [fourth wet run](bench.md#before-a-live-run) then timed out
   on feedback jitter at 20 % closing, and a mismatched Modbus reply
   prevented verification of the emergency close. Calibration now varies
   measurement density, skips unsupported samples when it is safe, and
   verifies closure after retrying an ambiguous zero acknowledgement. The
   fifth run stopped because the meter's instantaneous flow lagged, and the
   sixth completed the first full sweep, but its lagging means and coarse
   closing steps overstated the hysteresis. Calibration now times the
   meter's measured value and refines the closing pass wherever the opening
   flow changed. The [eighth run](bench.md#before-a-live-run) recorded its
   largest hysteresis, 0.79 L/min, in the steep range. Timing noise of about
   ±0.3 L/min on the plateau kept it from finding a plateau, so its table
   reaches full open at 100 % demand. Points now take the meter's mean
   instantaneous flow when it holds still and the measured value confirms
   it, and the [ninth run](bench.md#before-a-live-run) found the plateau on
   the bench, at 12.26 L/min from about 68 %, with its largest hysteresis,
   0.66 L/min, at 23 %. The command now picks up limits from
   a configured physical branch and saves traces and calibrations automatically.
   It reports calibration stages and settled measurements directly, with
   recovered retries kept in the trace by default.
   Still to do: find out why both passes of the ninth run read about
   0.35 L/min above the plateau near 60 %. Service loading of calibration
   data remains separate work.
1. **Valve restarts.** The bench valve's controller
   [restarts](a20/README.md#restarts) at more than half of its reversals, but
   never did in dry tests before water was connected. Its own 24 V supply, a
   440 µF capacitor and moving the meter ahead of it did not help, no
   condensation showed, and a restart sounds like a normal start that gives
   up. **Waiting:** a spare A20 on the same wiring and supply, which the
   operator can fit later: if it does not restart, this valve is faulty.
   Draining the bench valve and letting it dry out before testing it again
   would show whether moisture causes the restarts.
1. **Hardware-in-the-loop tests.** Run the bench tests against real devices
   when `PLESTEV_HIL_ENDPOINT`, `PLESTEV_HIL_VALVE` and
   `PLESTEV_HIL_FLOWMETER` are set, and skip them otherwise: decode a probe,
   move the valve to 30 % and see the feedback follow, then close it.

## Hardware and control

6. **Inventory.** Identify the pressure transmitters and the temperature
   probes, and the installed device counts (the **TBD** entries in the
   [hardware inventory](hardware.md)).
1. **Bus timing.** Find out why a device ignores requests that follow the
   other device's reply too closely, and why Modbus Poll lost more meter
   replies than valve replies, with an oscilloscope or a bus sniffer. Check the
   RS-485 termination too; Waveshare's FAQ recommends removing the 120 Ω
   resistors on short buses. A shorter quiet time would speed up every poll.
1. **Client-side quiet time.** Research whether Plestev's Modbus client should
   enforce a delay between requests to different unit IDs, rather than relying
   only on gateway conflict detection. Compare reliability and latency against
   the gateway's 200 ms bus-idle setting, including concurrent clients and
   gateways that do not provide bus-idle enforcement; use the results to decide
   whether and how to implement it.
1. **Hardware control.** The service is simulation-only. Driving plumbing
   needs hardware register maps, independent hardware protections and a
   separate safety review. Its 400 ms Modbus timeout suits the simulator only;
   through the bench gateway a request can take 450 ms, or about 700 ms with
   another client polling. The controller's cold-flow proof (2 s) and stop
   (10 s) timeouts were raised to fit the measured valve travel, so the
   review must check them against real flow. The proof is already too short
   for the simulated meter, whose reading creeps up to a new flow as the
   bench meter's did after an idle bench (see [K24 notes](k24/README.md)):
   it trips "cold flow was not established", so the three service
   simulation tests are ignored. Bench run 6 also put the cold branch's
   first flow between 10 and 15 % opening, well past the 2 % the proof
   assumes. The proof should wait for the measured value to rise, or for as
   long as the calibrated onset and the meter's lag need; the tests then
   need about 30 s to settle. A valve at rest ignores
   corrections of about 1.1 % or less, which is 0.55–0.65 L/min in the cold
   branch's steep range, 15–35 % opening, so the control loop must tolerate
   that dead band. There, closing also reaches each flow about 0.85 % lower
   in opening, so the same target passes about 0.5 L/min more when
   approached from above. The valve has no working
   communication-loss fallback, so a lost service leaves valves where they
   are. Its controller also restarts and forgets its target at more than half
   of the valve's reversals, so the control loop should avoid needless
   reversals, for example with hysteresis; rewrites within the dead band never
   restarted it. The service rewrites every target each period, so a lost
   target returns within a period, but it never reads targets back and does
   not notice the restart.
