# Changelog

What changed in each release of VajraDB, newest first. Releases are downloaded from [Releases](https://github.com/vajradb/vajradb/releases); the [user guide](https://vajradb.github.io/docs/) describes the current one.

## 0.12.0 - 2026-12-25

VajraDB 0.12.0 makes the server easier for AI models to use. Times over MCP are timestamps a model can read, tags are found by the words of a question, and answers about a tag name it. SQL takes times as strings. With these, the smaller local models we tried looked up values, averages and stale tags correctly, where before they gave wrong dates.

**Upgrading from 0.11.0:** install it over 0.11.0. The data directory, licenses, the HTTP API and SQL are as they were. Two changes break programs that call the MCP tools directly; AI agents follow the tools' new descriptions by themselves:

- **Times in MCP answers are RFC 3339 timestamps in UTC**, such as `"2026-01-31T08:00:05.250Z"`, where they were whole numbers in the data directory's unit. Arguments take either.
- **MCP's `find_tags` no longer takes `stale_after`**: with `stale` it goes by each tag's own limit. For another age, query `last` in the `tags` table with the `sql` tool. `GET /tags?stale=true&stale_after=` is as it was.

### Added

- **SQL functions take times as strings**: `start` and `end` may be RFC 3339 strings, as over HTTP, such as `stats('plant/area1/TI-101', '2026-12-20T00:00:00Z', '2026-12-21T00:00:00Z')`, over Flight SQL and MCP's `sql`. See [SQL](https://vajradb.github.io/docs/user/sql/#tables-and-functions).

### Changed

- **Tags are found by words.** `GET /tags?search=`, MCP's `find_tags` and the web page's search find the tags with every word of the text somewhere in their name, description, unit or labels, in any order: `reactor outlet temperature` now finds "Reactor R-1 outlet temperature". A one-word search finds what it did. `find_tags` no longer needs a text. See [Finding tags](https://vajradb.github.io/docs/user/server/#finding-tags).
- **Times in MCP answers are timestamps**, as above. Models often got the date wrong when they worked it out from a number.
- **MCP answers about one tag name it**: `recorded`, `interpolated`, `plot`, `time_weighted`, `stats`, `time_in_state` and `suggest_bound`, so a model asking about several tags in a row does not mix up their readings. See [MCP](https://vajradb.github.io/docs/user/mcp/).
- **`find_tags` goes by each tag's own staleness limit**, as above: models that chose an age made live tags look stale. See [Stale tags by another age](https://vajradb.github.io/docs/user/mcp/#stale-tags-by-another-age).
- **`stale_after` without `stale` is ignored** by `GET /tags`, where it was refused. An age below 0 is still refused.
- **The guide to choosing an AI model has new results.** See [Choosing an AI model](https://vajradb.github.io/docs/user/models/).

### Fixed

- **A timestamp before 1677 or after 2262 is taken as a time** by the HTTP API and MCP, in a data directory whose unit reaches it (seconds, milliseconds or microseconds); it was refused.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.12.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`. Python client: `pip install vajradb==0.8.0`.

## 0.11.0 - 2026-12-25

VajraDB 0.11.0 keeps a plant's events beside its readings: alarms, batches, trips and notes, linked to the tags they concern, to one tag, to many, or to a whole area. People and AI agents leave notes on the trend. The server reloads its tokens and certificate without a restart, logs the requests it refuses, and takes less CPU to write.

**Upgrading from 0.10.3:** install it over 0.10.3. The data directory opens as it was, and licenses and the HTTP API are as they were, but for three changes:

- **SIGHUP reloads the tokens and certificate** instead of stopping the server. To stop it, use SIGTERM (`systemctl stop`).
- **A token whose name begins with `notes:`** must be renamed: `notes:PREFIX` after the role now gives a token the right to write notes under that prefix.
- **`PUT /retention` refuses a field it does not know**, where it ignored one before.

### Added

- **Events beside the readings.** Alarms, batches, trips and remarks are kept with their times, properties and the tags they concern; changed later by id, or by the `source` and `key` of the system they came from, with every version kept and who wrote it. Find them by range, type, tag, path and whether they are open, over HTTP, in SQL (the tables `events` and `event_tags`, to join with readings) and over MCP (`find_events`, `write_event`). They are in backups, and kept forever unless you set a retention for them. See [Events](https://vajradb.github.io/docs/user/events/).
- **An event about a whole area**: link a path such as `plant/area1/`, and the event concerns every tag under it, those added later too. An event can also list any number of tags. See [An event about a whole area](https://vajradb.github.io/docs/user/events/#an-event-about-a-whole-area) and [An event on very many tags](https://vajradb.github.io/docs/user/events/#an-event-on-very-many-tags).
- **Notes on the trend.** The web page shows notes on the trend's tags, a flag at a moment or a shaded stretch, and a token that may write adds and edits them there. AI agents write them with the MCP tool `annotate` and delete their own with `delete_note`. A token limited to a prefix can be allowed to write notes on other tags, but not their readings, with `notes:PREFIX`. See [Notes](https://vajradb.github.io/docs/user/events/#notes) and [Notes on the web page](https://vajradb.github.io/docs/user/web/#notes).
- **Tokens and certificates are reloaded without a restart**, on SIGHUP or `systemctl reload vajradb`, for HTTP, MCP and Flight SQL. A file that cannot be read leaves the old one in force, with a warning. See [Change tokens or renew the certificate](https://vajradb.github.io/docs/user/server/#5-change-tokens-or-renew-the-certificate).
- **Requests refused for their token are logged**: the client's address, the request, the reason and the token's name, never the token, and counted in `/metrics`. See [See who was refused](https://vajradb.github.io/docs/user/server/#6-see-who-was-refused).
- **The MQTT connector can trust the system's certificate store**: `vajradb-mqtt --system-ca`, for a broker whose certificate comes from a public CA or a company CA installed on the machine. See [MQTT](https://vajradb.github.io/docs/user/mqtt/).
- **A guide to choosing the AI model that uses VajraDB**: a model on site, with which sizes answered well and how fast without a GPU, or a provider's model, and where the plant's data goes in each. See [Choosing an AI model](https://vajradb.github.io/docs/user/models/).

### Changed

- **Writing readings takes the server about a quarter less CPU** over HTTP, with the same answers.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.11.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`. Python client: `pip install vajradb==0.8.0`.

## 0.10.3 - 2026-12-23

VajraDB 0.10.3 closes a gap in tokens limited to a tag prefix, keeps the server's memory level over a long history, and gives AI agents a way to wait for readings, resources and starter prompts over MCP, with a guide to running one safely.

**Upgrading from 0.10.2:** install it over 0.10.2. Licenses, the options, the data directory and the HTTP API are as they were, but for one refusal: a token limited to a tag prefix (`admin:PREFIX`) can no longer change a connector's files, so give that right to an `admin` token that is not limited.

### Fixed

- **A token limited to a tag prefix can no longer change a connector's files.** `PUT /connectors/NAME/config` and MCP's `configure_connector` refuse an `admin:PREFIX` token with `403`, dry runs and reverts included, as purging and defining state sets already did: a connector's files decide what it collects for any tag. See [Changing a connector's files](https://vajradb.github.io/docs/user/server/#changing-a-connectors-files).
- **The server's memory stays level as its history grows.** Over a month at a million tags, the server's peak memory had risen from about 3 GB to 4.7 GB; it no longer rises with the history the server holds.
- **A subscription from a cursor** (`GET /subscribe?after=`) no longer misses readings when many readings older than a tag's retention period are still on disk.

### Added

- **AI agents can wait for readings** over MCP: `wait_for_readings` answers the readings of the tags named or under a path that came after a cursor, or else the next to arrive within a timeout, with the cursor to go on from, so an agent follows tags without polling. See [AI agents (MCP)](https://vajradb.github.io/docs/user/mcp/#waiting-for-readings).
- **Tags and paths are MCP resources** (`vajradb://tag/NAME`, `vajradb://path/PATH`) a client can show and attach as context, and **starter prompts**: `summarize_tag`, `compare_tags`, `find_similar_tags` and `check_stale_tags`. Both need only a `read` token. See [Resources](https://vajradb.github.io/docs/user/mcp/#resources) and [Prompts](https://vajradb.github.io/docs/user/mcp/#prompts).
- **A guide to running an AI agent against a plant safely**: which token to give it, limiting what it writes to a prefix of its own, trying changes first, what bounds its answers, and how to see what it wrote. See [Running an agent against a plant safely](https://vajradb.github.io/docs/user/agents/).

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.10.3`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`. Python client: `pip install vajradb==0.8.0`.

## 0.10.2 - 2026-12-23

VajraDB 0.10.2 keeps the license in backups, and lets a license name the releases it covers.

**Upgrading from 0.10.1:** install it over 0.10.1. Licenses, the options, the HTTP API and the data directory are as they were; `GET /server`'s `license` gains fields. A backup taken by 0.10.1 holds no license and restores as before: install the license again after restoring it.

### Changed

- **A backup holds the license file the server runs under**, and a restore puts it back, so a restored server runs under the same license with nothing to install. Restoring into a directory that already holds a license keeps it unless the backup's is valid now and not the free edition's; the one replaced is kept as `license.before-restore`. See [Backup and restore](https://vajradb.github.io/docs/user/backup/#the-license).

### Added

- **A license may name the releases it covers**, with an `updates` date: every release built on or before that day. A later release runs as the free edition, with a warning, and still takes readings for the tags already defined. A license without the date covers every release. `vajradb-cli license FILE` prints a release's date and whether the license covers it, so check before upgrading. `GET /server`, the web page and the start log show it too. See [License](https://vajradb.github.io/docs/user/license/).
- **The start log says what the license allows**, and warns of an expired one.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.10.2`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`. Python client: `pip install vajradb==0.8.0`.

## 0.10.1 - 2026-12-23

VajraDB 0.10.1 makes license files binary, and adds `vajradb-cli license` to say what one allows.

**Upgrading from 0.10.0:** install it over 0.10.0. A data directory holding the free edition's license gets the new free license at start, with nothing to do. A license issued for 0.10.0 (above 10,000 tags) is not read by 0.10.1: ask for it again before upgrading, or the server runs as the free edition until it is installed. The options, the HTTP API and the data directory are as they were.

### Changed

- **A license file is binary.** It is issued for you, and can no longer be read or edited by hand; a changed file is invalid, and the server then runs as the free edition, saying so. See [License](https://vajradb.github.io/docs/user/license/).

### Added

- **`vajradb-cli license FILE`** says what a license file allows (licensee, edition, tags, features, issue and expiry dates) and whether it is valid, so a file can be checked before it is installed. See [vajradb-cli](https://vajradb.github.io/docs/user/cli/#license).

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.10.1`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`. Python client: `pip install vajradb==0.8.0`.

## 0.10.0 - 2026-12-23

VajraDB 0.10.0 runs under a license file, free up to 10,000 tags; writes readings at `POST /readings`; lets connectors report their configuration to the server and have it changed through the server; and stops free-text tags from growing the data directory once their readings expire.

**Upgrading from 0.9.x:** this release changes the HTTP API. Readings are now written with `POST /readings`, and `POST /points` is gone, with no alias; the metric `vajradb_write_points_total` is now `vajradb_write_readings_total`. Upgrade the connectors, `vajradb-cli` and the Python client (0.8.0) together with the server, and change any script or dashboard using the old names. The server now runs under a license file: the free one, written into the data directory at start, allows 10,000 tags. A server holding more keeps them and their readings, but needs a license for more to define new tags. The options are as they were, and a 0.9 directory opens unchanged.

### Added

- **License files, and the free edition's 10,000 tags.** Every release includes the free edition's license, which a server writes into its data directory at start if it has none. At the license's limit, new tags are refused, by the server and by `vajradb-cli settings --dir` and `import --dir`, with a message naming the limit; readings for defined tags are always taken. `--license FILE` names a license file elsewhere. `GET /server` and MCP's `server` show the license and the tags in use, `/metrics` has `vajradb_license_tags`, `vajradb_license_tags_in_use` and `vajradb_license_expiry_timestamp_seconds`, and the web page warns near the limit and at expiry. See [License](https://vajradb.github.io/docs/user/license/).
- **Connectors report their configuration to the server.** At start and after each reload, the MQTT, OPC UA and Modbus connectors send their files (topic map, node list, discovery rules, register map, creation rules) exactly as on disk once they parse, and what they connect to, never a secret. `GET /connectors` and `GET /connectors/NAME/config` show them to anyone who may read, as does MCP's new `connectors` tool, so a person or an agent looking into a missing tag sees how its connector is set up. See [Running the server](https://vajradb.github.io/docs/user/server/#connectors).
- **A connector's files can be changed through the server**, without editing them on its machine or restarting it: `PUT /connectors/NAME/config` (role `admin`) and MCP's `configure_connector` give the new text of the MQTT topic map, the OPC UA node list or discovery rules, or the Modbus register map. The connector checks them as on a reload and applies them all or none, or refuses them with the reason and keeps what runs; the answer says which. `?dry_run=true` only checks, and `{"revert": true}` puts back the files the last change replaced. Not yet available for connectors on Windows, where they do not reload. See [Changing a connector's files](https://vajradb.github.io/docs/user/server/#changing-a-connectors-files).
- **A follower keeps its place across a restart of the server it follows**, for a program embedding the server: readings acknowledged while writes were held stay in the copy when the server restarts.

### Changed

- **Breaking: readings are written with `POST /readings`, and counted by `vajradb_write_readings_total`.** What a write takes are readings; a point is what a tag stores of them within its bound (see [Tags and compression](https://vajradb.github.io/docs/user/tags/)). The request, its checks, limits and answers are unchanged.
- **String tags' strings no longer pile up.** When retention or a purge removes the last reading holding a string, the string goes too, so a tag of free text (comments, batch ids) with a retention period stops growing the data directory; `vajradb-cli retention --dir` and `purge --dir` do the same.

### Fixed

- **A backup or a hold taken after a seal failed** (a full disk, say) holds every reading accepted before it; no reading was lost from the server itself.

### Terms

- The additional permissions now say that internal business use is within the license file's limits: the free license allows 10,000 tags on a server. Releases before 0.10.0 are no longer distributed; copies of them keep the terms they came with. See [PERMISSIONS.md](https://github.com/vajradb/vajradb/blob/main/PERMISSIONS.md) and [NOTICE.md](https://github.com/vajradb/vajradb/blob/main/NOTICE.md).

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.10.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`. Python client: `pip install vajradb==0.8.0`.

## 0.9.0 - 2026-12-22

VajraDB 0.9.0 enters readings by hand on the web page, answers how long a state tag held each state, maps MQTT topics and JSON payloads onto tags, and finds state sets and string variables when browsing OPC UA.

**Upgrading from 0.8.x:** install it over 0.8.0; the options, the HTTP API and the data directory are as they were, and nothing changes for an existing client.

### Added

- **Readings entered by hand on the web page.** For a token that may write a tag, **Enter a reading** adds a row with its value, time and quality; a round of several tags is saved at once, with every check a write gets, and a refusal shown as the server gives it. See [The web page](https://vajradb.github.io/docs/user/web/). `GET /server` and MCP's `server` tool now also say the asking token's `role` and `prefix`.
- **Time in state.** `GET /time-in-state`, SQL's `time_in_state(tag, start, end[, interval])` and MCP's `time_in_state` answer, for a state or string tag, how long each state held over a range or per interval and how often it was entered, the current state counted up to now.
- **A topic map for the MQTT connector** (`--map FILE`): which topics become which tags, and where in a JSON payload the value, time and quality are; several readings in one message each go to their own tag. SIGHUP rereads it.
- **The MQTT connector reloads on SIGHUP** rather than ending, as the other connectors do.
- **OPC UA discovery rules give collection settings** (`schedule=`, `deadband=`, `scale=`, `offset=`), and discovery reports itself in health tags (`discovery/nodes`, `discovery/added`, `discovery/removed`, `discovery/last_ok` and more).
- **`vajradb-opcua browse` finds state sets and string variables**: `--settings FILE` writes the variables' enumerations as state sets and their tags as state tags, ready for `vajradb-cli settings`, and `--strings` lists string variables too.
- **Checking a state set change first**: `PUT /states?dry_run=true` answers what would change and changes nothing.
- **More for AI agents over MCP**: `create_tag` creates tags without changing existing ones, and `define_states` and `states` define and list state sets.
- **The Python client** (0.6.0 to 0.7.1 on PyPI) gained `create_tags()`, `define_tags()` for many tags at once from a list or a table, `time_in_state()` and `define_states(dry_run=)`.

### Fixed

- **A write that fails part way** (a full disk, say) no longer risks the writes acknowledged after it: they are kept on the next start.
- **`PUT /states` refuses a whole list** when an entry drops a code an earlier entry defines; it wrote the earlier entries before refusing.
- **The self-signed certificate in Authentication and TLS works with `vajradb-cli` and the connectors**: the guide's `openssl` command now makes a server certificate they accept.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.9.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.8.0 - 2026-12-21

VajraDB 0.8.0 stores state and string tags, collects each OPC UA node and Modbus tag on its own schedule, lets connectors create the tags they read and discover OPC UA nodes while running, and gives the web page a light, dark or system theme.

**Upgrading from 0.7.x:** install it over any 0.7 release; the options and the data directory are as they were. Two things change:

- **A Bad value is `null` over HTTP by default.** `/recorded`, `/plot` and `/snapshot` now give a Bad reading's value as `null`, as SQL, MCP and `/interpolated` already did. A client that wants the stored value adds `bad=stored`. Use this release's `vajradb-cli` to export through a 0.8 server.
- **Once you define a state set or a state or string tag, 0.7 no longer opens the data directory.** A directory without them still opens in 0.7.

Upgrade the server before the connectors: a 0.8 connector creating tags needs a 0.8 server.

### Added

- **State and string tags.** A state tag takes its values from a named state set (`PumpState`: `Stopped`, `Running`, `Tripped`), written as names or codes and answered as names; a string tag takes any text, such as a batch or recipe name. Both keep every reading exactly. `PUT /states` defines and grows state sets and `GET /states` lists them. Every HTTP and MCP query answers names; SQL gains `text(tag, value)`. `vajradb-cli` imports, exports and defines them, the MQTT and OPC UA connectors send text, and the web page draws them as coloured bands. See [Tags and compression](https://vajradb.github.io/docs/user/tags/).
- **Collection settings per tag.** The OPC UA node list and the Modbus register map take named schedules, so a fast loop and a slow tank level come from one source at their own rates and offsets, and `enabled=false` keeps a line without collecting it. OPC UA lines also take a deadband and a scale and offset. Every existing file reads and collects as before.
- **Connectors create the tags they read.** `--create-tags`, or `--create-rules FILE` choosing a codec and bound by tag pattern, on `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`, with at most `--create-per-hour` new tags an hour. A connector needs only a `write` token limited to its tag prefix, and a tag someone has already defined keeps its settings.
- **OPC UA discovery while running.** `vajradb-opcua --discover RULES` runs the browse rules at start, at an interval and on SIGHUP, and collects the variables they choose alongside the node list.
- **Creating tags without changing existing ones.** `POST /tags/create` takes the body of `PUT /tags` and defines only the tags not yet defined, for an `admin` token or a `write` token limited to a prefix; `vajradb-cli settings --create-only` uses it.
- **A light, dark or system theme on the web page**, chosen in its header and kept in the browser.

### Changed

- **A Bad value is `null` over HTTP by default** (see Upgrading above).
- **`vajradb-mqtt` sends a JSON string payload as text** instead of dropping it: a string tag stores it, and a numeric tag refuses it, counted as refused.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.8.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.9 - 2026-12-20

VajraDB 0.7.9 backs up a running server, restores and verifies backups, and serves a data directory read-only.

**Upgrading from 0.7.x:** install it over 0.7.0 to 0.7.8; options, the HTTP API and the data directory are as they were, and a data directory this release has written still opens in 0.7.8.

### Added

- **Back up a running server.** `POST /backup` (role `admin`) or `vajradb-cli backup` writes a backup of the data directory into a new folder, named by its time, of a target folder you choose: every tag's history, settings and metadata as of the moment it starts, with a manifest of every file, and any extra files you name with `--with` (the tokens file, certificates, connectors' configuration). Writes, queries and the server's own work go on while it runs. `vajradb-cli backup --dir` backs up a stopped data directory. `GET /server` and `/metrics` report the last backup, to alert on. See [Backup and restore](https://vajradb.github.io/docs/user/backup/).
- **Backups taken often stay small.** A backup into a target holding earlier backups takes the files they already hold from them and copies only what is new, and with no tag changed since the last backup it copies only the new readings; each backup is still complete on its own. `vajradb-cli backup prune --keep 7` or `--keep-for 30d` removes old ones. The user guide has an hourly systemd timer and a cron line.
- **Restore and verify.** `vajradb-cli restore BACKUP DIR` writes a backup into a new or empty data directory, checking every file, and the server started on it answers as it did when the backup was taken. `vajradb-cli verify BACKUP` checks a backup where it is kept without restoring it. A backup taken by a release this one does not open is refused, naming the release.
- **Snapshots with LVM, ZFS or a backup product.** `vajradb-cli backup hold` (`POST /backup/hold`) holds the data directory's files still while another tool takes a snapshot, and `backup release` lets the server go on; writes and queries are answered throughout, and the hold ends on its own after a timeout. The user guide has the LVM and ZFS steps.
- **Read-only server.** `vajradb-server --read-only` serves a data directory without changing anything in it: a backup where it lies, a restored copy for a drill or an audit, or read-only media. Every query answers; writes and changes to tags are refused with `403`.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.9`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.8 - 2026-12-20

VajraDB 0.7.8 can keep history for a set time, and answers values at their step's decimals.

**Upgrading from 0.7.x:** install it over 0.7.0 to 0.7.7; options, the HTTP API and the data directory are as they were. Once a tag has a retention period of its own, the data directory no longer opens in earlier releases.

### Added

- **Retention: keep history for a set time.** Set a period for the whole data directory (`PUT /retention`, or `vajradb-cli retention`) and, where a tag needs another, for that tag (`retention` in `PUT /tags`, MCP's `define_tag` and `vajradb-cli settings` files; 0 keeps everything). From the moment a reading is older than its period, by the server's clock, no query answers it, and the server frees its disk on its own while it runs; `vajradb-cli retention --dir` frees it at once in a stopped data directory. `GET /server` gives the directory's period, and `GET /tags` and SQL's `tags` table a tag's own. See [Keeping history for a set time](https://vajradb.github.io/docs/user/server/#keeping-history-for-a-set-time).

### Fixed

- **Values come back at their step's decimals.** A tag stored with a step of 0.01 answered 490.21 as `490.21000000000004` through the HTTP API, SQL, MCP, exports and the web page; it now answers 490.21, within the tag's bound as before. Readings already stored read back the same way.

### Changed

- The OPC UA connector is built on the published release of its OPC UA library; nothing changes in how it runs.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.8`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.7 - 2026-12-19

VajraDB 0.7.7 makes history loaded offline take less disk.

**Upgrading from 0.7.x:** install it over 0.7.0 to 0.7.6; nothing else changes. Options, the HTTP API and the data directory are as they were.

### Fixed

- **History loaded with `vajradb-cli import --dir` takes less disk.** An offline import could return with its data left in many small pieces that were never put together, so the directory took more disk than a server's holding the same readings. The import now finishes that work before it returns, in about the same time. Every reading stays within its tag's bound, as before. A directory imported with an earlier release keeps its size; import it again to get the saving.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.7`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.6 - 2026-12-19

VajraDB 0.7.6 stores tags with the `swinging_door` codec in less disk, and keeps a server's memory bounded when readings arrive faster than it seals them.

**Upgrading from 0.7.x:** install it over 0.7.0 to 0.7.5; nothing else changes. Options, the HTTP API and the data directory are as they were.

### Improved

- **`swinging_door` tags take less disk.** The codec keeps fewer points for the same bound, most of all for history loaded with `vajradb-cli import --dir`, which kept nearly three times the points a server kept for the same readings. Every reading stays within its tag's bound, as before. Readings already stored are unchanged; new seals and imports keep fewer points.

### Fixed

- **A server sent readings far faster than it seals no longer runs out of memory.** Sealing held every reading since the last seal in memory, so a backfill of hundreds of millions of readings through the API within one seal interval could need more memory to seal than the machine had, and a stop could fail. The server now seals sooner once the readings not yet sealed pile up past what a seal can hold in a few GB, and if they keep coming faster than it can seal, writes are answered when the seal in progress ends, so the sender slows to the server's pace. See [Sealing](https://vajradb.github.io/docs/user/data-on-disk/#sealing).

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.6`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.5 - 2026-12-19

VajraDB 0.7.5 fixes background maintenance that could run forever on a large data directory.

**Upgrading from 0.7.x:** install it over 0.7.0 to 0.7.4; nothing else changes. Options, the HTTP API and the data directory are as they were.

### Fixed

- **Background maintenance always ends.** In a data directory that a week of writing a million tags had filled, the reorganising of stored files that follows writing could come back to where it started and repeat forever: `vajradb-cli import --dir` into that directory never returned, and a server would keep rewriting the same files after its seals, using a core and disk writes for nothing. It now always ends; the import into such a directory returns, and nothing is lost either way. Upgrading is enough: the first maintenance after it finishes what was left.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.5`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.4 - 2026-12-18

VajraDB 0.7.4 opens a data directory faster, answers queries over many tags faster, and keeps its memory peak lower late in a long run.

**Upgrading from 0.7.x:** install it over 0.7.0 to 0.7.3; nothing else changes. Options, the HTTP API and the data directory are as they were.

### Fixed

- **Opening a data directory is fast again.** 0.7.3 took longer than 0.7.2 to open a large directory, and the first queries after it were slower. 0.7.4 opens faster than either: the directory of a week of a million tags in 0.9 s, where 0.7.3 took 6.2 s.

### Improved

- **Queries over many tags are faster.** `/wide`, and `wide` through SQL and MCP and `vajradb-cli export --wide`, read their tags several at once, the first query after the server opens most of all. A `/wide` of 100 tags over 64 seals of a million tags took 96 ms (x86_64) and 32 ms (ARM) on hosted runners, where 0.7.3 took 116 and 686 ms.
- **A lower memory peak late in a long run.** Through a week of writing a million tags, the server's highest memory was 3.6 GB, where 0.7.3's was 4.5 GB, and its mean 1.5 GB against 1.7 GB. See [Sizing disk and memory](https://vajradb.github.io/docs/user/sizing/), and the [benchmark's results for 0.7.4](https://github.com/vajradb/vajradb-benchmarks/blob/main/results/0.7.4/README.md), which say how to repeat each run.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.4`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.3 - 2026-12-18

VajraDB 0.7.3 keeps writes flowing while a seal runs and when a server first opens, and holds less memory over a long run.

**Upgrading from 0.7.x:** install it over 0.7.0, 0.7.1 or 0.7.2; nothing else changes. Options, the HTTP API and the data directory are as they were.

### Fixed

- **Writes no longer wait while a seal starts and ends.** At a million tags, writes sent while a seal ran answered in up to 0.4 to 0.7 s on 0.7.2. They now answer in under 25 ms at the 99th percentile, and in about 0.1 s at most. See [Data on disk](https://vajradb.github.io/docs/user/data-on-disk/).
- **Writes no longer wait while a server's first window of readings is written.** After the server opened, writes at a million tags took about a quarter of a second each for the first half minute. They now answer as fast as later writes.

### Improved

- **Less memory over a long run.** The server's memory climbs much less through a week of writing. A million tags at a plant's typical rates, written over HTTP for a week, averaged about 1.6 GB and peaked at about 3.7 GB, against 2.3 GB and 4.6 GB on 0.7.2 on the same machine. See [Sizing disk and memory](https://vajradb.github.io/docs/user/sizing/).

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.3`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.2 - 2026-12-17

VajraDB 0.7.2 keeps writes flowing while the server is scraped for metrics, and uses less memory while it seals.

**Upgrading from 0.7.x:** install it over 0.7.0 or 0.7.1; nothing else changes. Options, the HTTP API and the data directory are as they were.

### Fixed

- **Scraping `/metrics` no longer holds writes back.** Counting stale tags for `vajradb_stale_tags` made every write sent during a scrape wait, about 0.3 s at a million tags, so a server scraped every second stalled writes that long every second. `vajradb_stale_tags` is now counted at every scrape, during a seal too. `GET /tags?stale=true`, MCP's `find_tags` with `stale`, and SQL's `tags` and `snapshot` tables no longer hold writes back either. At a million tags, writes while a seal runs now wait at most about 0.3 s. See [Data on disk](https://vajradb.github.io/docs/user/data-on-disk/).

### Improved

- **Less memory while a seal runs.** A million tags written over HTTP peak at about 2.4 GB while a seal runs, from 3.0 GB, and seals take about a tenth less time. What is stored is unchanged. See [Sizing disk and memory](https://vajradb.github.io/docs/user/sizing/).

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.2`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.1 - 2026-12-16

VajraDB 0.7.1 fixes the server's memory while many tags are written over HTTP.

**Upgrading from 0.7.0:** install it over 0.7.0; nothing else changes. Options, the HTTP API and the data directory are as they were.

### Fixed

- **The server gives memory back after each seal.** Writing many tags over HTTP, the server kept the memory of every seal's peak and grew to several times what it used: about 22 GB for a million tags at a plant's typical rates. The same load now holds about 1.9 GB, and up to about 4.4 GB while a seal runs. See [Sizing disk and memory](https://vajradb.github.io/docs/user/sizing/).

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.1`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.7.0 - 2026-12-16

VajraDB 0.7.0 loads a large history on every core, from files or straight from a program through a pipe, and keeps its data directory tidy with many tags writing often: far fewer files, and files and memory that grow with the readings stored rather than with how long the server has run.

**Upgrading from 0.6.x:** install it over 0.6; a data directory written by 0.6 opens as it is, with no migration step. Options and the HTTP API are unchanged.

### New

- **Import many files at once.** `vajradb-cli import --parallel` reads every file at the same time, each on a thread of its own, into a stopped data directory (`--dir`) or a server. A file may be a pipe, so readings can come straight from a program that generates or converts them. Into a directory on a 24-core machine it loads about 20 million readings a second, against about 2 million without `--parallel`. Each tag's readings must all be in one file, and the tags must be defined first. See [The command-line tool](https://vajradb.github.io/docs/user/cli/), "Many files at once".

### Improved

- **`vajradb-cli settings --dir` creates a new data directory** instead of refusing one that does not exist, so tags can be defined before an import. `--dry-run` still needs the directory to exist.
- **Far fewer files with many readings.** A data directory written at high reading rates holds about a fourteenth of the files it did: 93 instead of 659 after a week at 100,000 tags writing 0.04 readings a tag a second, for about 36 MB more memory.
- **Steady with millions of tags writing often.** With very many tags each writing often, the server could fall behind keeping its files in order, so files and memory kept growing for as long as it ran. It now keeps up at ten million tags. Directories written by 0.6 are tidied the same way as they are written to.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.7.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.6.0 - 2026-12-15

VajraDB 0.6.0 runs a million tags on one server in about 2 GB of memory, a third of what 0.5 needed, opens in under a second, browses and searches millions of tags in milliseconds, and answers plots and statistics over a year quickly. It adds renaming a tag, a guide to sizing disk and memory, and a redesigned web page.

**Upgrading from 0.5.x:** a data directory written by 0.5 or earlier does not open with 0.6; the server and `vajradb-cli` refuse it with a message. To keep its history, export it with the 0.5 `vajradb-cli export --dir`, then import the export into a new directory with the 0.6 `vajradb-cli import --dir`. Options and the HTTP API are otherwise unchanged. A directory written by 0.6 opens in every later release.

### New

- **Rename a tag.** `POST /tags/rename?tag=…&to=…` (role `admin`), the MCP tool `rename_tag` and `vajradb-cli rename --dir` give a tag a new name. Its history, current value, settings and metadata follow it at once, and no reading is rewritten. See [Running the server](https://vajradb.github.io/docs/user/server/), "Renaming a tag".
- **A guide to sizing disk and memory.** Disk per tag per year from its update rate and bound, with worked examples; memory by number of tags; how to measure your own data with `suggest` and `bench`; and the metrics to watch. See [Sizing disk and memory](https://vajradb.github.io/docs/user/sizing/).
- **`--index-cache MB`** sets how much memory the server keeps for finding recently queried tags' history (256 MB by default).

### Improved

- **Much less memory with many tags.** A million tags written and sealed every 10 minutes for a week held about 1.9 GB, at most 2.3 GB, where 0.5 needed about 6 GB and more as the archive grew. Memory now stays about level as readings are stored, and a server only answering queries holds about 0.2 KB per tag.
- **Opens in under a second.** A week of a million tags opens in about 0.9 s and 82 MB.
- **Browsing and search stay fast at any size.** `/browse`, `/tags?search=`, MCP's `browse` and `find_tags`, and the web page's search answer in milliseconds at ten million tags, where they took seconds, with the same answers. Defining many tags at once takes longer (about 10 s for a million new tags in batches) and the catalog file is about twice the size.
- **Long plots and statistics answer faster.** Over months or a year, `/plot`, `/time-weighted` and `/stats` (and their SQL and MCP counterparts) read about as much as the intervals asked for need, rather than everything stored in the range: a time-weighted average over a year of a one-second tag in about 3 ms, from 30. `/stats` counts, minimum, maximum, range and percentage Good are unchanged; averages and the standard deviation can differ in the last digits, as the time-weighted average already could.
- **A redesigned web page.** The tag's current value large with a quality badge and its age, labels as chips, settings under **Details**; the range as one row of buttons with **Custom**, the range's minimum, average, maximum and share Good; buttons to go back, copy the trend's link and download CSV; a taller trend with Bad stretches hatched; light and dark; **Ctrl K** to search; **Live** while new readings arrive. See [The web page](https://vajradb.github.io/docs/user/web/).
- **`vajradb_snapshot_tags`** now counts the tags written since the server started, and `vajradb_archive_summary_memory_bytes` stays about level as readings are stored.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.6.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.5.0 - 2026-12-13

VajraDB 0.5.0 keeps writes flowing while the server seals, lets you try a tag change before applying it, and makes secure OPC UA connections easier to provision and keep running. Upgrading from 0.4.x needs no steps: install the new programs or images in place of the old ones; data directories, options and the HTTP API are unchanged.

### New

- **Try a tag change first.** `PUT /tags?dry_run=true`, the MCP tool `define_tag` with `dry_run`, and `vajradb-cli settings` and `metadata` with `--dry-run` make every check a real change makes and answer, per tag, whether it is new, changed or unchanged, with each field's old and new value. Nothing is written. See [Running the server](https://vajradb.github.io/docs/user/server/), "Trying a change first".
- **Trust an OPC UA server's certificate from a file.** `vajradb-opcua --server-cert FILE` (DER or PEM), with `Sign` or `SignAndEncrypt`, trusts that certificate once the server presents it, so a provisioned connector connects on its first run. A server presenting a different certificate is refused, naming both thumbprints. See [OPC UA](https://vajradb.github.io/docs/user/opcua/), "Trusting the server".

### Improved

- **Writes and queries no longer wait for a seal.** The server holds them up only briefly as a seal starts and ends, not while it compresses readings and writes files: under a tenth of a second at 100,000 tags, and about half a second at a million tags, where writes used to wait several seconds.
- **A secure OPC UA connector follows a server whose certificate changes.** If the new certificate is already trusted, the connector reconnects with it without a restart; if not, it stops with the same error it gives at start, the certificate in `rejected/` for you to review.
- **A secure OPC UA connector reports while it waits for its server.** Its health tags are written from the start, so `endpoint/connected` reads 0 until the server answers.
- **Faster imports of many new tags.** `vajradb-cli import --codec` through a server defines tags 1,000 per request instead of one at a time.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.5.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.4.2 - 2026-12-13

VajraDB 0.4.2 is a security update for the OPC UA connector. Upgrade `vajradb-opcua` if it connects with `--security-mode Sign` or `SignAndEncrypt`; nothing else changes, and upgrading from 0.4.0 or 0.4.1 needs no steps.

### Security

- **OPC UA encrypted sessions.** The RSA implementation `vajradb-opcua` used for signed and encrypted sessions was open to a timing attack that could, over many sessions, reveal the connector's private key (RUSTSEC-2023-0071, the Marvin attack). 0.4.2 uses a fixed implementation. A connector using security None (the default) was not affected. If a connector ran with Sign or SignAndEncrypt where an attacker could observe its sessions, consider replacing its certificate: delete `own/cert.der` and `private/private.pem` under its `--pki` folder, start 0.4.2 to make new ones, and trust the new certificate on the OPC UA server.

### Improved

- **OPC UA connections.** The OPC UA library update brings its own fixes: the server's certificate is checked before a user's password is encrypted for it, readings lost when a connection drops are sent again once it returns, and reconnecting is more reliable.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.4.2`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.4.1 - 2026-12-12

VajraDB 0.4.1 adds `--version` to every program. Nothing else changes, and upgrading from 0.4.0 needs no steps: install the new programs or images in place of the old ones.

### New

- **`--version`** (or `-V`) on `vajradb-server`, `vajradb-mqtt`, `vajradb-opcua`, `vajradb-modbus` and `vajradb-cli` prints the program's name and version, such as `vajradb-server 0.4.1`; `vajradb-cli version` too.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.4.1`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.4.0 - 2026-12-12

VajraDB 0.4.0 is the first release published as binaries and container images only. It is free to use under the [PolyForm Internal Use License 1.0.0](https://github.com/vajradb/vajradb/blob/main/LICENSE.md) with [additional permissions](https://github.com/vajradb/vajradb/blob/main/PERMISSIONS.md): in your own operations, production included, for personal use, learning or evaluation, or as a contractor for someone who does. Selling it, redistributing it or offering it to others as a service is not allowed. Each archive and image carries these terms, the [notices](https://github.com/vajradb/vajradb/blob/main/NOTICE.md) and the licenses of the open-source components it contains.

### Before you upgrade

- **Data directories from 0.3 or earlier do not open in 0.4.** Export each one with `vajradb-cli export --dir` of the release that wrote it, then `vajradb-cli import --dir` the export into a new directory with 0.4. A 0.4 server started on an older directory refuses it and says this. From 0.4 on, a data directory opens in every later release as it is.
- **The tag catalog is no longer a text file to edit by hand.** Change tags with `PUT /tags`, or with `vajradb-cli settings --dir` and `metadata --dir` on a stopped directory.
- **Let each connector's buffer drain** before upgrading it.
- **OPC UA discovery rules may match more variables:** `type=` now also matches subtypes of the type named. Check what `vajradb-opcua browse --rules` lists before using its output.

### New

- **OPC UA security and login.** `vajradb-opcua` and `vajradb-opcua browse` connect with `--security-mode Sign` or `SignAndEncrypt`, trust the server's certificate explicitly, and log in with a user and password or a user certificate. Without these options they connect as before. See [OPC UA, Security and login](https://vajradb.github.io/docs/user/opcua/).
- **Define many tags in one request.** `PUT /tags` takes an array of up to 10,000 tags, applied together or not at all; `vajradb-cli settings` and `metadata` use it and are much faster on large tag lists.
- **OPC UA discovery rules by data type name**, such as `datatype=Double` or `datatype=Number`, as well as by node id.
- **Web page links** open the tag tree at the tag, and `search=` in a link fills in **Search tags**.

### Improved

- **Connectors keep the good readings of a refused batch.** When the server refuses a batch, for example because one reading is too far ahead of its clock, only the refused readings are dropped and counted, in the new health tag `readings/refused`.
- **Large tag counts.** Sealing a million tags with a reading each takes seconds instead of minutes, and the server's memory no longer grows with each seal at that scale.

### Other changes

- The Python client is released on its own from [vajradb/vajradb-python](https://github.com/vajradb/vajradb-python); `pip install vajradb` works as before.
- VajraDB 0.1.0 to 0.3.0 stay under the Apache License 2.0 for anyone who has a copy.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Archives for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` need glibc 2.35 or newer; container images: `ghcr.io/vajradb/vajradb:0.4.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## Earlier releases

VajraDB 0.1.0 to 0.3.0 were released under the Apache License 2.0 and are not downloadable here. A data directory they wrote opens in 0.4 only through `vajradb-cli export` and `import`.

## 0.3.0 - 2026-12-10

- **Python client** (`pip install vajradb`), with wide tables, deleting tags and purging.
- **Subscribing to new readings**: `GET /subscribe` sends each reading as it is written, as server-sent events, and a client that reconnects with a cursor gets what it missed.
- **Statistics per interval**: `GET /stats`, SQL's `stats` and MCP's `stats` give averages, minimum and maximum with their times, count, range, standard deviation and percentage Good.
- **Wide tables**: `GET /wide`, SQL's `wide` and MCP's `wide` give several tags on one time grid; `vajradb-cli export --wide` writes them to CSV or Parquet.
- **OPC UA discovery rules**: `vajradb-opcua browse --rules` chooses and names the variables that become tags; `--known` lists only new ones.
- **Suggested error bounds**: `vajradb-cli settings` loads the settings `vajradb-cli suggest` proposes; MCP's `suggest_bound` gives the same to an agent.
- **The web page** follows new readings live, keeps its trend in its link, gives each tag its own axis and takes sub-second times.
- **Long queries no longer hold up writes.**
- **Breaking: readings too far ahead of the clock are refused**, more than `--max-ahead` seconds (default 600); a writer storing forecasts needs `--max-ahead 0`.

## 0.2.0 - 2026-12-10

- **A web page** for browsing tags and their trends, built into the server.
- **Prometheus metrics** at `GET /metrics`.
- **Connector health as tags** under `_vajradb/connector/NAME/`, with `--name` and `--health-ms`.
- **Tags that stopped updating**: `stale_after` per tag, and `GET /tags?stale=true`.
- **Purging deleted tags through a running server**: `POST /purge` and MCP's `purge`.
- **HTTP queries** take several tags at once, RFC 3339 times, `bad=null`, and `/plot` by interval width.
- **Modbus**: bits of a register, 64-bit types, byte-swapped registers, and RTU over TCP.
- **A guide to Grafana.**
- Maintenance no longer holds up writes and queries, and memory stays flat as seals pile up.
- **Breaking: a server listening on a loopback address answers only requests addressed to a loopback host** (`localhost`, `127.x.x.x`, `[::1]`).

## 0.1.2 - 2026-12-09

- **The Modbus connector**, `vajradb-modbus`, for Modbus TCP and RTU devices, also as a container image.
- **Tag metadata** (description, unit, labels), browsing by path and searching tags, over HTTP and MCP; `vajradb-opcua browse --metadata` and `vajradb-cli metadata` load it.
- **Deleting tags** (`DELETE /tags`, MCP, `vajradb-cli delete`) and **purging** their history (`vajradb-cli purge`).
- **Tokens limited to tags**, `GET /server`, `--threads`, and container images of the MQTT and OPC UA connectors.
- **Fixed**: readings could be lost, or returned twice, after a crash during maintenance; other tools' files in the data directory are left alone.

## 0.1.1 - 2026-12-08

- **MCP for AI agents** at `/mcp`, read-only by role, with writing tools for `write` and `admin` tokens, and `vajradb-cli mcp` for stdio clients.
- **Late readings folded into the archive** automatically, and on demand with `vajradb-cli compact`.
- **OPC UA**: `vajradb-opcua browse` lists a server's variables as a node list; the node list reloads on SIGHUP.
- **`vajradb-cli import`** reads Parquet from other tools and large files in batches.
- Faster plot, time-weighted and single-tag queries.

## 0.1.0 - 2026-12-08

The first release: the historian server with error-bounded compression per tag, an HTTP API and SQL over Arrow Flight SQL, tokens and TLS; the MQTT (Unified Namespace and Sparkplug B) and OPC UA connectors with store-and-forward buffers; and `vajradb-cli` to import, export, inspect and benchmark.
