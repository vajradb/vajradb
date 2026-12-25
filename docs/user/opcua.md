# OPC UA connector

`vajradb-opcua` connects to an OPC UA server, subscribes to the nodes you list, and sends their values, with their status codes as [quality](quality.md), to a [VajraDB server](server.md). Run it next to the OPC UA server or the VajraDB server, as a service like the server itself.

## Start it

```sh
vajradb-opcua --endpoint opc.tcp://plc1:4840/ --nodes nodes.tsv \
  --server http://127.0.0.1:8650 --buffer /var/lib/vajradb-opcua
```

| Option | Default | |
|---|---|---|
| `--nodes` | (required) | The node list: which nodes to subscribe to and the tag of each (see [Nodes](#nodes)) |
| `--endpoint` | `opc.tcp://127.0.0.1:4840/` | OPC UA server's endpoint URL |
| `--server` | `http://127.0.0.1:8650` | VajraDB server to send readings to, `http://` or `https://` |
| `--server-ca` | the public CAs | PEM file of the CA certificates to trust for an `https://` server; a private or company CA is trusted only when given here, even if it is installed on this machine |
| `--token-file` | the `VAJRADB_TOKEN` variable | File holding the server's API token (`write` role), if the server [requires tokens](server.md#authentication-and-tls) |
| `--name` | `vajradb-opcua@HOST` | The connector's name in its [health tags](#health-tags), `_vajradb/connector/NAME/...`; give each connector on a machine its own, and keep it across restarts |
| `--health-ms` | `60000` | How often it writes its health tags, in milliseconds; `0` for never |
| `--create-tags` | off | Create the tags it reads that the server does not have, lossless; see [Creating tags](mqtt.md#creating-tags) |
| `--create-rules` | none | File of rules choosing which tags to create and with what settings; implies `--create-tags` |
| `--create-per-hour` | `100` | Most tags it creates in any hour |
| `--discover` | none | [Discovery rules](#discovery-rules) whose variables it collects besides the node list, found again while it runs; see [Discover nodes while it runs](#discover-nodes-while-it-runs) |
| `--discover-ms` | `3600000` | How often it browses again, in milliseconds (an hour) |
| `--discover-root`, `--discover-depth`, `--discover-max-nodes` | `i=85`, `10`, `100000` | Where it browses from and how far, as `browse`'s `--root`, `--depth` and `--max-nodes` |
| `--discovered` | `discovered.tsv` in the buffer directory | File it keeps the discovered nodes in |
| `--sampling-ms` | `1000` | How often the OPC UA server samples each node without a [schedule](#schedules), in milliseconds; the server may choose a slower rate |
| `--publishing-ms` | `1000` | How often the OPC UA server sends the changes it has sampled, in milliseconds (a schedule slower than this sends at its own interval) |
| `--buffer` | `vajradb-opcua-buffer` | Directory of the on-disk buffer (see [Delivery](#delivery)); give each connector its own |
| `--buffer-mb` | `1024` | Largest the buffer grows while the VajraDB server is unreachable, in megabytes |
| `--batch-size` | `1000` | Readings in one request to the VajraDB server |
| `--batch-ms` | `1000` | Longest a reading waits before it is sent, in milliseconds |

The [security and login options](#security-and-login) (`--security-mode`, `--security-policy`, `--pki`, `--user`, `--password-file`, `--user-cert`, `--user-key`) say how it connects to the OPC UA server; by default with security None and anonymously.

It prints `subscribed to N of M nodes` once the OPC UA server has taken the subscription and answered for every node turned on (those on a schedule once its first time has come), and logs to standard error: each node the server refuses (an unknown node id, say), and each loss and return of the connection. A refused node is asked for again, after 5 seconds and then twice as long each time, up to a minute, for as long as the connector runs; when the connection comes back after a loss it is asked for at once, and the waits start again from 5 seconds; it logs `node ...: subscribed` once the server takes it, so a node the server gains later (a new PLC program, say) needs no restart. Some servers take a node they do not have yet and report its value Bad instead; that Bad value is stored, then the node's values once it exists. On SIGTERM or Ctrl-C it stops cleanly and exits 0 (see [Delivery](#delivery)).

To the VajraDB server it connects as the MQTT connector does: over HTTPS with a token when the server requires them (see [Authentication and TLS](server.md#authentication-and-tls)). To the OPC UA server it connects with security None and anonymously unless told otherwise: see [Security and login](#security-and-login).

### Security and login

By default the connector connects with security policy None and no login, which suits a connector on the same machine as the OPC UA server or on a trusted network. Elsewhere, sign and encrypt the session, and log in:

```sh
vajradb-opcua --endpoint opc.tcp://plc1:4840/ --nodes nodes.tsv --buffer /var/lib/vajradb-opcua \
  --security-mode SignAndEncrypt --security-policy Basic256Sha256 \
  --user historian --password-file /etc/vajradb/opcua-password
```

| Option | Default | |
|---|---|---|
| `--security-mode` | `None` | `None`, `Sign` (messages signed) or `SignAndEncrypt` (signed and encrypted) |
| `--security-policy` | `Basic256Sha256` with `Sign` or `SignAndEncrypt` | `Basic256Sha256`, `Aes128_Sha256_RsaOaep` or `Aes256_Sha256_RsaPss`; the older, deprecated policies are not offered |
| `--pki` | `pki` in the buffer directory | The connector's certificate folders (below) |
| `--server-cert` | | Trust the OPC UA server's certificate in this file (DER or PEM), with `Sign` or `SignAndEncrypt` (below) |
| `--user` | | Log in with this user name |
| `--password-file` | the `VAJRADB_OPCUA_PASSWORD` variable | File holding `--user`'s password; a password is never taken on the command line, where other users of the machine would see it |
| `--user-cert`, `--user-key` | | Log in with this X.509 user certificate (DER or PEM) and its private key (PEM) instead of a user name |

With security other than None, or a login, the connector first asks the OPC UA server for its endpoints (trying again, from 1 up to 30 seconds apart, while the server cannot be reached) and takes the one with the mode and policy given that accepts the login. If there is none it stops, naming those the server offers: `no endpoint with security mode SignAndEncrypt and policy Aes256_Sha256_RsaPss; it offers: SignAndEncrypt Basic256Sha256 (UserName, Certificate)`. A login the server refuses also stops it (`login refused (BadUserAccessDenied)`), on the first try; after the connector has connected once, a refused session is logged and tried again, as any lost connection is.

**The PKI folders.** `--pki` holds the connector's certificate and what it trusts, in the OPC UA stack's layout:

| Path under `--pki` | |
|---|---|
| `own/cert.der` | The connector's application certificate, made on the first run with security if absent (RSA 2048, valid a year, application URI `urn:vajradb-opcua`); put your own here, with its key, to use a certificate your organisation issues |
| `private/private.pem` | Its private key; keep the folder readable by the connector only |
| `trusted/` | The OPC UA servers' certificates the connector trusts |
| `rejected/` | Server certificates it was shown and did not trust |

**Trusting the server.** The connector never trusts a server's certificate on its own. On the first run it finds the server's certificate unknown, saves it in `rejected/`, and stops:

```text
OPC UA server opc.tcp://plc1:4840/: its certificate is not trusted. It is in /var/lib/vajradb-opcua/pki/rejected/PLC1 [3f2a...].der: check it is the server's (thumbprint 3f2a...), then move it to /var/lib/vajradb-opcua/pki/trusted to trust it
```

Compare the thumbprint with the one the OPC UA server shows for its own certificate, move the file to `trusted/` (keeping its name), and start the connector again. The certificate must also name the host in `--endpoint` and be within its validity dates. If the server changes its certificate while the connector runs, the connector sees it when reconnecting fails: a new certificate already in `trusted/` is taken at once, with a new session (`it presents a new certificate, which is trusted; connecting with it`), and an untrusted one stops the connector with the same error as at start, the certificate saved in `rejected/`, until it is trusted.

**Trusting the server from a file.** Where certificates are provisioned ahead, by configuration management or in a container, give the server's certificate with `--server-cert FILE` instead: the connector checks it is the certificate the server presents, puts it in `trusted/`, and connects with no refused first run. If the server presents another certificate, the connector stops, naming both: `it presents a certificate with thumbprint 9c41..., not the one in --server-cert /etc/vajradb/plc1.der (thumbprint 3f2a...)`.

**Trusting the connector.** Most OPC UA servers likewise refuse a client certificate they do not know: the first session fails and the connector stops (`session refused (BadCertificateUntrusted); if it does not trust the connector's certificate .../pki/own/cert.der, trust it on the server`), and the server puts the connector's certificate in its own rejected list. Trust it there (in the server's configuration tool, or by moving it to the server's trusted certificates), then start the connector again.

`vajradb-opcua browse` takes the same options and connects the same way; give it the connector's `--pki` so it uses the certificate the server already trusts (without `--pki` it uses a temporary folder, with a new certificate).

### As a systemd service

See [Install](install.md#as-systemd-services) for the unit file. `systemctl stop` sends SIGTERM; the connector stops within a second or so, with nothing it has taken lost, and systemd reports a clean stop. `systemctl reload` sends SIGHUP, which [rereads the node list](#change-the-list-while-it-runs), through the unit's `ExecReload=/bin/kill -HUP $MAINPID`. Running as a Windows service is planned.

## Nodes

The node list is a text file, one node per line: the node id, a tab, and the tag to store its values under. Blank lines and lines starting with `#` are skipped.

```text
# node id	tag
ns=2;s=Boiler1.Temperature	plant/boiler1/TI-101
ns=2;s=Boiler1.Running	plant/boiler1/running
ns=3;i=1001	plant/line2/FI-7
```

Node ids are in the OPC UA text form: `ns=<namespace index>;s=<name>`, `;i=<number>`, `;g=<guid>` or `;b=<base64>`. A node or tag listed twice is an error, so the connector does not start.

### Collection settings per node

After the tag, a line may carry settings, each a tab and `key=value`, in any order. A line without them is collected as before: sampled every `--sampling-ms`, unscaled, every change sent.

```text
# node id	tag	settings
schedule	fast	1000
schedule	slow	60000	30000
ns=2;s=Loop1.PV	plant/loop1/PV	schedule=fast	deadband=0.1
ns=2;s=Tank3.Level	plant/tank3/level	schedule=slow	scale=0.01	offset=-5
ns=2;s=Pump4.Speed	plant/pump4/speed	deadband=2%
ns=2;s=Spare.Temp	plant/spare/TI-9	enabled=false
```

| Setting | |
|---|---|
| `schedule=NAME` | Sampled on the [schedule](#schedules) `NAME` instead of every `--sampling-ms` |
| `enabled=false` | Kept in the list but not collected: no subscription, no readings, until the line says `enabled=true` (the default) or loses the setting and the list is [reloaded](#change-the-list-while-it-runs) |
| `deadband=N` | The OPC UA server sends a value only when it differs from the last one sent by more than `N`, in the value's units |
| `deadband=N%` | The same in percent (0 to 100) of the variable's range (its `EURange` property); a server that has no range for the variable refuses the node, which is logged and asked for again as any refused node |
| `scale=X`, `offset=X` | The value stored is the value read × `scale` + `offset` (by default 1 and 0), as for the [Modbus connector](modbus.md#the-register-map); a Bad value is still stored as 0 |

A deadband saves the OPC UA server's and the network's work for a noisy value; storage does not need it, since each tag keeps every value within its [error bound](tags.md#the-error-bound) anyway. A deadband wider than the tag's error bound drops changes the tag would have kept.

An unknown setting, a value that does not parse, or a schedule not declared in the list is an error naming the line.

### Schedules

A schedule is a line `schedule`, its name, its interval in milliseconds and optionally an offset in milliseconds (0 by default, less than the interval), tab-separated, anywhere in the list. Its nodes are sampled every interval, at the offset past each whole multiple of the interval since midnight UTC, 1 January 1970: `schedule	slow	60000	30000` samples on the half minute, and an hourly schedule without an offset on the hour. Offsets keep schedules of one interval from all sampling at the same moment.

Each schedule has a subscription of its own, which publishes at its interval or `--publishing-ms`, whichever is longer. Its nodes are subscribed at the schedule's next time, so the server samples them in step with it; a node the server refused and takes later samples from when it is taken. The OPC UA server decides when it samples, and may choose a slower rate than asked.

### Browse a server for its nodes

`vajradb-opcua browse` connects to an OPC UA server and prints its variables as a node list, each with a tag suggested from its browse path (the browse names below the starting node, joined by `/`), sorted by tag:

```sh
vajradb-opcua browse --endpoint opc.tcp://plc1:4840/ > nodes.tsv
```

```text
# node id	tag: the variables below i=85 on opc.tcp://plc1:4840/
ns=2;s=Boiler1.Running	Boiler1/Running
ns=2;s=Boiler1.Temperature	Boiler1/Temperature
```

| Option | Default | |
|---|---|---|
| `--endpoint` | `opc.tcp://127.0.0.1:4840/` | OPC UA server to browse |
| `--root` | `i=85` (the Objects folder) | Node to start from; its own name is not part of the tags |
| `--depth` | `10` | Levels to go down at most |
| `--max-nodes` | `100000` | Objects and variables to visit at most |
| `--rules FILE` | | Choose and name the variables by [discovery rules](#discovery-rules) |
| `--known FILE` | | Print only the variables not in this node list, for [review](#new-nodes-for-review) |
| `--metadata FILE` | | Also write each variable's description and engineering unit to `FILE`, as [tag metadata](tags.md#names-paths-and-metadata) |
| `--settings FILE` | | Also write the variables' enumerations to `FILE` as [state sets](tags.md#states-and-text), with their tags' settings, for [`vajradb-cli settings`](cli.md#settings) |
| `--strings` | | Also list String and LocalizedText variables, to become string tags |

It follows the hierarchical references (Organizes, HasComponent and their subtypes) but not properties (such as a variable's EURange), visits each node once, and skips the server's own `Server` object (its diagnostics) unless it is `--root`. It leaves out variables whose data type the server says is not a number or a Boolean (strings, unless `--strings` is given, times, structures) and arrays; a variable of a type the server defines itself is kept, since it may be an enumeration or a number. When a limit stops it, it says so on standard error: browse a part with `--root`, or raise the limit. Edit the result before using it: drop what you do not want to keep, and rename the tags to your naming scheme (two variables with the same path get `_2`, `_3`, ...). It connects as the connector does, with the same [security and login options](#security-and-login).

With `--metadata FILE`, it also reads each variable's Description and the display name of its `EngineeringUnits` property (an EUInformation), and writes them to `FILE`, a line per variable that has either, under the same tags as the node list: `tag<TAB>description<TAB>unit`. Control characters in them become spaces. Rename the tags there as in the node list, define the tags, then load it with [`vajradb-cli metadata`](cli.md#metadata):

```sh
vajradb-opcua browse --endpoint opc.tcp://plc1:4840/ --metadata metadata.tsv > nodes.tsv
vajradb-cli metadata metadata.tsv
```

### States and strings

An OPC UA enumeration's values arrive as numbers, its codes, which a [state tag](tags.md#states-and-text) stores as its states' names once its set is defined. With `--settings FILE`, `browse` reads the names: a variable's own `EnumStrings` or `EnumValues` property (as a multi-state discrete variable has), or else its data type's (an enumeration's). It writes them to `FILE` as a settings file: a state set per enumeration, then each such variable's tag as a state tag of its set. A data type's set is named as the data type is, and shared by its variables; a variable's own set is named as its tag. `EnumStrings` give codes 0, 1, 2, ... in order, `EnumValues` each code's display name; an empty name is left out.

With `--strings`, `browse` also lists String and LocalizedText variables, and with `--settings` too, writes their tags to `FILE` as string tags. Without `--strings` its output is as before.

Rename the tags in `FILE` as in the node list, then define them with [`vajradb-cli settings`](cli.md#settings) before starting the connector:

```sh
vajradb-opcua browse --endpoint opc.tcp://plc1:4840/ --strings --settings settings.jsonl > nodes.tsv
vajradb-cli settings settings.jsonl
```

```text
{"set":"MotorState","states":{"Running":1,"Stopped":0,"Tripped":2}}
{"tag":"Boiler1/Pump","codec":"state","states":"MotorState"}
{"tag":"Boiler1/Recipe","codec":"string"}
```

### Discovery rules

Plants name and structure their nodes by convention: `Line1/*/PV`, or an object type for every motor. With `--rules FILE`, `browse` lists only the variables the rules choose, under the tags they give. The file has one rule per line: `include` or `exclude`, then conditions separated by tabs. Blank lines and lines starting with `#` are skipped.

```text
# rules.tsv: the first rule a variable matches decides; one no rule matches is left out
exclude	name=*Spare*
include	type=ns=2;s=MotorType	tag=motors/{-2}/{name}
include	path=Line1/*/PV	datatype=Double	tag=line1/{2}/pv
include	path=Line2/**
```

| Condition | Matches a variable |
|---|---|
| `path=GLOB` | whose browse path below `--root`, joined by `/`, matches: `*` is any part of one browse name, `?` one character, `**` any number of levels (`Line1/**/PV` matches `Line1/PV` and `Line1/A/B/PV`) |
| `name=GLOB` | whose own browse name matches |
| `type=NODE ID` | that has this type definition or one of its subtypes, or is below an object that has one on its path (every variable of every motor, for a motor type, including motors of a type derived from it) |
| `datatype=NAME` or `datatype=NODE ID` | whose DataType is this one or one of its subtypes: a standard data type by its name in the OPC UA specification (`Boolean`, `Int32`, `Float`, `Double`, `Number` for every numeric type, `Integer`, `UInteger`; case matters) or any by node id (`i=11` is `Double`). Subtypes count: `Double` also takes `Duration` |

`browse` reads the subtypes of each type the rules name from the server's type hierarchy (its HasSubtype references) once, at the start of a run.

A rule matches a variable when all its conditions do; `include` with none matches everything. An `include` may name the tag with `tag=TEMPLATE`, in which `{path}` is the browse path joined by `/`, `{name}` the variable's browse name, `{1}`, `{2}`, ... the browse names from the top and `{-1}`, `{-2}`, ... from the variable (`{-2}` is its parent). A rule whose template names a level the path does not have does not match, so the next rule may. Without `tag=`, the tag is the browse path, as without rules. An `include` may also say how its variables are collected, with the settings of a [node list](#node-list) line: `schedule=NAME`, `deadband=N` or `deadband=N%`, `scale=X` and `offset=X` (`include	path=Line1/*/PV	deadband=0.5	schedule=fast`). `browse` prints them on each line it lists; a schedule they name must be in the node list the lines go into. With the file above, `Line1/Motor3/Speed` under a `MotorType` object becomes `motors/Motor3/Speed`, and a Double `Line1/FIC-7/PV` becomes `line1/FIC-7/pv`. A rule that cannot be read stops `browse` with its line (`line 3: unknown key "colour"`).

```sh
vajradb-opcua browse --endpoint opc.tcp://plc1:4840/ --rules rules.tsv > nodes.tsv
```

#### New nodes for review

Programs change, and new nodes appear. With `--known nodes.tsv`, the connector's node list, `browse` prints only the variables the rules choose that the list does not have, under tags it does not use (`_2` added to one it does). Run it on a schedule, writing to a file someone reviews; it never changes the node list. Add the lines you want to `nodes.tsv` and reload the connector; for those you do not want, add an `exclude` rule so they are not listed again.

```sh
# crontab: every night at 02:00, the nodes found since, in new-nodes.tsv
0 2 * * * vajradb-opcua browse --endpoint opc.tcp://plc1:4840/ --rules /etc/vajradb/rules.tsv --known /etc/vajradb/nodes.tsv > /var/lib/vajradb-opcua/new-nodes.tsv.tmp && mv /var/lib/vajradb-opcua/new-nodes.tsv.tmp /var/lib/vajradb-opcua/new-nodes.tsv
```

Writing to a temporary file and moving it keeps the last list if a run fails (the OPC UA server is down, say): `browse` exits non-zero and prints nothing then. With `--metadata FILE` it writes the new variables' descriptions and units too.

### Discover nodes while it runs

Where new nodes should be collected without review, the connector can run the discovery rules itself: with `--discover rules.tsv` it browses the server over its own session when it starts, every `--discover-ms` (an hour by default) and on each SIGHUP, and collects the variables the rules choose besides those of the node list.

```sh
vajradb-opcua --endpoint opc.tcp://plc1:4840/ --nodes /etc/vajradb/nodes.tsv \
  --discover /etc/vajradb/rules.tsv --discover-ms 600000 \
  --create-rules /etc/vajradb/create.tsv --token-file /etc/vajradb/opcua.token ...
```

- **New nodes** the rules choose are subscribed to under the tag the rules give (`_2` added to one already used), with the schedule, deadband and scaling of the rule that chose them (the default schedule, no deadband and unscaled where it gives none), and logged (`node ns=2;s=Pump7.Speed: discovered, tag "pumps/Pump7/Speed"`). A schedule a rule names must be in the node list; a browse whose rules name one it lacks fails, is logged, and keeps the nodes found before. A node the node list has is collected as the list says, never as a discovered one.
- **Their tags.** With [`--create-tags` or `--create-rules`](mqtt.md#creating-tags), the tags of new nodes are created in the server's catalog with the settings the creation rules give, up to `--create-per-hour`; without, their readings are skipped until someone defines the tags, as for any tag.
- **Nodes gone.** A discovered node the server no longer has, or the rules no longer choose, is dropped and logged (`no longer found by the discovery rules`); its tag and history stay in the server. When `--discover-depth` or `--discover-max-nodes` stops a browse early, the nodes found before that it did not reach are kept.
- **Kept across restarts.** The discovered nodes are written to `--discovered` (by default `discovered.tsv` in the buffer directory) as a node list, `node id<TAB>tag` and their settings, each time they change, and read at start, so they are collected at once, before the first browse ends. A discovered node keeps its tag for as long as it is found, even if the rules would now name it otherwise. One whose schedule the node list no longer has is collected on the default schedule, and logged, until a browse says otherwise.
- **Rules reread.** Each browse reads the rules file again, so an edited file applies on the next SIGHUP: a discovered node whose rule now gives other settings is subscribed again with them, and logged (`collected with other settings`). A rules file that does not parse is logged and the nodes found before are kept. A browse that fails (the server is gone, say) is logged and tried at the next interval.
- **Health.** The [health tags](#health-tags) under `discovery/` count the nodes discovered and dropped, and say when the last browse ended, how long it took and whether it succeeded.

Each browse reads the server's address space below `--discover-root` as `browse` does, so keep the interval long on a large server.

### Change the list while it runs

On SIGHUP (`kill -HUP <pid>`, or `systemctl reload vajradb-opcua`) the connector rereads its node list: it subscribes to the nodes added or turned on, drops the nodes removed or turned off, and keeps the others subscribed as they are, so their values have no gap; a node whose tag changed stores its next values under the new tag. A node whose schedule or deadband changed, or whose schedule's interval or offset changed, is subscribed again with the new settings; a new scale or offset applies to the next value. A node added, turned on or subscribed again sends its current value first, as at start. It logs each node added, removed, given another tag or other settings, and a line counting them. A list that cannot be read, or has a bad line, is refused with the reason (`line 3: ...`) and the connector keeps the list it had.

Unless asked to, the connector creates no tags: a reading is stored only if its tag is in the server's [catalog](tags.md). Add the tags you want to keep, with their codec and error bound, before or while the connector runs; readings of other tags are skipped, as for the [MQTT connector](mqtt.md#tags). With `--create-tags` or `--create-rules`, it creates them itself, as many as `--create-per-hour` allows: see [Creating tags](mqtt.md#creating-tags).

## Values, times and quality

- **Values.** Booleans (stored as 1 and 0) and numbers of every OPC UA numeric type (`SByte` to `UInt64`, `Float`, `Double`) are stored. An enumeration's value is its number (its code), which a [state tag](tags.md#states-and-text) whose set has the enumeration's codes and names stores as its state. Strings, and a LocalizedText's text, are text, for a string tag (or a state tag, as a state's name). Anything else (arrays, structures, an empty value, NaN) is skipped: each such node is logged once, and the skipped values are counted in the minute log line.
- **Quality.** A value's status code is stored as its quality unchanged: OPC UA status codes are VajraDB's [quality codes](quality.md), so sub-codes such as `BadSensorFailure` and the info bits are kept. A Bad value (status `0x80000000` and up) has no value: it is stored as 0, whatever the OPC UA server sent with it.
- **Time.** A reading's time is the value's source timestamp, else its server timestamp, else the time the connector received it, to the millisecond. The connector buffers milliseconds and sends them in the server's [time unit](server.md#time-unit), which it reads from the server: rounded down to whole seconds for a server in seconds.
- **Changes, not samples.** OPC UA sends a node's value when it changes (value or status), not every sampling interval, so a steady value is stored once. The connector asks the OPC UA server to queue up to two publishing intervals' worth of samples per node, so a change between two publishes is not lost.

## Connection

If the OPC UA server cannot be reached at start, or the connection is lost, the connector retries, waiting from 1 second up to 30 seconds between tries, for as long as it runs. When it is back the subscription is moved to the new session, or created again if the OPC UA server lost it (after a restart, say), and the current value of every node comes again. Should a reconnect leave a second subscription or a node subscribed twice, the connector logs it and deletes the extra one. While disconnected it stores nothing: no Bad readings, and no guessed values. A trend shows a gap in the readings. Values that changed during the outage are recovered only if the OPC UA server kept the subscription and its queue (a short outage); otherwise they are lost, since reading the OPC UA server's own history is not supported yet.

## Health tags

Every minute (`--health-ms`), the connector writes its own state as readings of tags under `_vajradb/connector/NAME/`, where `NAME` is `--name` (by default `vajradb-opcua@HOST`, the machine's host name), so a site can trend and alert on a connector as on any tag. They go through the buffer like readings: health written while the server is down arrives once it is back, at the times it was written.

| Tag under `_vajradb/connector/NAME/` | |
|---|---|
| `endpoint/connected` | 1 while connected to the OPC UA server; else 0, Bad with the status code the client stack gave for the lost or failed connection (`BadNotConnected`, `0x808A0000`, before the first connection, also while a connector with security waits for the server to answer) |
| `readings/received` | Readings received and put in the buffer, since the connector started |
| `readings/sent` | Readings the server has taken, the health readings among them, since the connector started |
| `readings/dropped` | Readings dropped because the buffer was full, since the connector started |
| `readings/skipped` | Readings skipped because their tag is not in the server's catalog, since the connector started |
| `readings/rejected` | Readings dropped before or without the server storing them: health readings its token may not write (403), or a time that does not fit the server's unit, since the connector started |
| `readings/refused` | Readings the server refused one at a time (400, such as one too far ahead of its clock), found by splitting a refused batch, and dropped, since the connector started |
| `readings/unreadable` | Values that were not a number or a Boolean, since the connector started |
| `buffer/readings`, `buffer/bytes` | Readings in the buffer the server has not taken yet, and the bytes the buffer holds on disk |
| `buffer/oldest_age_seconds` | How old the oldest reading in the buffer is, by its time; 0 when the buffer is empty |
| `last_send_time` | When the server last took a batch, in seconds since the Unix epoch; written once one has been sent |
| `process/cpu_seconds`, `process/resident_memory_bytes` | The connector's CPU time (user and system) and resident memory, as the server's metrics name them; Linux only |
| `tags/created`, `tags/capped` | With [`--create-tags`](mqtt.md#creating-tags): tags created in the server's catalog, and tags held back because `--create-per-hour` was reached, since the connector started |
| `discovery/nodes` | With [`--discover`](#discover-nodes-while-it-runs): the discovered nodes collected now |
| `discovery/added`, `discovery/removed` | With `--discover`: nodes discovered, and discovered nodes dropped because no longer found, since the connector started |
| `discovery/last_time` | With `--discover`: when the last browse ended, in seconds since the Unix epoch; written once one has |
| `discovery/last_duration_seconds` | With `--discover`: how long the last browse took |
| `discovery/last_ok` | With `--discover`: 1 if the last browse succeeded; 0 if it failed (the server gone, a rules file that does not parse, a schedule the node list lacks), and the nodes found before were kept |

The counters start again from 0 when the connector restarts. A full buffer drops health readings too, without counting them.

The connector defines its health tags in the server's catalog itself, lossless (every value kept exactly; one point a minute each), when the server lets it: with no tokens, an `admin` token, or a `write` token [limited to a prefix](server.md#1-make-tokens) that covers them. With another `write` token it cannot: it logs that once and skips them, like any tag not in the catalog, and the readings go on as before. To keep them anyway, define the tags with an admin token (`PUT /tags` with `"codec": "lossless"`, see [Tags](server.md#tags)); a token limited to a prefix must then cover them too. If it does not, the server refuses the health readings (403): the connector sends them apart from the other readings, so those go on flowing, drops them and logs that once until the server takes them again. `--health-ms 0` turns health tags off.

## Configuration on the server

At start and after each reload (SIGHUP), the connector reports its configuration to the server, under its `--name`: the node list (`--nodes`, role `nodes`), the discovery rules (`--discover`, role `discover`) and the creation rules (`--create-rules`, role `create`), if given, and what it connects to: `endpoint`. The files go as they are on disk, once they parse; one that does not is not reported, as the connector keeps running what it had. No secret is sent: tokens, passwords, keys and certificates stay on the connector's machine. Anyone who may read the server sees them with [`GET /connectors`](server.md#connectors) and `GET /connectors/NAME/config`, and an agent with MCP's `connectors` tool.

The server takes the report only from a token that may write the connector's health tags (`_vajradb/connector/NAME/`); with another it refuses it, and the connector logs that and goes on collecting. A server that cannot be reached is tried again every 30 seconds; a server older than 0.10 refuses the report, which the connector logs and otherwise ignores.

An admin, or an agent with an admin token, can change the node list (role `nodes`) and the discovery rules (role `discover`) through the server ([Changing a connector's files](server.md#changing-a-connectors-files)): the connector picks a change up within a second or so, checks it as it does on SIGHUP, and either writes the files where they are and rereads them, or refuses it with the reason and keeps what runs. It logs `applied a change from the server` or `refused a change from the server` with the reason. The creation rules are not changed this way.

## Delivery

- **On disk first.** Every value the connector receives goes to the buffer on disk (`--buffer`), synced in groups, before it is sent.
- **Sent in order.** A sender drains the buffer to the VajraDB server in batches, oldest first, and removes each batch once the server has stored it. When the server cannot be reached it retries, waiting up to 30 seconds between tries, while the buffer grows.
- **When the buffer is full** (`--buffer-mb`), new readings are dropped, not old ones: the connector logs `BUFFER FULL` once, counts what it drops, and logs again when there is room.
- **A clean stop** (SIGTERM, Ctrl-C) stops taking values, syncs the buffer, closes the OPC UA session and exits 0. What the VajraDB server has not taken stays in the buffer for the next start.
- **At least once** to the VajraDB server, as for the MQTT connector: a batch may be sent twice, and the server keeps one copy.
- **A batch the server refuses** (`400`, such as a value whose source time is too far ahead of its clock) is split until each refused reading is alone; the rest are stored, and each refused one is logged, counted in `readings/refused` and dropped, as for the [MQTT connector](mqtt.md#delivery).
- **One connector per buffer.** The connector holds a lock on its buffer directory while it runs; a second one started on the same directory exits with an error naming it. A killed connector leaves no lock behind.
- **A crash can lose the last values.** The OPC UA client stack acknowledges notifications to the OPC UA server itself, so values received in the moment before the connector is killed (not stopped), and not yet synced, are lost; a clean stop loses nothing it has received.

## Not yet

- Reading the OPC UA server's history to fill an outage.
- Arrays and structures; events and alarms.
- Discovering string variables and state sets while running (`--discover` takes numbers only): use `browse --strings --settings` and review.
- Two-state discrete variables' `TrueState` and `FalseState` as a state set: a Boolean is stored as 1 and 0.
- Running as a Windows service.
