# The web page

![The web page showing tag plant/area1/boiler1/TI-101 chosen in the tag tree: its description, current value in degC with Good quality, settings and labels, Enter a reading, the range's minimum, average, maximum and share Good, and a six-hour trend with a step change and a hatched band where the readings were Bad](../images/web-trend.png)

The server serves a page for looking at the data in a browser: open the server's address, `http://127.0.0.1:8650/` by default. It browses and searches the tags, shows a tag's description, unit, labels, settings and current value, draws its trend over a time range, lists its recorded values, and downloads them as CSV. With a token that may write, it also [enters readings by hand](#entering-readings): rounds, lab results, tank dips, meter readings; and puts [notes](#notes) on the trend.

It is built into `vajradb-server` and always on, at `/`, with its script and stylesheet under `/ui/`. It reads everything through the [HTTP API](server.md), the same requests any other client makes. Its code is open source, under the Apache License 2.0: [vajradb/vajradb-web-ui](https://github.com/vajradb/vajradb-web-ui).

## Tokens

Without `--tokens`, the page just works. With them (see [Authentication and TLS](server.md#authentication-and-tls)), the page asks for a token the first time the server answers it `401`; a `read` token is enough to look, and a `write` or `admin` token also [enters readings](#entering-readings) and writes [notes](#notes). The token is kept in the browser tab's session storage, so it is gone when the tab is closed, and sent as an `Authorization: Bearer` header with each request the page makes. **Token** at the top (**Token set** once one is given) shows the box again, to change the token or to **Forget** it. Beside it, **Live** shows while new readings arrive as they are written ([below](#trend)); the server's address is at the top left.

The page and its files are served without a token: a browser cannot send a header when it opens a page, and they hold no data, only the code that asks for it. Every request for data needs the token as before. Serve the server over HTTPS (`--tls-cert`, `--tls-key`) whenever it is reached from other machines, or the token crosses the network in the clear.

## Theme

The menu at the top right, beside **Token**, picks the page's theme: **System** (the default) follows the operating system's light or dark setting, also when it changes while the page is open; **Light** and **Dark** keep that one. The choice is kept in the browser, for every tab of the page on that server, and applied before the page shows, so it never flashes the other theme.

![The web page in the dark theme, showing tag plant/area1/boiler1/TI-101 and its six-hour trend on a dark background](../images/web-trend-dark.png)

## Tags

The left side holds the tag tree: tag names are paths separated by `/` (see [Names, paths and metadata](tags.md#names-paths-and-metadata)), and each folder shows how many tags are under it and opens on a click. A folder with more than 1,000 entries shows the first 1,000; search to find the rest. Typing in **Search tags** lists the first 100 tags with every word typed somewhere in their name, description, unit or labels, ignoring case, in any order: `reactor temperature` finds a tag described as "Reactor R-1 outlet temperature" (see [Finding tags](server.md#finding-tags)).

![The tag search with "pressure" typed: three pressure tags listed by their full names, the first chosen and its trend shown](../images/web-search.png)

**Ctrl K** (**⌘ K** on a Mac) goes to **Search tags** from anywhere on the page.

Choosing a tag shows its path and name, description and labels, its current value with its unit, [quality](quality.md) and how long ago it was read (pointing at that shows its time), and its codec and bound; **Details** under them lists its unit, codec, deviation, step and maximum gap. The page's address then names the trend's tags and its range, so it can be bookmarked or shared and opens the same trend: `/#tag=plant%2Farea1%2FTI-101&tag=plant%2Farea1%2FPI-102&last=3600000` for the last hour (its length in the server's [time unit](server.md#time-unit)), or `&from=…&to=…` for a fixed range, its times whole numbers in the unit, exact. A link naming only a tag (`/#plant%2Farea1%2FTI-101`) opens it with the last 24 hours. A link opens the folders above its first tag in the tree, and `search=` in it types its text in **Search tags**: `/#search=pressure&tag=…`.

## Trend

The trend shows the last 24 hours at first. The buttons above it choose the last hour, 8 hours, 24 hours, 7 days or 30 days, and **Custom** opens **From** and **To** for any range, shown with **Show**. Beside them are the range's minimum, time-weighted average and maximum, and the share of it that is Good ([`/stats`](server.md#queries)), then **Back** (the arrow), the link to copy (it names the trend, as the page's address does) and **Download CSV**. **From** and **To** take a local time, `2026-12-10 14:00:00`, with a fraction of the second down to the server's unit (`2026-12-10 14:00:00.123456789` in a directory in `ns`); more digits than the unit holds are refused. Dragging across the trend zooms in to the stretch dragged across; **Back** returns to the range before. In a directory in `us` or `ns` it zooms on below a millisecond, down to a single step of the unit, its time labels then in seconds and their fraction to the unit's last digit.

While the page is open, it [subscribes](server.md#subscribing-to-new-readings) to the trend's tags: each new reading moves the current value on as it is written, and the trend is read again with it (at most once a second), a range chosen with a button (one that ends now) moving on to now. Without new readings, such a range moves on once a pixel's worth of time has passed. A range from **From** and **To** or a zoom stays where it is, and is read again only when a reading falls in it. If the subscription is refused or ends (the server restarted, say), the page reads the current value and a range that ends now again every 5 seconds, as it did before subscriptions, and subscribes again.

Pointing at the trend (or tapping it) shows the time there, to the unit's last digit, and each tag's value and [quality](quality.md) there as the trend draws it.

**+** beside a tag in the tree or the search results adds it to the trend, up to six tags, each in its own colour and scaled to its own values; the value axis is the first tag's, and choosing a tag's name in the legend shows its axis instead, in its colour. The readout gives each tag's values. **×** beside a tag in the legend takes it off. Choosing a tag starts the trend again with it alone; the current value, the recorded values and the CSV are always the chosen tag's.

The trend comes from [`/plot`](server.md#queries), one interval per pixel of its width, so it shows every peak and dip at any range without reading every value. It is drawn as the tag is read: straight lines between points, or each value held until the next for a `deadband` tag. It starts at the left edge with the value in force at the range's start ([`/interpolated`](server.md#queries) there, or the current value when the tag's last reading is before the range), so a value held from before the range or a long gap still shows, and ends at the right edge (or now) with the value there (interpolated, or for a `deadband` tag its last value held). Uncertain stretches are drawn dashed, and Bad ones as a hatched red band with no line, from the Bad point to the next one. A single tag's line is shaded below. A [state or string tag](tags.md#states-and-text) is drawn as bands instead, a span per value from one change to the next, each state or string in a colour of its own, with its name in it where it fits: alone across the trend's height, beside other tags in a strip of its own at the bottom. It has no value axis and no statistics, and its values in the readout, the recorded values and the CSV are its names.

All times are shown in the browser's time zone. The server's [time unit](server.md#time-unit) is read from its `vajradb-time-unit` header, and times are sent to it in that unit.

## Notes

The trend shows the [notes](events.md#notes) on its tags, written here, by [an agent](agents.md) or over the API: a line with a flag for one at a moment, a shaded stretch for one over a range (up to the right edge while it is still open). Pointing at one shows its text under the trend, and the notes in the range, up to 1,000 for each tag, are listed below it, each with its time, who wrote it (the name of their token), whether it was edited, its tags where there are several, the [paths](events.md#an-event-about-a-whole-area) it is on if any, and its text. Other types of event are not drawn.

For a token that may write the chosen tag, or [notes on it](server.md#1-make-tokens), **Add a note** (the page above the trend) opens a form:

- **From** and **To**: local times, as for a range. On a stretch dragged across or chosen with **Custom** they are that stretch, so zoom in on what the note is about first; otherwise **From** is now. Without **To** the note is at one moment.
- **The tags** it is on, of those on the trend: the chosen one, unless others are ticked.
- The text.

**Edit** changes a note's times and text, for a token that may write notes on all its tags and paths; the earlier text stays as a [version](events.md#changing-an-event). **Delete**, for the token that wrote the note or an `admin` one, hides it.

## Recorded values

![The recorded values of a tag over nine minutes, below its trend: each row's local time, its time in milliseconds, its value and its quality, one Bad row in red with no value, drawn as a hatched band on the trend](../images/web-recorded.png)

Below the trend, the recorded values in the range are listed 200 at a time (**More** for the next 200; [`/recorded`](server.md#queries) in pages), each with its local time, its time `t` as stored, in the server's unit, its value (none for a Bad one) and its quality, Uncertain and Bad rows coloured. `t` is exact even in nanoseconds, which a browser's numbers cannot hold: the page keeps it as the text the server sent.

**Download CSV** (the arrow down above the trend) downloads every recorded value in the range, in the format [`vajradb-cli export`](cli.md#export) writes: `tag,t_ms,value,quality` (the unit in the time column's name), times exact. `vajradb-cli import` reads it back.

## Entering readings

For a token that may write the chosen tag (a `write` or `admin` token, [limited to a prefix](server.md#1-make-tokens) or not, or any page on a server without `--tokens`), **Enter a reading** under the tag's details adds a row for it to **Readings to save** at the top of the page. A row takes:

- **Value**: a number for a numeric tag, one of its set's states for a [state tag](tags.md#states-and-text), any text for a string tag. A Bad reading needs none.
- **Time**: a local time, `2026-12-10 14:00:00`, as **From** and **To** take it; left empty, the time of saving.
- **Quality**: Good (the default), Uncertain or Bad ([quality](quality.md)).

Choose another tag and **Enter a reading** again to add its row: the rows stay while tags are chosen, so a round's readings are entered on one screen, and **×** takes a row off. **Save** writes them all at once, as [`POST /readings`](server.md#writing-readings) does: every check of a write applies (the tag's kind, `--max-ahead`, the token's prefix and role), and if any row is refused, none is written and the server's message shows at the top. A reading before the tag's last one is stored as a late reading. Saved, the rows are cleared, and a tag on the trend shows the reading in its current value, trend and recorded values.

A `read` token, or a [read-only](server.md#read-only) server, is offered no entry and no notes to write.

## Limits

- Defining tags, deleting and importing files are done with the API, the [command-line tool](cli.md) or [MCP](mcp.md).
