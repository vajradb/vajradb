# Tags and compression

## Tags

A tag is one measured or computed quantity: a temperature, a flow, a valve position, a setpoint. VajraDB stores one series per tag: each reading's timestamp, value and [quality](quality.md).

Timestamps are whole numbers of one unit since the Unix epoch, the same for every tag on a server: milliseconds, unless the data directory was created in seconds, microseconds or nanoseconds (see [Time unit](server.md#time-unit)). Readings may arrive late or out of order, for example when a connector catches up after an outage: VajraDB stores them exactly and merges them in when the tag is read, without moving the values around them (see [Running the server](server.md)). A reading at a time that already has one replaces it.

## The error bound

Each tag that is compressed has a **deviation**, `dev`, in the tag's own units. VajraDB guarantees that reading a stored tag back gives every original reading to within `dev`. It drops the readings it can reconstruct within that bound, and stores the rest.

Throughout this guide, a **reading** is a value as it arrives from the plant, and a **point** is what a tag stores of its readings, within its bound (a stored value with its time and quality; not a tag, as some historians use the word): a tag stored to a bound keeps far fewer points than the readings it received, and a lossless tag keeps a point for every reading.

Choose `dev` from what the reading is worth, not from what the sensor reports: a temperature transmitter accurate to ±0.2 °C gains nothing from a 0.01 °C bound. A common starting point is the instrument's accuracy, or about 0.1% to 1% of its range.

The data can suggest a bound too: [`vajradb-cli suggest`](cli.md#suggest) measures a series' noise and proposes `dev` at about three times its standard deviation, with the compression it would give ([`vajradb-cli settings`](cli.md#settings) loads its suggestions; an agent asks MCP's `suggest_bound`). A bound below the noise stores the noise; one well above it may hide real changes, so check the suggestion against the instrument's accuracy.

A tag also has a **step**: stored values are rounded to multiples of it, which makes them much cheaper to store. By default it is the largest power of ten no bigger than `dev / 4` (for `dev` = 0.5, a step of 0.1). Setting it to the sensor's resolution is also a good choice. Values come back written at the step's decimals: with a step of 0.01, 490.21, never 490.21000000000004.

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

For continuous signals, neither line codec wins everywhere: swinging door is a little smaller at tight bounds, optimal line segments smaller at loose bounds and on smooth data. [`vajradb-cli bench`](cli.md#bench) shows both on your own data.

A compressed tag never costs much more space than storing it losslessly, give or take about 1%: when exact storage would be smaller, as when `dev` is close to the sensor's resolution, VajraDB stores those readings exactly, and reading them back gives the readings themselves, which are within any `dev`.

How much space this saves depends on the data. On eight public datasets, at 1% of each series' range, VajraDB stores 0.003 to 0.94 bytes per reading, against 0.19 to 3.5 bytes for the same data stored losslessly.

## Setting a tag's codec

A tag must be in the catalog before readings for it are accepted. The catalog ([Data on disk](data-on-disk.md#the-catalog)) holds each tag's name, codec (`swinging_door`, `pla`, `deadband` or `lossless`, or `state` and `string` for [states and text](#states-and-text)), `dev`, `step` and `max_gap`:

```text
tag                 codec          dev  step  max_gap
plant/area1/TI-101  swinging_door  0.2  0.01  60000
plant/area1/FV-101  deadband       0.5  0.1   0
plant/area1/FQ-200  lossless       0    0     0
```

`dev` must be at least 0, `step` from 0 to twice `dev`, and `max_gap` at least 0; all three are ignored for lossless tags. Tag names can be up to 65,535 bytes and contain anything but control characters. Tags are added or changed through the server (`PUT /tags`, see [Running the server](server.md)), with `vajradb-cli import --codec`, or from a file with `vajradb-cli settings`, through a server or into a stopped directory with `--dir` (see [The command-line tool](cli.md)). A change of settings takes effect at the tag's next sealed block.

## States and text

Plants record states as well as measurements: a pump Running, Stopped or Tripped, a batch phase, a recipe name, an operator's comment. Two kinds of tag hold them:

- A **state tag** (`codec` `state`) takes its values from a named **state set**, each state a name and a whole-number code: `PumpState` with `Stopped` 0, `Running` 1, `Tripped` 2. Readings are written as a state's name or its code, as a PLC or an OPC UA enumeration gives it, and every answer gives the name.
- A **string tag** (`codec` `string`) takes any text, up to 65,535 bytes: a recipe name, a batch id, a comment. Free text takes disk for each different string; with a [retention period](server.md#keeping-history-for-a-set-time), that disk is used again once the readings that held the strings are removed.

Both keep every reading exactly, and hold each value until the next, as a step tag does: a trend draws them as bands, and an interpolated value is the state or text at that time. `dev`, `step` and `max_gap` are ignored. A reading with a Bad [quality](quality.md) holds no value: its state or text is answered as null, and its quality is kept. They have no averages, totals or statistics: `/time-weighted` and `/stats` refuse them. [`/time-in-state`](server.md#time-in-state) answers instead how long each state or string held, and how often it was entered.

A state set is defined before the tags that use it, with `PUT /states` (role `admin`):

```sh
curl -X PUT localhost:8650/states -H 'Content-Type: application/json' \
  -d '{"set": "PumpState", "states": {"Stopped": 0, "Running": 1, "Tripped": 2}}'
curl -X PUT localhost:8650/tags -H 'Content-Type: application/json' \
  -d '{"tag": "plant/area1/pump3/state", "codec": "state", "states": "PumpState"}'
curl -X PUT localhost:8650/tags -H 'Content-Type: application/json' \
  -d '{"tag": "plant/area1/batch/recipe", "codec": "string"}'
```

`PUT /states` takes one set or an array of them. Names may not be empty or hold control characters, no two states of a set share a name or a code, and codes are whole numbers from -2^53 to 2^53. Putting a set again changes it: states may be added and renamed, but a code once in a set stays in it (a set that leaves one out is refused with `400`), since readings already stored may hold it. A token limited to a prefix of tags cannot change sets, which any tag may use. `PUT /states?dry_run=true` checks the sets the same way and changes nothing, answering per set its `set`, `change` (`new`, `changed` or `unchanged`) and `states`, each state whose code would change with its `old` and `new` code (`null` where the state is not in the set), as [`PUT /tags?dry_run=true`](server.md#trying-a-change-first) does for tags. `GET /states` lists the sets, and `GET /tags` gives a state tag's set as `states`. A set is shared by every tag that names it: renaming a state renames it in every answer, past readings included.

A tag's kind never changes: a numeric tag cannot become a state or string tag, nor the other way, nor a state tag take another set (`400`); define a new tag instead.

A data directory that holds a state set, a state tag or a string tag is not opened by VajraDB 0.7, which refuses it at start. One without them opens in either.

## Names, paths and metadata

Name tags as paths separated by `/`, from the site down to the measurement, as Unified Namespace topics are: `plant/area1/pump3/flow`. The server can then be browsed a level at a time (`GET /browse`, MCP's `browse`), as a folder tree, each path with the number of tags beneath it.

A tag can also say what it measures, for the people and AI agents looking for it, without changing how it is stored:

- a **description**, such as `Pump 3 discharge flow`;
- a **unit**, the engineering unit of its values, such as `m3/h` or `degC`;
- **labels**, `key=value` pairs, such as `area=1` and `kind=pump`.

All three are optional, and none may hold control characters (tabs, line breaks); a label's key is not empty and has no `=`. They are set with `PUT /tags` or MCP's `define_tag` (on their own, without the settings, see [Running the server](server.md#tags)), loaded from a file with [`vajradb-cli metadata`](cli.md#metadata) (through a server, or into a stopped directory with `--dir`) (which [`vajradb-opcua browse --metadata`](opcua.md#browse-a-server-for-its-nodes) writes from what the OPC UA server knows), and returned by `GET /tags`, the [SQL](sql.md) `tags` table and MCP. `GET /tags?search=...` and MCP's `find_tags` search names, descriptions, units and labels ([Finding tags](server.md#finding-tags)).

## Tags that stop updating

A tag whose device or connector failed quietly keeps its last value: its trend looks flat, not broken. A tag can say how often it should update, `stale_after`, in the directory's time unit (for millisecond timestamps, 60000 is a minute). It is **stale** when its current value, the latest reading the server has, sealed or not, is older than that by the server's clock, or when it has never had a reading. It is 0 by default, meaning none; it must be at least 0.

`stale_after` is metadata, like the description: it never changes how the tag is stored, and it is set the same way, with `PUT /tags` or MCP's `define_tag`, with the settings or alone. Set it a few times longer than the tag's update rate, so one late reading does not flag it.

A tag can also say how long its history is kept, `retention`, set the same way; see [Keeping history for a set time](server.md#keeping-history-for-a-set-time).

Stale tags are listed by `GET /tags?stale=true` and MCP's `find_tags` ([Finding stale tags](server.md#finding-stale-tags)), shown in the [SQL](sql.md) `tags` table (`last`, `stale`), and counted in `/metrics` (`vajradb_stale_tags`, [Monitoring](server.md#monitoring)). A tag without `stale_after` is checked only when a request gives an age of its own, over HTTP or in SQL.

