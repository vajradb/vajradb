# MQTT connector

`vajradb-mqtt` subscribes to topics on an MQTT broker and sends the readings published there to a [VajraDB server](server.md). It reads two styles of topic: plain **Unified Namespace** topics with JSON payloads, and **Sparkplug B**. Run it next to the broker or the server, as a service like the server itself.

## Start it

```sh
vajradb-mqtt --broker 127.0.0.1:1883 --server http://127.0.0.1:8650 \
  --topic 'plant/#' --topic 'spBv1.0/#' --buffer /var/lib/vajradb-mqtt
```

| Option | Default | |
|---|---|---|
| `--broker` | `127.0.0.1:1883` | MQTT broker, as `HOST:PORT` |
| `--server` | `http://127.0.0.1:8650` | VajraDB server to send readings to, `http://` or `https://` |
| `--topic` | `#` | Topic filter to subscribe to; repeat it for several |
| `--client-id` | `vajradb-mqtt` | MQTT client id, which names the connector's session on the broker; give each connector on a broker its own, and keep it across restarts |
| `--buffer` | `vajradb-mqtt-buffer` | Directory of the on-disk buffer (see [Delivery](#delivery)); give each connector its own |
| `--buffer-mb` | `1024` | Largest the buffer grows while the server is unreachable, in megabytes |
| `--batch-size` | `1000` | Readings in one request to the server (a message with more goes in one request) |
| `--batch-ms` | `1000` | Longest a reading waits before it is sent, in milliseconds |
| `--ca` | none | Connect to the broker over TLS, trusting the CA certificates in this PEM file (see [TLS and logins](#tls-and-logins)) |
| `--cert`, `--key` | none | Client certificate and its private key (PEM) to present to the broker; needs `--ca` |
| `--username` | none | User name to log in to the broker with |
| `--password-file` | the `VAJRADB_MQTT_PASSWORD` variable | File holding the broker password |
| `--server-ca` | the public CAs | PEM file of the CA certificates to trust for an `https://` server |
| `--token-file` | the `VAJRADB_TOKEN` variable | File holding the server's API token (a `write` token) |
| `--name` | `vajradb-mqtt@HOST` | The connector's name in its [health tags](#health-tags), `_vajradb/connector/NAME/...`; give each connector on a machine its own, and keep it across restarts |
| `--health-ms` | `60000` | How often it writes its health tags, in milliseconds; `0` for never |
| `--create-tags` | off | Create the tags it reads that the server does not have, lossless; see [Creating tags](#creating-tags) |
| `--create-rules` | none | File of rules choosing which tags to create and with what settings; implies `--create-tags` |
| `--create-per-hour` | `100` | Most tags it creates in any hour |

It prints `subscribed on HOST:PORT` each time it has connected and subscribed, and logs to standard error. If the broker goes away it reconnects every second. On SIGTERM or Ctrl-C it stops cleanly and exits 0 (see [Delivery](#delivery)).

### As a systemd service

See [Install](install.md#as-systemd-services) for the unit file. `systemctl stop` sends SIGTERM; the connector stops within a second or so, with nothing lost, and systemd reports a clean stop. It does not wait for the server: what the server has not taken stays in the buffer for the next start. Running as a Windows service is planned.

To keep the password and the token out of the unit file, put them in files readable by the service's user only and name them with `--password-file` and `--token-file`, or set the variables with systemd's `LoadCredential=` or an `EnvironmentFile=`.

## TLS and logins

A broker that requires TLS, a client certificate or a login, and a server that requires a token over HTTPS, are set up with options; secrets come from files or environment variables, never the command line:

```sh
VAJRADB_MQTT_PASSWORD=... vajradb-mqtt --broker broker.plant:8883 \
  --ca /etc/vajradb-mqtt/broker-ca.pem --cert /etc/vajradb-mqtt/client.pem \
  --key /etc/vajradb-mqtt/client.key --username historian \
  --server https://historian:8650 --server-ca /etc/vajradb-mqtt/server-ca.pem \
  --token-file /etc/vajradb-mqtt/server.token --topic 'plant/#' --buffer /var/lib/vajradb-mqtt
```

- **TLS to the broker.** `--ca` switches TLS on (usually port 8883) and is the CA that signed the broker's certificate; the certificate must name the host given in `--broker`. For a broker with a certificate from a public CA, give the system's bundle (`/etc/ssl/certs/ca-certificates.crt` on Debian and Ubuntu, `/etc/pki/tls/certs/ca-bundle.crt` on Red Hat). Add `--cert` and `--key` if the broker asks for a client certificate.
- **A login.** `--username`, with the password from `--password-file` (surrounding whitespace dropped) or the `VAJRADB_MQTT_PASSWORD` variable. A broker that refuses the login makes the connector log the refusal and try again every second.
- **The server.** Make a `write` token for the connector (see [Authentication and TLS](server.md#authentication-and-tls)) and give it with `--token-file` or the `VAJRADB_TOKEN` variable; `--server-ca` is the CA of the server's certificate, unless it is from a public CA. If the server refuses the token (401 or 403), the connector logs it and keeps the readings in its buffer, retrying, until the token is fixed: a wrong setting loses nothing (health readings refused with 403 are the exception, see [Health tags](#health-tags)).

## Tags

Unless asked to (see [Creating tags](#creating-tags)), the connector creates no tags: a reading is stored only if its tag is in the server's [catalog](tags.md). Add the tags you want to keep, with their codec and error bound, before or while the connector runs. Readings of other tags are skipped: each such tag is logged once, and the counts are logged every minute. The connector reads the catalog when it sees a tag it does not know, at most every 10 seconds, so a newly added tag is picked up within about 10 seconds.

| Style | Topic | Tag |
|---|---|---|
| Plain | `plant/area1/TI-101` | `plant/area1/TI-101` (the topic) |
| Sparkplug B, node metric | `spBv1.0/factory/NDATA/edge1`, metric `Uptime` | `factory/edge1/Uptime` |
| Sparkplug B, device metric | `spBv1.0/factory/DDATA/edge1/plc1`, metric `Temperature` | `factory/edge1/plc1/Temperature` |

### Creating tags

Where new topics should be kept without a person defining each tag first, the connector can create the tags it reads that the server does not have. Every connector takes the same options: the [OPC UA](opcua.md) and [Modbus](modbus.md) connectors too.

```sh
vajradb-mqtt --topic 'plant/#' --token-file /etc/vajradb/mqtt.token \
  --create-rules /etc/vajradb/create.tsv --create-per-hour 100 ...
```

With `--create-tags`, every new tag is created lossless (every reading kept exactly). With `--create-rules FILE`, the rules choose which tags are created and with what [settings](tags.md#setting-a-tags-codec): one rule per line, `create` or `skip`, then tab-separated `tag=GLOB` and, for `create`, `codec=`, `dev=`, `step=` and `max_gap=` as `PUT /tags` takes them (`lossless` if no codec is given). The first rule a tag matches decides; a tag no rule matches is not created. In the glob, `*` is any part of one path level, `?` one character and `**` any number of levels. Blank lines and lines starting with `#` are skipped.

```text
# create.tsv: the first rule a tag matches decides
skip	tag=plant/test/**
create	tag=plant/**/TI-*	codec=swinging_door	dev=0.2	step=0.01
create	tag=plant/**/FQ-*	codec=lossless
create	tag=plant/**	codec=pla	dev=0.5	max_gap=60000
```

- **Through the server, with the connector's token.** Tags are created as [`POST /tags/create`](server.md#creating-tags-only) creates them, so the token must be a `write` token [limited to a prefix](server.md#1-make-tokens), which creates only tags under it and can change no existing tag, or an `admin` one. A limited token is the one to give a connector: subscribe it only to topics under its prefix, since the server refuses a batch holding any other tag. With a `write` token covering every tag the server refuses: the connector logs it once (`creating tags forbidden`), creates nothing more until it restarts, and skips the readings of tags not in the catalog, as without `--create-tags`. A definition the server refuses (a `step` larger than twice `dev`, say) is logged, and that tag's readings are skipped.
- **The first readings are kept.** A tag is created before the readings that named it are sent, so they are stored.
- **A tag defined meanwhile keeps its settings.** The server creates only tags it does not have, so a tag someone defined since the connector last looked is not changed; the connector logs that it kept it (`is defined already`) and sends its readings.
- **A cap an hour.** A broad topic filter can name a great many topics; the connector creates at most `--create-per-hour` tags in any hour (100 by default). When the cap is reached it logs it once, skips the readings of the tags it holds back, counts them in its [health tags](#health-tags) (`tags/capped`), and creates them once the hour has room again, as their readings keep coming. Each tag created is logged with its settings and counted (`tags/created`).

Check what a rules file creates before using it: the connector's log names each tag it creates, and `GET /tags` shows them.

## Time

Times are read as **milliseconds since the Unix epoch**, the unit Sparkplug B uses, and buffered so. The connector sends them in the server's [time unit](server.md#time-unit), which it reads from the server (a server too old to say is taken as milliseconds): rounded down to whole seconds for a server in seconds, multiplied for one in microseconds or nanoseconds.

## Plain topics

A topic outside `spBv1.0/` is a plain Unified Namespace topic, and its payload is JSON, one reading per message:

| Payload | Reading |
|---|---|
| `21.5` | value 21.5, at the time the connector received it, Good |
| `true` / `false` | value 1 / 0, at the time received, Good |
| `{"value": 21.5}` | the same as `21.5` |
| `"Running"` / `{"value": "Running"}` | text, for a [state or string tag](tags.md#states-and-text): a state's name or a string, at the time received, Good |
| `{"value": 21.5, "timestamp": 1700000000000, "quality": 1073741824}` | value 21.5 at that time (milliseconds), with that [quality code](quality.md) (here Uncertain) |

- `value` is a number, `true`/`false`, or a string. A string is text as it is, so `"21.5"` is the text `21.5`, which a numeric tag refuses (the server counts it as refused).
- `timestamp` is whole milliseconds since the epoch; `timestamp_ms`, as United Manufacturing Hub writes it, works too. Without one, the time the connector received the message is used.
- `quality` is an OPC UA status code, Good (0) if left out.
- Other fields (units, descriptions) are ignored.

Any other payload (text that is not JSON, an array, `null`, a timestamp as a date string) is skipped and counted as unreadable.

## Sparkplug B

Topics under `spBv1.0/` are read as Sparkplug B (protobuf payloads, Sparkplug 3.0), as a listening application: the connector sends no commands and does not ask nodes to rebirth.

- **Births and data.** Each numeric metric in `NBIRTH`, `DBIRTH`, `NDATA` and `DDATA` becomes a reading at the metric's timestamp, else the payload's, else the time received. Integer types, signed or not, floats and doubles are read by their data type; booleans are 1 and 0. String and Text metrics are text readings, for a [state or string tag](tags.md#states-and-text). Data sets, templates and other metrics are skipped and counted as unreadable.
- **Aliases.** Data messages may name metrics by the alias their birth gave them. The connector learns aliases and data types from births, so it needs to see a node's birth before its aliased data: start it before the edge nodes, or have them rebirth (from your SCADA or host application). Metrics with an alias it has not seen are skipped and counted. A metric sent by name without a data type, and with no birth, is read as signed if it is an integer.
- **Quality.** A metric's `Quality` property is an OPC DA code, mapped onto an OPC UA code by its quality bits: 192 to 255 (Good) is Good (0), 64 to 127 (Uncertain) is Uncertain (`0x40000000`), anything else is Bad (`0x80000000`). Without the property a reading is Good. A metric sent as null is stored as Bad.
- **Deaths.** When a node dies (`NDEATH`), every metric of the node and of its devices gets a Bad reading (`0x80000000`, value 0) at the time received, so the history shows the gap rather than interpolating across it; a device's death (`DDEATH`) does the same for its metrics. A node's death that carries the `bdSeq` of an earlier connection, not its latest birth, is ignored.
- **Host state** (`spBv1.0/STATE/...`) and commands (`NCMD`, `DCMD`) are ignored.

## Health tags

Every minute (`--health-ms`), the connector writes its own state as readings of tags under `_vajradb/connector/NAME/`, where `NAME` is `--name` (by default `vajradb-mqtt@HOST`, the machine's host name), so a site can trend and alert on a connector as on any tag. They go through the buffer like readings: health written while the server is down arrives once it is back, at the times it was written.

| Tag under `_vajradb/connector/NAME/` | |
|---|---|
| `broker/connected` | 1 while connected to the broker; else 0, Bad: `BadNotConnected` (`0x808A0000`) before the first connection, `BadCommunicationError` (`0x80050000`) once a connection failed |
| `readings/received` | Readings received and put in the buffer, since the connector started |
| `readings/sent` | Readings the server has taken, the health readings among them, since the connector started |
| `readings/dropped` | Readings dropped because the buffer was full, since the connector started |
| `readings/skipped` | Readings skipped because their tag is not in the server's catalog, since the connector started |
| `readings/rejected` | Readings dropped before or without the server storing them: health readings its token may not write (403), or a time that does not fit the server's unit, since the connector started |
| `readings/refused` | Readings the server refused one at a time (400, such as one too far ahead of its clock), found by splitting a refused batch, and dropped, since the connector started |
| `readings/unreadable` | Messages and Sparkplug B metrics that could not be read, since the connector started |
| `buffer/readings`, `buffer/bytes` | Readings in the buffer the server has not taken yet, and the bytes the buffer holds on disk |
| `buffer/oldest_age_seconds` | How old the oldest reading in the buffer is, by its time; 0 when the buffer is empty |
| `last_send_time` | When the server last took a batch, in seconds since the Unix epoch; written once one has been sent |
| `process/cpu_seconds`, `process/resident_memory_bytes` | The connector's CPU time (user and system) and resident memory, as the server's metrics name them; Linux only |
| `tags/created`, `tags/capped` | With [`--create-tags`](#creating-tags): tags created in the server's catalog, and tags held back because `--create-per-hour` was reached, since the connector started |

The counters start again from 0 when the connector restarts. A full buffer drops health readings too, without counting them.

The connector defines its health tags in the server's catalog itself, lossless (every value kept exactly; one point a minute each), when the server lets it: with no tokens, an `admin` token, or a `write` token [limited to a prefix](server.md#1-make-tokens) that covers them. With another `write` token it cannot: it logs that once and skips them, like any tag not in the catalog, and the readings go on as before. To keep them anyway, define the tags with an admin token (`PUT /tags` with `"codec": "lossless"`, see [Tags](server.md#tags)); a token limited to a prefix must then cover them too. If it does not, the server refuses the health readings (403): the connector sends them apart from the other readings, so those go on flowing, drops them and logs that once until the server takes them again. `--health-ms 0` turns health tags off.

## Delivery

Nothing the connector has acknowledged to the broker is lost, whether the server is unreachable, the connector is stopped or it is killed:

- **On disk first.** The connector subscribes with QoS 1 and acknowledges a message to the broker only once its readings are in the buffer on disk (`--buffer`) and synced. If it dies before that, the broker sends the message again.
- **A persistent session.** It connects with a clean session off, so the broker keeps its subscriptions, and the messages that arrive while it is down, under its client id, and delivers them when it is back. Keep `--client-id` the same across restarts; how many messages the broker keeps for an absent client is the broker's setting.
- **Sent in order.** A sender drains the buffer to the server in batches, oldest first, and removes each batch once the server has stored it. When the server cannot be reached it retries, waiting up to 30 seconds between tries, while the buffer grows. After an outage the buffered readings arrive late at the server, which stores them exactly (see [Tags and compression](tags.md)).
- **When the buffer is full** (`--buffer-mb`), new readings are dropped, not old ones: the connector logs `BUFFER FULL` once, counts what it drops in its minute log line, and logs again when there is room. The messages are still acknowledged, so the broker does not hold them either. Size the buffer for the longest server outage you want to ride out: a reading takes 24 bytes plus its tag's name, and each message 12 more.
- **A clean stop** (SIGTERM, Ctrl-C) stops reading from the broker, syncs and acknowledges what was accepted, disconnects, and exits 0. Messages the broker sends after that are not acknowledged, so it keeps them for the next session.
- **At least once.** A batch sent when the connector is killed, or the server fails before answering, is sent again after the restart. A reading at a time that already has one replaces it, so the server keeps one copy.
- **A batch the server refuses** (`400`, such as one reading too far ahead of its clock) is split in halves, and each half sent, until each refused reading is alone: the good readings are stored, and each refused one is logged with the server's message, counted in `readings/refused` and dropped. Readings of tags not in the catalog are skipped (see [Tags](#tags)).

The buffer is a directory of segment files, one small `read` file and a `lock` file; the connector cuts off a record torn by a crash when it opens the buffer. One connector owns a buffer directory: it holds a lock on it while it runs, and a second connector started on the same directory exits at once with an error naming it. The operating system releases the lock when the connector ends, however it ends, so a killed connector never leaves it held.
