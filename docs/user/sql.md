# SQL

The server can answer SQL over [Arrow Flight SQL](https://arrow.apache.org/docs/format/FlightSql.html), so Python, BI tools and any JDBC or ODBC client that speaks Flight SQL can query it. The historian queries are table functions, with the same arguments and answers as the [HTTP API](server.md#queries), and ordinary SQL (`WHERE`, `JOIN`, aggregates, ...) works on top. The SQL engine is [DataFusion](https://datafusion.apache.org/); its [SQL reference](https://datafusion.apache.org/user-guide/sql/index.html) lists the functions and syntax available.

SQL only reads: anything but a query (`CREATE`, `INSERT`, `COPY`, `SET`, ...) is refused. Readings are written and tags changed over the [HTTP API](server.md).

## Turn it on

Flight SQL is off unless `--flight` gives an address to serve it on:

```sh
vajradb-server --dir data --flight 127.0.0.1:8651
```

It prints `flight sql listening on ADDRESS` at start. With `--tokens`, every call needs a token, of any role (all of them may query); with `--tls-cert` and `--tls-key`, Flight SQL is served over TLS only, with the same certificate as HTTPS. See [Authentication and TLS](server.md#authentication-and-tls). As for HTTP, serving beyond `127.0.0.1` without `--tokens` logs a `WARNING` at start.

## Tables and functions

Times are whole numbers in the unit the readings were written in, as over HTTP. `start` and `end` are both included.

| Name | Arguments | Rows |
|---|---|---|
| `recorded(tag, start, end)` | | The stored points in the range: `t`, `value`, `quality` |
| `interpolated(tag, start, end, interval)` | `interval` > 0 | The value at `start`, `start + interval`, ... up to `end`: `t`, `value`, `quality` |
| `plot(tag, start, end, intervals)` | 1 to 250,000 `intervals` | Per interval, the first, last, smallest and largest point: `t`, `value`, `quality` |
| `time_weighted(tag, start, end)` | | One row: `average`, `integral` (value × time unit), `duration` (the time covered) |
| `tags` | | The catalog: `tag`, `codec`, `dev`, `step`, `max_gap` |
| `snapshot` | | Each tag's current value: `tag`, `t`, `value`, `quality` |

- `t`, `quality` and `duration` are 64-bit integers, `value`, `average`, `integral`, `dev` and `step` doubles. `quality` is the [quality code](quality.md).
- **`value` is null where the quality is Bad**, so aggregates such as `avg(value)` and `count(value)` skip Bad values. Over HTTP, `recorded`, `plot` and `/snapshot` give a Bad stored point's value as stored (0); otherwise every value is the same as over HTTP, bit for bit, with the same error bound.
- `interpolated` outside the stored points gives a row with `value` and `quality` both null, as over HTTP.
- The arguments must be constants: a tag name in single quotes and whole numbers. To query a list of tags, `UNION ALL` one call per tag, or `JOIN` them on `t`.
- A query returns at most 1,000,000 values per function call, as over HTTP. An unknown tag or a wrong argument is an error naming it.
- The tables are in catalog `vajradb`, schema `public`; `information_schema` is there too.

## Example queries

```sql
-- One value a minute (times in milliseconds) for an hour.
SELECT to_timestamp_millis(t) AS time, value, quality
FROM interpolated('plant/area1/TI-101', 1767225600000, 1767229200000, 60000);

-- Two tags side by side, and their difference.
SELECT a.t, a.value AS inlet, b.value AS outlet, a.value - b.value AS difference
FROM interpolated('plant/area1/TI-101', 0, 3600000, 60000) a
JOIN interpolated('plant/area1/TI-102', 0, 3600000, 60000) b USING (t);

-- Hourly averages of one-minute interpolated values (close to time-weighted).
SELECT t / 3600000 AS hour, avg(value) AS average, count(value) AS good
FROM interpolated('plant/area1/TI-101', 0, 86400000, 60000)
GROUP BY 1 ORDER BY 1;

-- The time-weighted average over the stored points, exactly.
SELECT average, duration FROM time_weighted('plant/area1/TI-101', 0, 86400000);

-- Every value outside its limits, and Bad stretches.
SELECT t, value FROM recorded('plant/area1/TI-101', 0, 86400000) WHERE value > 80;
SELECT t, quality FROM recorded('plant/area1/TI-101', 0, 86400000) WHERE value IS NULL;

-- Current values of one area, and the settings of every bounded tag.
SELECT tag, value FROM snapshot WHERE tag LIKE 'plant/area1/%';
SELECT tag, codec, dev FROM tags WHERE codec <> 'lossless';
```

## Python

With the [ADBC Flight SQL driver](https://arrow.apache.org/adbc/current/driver/flight_sql.html) (`pip install adbc-driver-flightsql pyarrow`, and `pandas` for `fetch_df`):

```python
import adbc_driver_flightsql.dbapi as flight_sql

with flight_sql.connect("grpc://127.0.0.1:8651", autocommit=True) as conn, conn.cursor() as cur:
    cur.execute("SELECT t, value FROM interpolated('plant/area1/TI-101', 0, 3600000, 60000)")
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
