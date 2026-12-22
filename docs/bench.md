# Hardware bench

The `plestev` subcommands talk to real A20-485 valves and K24 meters through a
Modbus TCP gateway, outside the control loop. Use `--endpoint HOST[:PORT]` or
`PLESTEV_ENDPOINT`; the port defaults to 502, and an IPv6 address with a port
needs brackets (`[::1]:502`). To try them without hardware, use `--simulate`
instead.

```sh
export PLESTEV_ENDPOINT=192.168.1.200
plestev probe --valve 71                       # decode every known register
plestev probe --flowmeter 51
plestev read --unit 51 --address 0x17 --count 3
plestev valve watch --unit 71 --samples 10     # sample without writing
plestev valve move --unit 71 --to 25 --csv move.csv
plestev write --unit 71 --address 0x10 --multiple 0
```

The `gateway` subcommands find, show and set up the serial gateway; see the
[gateway notes](gateway/README.md#configuration).

`valve move` writes the target, then samples until the feedback settles. It
leaves the valve at that target. In its CSV, `elapsed_s` counts from sending
the target to the valve reading; the flow is read straight after it. `write`
uses function 06 for a single value unless `--multiple` is given, and the
A20-485 needs `--multiple`.

The bench gateway serves alternating requests to the valve and the meter once
it enforces a quiet time on the bus (multi-host mode, 200 ms bus idle time).
Each request then takes 150–450 ms, so keep the default 1 s `--io-timeout-ms`.
`plestev probe --valve 71 --flowmeter 51` and
`plestev valve watch --unit 71 --flowmeter 51` check both units together.
If replies stop, the gateway's byte counters in `plestev gateway show` tell a
silent device from a lost request. See the
[rules for bench use](gateway/README.md#rules-for-bench-use).
