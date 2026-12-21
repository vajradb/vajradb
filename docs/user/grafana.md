# Grafana

[Grafana](https://grafana.com/oss/grafana/) can chart and tabulate VajraDB's data with data sources it already has, two ways:

- **SQL over Flight SQL**, through Grafana's built-in **InfluxDB** data source in its SQL mode, which speaks Arrow Flight SQL. The historian queries are [table functions](sql.md#tables-and-functions), and Grafana's time range goes into them as arguments. Nothing to install.
- **The HTTP API**, through the **Infinity** data source plugin (`yesoreyeram-infinity-datasource`, maintained by Grafana Labs), which reads JSON from a URL. Grafana's time range goes into the [query](server.md#queries) parameters.

Both work with a `read` token and TLS. SQL is the more flexible of the two (joins with the `tags` table, aggregates); the HTTP API needs no `--flight`. This page sets up both, from provisioning files you can copy, and a dashboard with a trend and a table from each.

![A Grafana trend panel over the SQL data source: two boiler temperatures on the left axis and a feedwater flow on the right, over a day, the first temperature's line broken for 45 minutes where its readings were Bad](../images/grafana-trend.png)

Tried with Grafana OSS 13.4.0 (the `grafana/grafana` image), its InfluxDB data source 13.2.0, Infinity 4.1.9 and VajraDB 0.8.0.

## 1. The server

Run the server with tokens, TLS and Flight SQL, as in [Authentication and TLS](server.md#authentication-and-tls), and make Grafana a `read` token:

```sh
vajradb-cli token --role read --name grafana grafana.token >> /etc/vajradb/tokens
vajradb-server --dir /var/lib/vajradb --listen 0.0.0.0:8650 --flight 0.0.0.0:8651 \
  --tokens /etc/vajradb/tokens --tls-cert /etc/vajradb/cert.pem --tls-key /etc/vajradb/key.pem
```

The certificate must name the host Grafana connects to; here it is `historian`. The examples assume the data directory's [time unit](server.md#time-unit) is milliseconds, the default; see [Other time units](#other-time-units) otherwise.

## 2. Grafana's files

Grafana needs the token and the server's certificate (or its CA's). Put them in a folder for Grafana, readable by the user Grafana runs as (uid 472 in its image; `vajradb-cli token` makes the token file readable by its owner only):

```text
grafana/
  vajradb/
    grafana.token
    cert.pem
  provisioning/
    datasources/vajradb.yaml
    dashboards/vajradb.yaml
  dashboards/
    vajradb.json
```

The provisioning files are below. To run Grafana in a container with them:

```sh
cd grafana
docker run -d --name grafana -p 3000:3000 --add-host historian:10.0.0.5 \
  -e GF_PLUGINS_PREINSTALL_SYNC=yesoreyeram-infinity-datasource \
  -e SSL_CERT_DIR=/etc/ssl/certs:/etc/grafana/vajradb \
  -v ./vajradb:/etc/grafana/vajradb:ro \
  -v ./provisioning:/etc/grafana/provisioning:ro \
  -v ./dashboards:/var/lib/grafana/dashboards:ro \
  grafana/grafana:13.4.0
```

- `GF_PLUGINS_PREINSTALL_SYNC` installs Infinity at start. Elsewhere, `grafana cli plugins install yesoreyeram-infinity-datasource`.
- `SSL_CERT_DIR` adds the folder with `cert.pem` to the certificates Grafana trusts. The InfluxDB data source has no setting for a CA certificate, so without this its connection fails with `x509: certificate signed by unknown authority`. A certificate from a CA the machine already trusts needs nothing. Outside a container, add the certificate to the system's trust store instead (`update-ca-trust` or `update-ca-certificates`).
- `--add-host` is only needed when `historian` is not in DNS.

### Data sources

`provisioning/datasources/vajradb.yaml`:

```yaml
apiVersion: 1
datasources:
  - name: VajraDB SQL
    uid: vajradb-sql
    type: influxdb
    url: https://historian:8651
    jsonData:
      version: SQL
    secureJsonData:
      token: $__file{/etc/grafana/vajradb/grafana.token}
  - name: VajraDB HTTP
    uid: vajradb-http
    type: yesoreyeram-infinity-datasource
    url: https://historian:8650
    jsonData:
      auth_method: bearerToken
      allowedHosts:
        - https://historian:8650
      tlsAuthWithCACert: true
    secureJsonData:
      bearerToken: $__file{/etc/grafana/vajradb/grafana.token}
      tlsCACert: $__file{/etc/grafana/vajradb/cert.pem}
```

`$__file{...}` reads the token from its file, so it is in no provisioning file. Both data sources send it as `Authorization: Bearer`. `allowedHosts` limits the URLs Infinity's queries may name, so the token goes to the server only. *Connections → Data sources → Test* checks each one.

Set up by hand instead, the same fields are: for **InfluxDB**, query language *SQL*, URL `https://historian:8651` and the token (the database name can stay empty); for **Infinity**, authentication *Bearer Token* with the token, *With CA Cert* with the certificate's PEM text, and `https://historian:8650` under *Allowed hosts*.

### Dashboards

`provisioning/dashboards/vajradb.yaml` loads the dashboards in the `dashboards` folder:

```yaml
apiVersion: 1
providers:
  - name: vajradb
    folder: VajraDB
    type: file
    options:
      path: /var/lib/grafana/dashboards
```

`dashboards/vajradb.json` is the dashboard below, with five panels: a trend and a table over SQL, a trend and a table over HTTP, and two tags interpolated at Grafana's interval in one HTTP query.

<details>
<summary><code>dashboards/vajradb.json</code></summary>

```json
{
  "uid": "vajradb",
  "title": "VajraDB",
  "time": { "from": "now-24h", "to": "now" },
  "panels": [
    {
      "id": 1, "type": "timeseries", "title": "Trend (SQL)",
      "gridPos": { "x": 0, "y": 0, "w": 12, "h": 9 },
      "datasource": { "type": "influxdb", "uid": "vajradb-sql" },
      "targets": [
        {
          "refId": "A", "datasource": { "type": "influxdb", "uid": "vajradb-sql" },
          "format": "time_series", "rawMode": true,
          "rawSql": "SELECT CAST(t AS TIMESTAMP) AS time, value AS \"TI-101\"\nFROM plot('plant/area1/TI-101', $__timeFrom, $__timeTo, interval '$__interval_ms milliseconds')"
        },
        {
          "refId": "B", "datasource": { "type": "influxdb", "uid": "vajradb-sql" },
          "format": "time_series", "rawMode": true,
          "rawSql": "SELECT CAST(t AS TIMESTAMP) AS time, value AS \"TI-102\"\nFROM plot('plant/area1/TI-102', $__timeFrom, $__timeTo, interval '$__interval_ms milliseconds')"
        }
      ]
    },
    {
      "id": 2, "type": "table", "title": "Current values (SQL)",
      "gridPos": { "x": 12, "y": 0, "w": 12, "h": 9 },
      "datasource": { "type": "influxdb", "uid": "vajradb-sql" },
      "targets": [
        {
          "refId": "A", "datasource": { "type": "influxdb", "uid": "vajradb-sql" },
          "format": "table", "rawMode": true,
          "rawSql": "SELECT s.tag, g.description, s.value, g.unit, s.quality, CAST(s.t AS TIMESTAMP) AS time\nFROM snapshot s JOIN tags g USING (tag)\nWHERE s.tag LIKE 'plant/area1/%'\nORDER BY s.tag"
        }
      ]
    },
    {
      "id": 3, "type": "timeseries", "title": "Trend (HTTP)",
      "gridPos": { "x": 0, "y": 9, "w": 12, "h": 9 },
      "datasource": { "type": "yesoreyeram-infinity-datasource", "uid": "vajradb-http" },
      "targets": [
        {
          "refId": "A", "datasource": { "type": "yesoreyeram-infinity-datasource", "uid": "vajradb-http" },
          "type": "json", "source": "url", "parser": "backend", "format": "timeseries",
          "url": "https://historian:8650/plot",
          "url_options": { "method": "GET", "params": [
            { "key": "tag", "value": "plant/area1/TI-101" },
            { "key": "start", "value": "${__from:date:iso}" },
            { "key": "end", "value": "${__to:date:iso}" },
            { "key": "interval", "value": "${__interval_ms}" },
            { "key": "bad", "value": "null" }
          ] },
          "columns": [
            { "selector": "t", "text": "time", "type": "timestamp_epoch" },
            { "selector": "v", "text": "TI-101", "type": "number" }
          ]
        }
      ]
    },
    {
      "id": 4, "type": "table", "title": "Recorded (HTTP)",
      "gridPos": { "x": 12, "y": 9, "w": 12, "h": 9 },
      "datasource": { "type": "yesoreyeram-infinity-datasource", "uid": "vajradb-http" },
      "targets": [
        {
          "refId": "A", "datasource": { "type": "yesoreyeram-infinity-datasource", "uid": "vajradb-http" },
          "type": "json", "source": "url", "parser": "backend", "format": "table",
          "url": "https://historian:8650/recorded",
          "url_options": { "method": "GET", "params": [
            { "key": "tag", "value": "plant/area1/TI-101" },
            { "key": "start", "value": "${__from:date:iso}" },
            { "key": "end", "value": "${__to:date:iso}" },
            { "key": "limit", "value": "10000" },
            { "key": "bad", "value": "null" }
          ] },
          "root_selector": "points",
          "columns": [
            { "selector": "t", "text": "time", "type": "timestamp_epoch" },
            { "selector": "v", "text": "value", "type": "number" },
            { "selector": "q", "text": "quality", "type": "number" }
          ]
        }
      ]
    },
    {
      "id": 5, "type": "timeseries", "title": "Two tags in one query (HTTP)",
      "gridPos": { "x": 0, "y": 18, "w": 24, "h": 8 },
      "transformations": [ { "id": "prepareTimeSeries", "options": { "format": "multi" } } ],
      "datasource": { "type": "yesoreyeram-infinity-datasource", "uid": "vajradb-http" },
      "targets": [
        {
          "refId": "A", "datasource": { "type": "yesoreyeram-infinity-datasource", "uid": "vajradb-http" },
          "type": "json", "source": "url", "parser": "backend", "format": "timeseries",
          "url": "https://historian:8650/interpolated",
          "url_options": { "method": "GET", "params": [
            { "key": "tag", "value": "plant/area1/TI-101" },
            { "key": "tag", "value": "plant/area1/TI-102" },
            { "key": "start", "value": "${__from:date:iso}" },
            { "key": "end", "value": "${__to:date:iso}" },
            { "key": "interval", "value": "${__interval_ms}" }
          ] },
          "root_selector": "$reduce($each($, function($v, $k){ $v.{\"tag\": $k, \"t\": t, \"v\": v} }), $append)",
          "columns": [
            { "selector": "t", "text": "time", "type": "timestamp_epoch" },
            { "selector": "tag", "text": "tag", "type": "string" },
            { "selector": "v", "text": "value", "type": "number" }
          ]
        }
      ]
    }
  ]
}
```

</details>

The sections below explain the queries, for writing your own panels.

## Queries over SQL

In a panel on the **VajraDB SQL** data source, switch the editor to code and write SQL as in [SQL](sql.md). Grafana replaces these macros before it sends the query:

| Macro | Becomes | Use |
|---|---|---|
| `$__timeFrom`, `$__timeTo` | The dashboard's time range, as `cast('2026-12-09T23:11:41Z' as timestamp)` | `start` and `end` of any table function |
| `$__interval_ms` | The time between points that fits the panel's width, in milliseconds (`30000`) | `interpolated`'s interval, or `plot`'s interval as `interval '$__interval_ms milliseconds'` (below) |
| `$__interval` | The same as an SQL interval, in whole seconds (`interval '30 second'`) | Not below one second: `interval '0 second'` is refused, so prefer `$__interval_ms` |

A **trend** uses `plot`, which keeps each interval's first, last, smallest and largest point, so no spike is lost however long the range. Its last argument is an interval, Grafana's, about one per pixel. Grafana replaces macros inside quotes too, so `$__interval_ms` makes an SQL interval (DataFusion cannot multiply `interval '1 millisecond'` by a number):

```sql
SELECT CAST(t AS TIMESTAMP) AS time, value AS "TI-101"
FROM plot('plant/area1/TI-101', $__timeFrom, $__timeTo, interval '$__interval_ms milliseconds')
```

Evenly spaced values, one per `$__interval`, come from `interpolated`:

```sql
SELECT CAST(t AS TIMESTAMP) AS time, value
FROM interpolated('plant/area1/TI-101', $__timeFrom, $__timeTo, $__interval_ms)
```

A **table** of current values, with each tag's description and unit:

```sql
SELECT s.tag, g.description, s.value, g.unit, s.quality, CAST(s.t AS TIMESTAMP) AS time
FROM snapshot s JOIN tags g USING (tag)
WHERE s.tag LIKE 'plant/area1/%'
ORDER BY s.tag
```

A **table of statistics** over the dashboard's range uses `stats`, one call per tag, each joined with its row of `tags` for the description and unit:

```sql
SELECT g.description, g.unit, s.time_average, s.min, s.max, s.std_dev, s.percent_good
FROM stats('plant/area1/TI-101', $__timeFrom, $__timeTo) s
CROSS JOIN tags g WHERE g.tag = 'plant/area1/TI-101'
UNION ALL
SELECT g.description, g.unit, s.time_average, s.min, s.max, s.std_dev, s.percent_good
FROM stats('plant/area1/TI-102', $__timeFrom, $__timeTo) s
CROSS JOIN tags g WHERE g.tag = 'plant/area1/TI-102'
ORDER BY description
```

![A Grafana table panel over the SQL data source: four tags' description, unit, time-weighted average, minimum, maximum, standard deviation and percentage of Good time over a day, one temperature at 96.7% Good](../images/grafana-stats.png)

Three things the InfluxDB data source needs:

- **`CAST(t AS TIMESTAMP)`.** The data source reads every timestamp as nanoseconds, whatever its unit, so `t` in milliseconds would land in January 1970. The cast turns it into nanoseconds.
- **A column named `time`** for the *Time series* format; without one Grafana answers `no time column found`. The *Table* format takes any columns.
- **One query per tag** in a trend (`A`, `B`, ...), each naming its value column, or one query joining the tags on `t` (see [Example queries](sql.md#example-queries)).

## Queries over HTTP

In a panel on the **VajraDB HTTP** data source, choose *Type* JSON, *Parser* Backend, *Source* URL, and give the URL of a [query](server.md#queries) with its parameters under *URL options*. The parameters can use Grafana's variables:

| Variable | Becomes |
|---|---|
| `${__from:date:iso}`, `${__to:date:iso}` | The dashboard's time range as RFC 3339 timestamps (`2026-12-09T07:01:39.993Z`), which the server takes in any [time unit](server.md#time-unit) |
| `${__from}`, `${__to}` | The same in milliseconds since the Unix epoch |
| `${__interval_ms}` | The time between points that fits the panel's width, in milliseconds |

Then list the columns: `t` as *Timestamp (epoch)* named `time`, `v` as *Number*, and `q` too in a table. For a trend, choose the *Time Series* format.

| Panel | URL | Parameters | Rows (*Root*) |
|---|---|---|---|
| Trend | `https://historian:8650/plot` | `tag`, `start=${__from:date:iso}`, `end=${__to:date:iso}`, `interval=${__interval_ms}`, `bad=null` | the answer |
| Interpolated | `https://historian:8650/interpolated` | the same, without `bad` | the answer |
| Table | `https://historian:8650/recorded` | `tag`, `start`, `end` as above, `limit=10000`, `bad=null` | `points` |

- `interval` on `/plot` is the width of an interval, so the trend gets about one per pixel, as over SQL.
- `bad=null` gives a Bad point's value as `null`, so the line breaks there (see [Bad quality](#bad-quality)).
- With `limit`, `/recorded` answers a page; the table shows the first `limit` points of the range. Without it, the answer is the plain list (and *Root* stays empty).

**Several tags in one query.** Repeat `tag` under *URL options* (up to 100). The answer is then an object of each tag's points by tag, which this *Root* turns into rows of `tag`, `t` and `v`:

```text
$reduce($each($, function($v, $k){ $v.{"tag": $k, "t": t, "v": v} }), $append)
```

List `tag` as a *String* column too. Infinity returns one table with a `tag` column; the *Prepare time series* transformation (*Multi-frame time series*) makes a series per tag, as panel 5 of the dashboard does.

## Bad quality

A [Bad](quality.md) stretch should show as a gap in a trend, not as a line to 0.

- **Over SQL** this needs nothing: `value` is null where the quality is Bad, and Grafana breaks the line at a null (*Connect null values: Never*, the default). A table shows the `quality` column; `WHERE value IS NULL` lists the Bad points.
- **Over HTTP**, `/interpolated` gives `null` where the quality is Bad, and so do `/recorded`, `/plot` and `/snapshot` (with `bad=stored` they give the Bad point as stored, with value 0). The `bad=null` in the queries above is the default since 0.8, and keeps them working against an older server.

In a table, a value mapping or a threshold on `quality` (2147483648 and up) colours Bad rows.

## Other time units

The intervals above are in milliseconds. In a data directory in another [unit](server.md#time-unit) (not tried yet):

- **SQL**: `$__timeFrom` and `$__timeTo` work in any unit, and so does `interval '$__interval_ms milliseconds'` in microseconds or nanoseconds. In seconds, an interval must be whole seconds: give `interpolated` and `plot` `$__interval` instead (`interval '30 second'`), which is refused below one second.
- **HTTP**: `${__from:date:iso}` and `${__to:date:iso}` work in any unit (a millisecond time in a directory in seconds is rounded inwards). `interval` is in the directory's unit: in microseconds or nanoseconds, append zeros (`${__interval_ms}000`, `${__interval_ms}000000`); in seconds, Grafana has no variable for it, so give `/plot` a count instead (`intervals=1000`).

## The FlightSQL plugin

Grafana's catalogue also lists a *FlightSQL* data source (`influxdata-flightsql-datasource`, 1.1.1). It is deprecated and its repository archived; its authors point to the InfluxDB data source instead. It connects to VajraDB, but it needs `$__timeFrom()` and `$__timeTo()` with parentheses inside a table function's arguments (`$__timeFrom,` followed by more arguments is left unreplaced) and, like the InfluxDB data source, reads timestamps as nanoseconds and takes no CA certificate. Use the InfluxDB data source.
