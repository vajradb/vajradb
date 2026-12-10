# The web page

The server serves a page for looking at the data in a browser: open the server's address, `http://127.0.0.1:8650/` by default. It browses and searches the tags, shows a tag's description, unit, labels, settings and current value, draws its trend over a time range, lists its recorded values, and downloads them as CSV. It only reads: it changes nothing on the server.

It is built into `vajradb-server` and always on, at `/`, with its script and stylesheet under `/ui/`. It reads everything through the [HTTP API](server.md), the same requests any other client makes.

## Tokens

Without `--tokens`, the page just works. With them (see [Authentication and TLS](server.md#authentication-and-tls)), the page asks for a token the first time the server answers it `401`; a `read` token is enough. The token is kept in the browser tab's session storage, so it is gone when the tab is closed, and sent as an `Authorization: Bearer` header with each request the page makes. **Token** at the top shows the box again, to change the token or to **Forget** it.

The page and its files are served without a token: a browser cannot send a header when it opens a page, and they hold no data, only the code that asks for it. Every request for data needs the token as before. Serve the server over HTTPS (`--tls-cert`, `--tls-key`) whenever it is reached from other machines, or the token crosses the network in the clear.

## Tags

The left side holds the tag tree: tag names are paths separated by `/` (see [Names, paths and metadata](tags.md#names-paths-and-metadata)), and each folder shows how many tags are under it and opens on a click. A folder with more than 1,000 entries shows the first 1,000; search to find the rest. Typing in **Search tags** lists the first 100 tags whose name, description, unit or labels contain the text, ignoring case.

Choosing a tag shows its name, description, current value with its unit, [quality](quality.md) and time, its unit, codec, deviation, step, maximum gap and labels. The page's address then names the tag (`/#plant%2Farea1%2FTI-101`), so it can be bookmarked or shared.

## Trend

The trend shows the last 24 hours at first. The buttons choose the last hour, 8 hours, 24 hours, 7 days or 30 days, and **From** and **To** any range, shown with **Show** (which also refreshes the current value). Dragging across the trend zooms in to the stretch dragged across; **Back** returns to the range before.

The trend comes from [`/plot`](server.md#queries), one interval per pixel of its width, so it shows every peak and dip at any range without reading every value. It is drawn as the tag is read: straight lines between points, or each value held until the next for a `deadband` tag. It starts at the left edge with the value in force at the range's start ([`/interpolated`](server.md#queries) there, or the current value when the tag's last reading is before the range), so a value held from before the range or a long gap still shows, and a `deadband` tag's last value is held to the right edge (or now). Uncertain stretches are drawn in orange, and Bad ones as a red band with no line, from the Bad point to the next one.

All times are shown in the browser's time zone. The server's [time unit](server.md#time-unit) is read from its `vajradb-time-unit` header, and times are sent to it in that unit.

## Recorded values

Below the trend, the recorded values in the range are listed 200 at a time (**More** for the next 200; [`/recorded`](server.md#queries) in pages), each with its local time, its time `t` as stored, in the server's unit, its value (none for a Bad one) and its quality, Uncertain and Bad rows coloured. `t` is exact even in nanoseconds, which a browser's numbers cannot hold: the page keeps it as the text the server sent.

**Download CSV** downloads every recorded value in the range, in the format [`vajradb-cli export`](cli.md#export) writes: `tag,t_ms,value,quality` (the unit in the time column's name), times exact. `vajradb-cli import` reads it back.

## Limits

- The page reads, it does not write: defining tags, writing readings and deleting are done with the API, the [command-line tool](cli.md) or [MCP](mcp.md).
- It shows one tag at a time.
- The trend's time axis is in milliseconds, as a browser's clock is: a range shorter than a millisecond cannot be zoomed into, though the recorded values keep their exact times.
