# SQL

The server can answer SQL over [Arrow Flight SQL](https://arrow.apache.org/docs/format/FlightSql.html), so Python, BI tools, [Grafana](grafana.md) and any JDBC or ODBC client that speaks Flight SQL can query it. The historian queries are table functions, with the same arguments and answers as the [HTTP API](server.md#queries), and ordinary SQL (`WHERE`, `JOIN`, aggregates, ...) works on top. The SQL engine is [DataFusion](https://datafusion.apache.org/); its [SQL reference](https://datafusion.apache.org/user-guide/sql/index.html) lists the functions and syntax available.

SQL only reads: anything but a query (`CREATE`, `INSERT`, `COPY`, `SET`, ...) is refused. Readings are written and tags changed over the [HTTP API](server.md).

## Turn it on

Flight SQL is off unless `--flight` gives an address to serve it on:

```sh
vajradb-server --dir data --flight 127.0.0.1:8651
```

It prints `flight sql listening on ADDRESS` at start. With `--tokens`, every call needs a token, of any role (all of them may query); with `--tls-cert` and `--tls-key`, Flight SQL is served over TLS only, with the same certificate as HTTPS. See [Authentication and TLS](server.md#authentication-and-tls). As for HTTP, serving beyond `127.0.0.1` without `--tokens` logs a `WARNING` at start.

## Tables and functions

Times are in the data directory's [time unit](server.md) (`--unit`, milliseconds unless the directory was created otherwise). `start` and `end` are both included, and each may be a timestamp or, as over HTTP, an RFC 3339 string (`'2026-01-01T00:00:00Z'`) or a whole number in that unit; `interpolated`'s `interval` may be an interval or a whole number. `plot`'s last argument is a whole number of intervals, or an interval (`interval '1 minute'`), their width: the range is then cut into the fewest intervals no wider than it, at most 250,000, as over HTTP. In the answers, `t` is a timestamp (UTC, in the directory's unit), so it compares with `now()` and timestamp literals and works with `date_trunc`, `date_bin` and the like.

| Name | Arguments | Rows |
|---|---|---|
| `recorded(tag, start, end)` | | The stored points in the range: `t`, `value`, `quality` |
| `interpolated(tag, start, end, interval)` | `interval` > 0 | The value at `start`, `start + interval`, ... up to `end`: `t`, `value`, `quality` |
| `plot(tag, start, end, intervals)` | 1 to 250,000 `intervals`, or an interval: their width | Per interval, the first, last, smallest and largest point: `t`, `value`, `quality` |
| `time_weighted(tag, start, end)` | | One row: `average`, `integral` (value × time unit), `duration` (the time covered) |
| `stats(tag, start, end)`, `stats(tag, start, end, interval)` | `interval` > 0, an interval or a whole number | One row for the range, or one per interval: `t`, `t_end`, `count`, `event_average`, `time_average`, `min`, `min_t`, `max`, `max_t`, `range`, `std_dev`, `percent_good`, as [`/stats`](server.md#statistics-per-interval) defines them |
| `time_in_state(tag, start, end)`, `time_in_state(tag, start, end, interval)` | a state or string tag; `interval` as `stats`' | One row per state held or entered in the range, or in each interval, then one for Bad: `t`, `t_end`, `value` (the state's name or the string, null in the Bad row), `bad`, `time` (in the directory's unit) and `entries`, as [`/time-in-state`](server.md#time-in-state) defines them |
| `wide(start, end, interval, tag, ...)` | `interval` > 0; one or more tags, at most 100 | Several tags on one grid, as [`/wide`](server.md#wide-tables): `t`, then per tag its value (null where Bad) as `"<tag>"` and quality as `"<tag>.q"` |
| `tags` | | The catalog: `tag`, `codec`, `dev`, `step`, `max_gap`, the [metadata](tags.md#names-paths-and-metadata) `description`, `unit`, `labels` (a JSON object, keys sorted, such as `{"area":"1"}`) and `stale_after`, null where unset; `last`, the time of the tag's current value (null if none), and `stale`, whether it is [stale](tags.md#tags-that-stop-updating) by the server's clock as the query starts (null without `stale_after`); and `retention`, the tag's own [retention period](server.md#keeping-history-for-a-set-time) (null when it takes the directory's) |
| `snapshot` | | Each tag's current value: `tag`, `t`, `value`, `quality` |
| `events` | | The [events](events.md), one row each, deleted and expired ones left out: `id`, `version`, `type`, `start`, `end` (null while open), `source` and `key` (null if none), `author`, `written`, `properties` (a JSON object, such as `{"product":"A-12"}`), `prefixes` (a list of the [path prefixes](events.md#an-event-about-a-whole-area) it links, empty if none) and `tag_count` (how many tags it links itself). `end` is a word of SQL's own: write it `"end"` |
| `event_tags` | | The tags each event links itself, not those its prefixes cover: `event` (its `id`) and `tag` |

- `t` is a timestamp in UTC, in the directory's unit; `quality`, `duration` and `max_gap` are 64-bit integers, `duration` and `max_gap` in the directory's unit; `value`, `average`, `integral`, `dev` and `step` are doubles. `quality` is the [quality code](quality.md).
- **`value` is null where the quality is Bad**, so aggregates such as `avg(value)` and `count(value)` skip Bad values. Over HTTP it is null too, unless asked for `bad=stored`; every value is the same as over HTTP, bit for bit, with the same error bound.
- A [state or string tag](tags.md#states-and-text)'s `value` is its code, a whole number (null where Bad). `text(tag, value)` gives its name: the state's name or the string, null for a numeric tag. `time_weighted` and `stats` refuse such tags, and `time_in_state` answers only them, its `value` the name itself:

  ```sql
  SELECT t, text('plant/area1/pump3/state', value) AS state
  FROM recorded('plant/area1/pump3/state', now() - interval '1 day', now())
  ```

  ```sql
  SELECT value, time / 3600000.0 AS hours, entries
  FROM time_in_state('plant/area1/pump3/state', now() - interval '1 day', now())
  WHERE NOT bad
  ```

- `interpolated` outside the stored points gives a row with `value` and `quality` both null, as over HTTP.
- The arguments must be constants: a tag name in single quotes, then times, as strings (`'2026-01-01T00:00:00Z'`, or with an offset, `'2026-01-01T01:00:00+01:00'`) or timestamps (`TIMESTAMP '2026-01-01T00:00:00'`, `now() - interval '1 hour'`), one without a zone being UTC, intervals (`interval '1 minute'`, not months, which vary in length) or whole numbers. The interval cannot be a string. Any argument may be an expression of constants and `now()`. To query a list of tags, `UNION ALL` one call per tag, or `JOIN` them on `t`.
- A `start` or `end` finer than the directory's unit is rounded inwards (`start` up, `end` down), which keeps exactly the stored points the range holds, so `now()`, which has nanoseconds, works in any directory; the answer's `t` column says the times used. An interval must be a whole number of the unit (in a millisecond directory, `interval '1 microsecond'` is refused), and every time must be within the unit's range.
- A query returns at most 1,000,000 values per function call, as over HTTP. An unknown tag or a wrong argument is an error naming it.
- The tables are in catalog `vajradb`, schema `public`; `information_schema` is there too.

## Example queries

```sql
-- One value a minute for an hour.
SELECT t, value, quality
FROM interpolated('plant/area1/TI-101', TIMESTAMP '2026-01-01T00:00:00',
                  TIMESTAMP '2026-01-01T01:00:00', interval '1 minute');

-- The same with times as strings, as over HTTP.
SELECT t, value, quality
FROM interpolated('plant/area1/TI-101', '2026-01-01T00:00:00Z',
                  '2026-01-01T01:00:00Z', interval '1 minute');

-- The same with times as whole numbers, here in milliseconds.
SELECT t, value, quality
FROM interpolated('plant/area1/TI-101', 1767225600000, 1767229200000, 60000);

-- The last hour, up to now.
SELECT t, value FROM recorded('plant/area1/TI-101',
    now() - interval '1 hour', now());

-- Two tags side by side, and their difference.
SELECT a.t, a.value AS inlet, b.value AS outlet, a.value - b.value AS difference
FROM interpolated('plant/area1/TI-101', TIMESTAMP '2026-01-01T00:00:00',
                  TIMESTAMP '2026-01-01T01:00:00', interval '1 minute') a
JOIN interpolated('plant/area1/TI-102', TIMESTAMP '2026-01-01T00:00:00',
                  TIMESTAMP '2026-01-01T01:00:00', interval '1 minute') b USING (t);

-- Hourly averages of one-minute interpolated values (close to time-weighted).
SELECT date_trunc('hour', t) AS hour, avg(value) AS average, count(value) AS good
FROM interpolated('plant/area1/TI-101', TIMESTAMP '2026-01-01T00:00:00',
                  TIMESTAMP '2026-01-02T00:00:00', interval '1 minute')
GROUP BY 1 ORDER BY 1;

-- The time-weighted average over the stored points, exactly.
SELECT average, duration FROM time_weighted('plant/area1/TI-101',
    TIMESTAMP '2026-01-01T00:00:00', TIMESTAMP '2026-01-02T00:00:00');

-- Each hour's averages, extremes and how much of it was Good.
SELECT t, time_average, min, max, percent_good FROM stats('plant/area1/TI-101',
    TIMESTAMP '2026-01-01T00:00:00', TIMESTAMP '2026-01-02T00:00:00', interval '1 hour');

-- Two tags side by side on one grid, without a join.
SELECT * FROM wide(TIMESTAMP '2026-01-01T00:00:00', TIMESTAMP '2026-01-01T01:00:00',
                   interval '1 minute', 'plant/area1/TI-101', 'plant/area1/TI-102');

-- Every value outside its limits, and Bad stretches, over the last day.
SELECT t, value FROM recorded('plant/area1/TI-101',
    now() - interval '1 day', now())
WHERE value > 80;
SELECT t, quality FROM recorded('plant/area1/TI-101',
    TIMESTAMP '2026-01-01T00:00:00', TIMESTAMP '2026-01-02T00:00:00')
WHERE value IS NULL;

-- Current values of one area, tags not updated for ten minutes, and the settings of
-- every bounded tag.
SELECT tag, value FROM snapshot WHERE tag LIKE 'plant/area1/%';
SELECT tag, t FROM snapshot WHERE t < now() - interval '10 minutes';
SELECT tag, codec, dev FROM tags WHERE codec <> 'lossless';

-- Tags by their metadata.
SELECT tag, description, unit FROM tags WHERE labels LIKE '%"area":"1"%';
-- Tags that stopped updating: by their stale_after, or by an age of the query's own.
SELECT tag, last FROM tags WHERE stale;
SELECT tag, last FROM tags WHERE last IS NULL OR last < now() - interval '1 hour';
```

## Python

The [Python client](python.md) runs SQL with `sql(query)`, and the historian queries over HTTP, as Arrow tables. Any Flight SQL client works too; with the [ADBC Flight SQL driver](https://arrow.apache.org/adbc/current/driver/flight_sql.html) (`pip install adbc-driver-flightsql pyarrow`, and `pandas` for `fetch_df`):

```python
import adbc_driver_flightsql.dbapi as flight_sql

with flight_sql.connect("grpc://127.0.0.1:8651", autocommit=True) as conn, conn.cursor() as cur:
    cur.execute(
        "SELECT t, value FROM interpolated('plant/area1/TI-101', "
        "TIMESTAMP '2026-01-01T00:00:00', TIMESTAMP '2026-01-01T01:00:00', interval '1 minute')"
    )
    table = cur.fetch_arrow_table()  # or cur.fetch_df() for pandas
```

With tokens and TLS, give the token and the server's certificate (or its CA's):

```python
import adbc_driver_flightsql.dbapi as flight_sql
from adbc_driver_flightsql import DatabaseOptions

token = open("grafana.token").read().strip()
conn = flight_sql.connect(
    "grpc+tls://historian:8651",
    autocommit=True,  # there are no transactions; this skips a warning
    db_kwargs={
        DatabaseOptions.AUTHORIZATION_HEADER.value: f"Bearer {token}",
        DatabaseOptions.TLS_ROOT_CERTS.value: open("/etc/vajradb/cert.pem").read(),
    },
)
```

## DBeaver and other JDBC clients

Use the [Arrow Flight SQL JDBC driver](https://arrow.apache.org/docs/java/flight_sql_jdbc_driver.html) (Maven `org.apache.arrow:flight-sql-jdbc-driver`). In DBeaver, use its **Arrow Flight SQL** driver if your version lists one under *New Database Connection*; otherwise add one under *Database → Driver Manager* with the driver jar and the class `org.apache.arrow.driver.jdbc.ArrowFlightJdbcDriver`. On Java 17 and later the driver needs the JVM option `--add-opens=java.base/java.nio=org.apache.arrow.memory.core,ALL-UNNAMED` (in DBeaver, a line in `dbeaver.ini` after `-vmargs`).

Without TLS, the URL is:

```text
jdbc:arrow-flight-sql://127.0.0.1:8651/?useEncryption=false
```

With TLS, leave `useEncryption` out (it is on by default) and name the server's certificate (or its CA's) as a PEM file; with tokens, give the token:

```text
jdbc:arrow-flight-sql://historian:8651/?tlsRootCerts=/etc/vajradb/cert.pem&token=TOKEN
```

A client that only has user and password fields (DBeaver's connection dialog, say) can log in with any user name and the token as the password: the driver sends them in a handshake, and the server answers with the token to use from then on. Keep the token out of saved URLs where you can; DBeaver keeps passwords in its credentials store.

DBeaver's navigator shows the `tags` and `snapshot` tables; run the table functions from an SQL editor. Statements are prepared without parameters: write the values into the query.

ODBC clients (Excel, Power BI, Tableau) need an Arrow Flight SQL ODBC driver (Dremio's, for one, works with any Flight SQL server); point it at the same address, with the token as the password. These have not been tried with VajraDB yet.
