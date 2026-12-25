# Events

A [tag](tags.md) says what a value was at each moment. An **event** says that something happened: an alarm from its raise to its clear, a batch from its start to its end, a trip, a shift's handover, an engineer's remark on a spike. Events are kept beside the readings, in the same data directory, and each names the tags it concerns, so you can ask what happened around a change in a tag, or what every tag of a batch did while it ran.

An event is one of three things in time:

| | `start` | `end` | Example |
|---|---|---|---|
| over a time | when it began | when it ended | a batch, a cleared alarm |
| open, still going on | when it began | none (`null`) | an alarm not cleared yet |
| at an instant | the instant | the same as `start` | a trip, a remark on one moment |

Writing events changes no tag, reading or answer about them, and a server with none works as it did.

## What an event holds

```json
{"id": 17, "version": 2, "type": "alarm", "start": 1767225600000, "end": 1767226020000,
 "source": "dcs", "key": "AE-00017",
 "properties": {"message": "Pressure high", "severity": 700},
 "tags": [{"tag": "plant/p12/pressure"}],
 "author": "dcs connector", "written": 1767226020412}
```

| Field | |
|---|---|
| `id` | A whole number the server gives each event |
| `type` | What kind of event it is: a name you choose, such as `alarm`, `batch`, `trip` or `note`, without a `/` |
| `start`, `end` | Its times, in the directory's [time unit](server.md#time-unit); `end` is `null` while it is open |
| `properties` | Anything else about it, by name: each a number, text or `true`/`false` |
| `tags` | The tags it concerns, possibly none. One deleted since has `"deleted": true` |
| `tag_count` | How many tags it links, only where they are more than 1,000: `tags` is then empty, and they are [listed by the page](#an-event-on-very-many-tags) |
| `prefixes` | Paths ending in `/`, each standing for every tag under it ([below](#an-event-about-a-whole-area)); left out if there is none |
| `source`, `key` | The event's id in the system it came from, if that system has one ([below](#events-from-another-system)) |
| `version` | How many times it was written |
| `author`, `written` | Kept by the server: the name of the token that wrote this version (empty without [tokens](server.md#authentication-and-tls)), and when |

An event is at most 64 KiB, not counting its tags where they are more than 1,000. It links any number of tags and at most 1,000 prefixes.

## Writing events

`POST /events` (role `write`) takes a JSON array of events, at most 10,000, and answers their ids once they are on disk. All are written or, if any is refused, none.

```sh
curl -X POST localhost:8650/events -H 'Content-Type: application/json' -d '[
  {"type": "batch", "start": "2026-01-01T00:00:00Z", "tags": ["plant/r1/temperature", "plant/r1/level"],
   "properties": {"product": "A-12", "recipe": 4}},
  {"type": "trip", "start": 1767225700000, "end": 1767225700000, "tags": ["plant/area1/pump3/state"]}]'
# {"ids":[1,2]}
```

A new event needs a `type` and a `start`. Times are whole numbers in the time unit or RFC 3339 timestamps; one finer than the unit is refused. The tags must exist.

### An event about a whole area

A trip or a turnaround can concern every tag of a unit. Give the unit's path in `prefixes`, ending in `/`, instead of listing the tags:

```sh
curl -X POST localhost:8650/events -H 'Content-Type: application/json' -d '[
  {"type": "trip", "start": 1767225700000, "end": 1767225700000, "prefixes": ["plant/area1/"]}]'
```

The event then concerns every tag whose name begins with `plant/area1/`, however many, those defined later too, and is found by each of them. A prefix is a path, not the tags that were under it when the event was written: a tag renamed into the area is linked from then on, and one renamed out of it no longer. A tag in `tags` stays linked under any name. An event may have both.

### An event on very many tags

Where the tags are not all those of an area, `tags` may list any number of them, as many as fit in one request of 16 MiB: about 500,000 names of 30 characters. An event with more than 1,000 is answered with `tag_count` and an empty `tags`, and `GET /events/ID/tags` lists them by name:

```sh
curl 'localhost:8650/events/42/tags?limit=2'
# {"tags":[{"tag":"plant/area1/FI-001"},{"tag":"plant/area1/FI-002"}],"next":"plant/area1/FI-002"}
curl 'localhost:8650/events/42/tags?limit=2&after=plant/area1/FI-002'
```

`limit` is 1,000 unless given, at most 10,000. When `next` is not `null` there are more, asked for with `after` set to it. The event is found by each of its tags as any other is, and a change that does not name `tags` leaves them as they are.

### Changing an event

An event is often finished later: the batch ends, the alarm clears, a remark is corrected. Name it by its `id` and give only what changes:

```sh
curl -X POST localhost:8650/events -H 'Content-Type: application/json' \
  -d '[{"id": 1, "end": "2026-01-01T06:30:00Z", "properties": {"yield": 0.94}}]'
```

- A field left out stays as it was.
- `properties` are joined to those it has, by name; `null` removes one.
- `tags` replace those it has, and so do `prefixes`.
- `"end": null` opens it again.

Every write makes a new **version**, with its author and time. Answers give the latest; `GET /events/1?versions=true` gives them all, first to last, as `{"versions": [...]}`: who changed what, and when.

### Events from another system

A control system or an MES gives its alarms and batches ids of its own. Write them as `source` (the system's name) and `key` (its id), without `id`: the first write makes the event, and later ones with the same pair change it, so a script that sends an event again after a failure never makes it twice.

```sh
curl -X POST localhost:8650/events -H 'Content-Type: application/json' \
  -d '[{"source": "mes", "key": "B-2291", "type": "batch", "start": 1767225600000}]'
```

A pair is remembered while the event is open and for the directory's `event_hot` period after it ended or was last written, 30 days unless [changed](#keeping-events-for-a-set-time). Sent again after that, it makes a new event; change an older event by its `id`.

## Finding events

```sh
curl 'localhost:8650/events?from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z&type=alarm&path=plant/area1'
# {"events":[{"id":17,"type":"alarm",...},...],"next":null}
```

`GET /events` (role `read`) answers events, the last to start first. Every parameter is optional:

| Parameter | Only events |
|---|---|
| `from`, `to` | that overlap the range, both ends included. One that began before `from` and was still going on is in it |
| `type` | of this type |
| `tag`, or else `path` | concerning this tag, or any tag under this path: linking it, or a prefix it is under |
| `open` | `true`: still going on; `false`: ended |
| `limit` | at most this many: 100 unless given, at most 1,000 |
| `cursor` | after those already answered: when `next` is not `null` there are more, asked for with the same parameters and `cursor` set to it |

Asked for by `tag` or `path`, each event also has `matched`: `"tag"` if it links such a tag itself, `"prefix"` if it was found only by a prefix.

`GET /events/17` answers one event, `404` if there is none.

In [SQL](sql.md) events are the tables `events` and `event_tags`, so one query joins them with readings: here, what a tag averaged during each batch that concerned it.

```sql
SELECT e.id, e.start, avg(r.value) AS mean
FROM events e
JOIN event_tags l ON l.event = e.id
JOIN recorded('plant/r1/temperature', now() - interval '30 days', now()) r
  ON r.t BETWEEN e.start AND e."end"
WHERE e.type = 'batch' AND l.tag = 'plant/r1/temperature'
GROUP BY e.id, e.start
```

`event_tags` has a row for each tag an event links itself, however many: where some link very many, ask it for one tag or one event (`WHERE event = 42`). An event's `prefixes` are a list in `events`; this names every tag they cover:

```sql
SELECT e.id, t.tag
FROM (SELECT id, unnest(prefixes) AS prefix FROM events WHERE type = 'trip') e
JOIN tags t ON starts_with(t.tag, e.prefix)
```

[AI agents](mcp.md) have them as the tools `find_events` and `write_event`.

## Notes

A **note**, or annotation, is an event of type `note` with its text in the property `text`: what a person or an agent has to say about some tags, at a moment or over a stretch of time.

- People write, edit and delete notes [on the trend](web.md#notes) of the web page, which shows every note on the tags in view.
- Agents write them with the MCP tool [`annotate`](mcp.md#writing-and-defining), and delete those they wrote with `delete_note`.
- Anything else writes them as any event:

```sh
curl -X POST localhost:8650/events -H 'Content-Type: application/json' -d '[
  {"type": "note", "start": "2026-01-01T06:10:00Z", "end": "2026-01-01T06:25:00Z",
   "tags": ["plant/area1/TI-101"], "properties": {"text": "Sensor recalibrated"}}]'
```

An edited note keeps its earlier texts as versions.

## Deleting an event

`DELETE /events/17` (role `admin`, or `write` for [a note the token wrote](#who-may-write-what)) hides the event from every list and from SQL. Its versions stay, and `GET /events/17?versions=true` still answers them, until a [purge](server.md#purging-deleted-tags) removes it for good. There is no undelete, and a later write with its `source` and `key` does not bring it back.

Renaming a tag changes its name in every event that links it. Deleting a tag keeps its links, with `"deleted": true`, until the tag is purged.

## Who may write what

Reading events needs the role `read`, writing and changing them `write`, and deleting them `admin`.

A `write` token may also delete the notes it wrote itself: events of type `note`, from their first version on, whose first version has the token's name as its `author`. Editing someone else's note does not make it yours to delete. The name in the tokens file is what tells tokens apart, so give each its own: two with the same name may delete each other's notes, and one without a name may delete none.

A token [limited to a prefix](server.md#1-make-tokens) may write only events that link at least one tag or prefix, and only tags and prefixes under its own, and may change only events that already do. It may be given [more prefixes for notes](server.md#1-make-tokens) (`write:agents/ notes:plant/`): it then writes, edits and deletes its own notes on tags and prefixes under those too, but no other type of event and no readings. An event of another type cannot be turned into a note there, nor a note into another type.

## Keeping events for a set time

Events are kept forever unless you say otherwise; a tag's or the directory's [retention period](server.md#keeping-history-for-a-set-time) does not touch them. They have their own (role `admin`, not a token limited to a prefix), a whole number in the time unit:

```sh
curl -X PUT localhost:8650/retention -H 'Content-Type: application/json' \
  -d '{"event_retention": 94608000000}'
```

An event that ended longer ago than `event_retention` is answered by no query, and the server removes it from disk in the background. An open event never expires; 0 keeps everything.

`event_hot`, set the same way, is how long an event stays in `events.redb` after it ended or was last written, before it moves to the compact files in `events/` ([Data on disk](data-on-disk.md#events)). Answers are the same from either. A shorter period saves disk on a site with very many events; a longer one lets other systems send an event again, by `source` and `key`, later.

[`vajradb-cli retention`](cli.md#retention) sets both too.
