# Glossary

The terms this guide uses, each with where it is explained. Some words mean other things in other historians and time-series databases; here they mean only what is written below.

**Codec.** How a tag is stored: to its error bound (swinging door, optimal line segments or deadband) or exactly (lossless). See [Codecs](tags.md#codecs).

**Connector.** A program that reads one kind of source (an MQTT broker, an OPC UA server, Modbus devices) and writes its readings to the server, keeping them on disk while the server cannot take them. See [MQTT](mqtt.md), [OPC UA](opcua.md) and [Modbus](modbus.md).

**Current value.** A tag's latest reading, as `GET /snapshot` answers it. See [Queries](server.md#queries).

**Error bound (`dev`).** The most a stored tag's answers may differ from any of its readings, in the tag's own units. Every answer is within it. See [The error bound](tags.md#the-error-bound).

**Event.** Something that happened, over a time or at an instant, kept beside the readings: an alarm, a batch, a trip, a remark. It has a type, a start, an end, properties and links to the tags it concerns. A reading is a tag's value; an event is not. See [Events](events.md).

**Health tags.** A connector's own state (connected or not, counts, its buffer), written as readings under `_vajradb/connector/<name>/`, so it can be trended and alerted on like any tag. See [Health tags](mqtt.md#health-tags).

**Interpolated values.** Values at times you choose, worked out from the stored points, within the tag's bound. See [Queries](server.md#queries).

**Late reading.** A reading that is not after its tag's current value, such as a backfill or a connector catching up out of order. It is stored exactly until the server folds it in. See [Late readings](sizing.md#late-readings).

**License.** The file a server runs under, saying how many tags it may hold and which features it has. Every server has one: the free edition's allows 10,000 tags. See [License](license.md).

**Link.** An event naming a tag it concerns, or a path prefix that stands for every tag under it. See [What an event holds](events.md#what-an-event-holds).

**Note (annotation).** An event of type `note`: a text a person or an AI agent leaves on some tags, at a moment or over a range, shown on their trends. See [Notes](events.md#notes).

**Open event.** An event still going on: it has a start and no end yet, such as an alarm not cleared. See [Events](events.md).

**Point.** What a tag stores of its readings, within its bound: a stored value with its time and quality. A tag stored to a bound keeps far fewer points than the readings it received; a lossless tag keeps one for every reading. A point is never a tag. See [The error bound](tags.md#the-error-bound).

**Property.** A named number, text or true/false an event holds, such as a batch's `product` or an alarm's `severity`. See [What an event holds](events.md#what-an-event-holds).

**Purge.** Removing deleted tags' history and deleted events from disk for good. Deleting only hides them. See [Purging deleted tags](server.md#purging-deleted-tags).

**Quality (`q`).** A reading's status code, Good, Uncertain or Bad, the same codes OPC UA uses. See [Quality codes](quality.md).

**Reading.** A value as it arrives from the plant, with its time and quality. Readings are written with `POST /readings`. See [Writing readings](server.md#writing-readings).

**Recorded values.** A tag's stored points as they are, over a range. See [Queries](server.md#queries).

**Retention.** How long the server keeps a tag's history: readings older than the period are treated as never recorded and removed from disk. Events have a period of their own. See [Keeping history for a set time](server.md#keeping-history-for-a-set-time) and [Keeping events for a set time](events.md#keeping-events-for-a-set-time).

**Role.** What a token may do: `read`, `write` (optionally only for tags under a prefix, with more prefixes for notes alone) or `admin`. See [Authentication and TLS](server.md#authentication-and-tls).

**Schedule.** When a connector collects a line of its file: on a named interval and offset, rather than the connector's default. See [Schedules](opcua.md#schedules) and [Schedules and turning a tag off](modbus.md#schedules-and-turning-a-tag-off).

**Seal.** The server storing the readings it has taken in: it compresses each tag's new readings to its bound and writes them to the archive, every `--seal-every`. Until then, readings are kept in the write-ahead log, so none is lost in a crash. See [Sealing](data-on-disk.md#sealing).

**Stale tag.** A tag whose current value is older than its `stale_after`. See [Tags that stop updating](tags.md#tags-that-stop-updating).

**State tag, state set.** A tag whose values are named states (`Running`, `Stopped`), stored as codes, with its names defined once in a state set. See [States and text](tags.md#states-and-text).

**Step.** What a tag's stored values are rounded to, so that they store compactly: by default the largest power of ten no bigger than `dev / 4`. See [The error bound](tags.md#the-error-bound).

**String tag.** A tag whose values are free text, such as comments or batch ids. See [States and text](tags.md#states-and-text).

**Tag.** One measured or computed quantity, such as a temperature, a flow or a valve position, and the series of its readings, with its settings. Other systems may call it a point, a channel or a signal. See [Tags](tags.md#tags).

**Time unit.** The unit of every timestamp on a server: milliseconds, unless the data directory was created in seconds, microseconds or nanoseconds. See [Time unit](server.md#time-unit).

**Token.** A secret a client sends to identify itself; each has a role. See [Make tokens](server.md#1-make-tokens).

**Version (of an event).** The event as one write left it. Each change makes a new one, with who wrote it and when; answers give the latest. See [Changing an event](events.md#changing-an-event).
