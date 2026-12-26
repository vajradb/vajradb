# AI agents (MCP)

The server speaks the [Model Context Protocol](https://modelcontextprotocol.io) (MCP), so an AI agent (Claude Code, an IDE's agent, your own) can find and run the historian's queries itself: list the tags, read current values, query a range, run SQL. The endpoint is `/mcp` on the server's HTTP address, always on, behind the same [tokens and TLS](server.md#authentication-and-tls) as the HTTP API. With a `read` token it only reads; a `write` token adds a tool to write readings, and an `admin` token ones to define, delete and purge tags and to define state sets (see [Which token](#which-token)). Before connecting one to a real plant, read [Running an agent against a plant safely](agents.md); for which model to use, one run on site or a provider's, and where the plant's data goes with each, [Choosing an AI model](models.md).

## Tools

| Tool | Arguments | Answer |
|---|---|---|
| `tags` | | Every tag's `codec`, `dev`, `step`, `max_gap`, its metadata where set (`description`, `unit`, `labels`), and the data directory's time `unit` |
| `states` | | As [`GET /states`](tags.md#states-and-text): `sets`, each a `set` (its name) and `states`, each state's name and code |
| `browse` | `path`, `limit` | As [`GET /browse`](server.md#browsing): the `paths` beneath `path` (the root without it) with their tag counts, then its `tags`, at most `limit` together (default 100, at most 10,000), and `truncated` |
| `find_tags` | `text`, `path`, `limit`, `stale` | The tags with every word of `text` somewhere in their name, description, unit or labels, ignoring case, in any order (words are separated by spaces: [Finding tags](server.md#finding-tags)); every tag without `text`. Under `path` if given, at most `limit` (default 100), and `truncated`. With `stale`, only the [stale tags](server.md#finding-stale-tags), by each tag's own `stale_after`, each with `last`, the time of its current value. For an age of your own, use `sql` ([below](#stale-tags-by-another-age)) |
| `describe_tag` | `tag` | The tag's settings, metadata, `current` value (`t`, `v`, `q`; null if none) and whether it is `stale` (null without a `stale_after`) |
| `suggest_bound` | `tag` (lossless), optional `start` and `end` | A suggested error bound from the tag's Good readings (at most 100,000 from `start`), as [`vajradb-cli suggest`](cli.md#suggest) gives it: `noise`, `dev`, `step`, `codec` (`swinging_door`, or `lossless` with no noise found) and how many `readings`; apply it with `define_tag` |
| `server` | | How the server runs, as [`GET /server`](server.md#how-the-server-runs) answers it: version, time unit, seal interval and last seal, file format, how far ahead a reading may be (`max_ahead`), Flight SQL, TLS, tokens, the data directory's size and files |
| `snapshot` | `tags`: a list of tag names | Each tag's current value (`tag`, `t`, `v`, `q`), and the tags without one in `missing` |
| `recorded` | `tag`, `start`, `end`, `limit` | The stored points in the range, at most `limit` (default 1,000, at most 10,000), and `next` |
| `interpolated` | `tag`, `start`, `end`, `interval`, `limit` | The value at `start`, `start + interval`, ... up to `end`, at most `limit`, and `next` |
| `plot` | `tag`, `start`, `end`, and `intervals` (a count, 1 to 2,500) or `interval` (a width in the directory's unit, as HTTP's `/plot` takes it, making at most 2,500) | Per interval, the first, last, smallest and largest point |
| `time_weighted` | `tag`, `start`, `end` | `average`, `integral` (value × time unit), `duration` |
| `stats` | `tag`, `start`, `end`, optional `interval` (a width in the directory's unit, making at most 10,000 rows) | As [`GET /stats`](server.md#statistics-per-interval): one row for the range, or one per interval, of averages, minimum and maximum with their times, count, range, standard deviation and `percent_good`, in `rows`: a range in a few numbers |
| `time_in_state` | `tag` (a state or string tag), `start`, `end`, optional `interval` (as `stats`') | As [`GET /time-in-state`](server.md#time-in-state): per interval, each state's `time` and `entries`, and Bad's apart, in `rows` |
| `wide` | `tags` (1 to 100), `start`, `end`, `interval`, `limit` | As [`GET /wide`](server.md#wide-tables): a row per time of `t` and each tag's value and `.q` quality, at most `limit` rows and at most 10,000 values, and `next` |
| `sql` | `query`, `limit` | The query's `rows` as objects, at most `limit`, and `truncated`, true if there were more |
| `find_events` | optional `from`, `to`, `type`, `tag` or `path`, `open`, `limit` (default 100, at most 1,000), `cursor` | As [`GET /events`](events.md#finding-events): the `events`, the last to start first, and `next`, the `cursor` of the page after. An event on more than 1,000 tags has `tag_count` and an empty `tags`; `sql` lists them (`SELECT tag FROM event_tags WHERE event = 42`) |
| `wait_for_readings` | `tags` (a list), `path` or both, optional `after`, `timeout` (seconds, default 30, at most 50), `limit` | The next readings of those tags, in `readings`, and `next`, the cursor to go on from ([below](#waiting-for-readings)) |
| `connectors` | optional `name` | Without `name`, as [`GET /connectors`](server.md#connectors): each connector that reported its configuration, its `kind`, when it `reported`, its `files`' roles and its `connection`, in `connectors`; with `name`, as `GET /connectors/NAME/config`: its files' text by role, exactly as on its disk |
| `write_readings` (`write`) | `readings`: a list of `tag`, `t`, `v`, `q` (default 0, Good) | `written`, how many |
| `write_event` (`write`) | a new event's `type`, `start`, `end`, `properties`, `tags`, `prefixes`; or an `id`, or `source` and `key`, and the fields to change | `id`, the event's |
| `annotate` (`write`) | `tags`, `prefixes` or both, `text`, `start`, optional `end` | `id`, the note's: a text on those tags, or every tag under those [prefixes](events.md#an-event-about-a-whole-area), at `start` or from it to `end` |
| `delete_note` (`write` for a note the token wrote, `admin` for any) | `id` | `deleted`, the note's id |
| `create_tag` (`admin`, or `write` limited to a prefix) | as `define_tag`, `codec` required, no `dry_run` | `tag` and `created`: true if the tag was added, false if it was already defined and left as it was |
| `define_tag` (`admin`) | `tag`, `codec`, `dev`, `step`, `max_gap`, `states` (with `codec` `state`), `description`, `unit`, `labels`, `stale_after`, `retention` (without `codec`: the metadata alone, of a tag that exists), optional `dry_run` | `defined`, the tag; with `dry_run` true, nothing changed and what would: `tag`, `change` (`new`, `changed` or `unchanged`) and `fields`, each field that would change with its `old` and `new` value |
| `define_states` (`admin`) | `sets`: a list of `set` and `states` (each state's name and code), optional `dry_run` | `defined`, the sets' names; with `dry_run` true, nothing changed and what would: `changes`, per set its `set`, `change` (`new`, `changed` or `unchanged`) and `states`, each state whose code would change with its `old` and `new` code |
| `rename_tag` (`admin`) | `tag`, `to` | `renamed`, the old name, and `to`, the new one |
| `configure_connector` (`admin`) | `name`, `files` (each file's whole new text by role), optional `dry_run`; or `revert` true in place of `files` | As [`PUT /connectors/NAME/config`](server.md#changing-a-connectors-files): `version` and `verdict`, `applied`, `refused` with the connector's `message`, `pending`, or with `dry_run` `would_apply`, changing nothing |
| `delete_tag` (`admin`) | `tag` | `deleted`, the tag |
| `purge` (`admin`) | | `tags`, the deleted tags purged; `files`, archive files removed; `bytes`, bytes freed; `events`, deleted events removed, if any |

The tools a `read` token is offered are the [HTTP queries](server.md#queries) and [SQL](sql.md) (the same read-only session as Flight SQL, whether or not `--flight` is on), with these differences, which the tools' descriptions also tell the agent:

- **Times** in answers are RFC 3339 timestamps in UTC, where HTTP gives whole numbers ([below](#times)). `start`, `end` and other times in arguments may be those timestamps, ones with an offset, or whole numbers in the data directory's [time unit](server.md#time-unit), milliseconds since the Unix epoch unless the directory was created otherwise; both ends of a range are included. A start finer than the unit rounds up and an end down. `interval` is a whole number in the unit.
- **Values** are within each tag's `dev` of what was recorded (see [Tags and compression](tags.md)). `q` is the [quality code](quality.md): 0 is Good; a Bad value is `null`, as in SQL and the HTTP API.
- **Answers are bounded**, since an agent's context is small. `recorded`, `interpolated` and `wide` answer at most `limit` points (`wide` rows); when `next` is not `null`, more follow, from `start` = `next`. `plot` answers at most four points per interval, `time_weighted` one row, `stats` one per interval and `time_in_state` one per state per interval, so for a long range the descriptions steer the agent to those.
- **An answer about one tag names it**: `recorded`, `interpolated`, `plot`, `time_weighted`, `stats`, `time_in_state` and `suggest_bound` answer with the `tag` asked about beside their points or numbers, so an agent that asks about several tags in a row can tell the answers apart.
- **Mistakes** (an unknown tag, a bad time, an SQL error) come back as tool errors the agent reads and can correct.

### Times

Every time in an answer, from a point's `t` to `next`, is a timestamp such as `"2026-01-31T08:00:05.250Z"`: language models often get the date wrong when they work it out from a whole number.

- **It is exact** in every time unit, with 3, 6 or 9 digits after the second when it needs them and none for a whole second. Given back as an argument (`next` as `start`, a point's `t` as an `end`), it is the same time.
- **Lengths of time** (`interval`, `stale_after`, `retention`, `duration`, `time` in `time_in_state`) are whole numbers in the unit.
- A time outside the years 0 to 9999, which RFC 3339 cannot write, stays a whole number, which arguments take too.
- `find_events`' `next` is not a time but a cursor: give it back as it is.

Up to version 0.11, answers gave times as whole numbers in the unit, as the HTTP API does. **A program that reads them from MCP must read timestamps instead**, or use the [HTTP API](server.md#queries), which has not changed. Agents need nothing: the tools' descriptions tell them.

### Stale tags by another age

`find_tags` takes no age of its own, as `GET /tags?stale_after=` does: a model that chooses one often makes live tags look stale. Each tag's own [`stale_after`](tags.md#tags-that-stop-updating) says when it is late. To ask about any other age, tags without a `stale_after` included, an agent uses `sql`:

```sql
SELECT tag, last FROM tags WHERE last IS NULL OR last < now() - interval '1 hour';
```

### Waiting for readings

`wait_for_readings` lets an agent follow tags without polling, as [`GET /subscribe`](server.md#subscribing-to-new-readings) lets an HTTP client. It follows the `tags` named and every tag under `path` (`plant/area1`, those defined later too; empty for every tag), at most 100 together:

- **With `after`**, the points stored after it are answered at once if there are any, oldest first. If there are none, the call waits.
- **Without `after`**, it waits for readings written from then on.
- **A wait ends** with the first readings written to those tags, answered in the order written, or after `timeout` seconds (default 30, at most 50, since many clients give up a call after 60; 0 only looks) with `readings` empty.

Each reading has its `tag`, `t`, `v` and `q`, and `late` true if it was [late](server.md#writing-readings) when it arrived. The answer also has `next`, the cursor, and `more`, true if there were more than `limit` readings (default 1,000, at most 10,000).

```json
{"readings": [{"tag": "plant/area1/TI-101", "t": "2026-01-01T00:01:00Z", "v": 21.4, "q": 0}],
 "next": {"plant/area1/TI-101": "2026-01-01T00:01:00Z", "plant/area1/FI-7": "2026-01-01T00:00:55Z"},
 "more": false}
```

To follow the tags, call again with `after` set to `next` as it was answered, after an empty answer too. No reading then comes twice, and none is missed, however far apart the tags' times are, with one exception: a late reading, at or before its tag's time in the cursor, is answered only if it arrives while a call waits and fits its `limit`. `recorded` has those. As in `recorded`, readings written between two calls come as they are stored, which for a compressed tag may be fewer points than were written.

`next` holds a time per tag. A tag not in it is read from its first reading: that is a tag with no reading yet, one defined since, one renamed, or one added to `tags`. `after` may also be one time for every tag (a whole number in the unit or an RFC 3339 timestamp), to start from.

A waiting call holds up nothing in the server. Through [`vajradb-cli mcp`](#stdio-clients), which relays one message at a time, the client's other calls wait for it to end: give a short `timeout` there.

### Writing and defining

`write_readings` and `define_tag` are [`POST /readings` and `PUT /tags`](server.md#writing-readings) as tools: the same checks, and the same answer once on disk. `define_tag` with `dry_run` is [`PUT /tags?dry_run=true`](server.md#trying-a-change-first): every check, nothing written, so an agent can show the user what a change would do before making it. If any reading in a call is refused (a tag not in the catalog, a value that is not finite, a time finer than the unit), none is written. `t` is a whole number in the unit or an RFC 3339 timestamp. A [state or string tag](tags.md#states-and-text)'s `v` is written and answered as its state's name or its text, as over HTTP; state sets are defined with `define_states`, as [`PUT /states`](tags.md#states-and-text) defines them (states may be added and renamed, never removed), and listed with `states`. A reading at a time the tag already has replaces it, so writing the same readings twice changes nothing. Their annotations mark them as writes that may replace data, so a client asks before running them.

`write_event` is [`POST /events`](events.md#writing-events) for one event: it makes a new one, or changes the one named, by the same rules. A token limited to a prefix writes only events linking tags and prefixes under it, at least one, and notes also under its [`notes:` prefixes](server.md#1-make-tokens). Its annotations mark it a write that destroys nothing (every version is kept) and is not idempotent. `annotate` writes a [note](events.md#notes), an event of type `note`, on one or more tags or prefixes by the same rules: what an agent found, for [people to see on the trend](web.md#notes) and other agents to find. `delete_note` is [`DELETE /events/ID`](events.md#deleting-an-event) for notes: a `write` token deletes only the [notes it wrote itself](events.md#who-may-write-what), an `admin` one any, and an event of another type is refused, whatever the token. Its annotations mark it destructive, since there is no undelete. Deleting other events is not a tool: it is done over HTTP, with an `admin` token.

`create_tag` is [`POST /tags/create`](server.md#creating-tags-only) as a tool: it adds a tag that is not in the catalog and leaves one that is exactly as it was, settings and metadata alike, so an agent can set up the tags it writes without the right to change anyone else's. It is offered to an `admin` token and to a `write` token limited to a prefix, which creates only under it; a `write` token covering every tag is not offered it. Its annotations mark it a write that changes no existing data and is idempotent (creating again changes nothing).

`delete_tag` is [`DELETE /tags`](server.md#deleting-a-tag) as a tool: the tag leaves the catalog and its history, current value and unsealed readings are gone from every answer at once, and there is no undelete through the server. Its annotations mark it destructive and not idempotent (deleting a name again after it was defined again deletes the new history), and its description tells the agent to confirm with the user first.

`rename_tag` is [`POST /tags/rename`](server.md#renaming-a-tag) as a tool: the tag's history, current value, settings and metadata follow it to the new name at once, and readings must use the new name from then on. Its annotations mark it a write that loses nothing and is not idempotent (the old name is gone after the first).

`purge` is [`POST /purge`](server.md#purging-deleted-tags) as a tool: deleted tags' history is removed from the archive files for good, while the server goes on answering, and it answers what it removed. No query's answer changes. Its annotations mark it destructive and idempotent (purging again changes nothing more), and its description tells the agent to confirm with the user first. A token limited to tags gets a tool error: a purge applies every tag's deletions.

## Resources

Tags and paths are also MCP resources, so a client that shows resources lets you pick one and attach it to a conversation:

| Resource | Read as |
|---|---|
| `vajradb://tag/NAME` | The tag's settings, metadata and `current` value, as `describe_tag` answers |
| `vajradb://path/PATH` | What is directly beneath the path, as `browse` answers: its `paths` and `tags`, at most 100 together, `truncated` if there are more, and each with the `uri` to read it by. `vajradb://path/` is the root |

The list of resources (`resources/list`) holds the root and the paths and tags directly in it, at most 100; reading a path gives what is under it, so a client can walk down from there. The two are also offered as templates (`vajradb://tag/{+tag}` and `vajradb://path/{+path}`), so a client can open any tag or path by its name. In a URI a name is percent-encoded (`Load 5%` is `vajradb://tag/Load%205%25`), its `/` kept as it is or encoded as `%2F`. Reading a tag or path that does not exist is an error. A resource is read when asked for: the server sends no notice when a value changes.

## Prompts

Starter prompts, which many clients show in a menu or as commands, each a question with the steps to answer it well:

| Prompt | Arguments | Asks |
|---|---|---|
| `summarize_tag` | `tag`, `start`, `end` | What the tag did over the range: its level, spread, extremes and gaps |
| `compare_tags` | `tag`, `other`, `start`, `end` | How two tags differ over the range, and whether they move together |
| `find_similar_tags` | `tag` | Which tags measure the same kind of thing, or sit beside it |
| `check_stale_tags` | optional `path` and `stale_after` | Which tags stopped updating, since when, and what they have in common |

`start`, `end` and `stale_after` may be written as you would say them (`yesterday 8:00`, `1 hour`): the agent turns them into what the tools take. The prompts use the query tools only, so none writes anything.

## Which token

The tools an agent is offered (`tools/list`) are the ones its token's role allows, and calling another is refused, and [logged by the server](server.md#6-see-who-was-refused). Resources and prompts follow the same rule; all of them need only `read`.

| The agent should | Give it a token with role | Tools |
|---|---|---|
| answer questions about the data | `read` | the queries |
| also record readings (a backfill from a file, a derived value, an [event or a note](events.md)) | `write` | and `write_readings`, `write_event`, `annotate` and `delete_note` |
| also create the tags it writes, under a prefix, without changing existing ones | `write` limited to a prefix (`write:derived/`) | and `create_tag` |
| also put notes on the plant's tags, without writing their readings | `write` limited to a prefix, with `notes:` prefixes (`write:derived/ notes:plant/`) | the same |
| also set up, change, rename or delete tags, and purge deleted ones | `admin` | and `create_tag`, `define_tag`, `define_states`, `rename_tag`, `delete_tag` and `purge` |
| also change what a connector collects | `admin`, not limited to a prefix | and `configure_connector` |

Give an agent the lowest role that does the job, in a token of its own so it can be revoked alone. **An agent with `write` can write any tag in the catalog**, including ones fed by connectors, and a reading at an existing time replaces the recorded one, unless its token is [limited to tags starting with a prefix](server.md#1-make-tokens) (`write:derived/`, say): then `write_readings`, `write_event`, `annotate`, `create_tag`, `define_tag`, `rename_tag` and `delete_tag` say so in their descriptions, and a call naming another tag is a tool error, with nothing written; `define_states`, `purge` and `configure_connector`, which concern every tag, are refused. The limit is on writes: the agent still reads every tag. Without `--tokens` every tool is offered.

## Connect Claude Code

With the server on HTTPS and a [read token](server.md#1-make-tokens) in `read.token`:

```sh
claude mcp add --transport http vajradb https://historian.example.com:8650/mcp \
  --header "Authorization: Bearer $(cat read.token)"
```

For writes, use a `write` or `admin` token instead (see [Which token](#which-token)). If the certificate comes from a private CA, tell Claude Code (a Node.js program) to trust it: start it with `NODE_EXTRA_CA_CERTS=ca.pem`. On one machine without tokens, `claude mcp add --transport http vajradb http://127.0.0.1:8650/mcp` is enough.

Then ask: "Which tags does VajraDB have?", "What was the average of TI-101 per hour yesterday?". `/mcp` in Claude Code lists the server and its tools, `@` attaches a [resource](#resources), and the [prompts](#prompts) are commands (`/mcp__vajradb__summarize_tag`).

## Stdio clients

A client that only launches local servers (a command it runs, talking on standard input and output) runs `vajradb-cli mcp`, which relays to the server over HTTP or HTTPS. It takes `--server`, `--ca`, and the token from `--token-file` or the `VAJRADB_TOKEN` variable, as the [command-line tool](cli.md#mcp) does. With Claude Code:

```sh
claude mcp add vajradb -- vajradb-cli mcp --server https://historian.example.com:8650 \
  --ca ca.pem --token-file /home/me/.config/vajradb/agent.token
```

Or in a client's JSON configuration:

```json
{
  "mcpServers": {
    "vajradb": {
      "command": "vajradb-cli",
      "args": ["mcp", "--server", "https://historian.example.com:8650", "--ca", "/etc/vajradb/ca.pem"],
      "env": { "VAJRADB_TOKEN": "the agent's token" }
    }
  }
}
```

Give paths in full: the client may start it in any directory. The tools, resources and prompts, their answers and the role they need are the server's; the relay adds nothing. A request the server cannot answer (unreachable, a refused token) gets an error that says why.

## Other MCP clients

Any client that speaks the Streamable HTTP transport connects with the URL and the header. Many take a JSON file like this one (Claude Code's `.mcp.json` format, which expands `${VAJRADB_TOKEN}` from the environment):

```json
{
  "mcpServers": {
    "vajradb": {
      "type": "http",
      "url": "https://historian.example.com:8650/mcp",
      "headers": { "Authorization": "Bearer ${VAJRADB_TOKEN}" }
    }
  }
}
```

The server is stateless: it answers each request with one JSON body, keeps no session and offers no event stream (`GET /mcp` is `405`). It speaks protocol revisions 2024-11-05 to 2026-07-28. By hand, a tool call is one POST:

```sh
curl -s --cacert ca.pem https://historian.example.com:8650/mcp \
  -H "Authorization: Bearer $(cat read.token)" \
  -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call",
       "params":{"name":"recorded","arguments":{"tag":"TI-101","start":"2026-01-31T08:00:00Z","end":"2026-01-31T09:00:00Z","limit":100}}}'
```

## Security

- Without `--tokens`, anyone who can reach the server can query it over MCP, as over HTTP; the server listens on `127.0.0.1` unless told otherwise, and warns at start when it is told to listen beyond it without tokens.
- With `--tokens`, every request needs a token of any role (`401` without one); with `--tls-cert` and `--tls-key`, `/mcp` is served over HTTPS only.
- A request from a web browser (one with an `Origin` header) is refused (`403`), so a web page cannot use an agent's access. On a loopback address the server also refuses a `Host` other than `localhost`, `127.0.0.1` or `::1`, against DNS rebinding.
- An agent can read every tag, and with a `write` token write any tag, or only those under a prefix if the token is limited to them. Give it a token of its own with the lowest role that does the job, so it can be revoked alone.
