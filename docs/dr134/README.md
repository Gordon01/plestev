# PUSR USR-DR134 serial device server

The USR-DR134 is a DIN-rail serial device server from PUSR (Jinan USR IOT)
with one RS-485 port and one 10/100 Mbit/s Ethernet port. Its Modbus gateway
converts Modbus TCP to RTU, like the [Waveshare gateway](../gateway/README.md).
It is set up through its built-in web interface, which Plestev uses, the
EthernetTool setup software or AT commands.

- [Product page](https://www.pusr.com/products/Lipstick-Size-Serial-Device-Server.html)
  (USR-DR132/DR134)
- [User manual](https://www.pusr.com/uploads/20250124/57fbba66ef75af78cf72c900bc464d8d.pdf),
  sections 4.1–4.3 cover the Modbus gateway modes
- [Specification](https://www.pusr.com/uploads/20240416/7ac1d1cf166f027f4001075ae117e270.pdf)
- [EthernetTool V1.4](https://www.pusr.com/support/download/Setup-Software-EthernetTool-V1-4-Edge-computing.html),
  the Windows setup software the web interface refers to

The specification gives 5–24 V DC at 97 mA (5 V), 600–230,400 baud, up to 16
TCP clients in TCP server mode and −40–85 °C. The manual adds 1.5 kV
magnetic isolation on the Ethernet port and says nothing of isolation on the
RS-485 side.

## Bench settings

The bench unit is at `192.168.1.112` (DHCP), MAC `d4-ad-20-e2-f8-71`,
firmware V2.0.07 with web pages V4304. It is a TCP server on port 502 for up
to 4 clients and drops the oldest when another connects. Its serial side runs
at 9600 baud, 8N1, and its Modbus gateway is in multi-host mode with a
200 ms poll timeout, a 200 ms poll interval and no abnormal response (see
[Observed behaviour](#observed-behaviour)). It restarts itself after an hour
without network data.

It serves its own RS-485 bus, separate from the Waveshare's. Since 24
December 2026 this bus carries the K24 meters 50 and 51 and the
[SBWR temperature and pressure probe](../sbwr/README.md) 30, behind an
[E810-R18 isolated hub](../e810/README.md). Valve 70 moved to the Waveshare.
Before that, unit 70 was an A20-485 valve and unit 50 a K24 meter, both at
9600 baud, and the measurements below come from that layout. `probe` decodes
both register maps.

## Modbus modes

| Mode | Web interface | Behaviour, from the manual |
| ---- | ------------- | -------------------------- |
| `off` | Close | No Modbus gateway |
| `simple` | Modbus Simple Protocol Conversion | Converts each Modbus TCP request to RTU |
| `multi-host` | Modbus Multi Host Polling | Queues requests from several clients so that replies are not mixed up |
| `custom-polling` | Modbus Custom Polling | Polls up to five stored commands itself |
| `light-edge` | Light EDGE | Polls a point table and reports it as JSON |

The poll timeout is how long the gateway waits for a serial reply before it
sends the next request (at least 50 ms). The poll interval is the gap between
two requests. The web interface shows both only in the polling modes; whether
simple mode uses them has not been measured. An abnormal response answers a
request that the serial device leaves unanswered with a Modbus exception.

## Configuration

The web interface is HTTP/1.0 on port 80 (lwIP 1.3.1) with Basic
authentication; the factory login is admin/admin. EthernetTool finds units by
UDP broadcast with an undocumented protocol, and Plestev does not use it.

On the bench unit:

- Each settings page carries its current values as JavaScript variables after
  a server-side include marker (`<!--#portvars-->`, `<!--#mdsvars-->`,
  `<!--#sysvars-->`). Its form saves with `GET /<page>.cgi?<fields>`, and the
  reply is the restart page.
- A save sets every field it omits to zero or empty: `modbus.cgi?mdpi=100`
  alone turned Modbus off and the poll timeout to 0. Plestev therefore sends
  the whole form as read, with checkboxes only when ticked, as a browser
  does. A save of each page with nothing changed reads back unchanged.
- Saved values read back at once. According to the manual, a restart applies
  them and stores them in flash.
- `GET /manage.cgi?reset=1&rup=0&rfp=0` restarts the gateway without a reply.
  It stops answering about 0.5 s later and serves pages again about 3.5 s
  after the request. The restart drops every TCP client and clears the
  status page's counters.

### Command line

```sh
plestev gateway dr134 show --host 192.168.1.112  # identity, settings, clients
plestev gateway dr134 set --host 192.168.1.112 --mac d4-ad-20-e2-f8-71 \
    --mode multi-host --poll-interval-ms 200 --dry-run
```

`--host` also reads `PLESTEV_GATEWAY`. `--user` and `--password` default to
admin, and the password also reads `PLESTEV_GATEWAY_PASSWORD`. `--simulate`
uses an in-process gateway that starts with the bench pages, clears omitted
fields on a save, and drops connections for 3.5 s after a restart request.

`set` reads the pages, applies the settings and saves only the pages they
change. It reads them back and does not restart a gateway that did not keep
a save. It then restarts the gateway, waits until it stops answering, and
reads it until it reports the settings, for up to 20 s. With `--mac` it
refuses to write to another gateway. On the bench a write takes about 6 s.

Plestev changes only the settings below. It sends every other field back as
it read it, so the network settings, the work mode, the login and the edge
gateway settings still need the web interface.

| Setting | Values |
| ------- | ------ |
| `name` | up to 14 letters, digits, spaces, `-`, `_` or `.` |
| `modbus_port` | TCP port for Modbus clients |
| `baud` | 600 to 230,400 |
| `parity` | `none`, `even`, `odd`, `mark`, `space` |
| `data_bits` | 5 to 8, as the web interface offers; the specification lists 7 and 8 |
| `stop_bits` | 1 or 2 |
| `mode` | `off`, `simple`, `multi-host`, `custom-polling`, `light-edge` |
| `poll_timeout_ms` | 50 to 65,535 |
| `poll_interval_ms` | 1 to 65,535 |
| `abnormal_response` | `true` or `false` |

### At service start

```toml
[[gateways]]
id = "dr134"
modbus_endpoint = "192.168.1.112:502"
manage = true

[gateways.management]
model = "dr134"
host = "192.168.1.112"
mac = "d4-ad-20-e2-f8-71"
# user and password default to "admin"

[gateways.management.settings]
mode = "multi-host"
poll_interval_ms = 200
```

As with the [Waveshare](../gateway/README.md#at-service-start), gateway
management is independently opt-in with `manage = true`; it defaults to
disabled. The service attempts setup in the background and logs an error and
carries on if it cannot. This setting configures the gateway only; the control
loop remains connected to its local simulator.

## Observed behaviour

While the bench unit was examined, a client at `192.168.1.5` kept a
connection open and sent requests, and the status page's TX count for it
stayed at 0.

In simple mode the gateway forwards each request as soon as it arrives; the
100 ms poll interval it then had did not space them. Meter 50 ignored a read
sent at once after valve 70's reply. On 24 December 2026, a raw Modbus client
on one connection read the valve, waited, then read the meter, four times per
wait:

| Wait after the valve's reply | Meter reads answered |
| --- | --- |
| 0 ms | 0 of 4 |
| 50 ms | 3 of 4 |
| 100–500 ms | 19 of 20 |

The meter answered at once after its own reply, and the valve after either
unit's, so only the meter needs the quiet time. A few requests went
unanswered with no pattern: one of four meter reads 500 ms after the meter's
reply, and one of four first valve reads in a valve-then-valve pair. It
answered about 75 ms after the request and the valve about 30 ms, within the
poll timeout. `probe` and
`valve watch`, which read the meter straight after the valve, timed out on it
every time.

Switched to multi-host mode with a 200 ms poll interval, the gateway waits
200 ms after a reply before it sends the next request, so a meter read sent
at once after the valve's was answered about 270 ms later. All 56 pairs of
reads in both orders were answered, `probe` decoded both units and `valve watch`
sampled 20 pairs without a loss.
