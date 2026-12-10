# Tags and compression

## Tags

A tag is one measured or computed quantity: a temperature, a flow, a valve position, a setpoint. VajraDB stores one series per tag: each reading's timestamp, value and [quality](quality.md).

Timestamps are whole numbers of one unit since the Unix epoch, the same for every tag on a server: milliseconds, unless the data directory was created in seconds, microseconds or nanoseconds (see [Time unit](server.md#time-unit)). Readings may arrive late or out of order, for example when a connector catches up after an outage: VajraDB stores them exactly and merges them in when the tag is read, without moving the values around them (see [Running the server](server.md)). A reading at a time that already has one replaces it.

## The error bound

Each tag that is compressed has a **deviation**, `dev`, in the tag's own units. VajraDB guarantees that reading a stored tag back gives every original reading to within `dev`. It drops the readings it can reconstruct within that bound, and stores the rest.

Choose `dev` from what the reading is worth, not from what the sensor reports: a temperature transmitter accurate to ±0.2 °C gains nothing from a 0.01 °C bound. A common starting point is the instrument's accuracy, or about 0.1% to 1% of its range.

The data can suggest a bound too: [`vajradb-cli suggest`](cli.md#suggest) measures a series' noise and proposes `dev` at about three times its standard deviation, with the compression it would give ([`vajradb-cli settings`](cli.md#settings) loads its suggestions; an agent asks MCP's `suggest_bound`). A bound below the noise stores the noise; one well above it may hide real changes, so check the suggestion against the instrument's accuracy.

A tag also has a **step**: stored values are rounded to multiples of it, which makes them much cheaper to store. By default it is the largest power of ten no bigger than `dev / 4` (for `dev` = 0.5, a step of 0.1). Setting it to the sensor's resolution is also a good choice.

## Maximum time between stored points

A flat tag stores almost nothing: a temperature that holds within `dev` all day may store two points. A tag can set a **maximum gap**, `max_gap`, in its time unit (for millisecond timestamps, 60000 is a minute): VajraDB then stores a point at least that often, as long as readings keep arriving, even when the value stays within the bound. The history then shows the tag was alive, and no line or held value spans hours of stored silence. It is 0 by default, meaning no maximum.

The extra points come from the readings themselves, so every value read back is still within `dev`. When the readings themselves stop for longer than `max_gap` (a sensor or connector outage), there is nothing to store in between: the stored points either side are the last reading before the outage and the first after it. So a gap between stored points is never longer than `max_gap` unless no reading arrived in it, or the readings in it are Bad: a Bad stretch stores its status, not its values (see [Quality](quality.md)), and reads as Bad until the next stored point.

## Codecs

| Codec | For | Read back by |
|---|---|---|
| **Swinging door** | Continuous signals: temperatures, pressures, flows | Straight lines between stored points |
| **Optimal line segments** (`pla`) | Continuous signals, especially smooth ones | Straight lines between stored points |
| **Deadband** | Step tags: setpoints, modes, states, counts | Holding each value until the next |
| **Lossless** | Tags that need every reading exactly: custody transfer, regulatory, audit | The readings as written |

For continuous signals, neither line codec wins everywhere: swinging door is a little smaller at tight bounds, optimal line segments up to 2.7 times smaller at loose bounds and on smooth data. A planned improvement will store each sealed block with whichever of the two is smaller.

When a compressed tag's block would be smaller stored exactly, as when `dev` is close to the sensor's resolution, VajraDB stores that block's readings exactly instead, so compression never costs more space than lossless storage. Reading such a block gives back the readings themselves, which are within any `dev`.

How much space this saves depends on the data. On eight public datasets, at 1% of each series' range, VajraDB stores 0.003 to 0.94 bytes per reading, against 0.19 to 3.5 bytes for the same data stored losslessly. The [compression](../compression.md) chapter has the full numbers.

## Setting a tag's codec

A tag must be in the catalog before readings for it are accepted. The catalog is a text file, `catalog.tsv`, with one tag per line: its name, codec (`swinging_door`, `pla`, `deadband` or `lossless`), `dev`, `step` and `max_gap`, separated by tabs:

```text
# tag	codec	dev	step	max_gap
plant/area1/TI-101	swinging_door	0.2	0.01	60000
plant/area1/FV-101	deadband	0.5	0.1	0
plant/area1/FQ-200	lossless	0	0	0
```

`dev` must be at least 0, `step` from 0 to twice `dev`, and `max_gap` at least 0; all three are ignored for lossless tags. A line without `max_gap`, as in catalogs written before it existed, means 0. Tag names can be up to 65,535 bytes and contain anything but control characters. Tags are added or changed through the server (`PUT /tags`, see [Running the server](server.md)), with `vajradb-cli import --codec` (see [The command-line tool](cli.md)), or by editing the file while the server is stopped. A change of settings takes effect at the tag's next sealed block.

## Names, paths and metadata

Name tags as paths separated by `/`, from the site down to the measurement, as Unified Namespace topics are: `plant/area1/pump3/flow`. The server can then be browsed a level at a time (`GET /browse`, MCP's `browse`), as a folder tree, each path with the number of tags beneath it.

A tag can also say what it measures, for the people and AI agents looking for it, without changing how it is stored:

- a **description**, such as `Pump 3 discharge flow`;
- a **unit**, the engineering unit of its values, such as `m3/h` or `degC`;
- **labels**, `key=value` pairs, such as `area=1` and `kind=pump`.

All three are optional, and none may hold control characters (tabs, line breaks); a label's key is not empty and has no `=`. They are set with `PUT /tags` or MCP's `define_tag` (on their own, without the settings, see [Running the server](server.md#tags)), loaded from a file with [`vajradb-cli metadata`](cli.md#metadata) (through a server, or into a stopped directory with `--dir`) (which [`vajradb-opcua browse --metadata`](opcua.md#browse-a-server-for-its-nodes) writes from what the OPC UA server knows), and returned by `GET /tags`, the [SQL](sql.md) `tags` table and MCP. `GET /tags?search=...` and MCP's `find_tags` search names, descriptions, units and labels ([Finding tags](server.md#finding-tags)).

In `catalog.tsv` they follow `max_gap`, only on the lines of tags that have them: the description, the unit, the expected interval if set (below), then a column per label:

```text
plant/area1/pump3/flow	pla	0.5	0.1	0	Pump 3 discharge flow	m3/h	60000	area=1	kind=pump
```

The expected interval is the only column after the unit without `=`, so a line without it, as written before it existed, reads as it did.

## Tags that stop updating

A tag whose device or connector failed quietly keeps its last value: its trend looks flat, not broken. A tag can say how often it should update, `stale_after`, in the directory's time unit (for millisecond timestamps, 60000 is a minute). It is **stale** when its current value, the latest reading the server has, sealed or not, is older than that by the server's clock, or when it has never had a reading. It is 0 by default, meaning none; it must be at least 0.

`stale_after` is metadata, like the description: it never changes how the tag is stored, and it is set the same way, with `PUT /tags` or MCP's `define_tag`, with the settings or alone. Set it a few times longer than the tag's update rate, so one late reading does not flag it.

Stale tags are listed by `GET /tags?stale=true` and MCP's `find_tags` ([Finding stale tags](server.md#finding-stale-tags)), shown in the [SQL](sql.md) `tags` table (`last`, `stale`), and counted in `/metrics` (`vajradb_stale_tags`, [Monitoring](server.md#monitoring)). A tag without `stale_after` is checked only when a request gives an age of its own.

