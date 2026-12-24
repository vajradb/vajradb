# License

The server always runs under a license: a file that says who it is licensed to, how many tags it may hold and which features it has.

## The free edition

Every release includes the free edition's license, which allows **10,000 tags** and every feature of the free edition. A server with no license file in its data directory writes the free one there when it starts, and logs that it did. So a new server runs as the free edition with nothing to install.

Tags under `_vajradb/` (the [health tags](glossary.md) the connectors write about themselves) are not counted, up to 1,000 of them, the health tags of dozens of connectors; past that they count like any other.

## Installing a license

A license for more tags, or for more features, is another license file. Install it in either of two ways:

- replace the `license` file in the data directory with it, or
- give it with `--license FILE`.

Then restart the server. A license file is issued for you and can be kept with the server's other configuration; a changed file is invalid. `vajradb-cli license FILE` says what a file allows (its licensee, edition, tags, features, issue and expiry dates, and the releases it covers) and whether it is valid, before you install it. A [backup](backup.md#the-license) holds it, so a server restored from one runs under the same license.

## At the limit

When the server holds as many tags as its license allows, defining another is refused (`403`), with a message that names the limit, whether it is defined with `PUT /tags`, `POST /tags/create`, by a connector [creating tags](mqtt.md#creating-tags) or over [MCP](mcp.md). A list of tags is refused whole if one of it is past the limit. The tools that define tags without a server, [`vajradb-cli settings --dir` and `import --dir`](cli.md), hold the data directory's license's limit the same way. Nothing else is limited:

- readings for tags already defined are always taken, at any count, so collection never stops;
- changing a defined tag's settings or metadata, renaming it and queries go on as before;
- a deleted tag frees its place.

A data directory given more tags than its license allows by other means (an older `vajradb-cli`, say) keeps them, but the server takes readings only for as many as it is licensed for, the tags defined first; a reading for one of the others is refused (`400`), with a message naming the limit, and logged at start. Deleting tags, or installing a license for more, makes room. A directory remembers the largest license it ran under: once that license expires or is replaced by a smaller one, every tag defined while it held keeps collecting, and only new tags past the current limit are refused.

## Expiry

A license may have an expiry date: it holds through that day (UTC). For the 30 days before it, the license is `expiring`; after it, `expired`. An expired license still holds for 30 more days. Then the server runs under the free edition's limit and features until a new license is installed: tags beyond 10,000 stay, with their readings, but no tag can be added. The free edition's license does not expire.

## The releases a license covers

A license may have an `updates` date: it covers every release of VajraDB built on or before that day, and goes on running them after it. Each release has its date built in, so nothing is looked up. A license without the date, the free edition's among them, covers every release.

A release built after the date runs as the free edition, as after an expiry, and says so with a warning at start: readings for the tags already defined are still taken and the tags stay, but no tag past 10,000 can be added and the license's features are off, until a license covering the release is installed or the server goes back to a release it covers. So check before upgrading, with the new release's tool: `vajradb-cli license FILE` prints its release date and `covered` or `not covered`. A server that has run a newer release goes back only [from a backup](data-on-disk.md) taken before the upgrade.

A license file that cannot be used (a `--license` file that cannot be read, one not issued by VajraDB, or one changed) is logged at start with a warning, and the server runs as the free edition until it is replaced. A data directory's `license` file that is deleted is written again, as the free edition's, at the next start.

## Seeing the license

`GET /server` (and MCP's `server`) answers it under `license`:

```json
"license": {"id": "free", "licensee": "Anyone", "edition": "free", "tags": 10000,
  "in_use": 1234, "features": [], "issued": "2026-12-23", "expires": null,
  "updates": null, "server": null, "released": "2026-12-23", "covered": true,
  "state": "ok", "problem": null}
```

| Field | |
|---|---|
| `tags` | The tags it allows now (the free edition's once an expired license's 30 days are over, or if it does not cover this release) |
| `in_use` | The tags it counts: all but the first 1,000 `_vajradb/` ones |
| `features` | The features it turns on now |
| `expires` | The last day it holds, or null |
| `updates` | It covers releases built on or before this day; null for every release |
| `released` | The day this release was built |
| `covered` | Whether the license covers this release |
| `state` | `ok`, `expiring`, `expired`, `uncovered` (it does not cover this release: the free edition holds) or `invalid` (the file could not be used: the free edition holds) |
| `problem` | Why, when `invalid` |

`/metrics` has `vajradb_license_tags`, `vajradb_license_tags_in_use` and `vajradb_license_expiry_timestamp_seconds` (0 for a license that does not expire), for an alert well before either is reached. The web page shows a warning when 90% of the tags are in use, and when the license is expiring, expired, invalid or does not cover this release; pointing at the server's name in its header shows what the license allows and the releases it covers. The server logs the same when it starts.
