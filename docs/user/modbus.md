# Modbus connector

`vajradb-modbus` polls Modbus devices, over Modbus TCP, or Modbus RTU on a serial line or through a serial-to-Ethernet converter, and sends their values to a [VajraDB server](server.md). Modbus has no quality codes: a value read is Good, and a device that does not answer turns its tags [Bad](quality.md) until it answers again. Run it next to the devices or the VajraDB server, as a service like the server itself.

## Start it

```sh
vajradb-modbus --map map.tsv \
  --server http://127.0.0.1:8650 --buffer /var/lib/vajradb-modbus
```

| Option | Default | |
|---|---|---|
| `--map` | (required) | The register map: the devices, and which registers to read for each tag (see [The register map](#the-register-map)) |
| `--server` | `http://127.0.0.1:8650` | VajraDB server to send readings to, `http://` or `https://` |
| `--server-ca` | the public CAs | PEM file of the CA certificates to trust for an `https://` server; a private or company CA is trusted only when given here, even if it is installed on this machine |
| `--token-file` | the `VAJRADB_TOKEN` variable | File holding the server's API token (`write` role), if the server [requires tokens](server.md#authentication-and-tls) |
| `--name` | `vajradb-modbus@HOST` | The connector's name in its [health tags](#health-tags), `_vajradb/connector/NAME/...`; give each connector on a machine its own, and keep it across restarts |
| `--health-ms` | `60000` | How often it writes its health tags, in milliseconds; `0` for never |
| `--create-tags` | off | Create the tags it reads that the server does not have, lossless; see [Creating tags](mqtt.md#creating-tags) |
| `--create-rules` | none | File of rules choosing which tags to create and with what settings; implies `--create-tags` |
| `--create-per-hour` | `100` | Most tags it creates in any hour |
| `--timeout-ms` | `1000` | Longest a device may take to accept a connection or answer a read, in milliseconds |
| `--buffer` | `vajradb-modbus-buffer` | Directory of the on-disk buffer (see [Delivery](#delivery)); give each connector its own |
| `--buffer-mb` | `1024` | Largest the buffer grows while the VajraDB server is unreachable, in megabytes |
| `--batch-size` | `1000` | Readings in one request to the VajraDB server |
| `--batch-ms` | `1000` | Longest a reading waits before it is sent, in milliseconds |

It prints `polling N tags on M devices` once it has read the map (the tags turned off not counted), and logs to standard error each device that stops answering and answers again, and each read a device refuses. On SIGTERM or Ctrl-C it stops cleanly and exits 0 (see [Delivery](#delivery)).

To the VajraDB server it connects as the other connectors do: over HTTPS with a token when the server requires them (see [Authentication and TLS](server.md#authentication-and-tls)). Modbus itself has no login or encryption: keep the devices on a trusted network.

### As a systemd service

See [Install](install.md#as-systemd-services) for the unit file. `systemctl stop` sends SIGTERM; `systemctl reload` sends SIGHUP, which [rereads the map](#change-the-map-while-it-runs). For a serial line, the `vajradb` user needs to be allowed to open it: on most distributions, add it to the `dialout` group.

## The register map

The register map is a text file, one device or tag per line, the fields separated by tabs. Blank lines and lines starting with `#` are skipped. A device line starts with `device`:

```text
# device	name	link	unit id	poll every (ms)
device	boiler	tcp:10.0.0.5	1	1000
device	meter	rtu:/dev/ttyUSB0:19200:8E1	3	5000
device	pump	rtutcp:10.0.0.9:4001	7	1000

# device	kind	address	type	[scale	[offset]]	tag
boiler	holding	0	f32	plant/boiler/TI-101
boiler	holding	2	f32-swap	plant/boiler/PI-102
boiler	input	10	i16	0.1	plant/boiler/TI-103
boiler	input	11	u16	0.01	-40	plant/boiler/TI-104
boiler	coil	0	bool	plant/boiler/running
meter	holding	100	u32	plant/meter/energy-wh
```

**Devices.** `device`, a name the tag lines use, the link, the unit id (0 to 255; also called the slave id) and how often to poll it, in milliseconds.

| Link | |
|---|---|
| `tcp:HOST` or `tcp:HOST:PORT` | Modbus TCP, port 502 if left out; an IPv6 address in brackets (`tcp:[fd00::5]:502`) |
| `rtutcp:HOST:PORT` | Modbus RTU over TCP: RTU frames, CRC included, sent unchanged over a TCP connection, as a serial-to-Ethernet converter in transparent (raw socket) mode passes them to its RS-485 line; the port is the converter's, so it has no default. A converter that translates to Modbus TCP itself (a Modbus gateway) takes `tcp:` instead |
| `rtu:PATH:BAUD` or `rtu:PATH:BAUD:FRAME` | Modbus RTU on serial port `PATH` (`/dev/ttyUSB0`, `/dev/ttyS1`, `COM3`) at `BAUD`; the frame is `8N1` (the default), `8E1`, `8O1` or `8N2`: 8 data bits, no, even or odd parity, 1 or 2 stop bits |

Several devices may share a link: unit ids behind one TCP gateway, or several devices on one RS-485 line, local or behind a converter. A link has one connection, and its devices are polled one at a time.

**Tags.** The device's name, the register kind, the address, the type, optionally a scale and an offset, and last the tag.

- **Kind**: `coil` (read with function code 1), `discrete` (discrete input, 2), `holding` (holding register, 3) or `input` (input register, 4).
- **Address**: the address on the wire, 0 to 65535, as the device's manual lists it in a protocol or 0-based column. Many manuals give references instead, 1-based and with the kind in front: holding register `40001` is `holding` address 0, input register `30011` is `input` address 10, coil `00001` is `coil` address 0.
- **Type**: what the register or registers hold.

  | Type | Registers | Value |
  |---|---|---|
  | `bool` | 1 | A coil or discrete input; on a register, 1 if it is not 0 |
  | `bool.N` | 1 | Bit `N` of a register, 0 (the least significant) to 15, as 1 or 0: one flag of a status word |
  | `u16`, `i16` | 1 | 16-bit integer, unsigned or signed (two's complement) |
  | `u32`, `i32` | 2 | 32-bit integer, unsigned or signed |
  | `f32` | 2 | 32-bit IEEE 754 float |
  | `u64`, `i64` | 4 | 64-bit integer, unsigned or signed, such as an energy counter |
  | `f64` | 4 | 64-bit IEEE 754 float |

  Coils and discrete inputs are always `bool`; `bool.N` is for holding and input registers, and several tags may read bits of the same register. A 32-bit value takes the register at its address and the next one, a 64-bit value the register at its address and the next three. Modbus does not say which comes first: the 32- and 64-bit types take the highest word first (at the lowest address), which most devices use; add `-swap` (`u32-swap`, `f64-swap` and so on) for a device that puts the lowest word first, the words in reverse order. Within each register the bytes come high byte first, as Modbus sends them; add `-byteswap` to any number type (`u16-byteswap`, `f32-byteswap`, `f64-swap-byteswap`; `-swap` comes first) for a device that puts the low byte first. For example, 21.5 as a float is `0x41AC0000`, held at the address and the next register as:

  | Type | Registers | Order, often called |
  |---|---|---|
  | `f32` | `0x41AC 0x0000` | ABCD, big-endian |
  | `f32-swap` | `0x0000 0x41AC` | CDAB, word-swapped |
  | `f32-byteswap` | `0xAC41 0x0000` | BADC, byte-swapped |
  | `f32-swap-byteswap` | `0x0000 0xAC41` | DCBA, little-endian |

  The server stores every value as a 64-bit float, which holds integers exactly up to 2^53 (9,007,199,254,740,992); a `u64` or `i64` beyond that is stored as the nearest float, off by at most one part in 2^53.
- **Scale and offset**: the value stored is the raw value times the scale plus the offset, so a temperature sent in tenths of a degree is `0.1`, and one sent as hundredths offset by 40 degrees is `0.01	-40`. Both default to no change (1 and 0).

### Schedules and turning a tag off

A tag line may end with settings, each a tab and `key=value`, after the tag:

```text
# schedule	name	every (ms)	[offset (ms)]
schedule	fast	1000
schedule	slow	60000	30000

boiler	holding	0	f32	plant/boiler/TI-101	schedule=fast
boiler	input	20	u16	0.01	plant/boiler/LI-120	schedule=slow
boiler	input	21	u16	plant/boiler/spare	enabled=false
```

| Setting | |
|---|---|
| `schedule=NAME` | Read on the schedule `NAME` instead of at the device's interval |
| `enabled=false` | Kept in the map but not read, until the line says `enabled=true` (the default) or loses the setting and the map is [reloaded](#change-the-map-while-it-runs) |

A schedule is a line `schedule`, its name, its interval in milliseconds and optionally an offset in milliseconds (0 by default, less than the interval). Its tags are read every interval, at the offset past each whole multiple of the interval since midnight UTC, 1 January 1970: `schedule	slow	60000	30000` reads on the half minute, and an hourly schedule without an offset on the hour. Offsets keep schedules of one interval from all reading at the same moment. A device's tags on one schedule are read together (see [How it reads](#how-it-reads)), apart from its tags on another schedule or at the device's interval. A line starting with `schedule` with three or four fields is a schedule; a device may still be called `schedule`, as its tag lines have at least five fields.

A device or tag listed twice, a tag naming a device or schedule not in the map, a setting given twice or whose value does not parse, a coil that is not `bool`, `-swap` on a 16-bit type or `-byteswap` on a Boolean, or a value running past address 65535 (a 32-bit value at 65535, a 64-bit one from 65533) is an error, naming the line, so the connector does not start.

Unless asked to, the connector creates no tags: a reading is stored only if its tag is in the server's [catalog](tags.md). Add the tags you want to keep, with their codec and error bound, before or while the connector runs; readings of other tags are skipped, as for the [MQTT connector](mqtt.md#tags). With `--create-tags` or `--create-rules`, it creates them itself, as many as `--create-per-hour` allows: see [Creating tags](mqtt.md#creating-tags).

### How it reads

Each poll reads a device's tags in as few requests as Modbus allows: tags of one kind and one schedule whose registers touch or overlap share a request, up to 125 registers or 2000 coils or discrete inputs. A 32- or 64-bit value is never split between two requests. Registers between two tags are not read (devices often refuse registers they do not have), so list neighbouring registers to read them together. Each poll of a device starts its interval after the last poll was due; if a poll takes longer than the interval, the polls it missed are skipped, not made up. Tags on a schedule are read at the schedule's times, by the system clock; one missed is likewise skipped. A device's polls on its interval and on each schedule share its link's connection, one request at a time.

### Change the map while it runs

On SIGHUP (`kill -HUP <pid>`, or `systemctl reload vajradb-modbus`) the connector rereads its map. If it reads, the connector closes its connections and polls the new map from scratch: each device is connected to again, and a device that is still not answering gets one more Bad reading per tag. A map that cannot be read, or has a bad line, is refused with the reason (`line 3: ...`) and the connector keeps the map it had.

## Values, times and quality

- **Values.** Every poll stores each tag's value, whether it changed or not; the tag's [codec](tags.md) keeps only what its error bound needs. Booleans are stored as 1 and 0. A float that is not a number (NaN) or infinite is skipped: each such tag is logged once, and the skipped values are counted in the minute log line.
- **Time.** A reading's time is when its poll started, to the millisecond: every tag of one poll has the same time. Modbus devices send no time of their own. The connector buffers milliseconds and sends them in the server's [time unit](server.md#time-unit).
- **Quality.** A value read is Good (0). When a device does not answer (it refuses the connection, a read times out after `--timeout-ms`, or the line breaks), each of its tags gets one Bad reading, `BadCommunicationError` (`0x80050000`), at the time of that poll, not one per failed poll; the connector logs it once and tries again at each poll, connecting afresh. When the device answers, its tags are Good again from that poll. When a device answers a read with a Modbus exception (an address it does not have, say), the tags in that read get one Bad reading, `BadDeviceFailure` (`0x808B0000`), and the other tags of the device go on as before. A Bad reading's value is 0.

## Health tags

Every minute (`--health-ms`), the connector writes its own state as readings of tags under `_vajradb/connector/NAME/`, where `NAME` is `--name` (by default `vajradb-modbus@HOST`, the machine's host name), so a site can trend and alert on a connector as on any tag. They go through the buffer like readings: health written while the server is down arrives once it is back, at the times it was written.

| Tag under `_vajradb/connector/NAME/` | |
|---|---|
| `device/DEVICE/connected` | For each device in the map: 1 while it answers; else 0, Bad: `BadCommunicationError` (`0x80050000`), as its tags get. A device answering with a Modbus exception still counts as connected |
| `readings/received` | Readings received and put in the buffer, since the connector started |
| `readings/sent` | Readings the server has taken, the health readings among them, since the connector started |
| `readings/dropped` | Readings dropped because the buffer was full, since the connector started |
| `readings/skipped` | Readings skipped because their tag is not in the server's catalog, since the connector started |
| `readings/rejected` | Readings dropped before or without the server storing them: health readings its token may not write (403), or a time that does not fit the server's unit, since the connector started |
| `readings/refused` | Readings the server refused one at a time (400, such as one too far ahead of its clock), found by splitting a refused batch, and dropped, since the connector started |
| `readings/unreadable` | Values that were not finite, since the connector started |
| `buffer/readings`, `buffer/bytes` | Readings in the buffer the server has not taken yet, and the bytes the buffer holds on disk |
| `buffer/oldest_age_seconds` | How old the oldest reading in the buffer is, by its time; 0 when the buffer is empty |
| `last_send_time` | When the server last took a batch, in seconds since the Unix epoch; written once one has been sent |
| `process/cpu_seconds`, `process/resident_memory_bytes` | The connector's CPU time (user and system) and resident memory, as the server's metrics name them; Linux only |
| `tags/created`, `tags/capped` | With [`--create-tags`](mqtt.md#creating-tags): tags created in the server's catalog, and tags held back because `--create-per-hour` was reached, since the connector started |

The counters start again from 0 when the connector restarts. A full buffer drops health readings too, without counting them.

The connector defines its health tags in the server's catalog itself, lossless (every value kept exactly; one point a minute each), when the server lets it: with no tokens, an `admin` token, or a `write` token [limited to a prefix](server.md#1-make-tokens) that covers them. With another `write` token it cannot: it logs that once and skips them, like any tag not in the catalog, and the readings go on as before. To keep them anyway, define the tags with an admin token (`PUT /tags` with `"codec": "lossless"`, see [Tags](server.md#tags)); a token limited to a prefix must then cover them too. If it does not, the server refuses the health readings (403): the connector sends them apart from the other readings, so those go on flowing, drops them and logs that once until the server takes them again. `--health-ms 0` turns health tags off.

## Configuration on the server

At start and after each reload (SIGHUP), the connector reports its configuration to the server, under its `--name`: the register map (`--map`, role `map`) and the creation rules (`--create-rules`, role `create`), if given; its links are in the map. The files go as they are on disk, once they parse; one that does not is not reported, as the connector keeps running what it had. No secret is sent: tokens, passwords, keys and certificates stay on the connector's machine. Anyone who may read the server sees them with [`GET /connectors`](server.md#connectors) and `GET /connectors/NAME/config`, and an agent with MCP's `connectors` tool.

The server takes the report only from a token that may write the connector's health tags (`_vajradb/connector/NAME/`); with another it refuses it, and the connector logs that and goes on collecting. A server that cannot be reached is tried again every 30 seconds; a server older than 0.10 refuses the report, which the connector logs and otherwise ignores.

An admin, or an agent with an admin token, can change the register map (role `map`) through the server ([Changing a connector's files](server.md#changing-a-connectors-files)): the connector picks a change up within a second or so, checks it as it does on SIGHUP, and either writes the files where they are and rereads them, or refuses it with the reason and keeps what runs. It logs `applied a change from the server` or `refused a change from the server` with the reason. The creation rules are not changed this way.

## Delivery

As for the other connectors:

- **On disk first.** Each poll's readings go to the buffer on disk (`--buffer`), synced in groups, before they are sent.
- **Sent in order.** A sender drains the buffer to the VajraDB server in batches, oldest first, and removes each batch once the server has stored it. When the server cannot be reached it retries, waiting up to 30 seconds between tries, while the buffer grows; polling goes on meanwhile.
- **When the buffer is full** (`--buffer-mb`), new readings are dropped, not old ones: the connector logs `BUFFER FULL` once, counts what it drops, and logs again when there is room.
- **A clean stop** (SIGTERM, Ctrl-C) stops polling, syncs the buffer and exits 0. What the VajraDB server has not taken stays in the buffer for the next start.
- **At least once** to the VajraDB server: a batch may be sent twice, and the server keeps one copy.
- **A batch the server refuses** (`400`) is split until each refused reading is alone; the rest are stored, and each refused one is logged, counted in `readings/refused` and dropped, as for the [MQTT connector](mqtt.md#delivery).
- **One connector per buffer.** The connector holds a lock on its buffer directory while it runs; a second one started on the same directory exits with an error naming it.
- **While the connector is stopped nothing is read**: Modbus devices keep no history, so the trend shows a gap.

## Not yet

- Writing to devices.
- Strings, which wait for the server to store text values.
- Modbus ASCII.
- Running as a Windows service.
