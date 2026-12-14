# The web page

![The web page showing tag plant/area1/boiler1/TI-101 chosen in the tag tree: its description, current value in degC with Good quality, settings and labels, and a six-hour trend with a step change and a red band where the readings were Bad](../images/web-trend.png)

The server serves a page for looking at the data in a browser: open the server's address, `http://127.0.0.1:8650/` by default. It browses and searches the tags, shows a tag's description, unit, labels, settings and current value, draws its trend over a time range, lists its recorded values, and downloads them as CSV. It only reads: it changes nothing on the server.

It is built into `vajradb-server` and always on, at `/`, with its script and stylesheet under `/ui/`. It reads everything through the [HTTP API](server.md), the same requests any other client makes. Its code is open source, under the Apache License 2.0: [vajradb/vajradb-web-ui](https://github.com/vajradb/vajradb-web-ui).

## Tokens

Without `--tokens`, the page just works. With them (see [Authentication and TLS](server.md#authentication-and-tls)), the page asks for a token the first time the server answers it `401`; a `read` token is enough. The token is kept in the browser tab's session storage, so it is gone when the tab is closed, and sent as an `Authorization: Bearer` header with each request the page makes. **Token** at the top shows the box again, to change the token or to **Forget** it.

The page and its files are served without a token: a browser cannot send a header when it opens a page, and they hold no data, only the code that asks for it. Every request for data needs the token as before. Serve the server over HTTPS (`--tls-cert`, `--tls-key`) whenever it is reached from other machines, or the token crosses the network in the clear.

## Tags

The left side holds the tag tree: tag names are paths separated by `/` (see [Names, paths and metadata](tags.md#names-paths-and-metadata)), and each folder shows how many tags are under it and opens on a click. A folder with more than 1,000 entries shows the first 1,000; search to find the rest. Typing in **Search tags** lists the first 100 tags whose name, description, unit or labels contain the text, ignoring case.

![The tag search with "pressure" typed: three pressure tags listed by their full names, the first chosen and its trend shown](../images/web-search.png)

Choosing a tag shows its name, description, current value with its unit, [quality](quality.md) and time, its unit, codec, deviation, step, maximum gap and labels. The page's address then names the trend's tags and its range, so it can be bookmarked or shared and opens the same trend: `/#tag=plant%2Farea1%2FTI-101&tag=plant%2Farea1%2FPI-102&last=3600000` for the last hour (its length in the server's [time unit](server.md#time-unit)), or `&from=…&to=…` for a fixed range, its times whole numbers in the unit, exact. A link naming only a tag (`/#plant%2Farea1%2FTI-101`) opens it with the last 24 hours. A link opens the folders above its first tag in the tree, and `search=` in it types its text in **Search tags**: `/#search=pressure&tag=…`.

## Trend

The trend shows the last 24 hours at first. The buttons choose the last hour, 8 hours, 24 hours, 7 days or 30 days, and **From** and **To** any range, shown with **Show**. **From** and **To** take a local time, `2026-12-10 14:00:00`, with a fraction of the second down to the server's unit (`2026-12-10 14:00:00.123456789` in a directory in `ns`); more digits than the unit holds are refused. Dragging across the trend zooms in to the stretch dragged across; **Back** returns to the range before. In a directory in `us` or `ns` it zooms on below a millisecond, down to a single step of the unit, its time labels then in seconds and their fraction to the unit's last digit.

While the page is open, it [subscribes](server.md#subscribing-to-new-readings) to the trend's tags: each new reading moves the current value on as it is written, and the trend is read again with it (at most once a second), a range chosen with a button (one that ends now) moving on to now. Without new readings, such a range moves on once a pixel's worth of time has passed. A range from **From** and **To** or a zoom stays where it is, and is read again only when a reading falls in it. If the subscription is refused or ends (the server restarted, say), the page reads the current value and a range that ends now again every 5 seconds, as it did before subscriptions, and subscribes again.

Pointing at the trend (or tapping it) shows the time there, to the unit's last digit, and each tag's value and [quality](quality.md) there as the trend draws it.

**+** beside a tag in the tree or the search results adds it to the trend, up to six tags, each in its own colour and scaled to its own values; the value axis is the first tag's, and choosing a tag's name in the legend shows its axis instead, in its colour. The readout gives each tag's values. **×** beside a tag in the legend takes it off. Choosing a tag starts the trend again with it alone; the current value, the recorded values and the CSV are always the chosen tag's.

The trend comes from [`/plot`](server.md#queries), one interval per pixel of its width, so it shows every peak and dip at any range without reading every value. It is drawn as the tag is read: straight lines between points, or each value held until the next for a `deadband` tag. It starts at the left edge with the value in force at the range's start ([`/interpolated`](server.md#queries) there, or the current value when the tag's last reading is before the range), so a value held from before the range or a long gap still shows, and ends at the right edge (or now) with the value there (interpolated, or for a `deadband` tag its last value held). Uncertain stretches are drawn dashed, and Bad ones as a red band with no line, from the Bad point to the next one.

All times are shown in the browser's time zone. The server's [time unit](server.md#time-unit) is read from its `vajradb-time-unit` header, and times are sent to it in that unit.

## Recorded values

![The recorded values of a tag over nine minutes, below its trend: each row's local time, its time in milliseconds, its value and its quality, one Bad row in red with no value, drawn as a red band on the trend](../images/web-recorded.png)

Below the trend, the recorded values in the range are listed 200 at a time (**More** for the next 200; [`/recorded`](server.md#queries) in pages), each with its local time, its time `t` as stored, in the server's unit, its value (none for a Bad one) and its quality, Uncertain and Bad rows coloured. `t` is exact even in nanoseconds, which a browser's numbers cannot hold: the page keeps it as the text the server sent.

**Download CSV** downloads every recorded value in the range, in the format [`vajradb-cli export`](cli.md#export) writes: `tag,t_ms,value,quality` (the unit in the time column's name), times exact. `vajradb-cli import` reads it back.

## Limits

- The page reads, it does not write: defining tags, writing readings and deleting are done with the API, the [command-line tool](cli.md) or [MCP](mcp.md).
