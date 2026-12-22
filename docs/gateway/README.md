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
serial side runs at 9600 baud, 8N1. The A20-485 valve (unit 71) and the K24
meter (unit 51) share its single RS-485 bus.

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
77 out of 1,015 for the meter. The cause of the difference from Plestev's
tools is still open.

### Requests devices never answer

Devices never answer some requests: function 06 to the A20-485, and K24
reads of more than 25 registers. After a series of those, the gateway
stopped answering everything for minutes, until it was rebooted.

### Rules for bench use

Until alternating reads are reliable:

- query one unit at a time;
- wait at least 6 s before switching units;
- never send requests a device does not answer.

## Web interface

The web interface should be served at `http://192.168.1.200/` (HTTP port 80 in
the parameter block). On the bench gateway, port 80 accepts the TCP
connection but closes it without an HTTP response for every path, including
`/`, `/index.html` and `/ip_en.html`. Earlier it refused connections
instead.

Waveshare's FAQ attributes this to the web-page flash area being overwritten,
for example by MQTT or JSON configuration downloads. The fix is to download
the [2043 configuration web page package](https://files.waveshare.com/upload/4/40/2043_waveshare_web_zx.zip)
to the gateway with Vircom.
