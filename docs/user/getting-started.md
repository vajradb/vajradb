# Getting started

This page takes you from installing VajraDB to a first tag, its first readings and a first query, then measures how small it stores your own data.

## Install

[Install](install.md) the programs from a release, or build them from source. Then, in an empty directory:

```sh
vajradb-server
```

It makes the data directory `data` here and prints `listening on 127.0.0.1:8650`. Leave it running, and use another terminal for the rest. (From a source checkout without installing, `cargo run --release -p vajradb-server` does the same.)

## A first tag

Readings are stored only for tags in the catalog. Add one: a temperature, stored with [swinging door](tags.md) compression, each value read back within 0.5 of the reading:

```sh
curl -X PUT localhost:8650/tags -H 'Content-Type: application/json' \
  -d '{"tag": "plant/area1/TI-101", "codec": "swinging_door", "dev": 0.5, "step": 0.1}'
curl localhost:8650/tags
```

```json
[{"tag":"plant/area1/TI-101","codec":"swinging_door","dev":0.5,"step":0.1,"max_gap":0}]
```

## First readings

Write four readings a minute apart. Times are milliseconds since 1970-01-01 UTC (here from 2026-01-01 00:00); a connector does this for you from MQTT or OPC UA.

```sh
curl -X POST localhost:8650/points -H 'Content-Type: application/json' -d '[
  {"tag": "plant/area1/TI-101", "t": 1767225600000, "v": 20.0},
  {"tag": "plant/area1/TI-101", "t": 1767225660000, "v": 21.0},
  {"tag": "plant/area1/TI-101", "t": 1767225720000, "v": 22.1},
  {"tag": "plant/area1/TI-101", "t": 1767225780000, "v": 21.6}
]'
```

The server answers once the readings are on disk.

## A first query

The stored points, and the value every 30 seconds:

```sh
curl 'localhost:8650/recorded?tag=plant%2Farea1%2FTI-101&start=1767225600000&end=1767225780000'
curl 'localhost:8650/interpolated?tag=plant%2Farea1%2FTI-101&start=1767225600000&end=1767225780000&interval=30000'
```

```json
[{"t":1767225600000,"v":20.0,"q":0},{"t":1767225720000,"v":22.1,"q":0},{"t":1767225780000,"v":21.6,"q":0}]
[{"t":1767225600000,"v":20.0,"q":0},{"t":1767225630000,"v":20.525,"q":0},{"t":1767225660000,"v":21.05,"q":0},...]
```

The reading of 21.0 was not stored: the line from 20.0 to 22.1 passes within 0.5 of it, so reading the tag at that time gives 21.05. That is the error bound at work; a tag whose every reading must be kept uses the `lossless` codec. `q` is each point's [quality](quality.md), 0 for Good.

## See it in the browser

The server serves a [web page](web.md) for browsing tags and drawing their trends. Its trend opens on the last 24 hours, so first write readings that fall in it: an hour of them ending now, one a second and oldest first, a slow wave with a little noise:

```sh
python3 -c '
import json, math, random, time
now = int(time.time() * 1000)
print(json.dumps([{"tag": "plant/area1/TI-101", "t": now - i * 1000,
  "v": round(21 + 2 * math.sin(i / 300) + random.gauss(0, 0.1), 2)} for i in range(3599, -1, -1)]))
' | curl -X POST localhost:8650/points -H 'Content-Type: application/json' -d @-
```

Then open <http://127.0.0.1:8650/> (or `http://localhost:8650/`; the server refuses other names for itself), open `plant` and `area1`, and pick `TI-101`: its settings, current value and trend, and its recorded values below, which download as CSV.

From here:

- [Running the server](server.md): the other queries (snapshot, plot values, time-weighted averages), tokens and HTTPS.
- [SQL](sql.md): the same queries in SQL, from Python or a JDBC client such as DBeaver.
- [The web page](web.md): what the page shows, and the token it asks for when the server needs one.
- [Grafana](grafana.md): trends and tables on a dashboard.
- [MQTT connector](mqtt.md), [OPC UA connector](opcua.md) and [Modbus connector](modbus.md): readings from a broker, a PLC or a field device instead of `curl`.
- [Tags and compression](tags.md): choosing each tag's codec and error bound.

## Measure compression on your data

Export one tag's history to a CSV file with one reading per line, either `timestamp,value` (integer timestamps, in any unit, strictly increasing) or just `value`. A header line is skipped, and commas, semicolons or tabs all work as separators.

```sh
vajradb-cli bench my-tag.csv
```

The output lists, for error bounds from 0.1% to 5% of the series' value range, how many points each codec keeps and the size on disk in bytes per input point:

```text
my-tag.csv: 50000 points, value range 10.340000000000002
       dev      step      door    B/pt       pla    B/pt  deadband    B/pt  parquet
  lossless         -     50000   0.682                                        5.049
    0.0103     0.001     42268   0.738     43858   0.786     41724   0.650    5.082
    0.0517      0.01     21066   0.470     18744   0.426     21948   0.435    2.201
...
```

- **dev**: the error bound for that row, in the tag's units.
- **door**, **pla**, **deadband**: points kept by each codec (see [Tags and compression](tags.md)).
- **B/pt**: bytes per input point in a Vortex file. For comparison, the well-known Gorilla encoding stores about 1.37 bytes per point losslessly.
- **lossless**: storing every reading exactly.

The run also checks that every codec stays within its bound on every reading, and that lossless storage gives back every value bit for bit; it stops with an error if not.

## Compare with published results

`scripts/public-datasets.sh` downloads eight public time series used in the compression literature and runs the same measurement on each. Results are in the [compression](../compression.md) chapter.
