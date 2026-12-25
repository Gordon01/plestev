# Waveshare RS232/485/422 TO POE ETH (B) gateway

The gateway bridges Plestev's Modbus TCP client to the RS-485 Modbus RTU
field bus. It is a rebadged ZLAN serial device server (firmware V1.523 on the
bench), so ZLAN's Vircom tool and documents apply to it.

- [Product wiki and FAQ](https://www.waveshare.com/wiki/RS232/485/422_TO_POE_ETH_%28B%29)
- [User manual v1.33](https://files.waveshare.com/upload/4/4d/RS485-to-eth-b-user-manual-EN-v1.33.pdf),
  sections 7.2–7.5 cover the Modbus gateway modes
- [Parameter block and serial command protocol](https://files.waveshare.com/wiki/RS485-TO-ETH-B/Manual/RS485%20TO%20ETH%20code%20Serial%20port%20modification%20parameters%20and%20hardware%20TCPIP%20protocol%20stack.docx)

## Bench settings

The bench gateway is at `192.168.1.200` and serves Modbus TCP on port 502. Its
serial side runs at 9600 baud, 8N1, the A20-485 valves' fixed rate. Since 24
December 2026 its RS-485 bus carries only valves 70 and 71, and the meters
are on the [DR134](../dr134/README.md). Before that, valve 71 and K24 meter
51 shared it, and the measurements below come from that layout.

It converts Modbus TCP to RTU in multi-host mode with a 512 ms multi-host
wait, a 200 ms bus idle time and a 3 ms packet interval. The bus idle time
lets clients alternate between units: the valves read each other's replies
fine, but ignore requests soon after the other valve's write; see
[quiet time between units](#quiet-time-between-units) and
[valves alone](#valves-alone).

## Configuration

Vircom configures the gateway over UDP port 1092 (manual section 9), and
Plestev speaks the same protocol. The packet layout comes from the parameter
document above and from
[VirCom-KF5O](https://github.com/mikeg-dal/VirCom-KF5O), an open-source port
of Vircom 5.68. Each packet is `5A 4C` ("ZL"), a command byte and the 167-byte
parameter block:

| Command | Meaning |
| ------- | ------- |
| `00` | Search, unicast or broadcast; Plestev sends an all-zero block |
| `01` | Parameters, the answer to a search |
| `02` | Write: replaces the whole block, then the gateway restarts |
| `04` | Sent by Vircom; never answered, purpose unknown |
| `0C` | Refused, when changes need a key (from VirCom-KF5O; not seen on the bench) |
| `11`, `12` | Web page download and its acknowledgement; see [web interface](#web-interface) |

On the bench gateway:

- A unicast search is answered in about 150 ms. Broadcasts to
  `255.255.255.255` and `192.168.1.255` are answered too.
- A write gets no reply. The gateway stops answering searches for about 2.6 s
  while it restarts, then reports the new block. Only the bytes the write
  changed differ, and Modbus TCP works again afterwards.
- The gateway ignores a write whose device ID (`28-82-C7-34-23-DE`, not the
  MAC address) is not its own, so every write starts from a fresh read.
- The "key to modify" flag (bit 2 of `0x6E`, `key_required` in `show`) is
  clear. Plestev cannot send a key, so it refuses to write when the flag is
  set instead of waiting for a `0C` refusal.

A capture of Vircom searching, opening the settings and downloading web
pages showed it doing a few things differently. None of them matter to the
gateway:

- Its searches are broadcast and their blocks hold varying non-zero bytes. The
  gateway answers them in about 40 ms, as it answers Plestev's zero-filled
  ones.
- It broadcasts every write to `255.255.255.255` twice, about 30 µs apart.
  Plestev sends one write to the gateway's address, which the bench gateway
  applies just as well.
- Its writes clear the two byte counters; the restart clears them anyway.
- It also sends command `04` to the gateway's address, apparently when the
  device settings are opened, with a block that is neither the search nor the
  parameters. The gateway does not answer.

### Command line

```sh
plestev gateway waveshare discover                   # broadcast a search
plestev gateway waveshare show --host 192.168.1.200  # identity, settings, counters
plestev gateway waveshare set --host 192.168.1.200 --device-id 28-82-C7-34-23-DE \
    --mode multi-host --multi-host-wait-ms 512 --bus-idle-ms 200 --dry-run
```

`--host` also reads `PLESTEV_GATEWAY`. `--simulate` uses an in-process
gateway that starts with the bench parameters and, like the bench gateway,
never answers a write and stays silent for 2.6 s while it restarts.

`set` reads the gateway and applies the settings to the block it read. It
writes only if that changes a byte, and `--dry-run` lists the changes without
writing. Since the write gets no reply, `set` then reads again until the
gateway reports the settings, for up to 15 s. With `--device-id` it refuses to
write to another gateway.

Plestev changes only the settings below. It sends every other byte back as it
read it, so the IP address, work mode and anything else still need Vircom.

| Setting | Values |
| ------- | ------ |
| `name` | up to 9 printable ASCII characters |
| `modbus_port` | TCP port for Modbus clients |
| `baud` | 300 to 460,800, as Vircom lists them |
| `parity` | `none`, `odd`, `even`, `mark`, `space` |
| `data_bits` | 5 to 8 |
| `stop_bits` | 1 or 2 |
| `protocol` | `modbus-tcp` (TCP to RTU), `none` (raw bytes), `realcom` |
| `mode` | `simple`, `multi-host`, `storage`, `client-and-slave` |
| `multi_host_wait_ms` | 32 to 8,160, rounded up to 32 ms steps; every mode but `simple` needs one |
| `bus_idle_ms` | 0 to 255; every mode but `simple` needs a non-zero value |

A mode other than `simple` without `multi_host_wait_ms` keeps the gateway's
current wait. A wait on its own keeps the gateway's mode, so it fails on a
gateway in simple mode.
| `packet_interval_ms` | 0 to 255, the silence that ends a serial frame |

Vircom derives the mode from two bytes. A non-zero multi-host wait (`0x71`)
turns the queued modes on. The conflict byte (`0x37`) then picks one: 2 for
multi-host, 4 for client and slave, anything else for storage. The vendor
document stores the wait in 32 ms steps. According to VirCom-KF5O, Vircom
writes one step more than it shows, so the wait it shows grows each time it
saves. Plestev rounds up to the next step and shows what the gateway stores.
At 9600 baud Vircom suggests at least a 262 ms wait and a 20 ms bus idle time.

On 25 December 2026, `set --bus-idle-ms 210` changed only the bus-idle setting
from the bench's 200 ms. `show` reported 210 ms after restart, and valves 70
and 71 answered read-only probes. Restoring 200 ms was independently verified
with `show` and both valve probes. No network or other serial settings changed.

`show` also prints two byte counters from the parameter block's list of
optional entries (types 9 and 10, which VirCom-KF5O leaves unidentified).
They count the bytes the gateway received from network clients and from the
serial bus since it last restarted, and every write restarts it. A Modbus TCP
read adds 12 to the network count. Its reply adds its RTU length to the serial
count: 13 bytes for four valve registers, 11 for three meter registers. A
request that leaves the serial count unchanged got no reply at all, not a
garbled one. Management searches are not counted.

### At service start

```toml
[[gateways]]
id = "waveshare"
modbus_endpoint = "192.168.1.200:502"
manage = true

[gateways.management]
model = "waveshare"
host = "192.168.1.200"
device_id = "28-82-C7-34-23-DE"

[gateways.management.settings]
protocol = "modbus-tcp"
mode = "multi-host"
multi_host_wait_ms = 512
bus_idle_ms = 200
```

Gateway inventory is recorded under `[[gateways]]` in the installation
configuration. Each gateway is unmanaged by default. Setting `manage = true`
requires its own `[gateways.management]` details and opts that gateway into
background setup at service start; other gateways remain untouched. The model
may be `waveshare` or `dr134` for the [USR-DR134](../dr134/README.md). Setup
uses the same read/plan/write/read-back flow as `set`. If one gateway cannot
be set up, the service logs its error and continues. This does not change the
service's loopback-only simulation bus. Configuration rejects invalid values
and combinations no gateway accepts; state-dependent changes are checked
against a fresh gateway read.

## Observed behaviour

### Storage mode

The gateway first ran Modbus TCP-to-RTU conversion in Waveshare's *storage*
mode, Vircom's default for that protocol. Measured with both bench devices on
one bus:

- The first read of a register block goes to the bus. On a quiet bus the valve
  answered in about 30 ms and the meter in 70–110 ms. The gateway then stores
  the request and keeps polling it while the requesting TCP connection stays
  open, and it answers repeats from that cache in about 15 ms.
- A stored request expires 5 s after the last time it was asked for. Closing
  the connection appears to stop the polling, but the cached value can still
  be served: a reconnect 2 s later returned a K24 clock reading 2 s old.
- While a request for one unit is stored, requests for other units usually go
  unanswered, even on another connection. After one valve read, the meter
  stayed silent for 6 s, and the same happened the other way round. In 60
  rounds alternating both units every 250 ms, the meter missed its first 16
  replies and the valve its last 13. Different register blocks on the same
  unit work.

### Simple mode

The storage settings were then cleared in Vircom. A later read of the
gateway's parameters over its management port showed:

- multi-host and bus conflict detection disabled, which is Vircom's "Simple
  Modbus TCP to RTU" mode;
- a 20 ms bus idle time.

The cross-unit failures continued:

- In 10 rounds of alternating valve and meter reads one second apart, the
  valve answered all 10 times and the meter none.
- The meter answered by itself in 83 ms, but timed out for 3 s when read
  immediately after a valve request.
- Alternating every 200 ms, the unit read first kept answering and the other
  did not. This happened with one shared connection and with one connection
  per unit, and in both orders.

Modbus Poll on a Windows PC on the same LAN polled both units every 200 ms:
the valve's holding registers `0-5` and the meter's `0-22`. It received most
replies but still had errors: 20 out of 1,013 requests failed for the valve and
77 out of 1,015 for the meter.

### Quiet time between units

The simple-mode failures are not caused by the gateway's Modbus conversion. A
device ignores a request that arrives too soon after the *other* device's
reply. Measured in simple mode with a raw Modbus client on one connection,
reading the valve's registers `0-3` and the meter's flow `0x17-0x19`:

- Each unit answered on its own, the valve in 35–47 ms and the meter in
  100–130 ms. Reads of the same unit sent straight after its reply all
  succeeded.
- A read of the other unit sent straight after a reply was never answered,
  in either order, and no late reply arrived.
- With the gateway passing raw RTU frames (`protocol = "none"`), the failures
  were the same, and no stray bytes arrived within 300 ms of any reply.
- The gateway's serial byte counter did not change for the failed requests,
  so the device sent nothing.

Pausing after a reply before sending the next request:

| Next request | Pauses that failed | Pauses that worked |
| ------------ | ------------------ | ------------------ |
| Meter after a valve reply | 5 and 10 ms | 20 ms and more |
| Valve after a meter reply | 50 and 75 ms | 130 ms and more |

At 100 ms, 3 of 4 valve reads were answered.

Why the devices need this time is unknown; finding out would take an
oscilloscope or a bus sniffer. It explains the earlier results: an unanswered
request costs the client its full timeout, which leaves the bus quiet, so the
unit polled first always answers. Modbus Poll's two polls, each running every
200 ms, probably left long enough pauses most of the time; its timing was not
measured. This does not explain why Modbus Poll lost more meter replies than
valve replies.

In multi-host mode the gateway sends a request only after the bus has been
idle for the bus idle time; simple mode ignores that setting. With a 512 ms
multi-host wait and the client sending each request straight after the last
reply, in rounds of one valve read and one meter read:

| Bus idle | Valve answered | Meter answered |
| -------- | -------------- | -------------- |
| 80 ms | 1 of 30 | 30 of 30 |
| 110 ms | 1 of 30 | 30 of 30 |
| 130 ms | 20 of 30 | 30 of 30 |
| 150 ms | 60 of 60 | 60 of 60 |
| 200 ms | 60 of 60 | 60 of 60 |

The bench uses 200 ms to leave a margin over the 130–150 ms the valve needs.
The gateway waits for it before every request, so at 200 ms the valve
answered in 210 ms on average (330 ms at most) and the meter in 277 ms
(434 ms at most). A round of both took about 490 ms. Two clients on separate
connections, one per unit, both got 30 of 30 replies; each waited 480 ms on
average and up to 681 ms, because the gateway queues their requests. Plestev's
`probe` of both units and `valve watch --flowmeter` work in this mode.
Multi-host mode does not cache: every request goes to the bus.

### Valves alone

On 25 December 2026, with only valves 70 and 71 on the bus, the bus idle time
was stepped down in multi-host mode (512 ms wait). One client read registers
`0-3` in the order 70, 70, 71, 71, which covers all four ordered pairs of
units, with a 1.5 s timeout. No valve moved.

| Bus idle | Reads answered | Median latency | p95 latency | Reads/s |
| --- | --- | --- | --- | --- |
| 200 ms | 240 of 240 | 226 ms | 309 ms | 4.44 |
| 150 ms | 240 of 240 | 176 ms | 250 ms | 5.70 |
| 100 ms | 240 of 240 | 126 ms | 210 ms | 7.89 |
| 50 ms | 240 of 240 | 76 ms | 80 ms | 13.20 |
| 20 ms | 900 of 900 | 46 ms | 50 ms | 21.79 |
| 10 ms | 240 of 240 | 36 ms | 42 ms | 26.83 |
| 5 ms | 240 of 240 | 35 ms | 41 ms | 27.59 |
| 1 ms | 240 of 240 | 35 ms | 41 ms | 27.65 |

A valve answers a read straight after the other valve's reply. Below 10 ms
the latency stops falling, at the valve's own reply time. Two independent
clients, 450 reads each, got 900 of 900 at 20 ms, with a median of 91 ms
each.

Writes need the quiet time again. Later that day both valves, closed with
unset targets, were sent function 16 writes that cannot move them: 0 to the
ignored communication-loss registers `0x0010-0x0011`, and a target of 0 to
`0x0001`. Their feedback stayed within 24 counts of closed throughout, and
both targets now read 0. Each acknowledgement is a normal 8-byte reply, and
is as quick as a read (median 43–46 ms at a 20 ms bus idle time). But the
other valve then ignored the next request. With one client alternating two
requests, 30 times each at a 20 ms bus idle time:

| First request | Next request | Next answered |
| --- | --- | --- |
| Valve 70 comm-loss write | Valve 71 comm-loss write | 0 of 30 |
| Valve 71 comm-loss write | Valve 70 read | 2 of 30 |
| Valve 70 read | Valve 71 target write | 24 of 30 |
| Valve 71 read | Valve 70 target write | 30 of 30 |
| Valve 70 target write | Valve 71 target write | 30 of 30 |
| Same valve, any order | | 30 of 30 |

A client pause of 100 ms after each reply still lost requests, and 200 ms
lost none. Stepping the gateway's bus idle time up instead:

| Bus idle | Target write to 71 after 70's read | Read of 70 after a comm-loss write to 71 | Comm-loss write to 71 after one to 70 |
| --- | --- | --- | --- |
| 100 ms | 23 of 30 | 1 of 30 | 0 of 30 |
| 150 ms | 26 of 30 | 1 of 30 | 0 of 30 |
| 200 ms | 130 of 130 | 129 of 130 | 130 of 130 |

At 200 ms a mixed run of 600 requests (both write kinds and reads on each
valve) was answered in full, at a median of 225 ms, and two clients each
alternating a read and the other valve's target write got 400 of 400. So the
bench keeps a 200 ms bus idle time even with only valves on the bus. Why a
valve goes deaf after the other's write, mostly after a communication-loss
write, is unknown. Writes that move a valve were not timed.

### Requests devices never answer

Devices never answer some requests: function 06 to the A20-485, and K24
reads of more than 25 registers. After a series of those, the gateway
stopped answering everything for minutes, until it was rebooted.

### Clients that disconnect mid-request

If a client closes its connection while a request is on the bus, the gateway
can send that reply to the next connection. On 24 December 2026, `valve move`
was killed about 2 s into each of five moves. Each time, the next command's
close write got the killed client's read reply (transaction 9 or 10 instead
of 0) as its acknowledgement, and the command stopped on the mismatch. The
write still landed: the valve was closing when the next move started.
This may explain the mismatched reply to an emergency close in the
[fourth wet run](../bench.md#before-a-live-run).

### Rules for bench use

- Keep the gateway in multi-host mode with a bus idle time of at least
  200 ms. Valve reads alone would work at 20 ms, but not writes.
- Give requests a timeout of at least 1 s, since each one waits for the bus
  idle time and possibly for other clients' requests.
- Never send requests a device does not answer.
- If replies stop, compare `plestev gateway waveshare show` before and after a read: a
  serial count that does not grow means the device did not answer.

To restore the bench settings:

```sh
plestev gateway waveshare set --host 192.168.1.200 --device-id 28-82-C7-34-23-DE \
    --mode multi-host --multi-host-wait-ms 512 --bus-idle-ms 200
```

## Web interface

The bench gateway serves its web interface at `http://192.168.1.200/` (HTTP
port 80 in the parameter block): `/` is a login page and `/ip_en.html` the
English settings page.

It used to accept connections on port 80 and close them without a response.
Waveshare's FAQ attributes this to the web page flash area being overwritten,
for example by MQTT or JSON configuration downloads, which share it. Writing
Waveshare's
[2043 configuration web page package](https://files.waveshare.com/upload/4/40/2043_waveshare_web_zx.zip)
back with Vircom fixed it. Plestev does not implement that download.

1. Extract the package. The `2043_waveshare_web_zx` folder holds
   `index.html`, `ip.html`, `ip_en.html`, `ok.html` and `logo.png`.
1. In Vircom, search for the gateway and open its device settings.
1. Open the web page and code download tool, choose a web page download,
   select the extracted folder, and download it to the gateway.
1. Check that `curl http://192.168.1.200/` returns the login page.

The capability byte (`0x68` = `0xBE`) does not advertise web download (bit 0
is clear), yet the bench gateway accepted it.

### Web page download

A capture of that download matched VirCom-KF5O's notes for the 2003 and 7004
models. Vircom packs the folder into one image:

- one record per file, in case-insensitive name order: `FA F3 EA D3`, the
  path from the folder (`/index.html`) and a NUL, the file length as a
  big-endian u32, then the file;
- zeros after the last record, up to a whole number of 4 KiB sectors. The
  Waveshare package fills 30,307 bytes and is sent as 32,768.

It sends the image to UDP port 1092 in 140-byte packets, one at a time:

| Offset | Size | Meaning |
| ------ | ---- | ------- |
| 0 | 3 | `5A 4C 11` |
| 3 | 4 | Offset in the image, big-endian |
| 7 | 2 | Data length, big-endian; 128 |
| 9 | 2 | CRC-16/Modbus of bytes 3–139 with this field zero, low byte first |
| 11 | 1 | `00` for web pages (code downloads use `01`, and `81` for the last) |
| 12 | 128 | Data |

The gateway acknowledges each packet with a 170-byte `5A 4C 12` packet that
holds the next offset (big-endian u32) at byte 15 and `code_w_with_seq` at
byte 69. It answered in 2–18 ms, and the 256 packets took 6.1 s. A
download replaces the whole web area, configuration files included.

Vircom then wrote the unchanged parameters, which restarts the gateway. It
was silent at 1.6 s and answering searches at 4.0 s. Whether the new pages
need that restart is untested.
