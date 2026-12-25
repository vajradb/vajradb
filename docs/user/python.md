# Python

The `vajradb` package is the Python client: the historian queries over the [HTTP API](server.md#queries) and [SQL](sql.md) over Arrow Flight SQL, answered as [Arrow](https://arrow.apache.org/docs/python/) tables, and writing readings and defining tags. It is pure Python, needing only `pyarrow`, and Python 3.9 or later. Its source is [vajradb/vajradb-python](https://github.com/vajradb/vajradb-python), Apache 2.0, versioned apart from the server.

```sh
pip install vajradb
```

A table goes to pandas with `.to_pandas()` (`pip install pandas`) and to Polars with `polars.from_arrow(table)`.

## Connect

```python
import vajradb

db = vajradb.Client("http://127.0.0.1:8650")
```

With [tokens and TLS](server.md#authentication-and-tls), give the token (its text) and the server's certificate (or its CA's) as a PEM file; leave `ca` out for a certificate the system trusts:

```python
token = open("analyst.token").read().strip()
db = vajradb.Client("https://historian:8650", token=token, ca="/etc/vajradb/cert.pem")
```

The token's [role](server.md#authentication-and-tls) decides what the client may do: `read` for queries and SQL, `write` to write readings (and, limited to a prefix, to create tags under it), `admin` to define tags. A request the server refuses raises `vajradb.Error`, with the HTTP status as `status` and the server's message (`404: no tag "plant/area1/TI-999"`).

## Queries

Each query takes one tag or a list of up to 100, and a range `start` to `end`, both included. A time is a whole number in the data directory's [time unit](server.md#time-unit), an RFC 3339 string (`"2026-01-01T00:00:00Z"`) or a `datetime` (one without a zone is UTC); as over HTTP, one finer than the unit is rounded inwards. A width (`interval`) is a whole number in the unit or a `timedelta`.

| Method | Answer |
|---|---|
| `recorded(tags, start, end)` | The stored points in the range, every one: it reads in pages, so the server's 1,000,000-value bound does not apply |
| `interpolated(tags, start, end, interval)` | The value at `start`, `start + interval`, ... up to `end` |
| `plot(tags, start, end, intervals=N)` or `interval=W` | Per part of the range, the first, last, smallest and largest point |
| `time_weighted(tags, start, end)` | One row per tag: `average`, `integral` (value × time unit), `duration` |
| `time_in_state(tag, start, end, interval=None)` | For a state or string tag, as [`/time-in-state`](server.md#time-in-state): a row per value held or entered per interval, `t`, `t_end`, `value`, `bad`, `time`, `entries` |
| `snapshot(tags)` | Each tag's current value |
| `wide(tags, start, end, interval)` | One table with a row per time on the grid and a column per tag, as [`GET /wide`](server.md#wide-tables) answers: `t`, then each tag's value under its name and quality under the name with `.q`. Read in pages, so no bound on the rows; `start` and `end` finer than the unit raise `ValueError` |

The points come as a table of `tag`, `t` (a UTC timestamp in the directory's unit), `v` (a double) and `q` (the [quality code](quality.md)); `v` is null where the quality is Bad, as in SQL. When a point holds text, a [state or string tag](tags.md#states-and-text)'s state name or string, the table gains a `text` column holding it, `v` being null there; `wide` gives such a tag's column as text. `time_weighted` raises `Error` (400) for them. See [How values are read](server.md#queries) for what each query answers.

```python
from datetime import datetime, timedelta, timezone

start = datetime(2026, 1, 1, tzinfo=timezone.utc)
table = db.interpolated(["plant/area1/TI-101", "plant/area1/TI-102"],
                        start, start + timedelta(hours=1), timedelta(minutes=1))
wide = db.wide(["plant/area1/TI-101", "plant/area1/TI-102"],
               start, start + timedelta(hours=1), timedelta(minutes=1)).to_pandas()
```

The catalog:

| Method | Answer |
|---|---|
| `tags()` | Every tag: `tag`, `codec`, `dev`, `step`, `max_gap`, `description`, `unit`, `labels` (a map), `stale_after`, `retention` (the tag's own period, null when it takes the server's) |
| `find_tags(search, path=None, limit=None)` | The tags with every word of `search` somewhere in their name, description, unit or labels, ignoring case ([Finding tags](server.md#finding-tags)), under `path`; at most `limit` (default 100), with a warning if more match. With `stale=True`, only [stale tags](server.md#finding-stale-tags) (or, with `stale_after=AGE`, those not updated within `AGE`), with `last`, their current value's time |
| `browse(path=None)` | What is directly beneath `path`: a dict of `paths` (a table of `path` and the number of `tags` under it), `tags` (a table as `tags()` gives) and `truncated` |
| `states()` | Every [state set](tags.md#states-and-text), a row per state: `set`, `state` (its name), `code` |

`tags()` also gives `states`, a state tag's set.

## SQL

`sql(query)` runs a query over [Flight SQL](sql.md) and returns its answer as a table, with the same token and certificate as the HTTP API. The server must be started with `--flight`; the client asks it for its Flight SQL port and connects to it on the URL's host. To give the address yourself (behind a proxy, say), pass `flight="HOST:PORT"` to `Client`.

```python
hourly = db.sql("""
    SELECT date_trunc('hour', t) AS hour, avg(value) AS average
    FROM interpolated('plant/area1/TI-101', now() - interval '1 day', now(), interval '1 minute')
    GROUP BY 1 ORDER BY 1
""").to_pandas()
```

## Writing

`write(readings)` writes readings (role `write`): a list of dicts with `tag`, `t`, `v` (a number; for a state tag a state's name or code, for a string tag a string) and optionally `q` (0, Good, if left out), or a table with those columns: a `pyarrow.Table`, or a pandas or Polars DataFrame. `t` is a whole number in the time unit, a `datetime`, an RFC 3339 string or a timestamp column; one finer than the unit raises `ValueError` rather than being rounded. The tags must be defined first.

```python
db.write([
    {"tag": "plant/area1/TI-101", "t": 1767225600000, "v": 21.37},
    {"tag": "plant/area1/TI-101", "t": 1767225601000, "v": 21.40, "q": 1073741824},
])
db.write(df)  # a DataFrame with columns tag, t, v (and q)
```

The readings go in requests of 10,000, each stored whole or refused whole, as [`POST /readings`](server.md#writing-readings) stores a batch: if one is refused, the requests before it are stored. NaN and infinity cannot be sent.

`define(tag, ...)` defines a tag or changes it (role `admin`), as [`PUT /tags`](server.md#tags) does: with `codec` (and `dev`, `step`, `max_gap` as it needs) its settings, and its metadata, `description`, `unit` (the engineering unit), `labels` (a dict), `stale_after` and `retention` (how long its history is kept, see [Keeping history for a set time](server.md#keeping-history-for-a-set-time)); metadata left out stays as it is.

```python
db.define("plant/area1/TI-101", codec="swinging_door", dev=0.5, step=0.1,
          description="Boiler 1 outlet temperature", unit="degC", labels={"area": "1"})
```

`define_tags(tags)` defines or changes many tags at once, each as `define` does, through [`PUT /tags` with a list](server.md#many-tags-in-one-request): `tags` is a list of dicts with the keys `define` takes, `tag` in each, or a table with those columns (a `pyarrow.Table`, a pandas or Polars DataFrame; a null is a key left out, and a map column is `labels`). The tags go in requests of 10,000, in order, each applied whole or refused whole: a refused one raises `vajradb.Error` naming the entry by its index in `tags`, and the requests before it stay applied.

```python
db.define_tags([
    {"tag": "line2/TI-201", "codec": "swinging_door", "dev": 0.5, "step": 0.1, "unit": "degC"},
    {"tag": "line2/FT-202", "codec": "lossless", "description": "Feed flow"},
])
db.define_tags(pandas.read_csv("tags.csv"))  # columns tag, codec, dev, step, unit, ...
```

`create_tags(tags)` defines the tags that are not yet defined and leaves the others exactly as they are, as [`POST /tags/create`](server.md#creating-tags-only) does: for an `admin` token, or a `write` token [limited to a prefix](server.md#1-make-tokens), which creates only under it. `tags` is as for `define_tags`, with `tag` and `codec` in each. It answers a table of `tag` and `created`, a row per dict: true if the tag was defined, false if it already was. The tags go in requests of 10,000, each created whole or refused whole.

```python
db.create_tags([
    {"tag": "line2/TI-201", "codec": "swinging_door", "dev": 0.5, "unit": "degC"},
    {"tag": "line2/FT-202", "codec": "lossless"},
])
```

`define_states(name, states, dry_run=False)` defines a state set or changes it (role `admin`), as `PUT /states` does: `states` a dict of each state's name to its code. With `dry_run=True` it changes nothing and answers what would change, as [`PUT /states?dry_run=true`](tags.md#states-and-text) does: a dict of `set`, `change` and `states`. A state tag names it: `define(tag, codec="state", states=name)`; a string tag is `codec="string"`.

```python
db.define_states("PumpState", {"Stopped": 0, "Running": 1, "Tripped": 2})
db.define("plant/area1/P-101/state", codec="state", states="PumpState")
db.write([{"tag": "plant/area1/P-101/state", "t": 1767225600000, "v": "Running"}])
```

`delete_tag(tag)` deletes a tag and `purge()` removes deleted tags' history from disk (role `admin`; `purge` refuses a token limited to tags), as [deleting](server.md#deleting-a-tag) and [purging](server.md#purging-deleted-tags) over HTTP do. `purge()` answers a dict of the `tags` purged, the archive `files` removed and the `bytes` freed.

```python
db.delete_tag("plant/area1/TI-999")
db.purge()  # {"tags": ["plant/area1/TI-999"], "files": 12, "bytes": 48213990}
```
