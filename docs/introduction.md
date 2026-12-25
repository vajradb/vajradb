# VajraDB

**AI-ready industrial data infrastructure on an open-format historian foundation.**\
Free to run.

At its core, VajraDB is a time-series historian for industrial data: readings from sensors, PLCs and plant systems, stored one series per tag, small on disk, with a guaranteed error.

Each tag says how far a stored value may stray from what the sensor reported. VajraDB keeps only the points it needs to stay within that bound, stores them in open columnar files (Parquet or [Vortex](https://github.com/vortex-data/vortex)) that other tools can read, and keeps each reading's quality code alongside it. Tags that need every reading are stored losslessly, bit for bit.

## Status

VajraDB 0.7 is the current release: the historian server, MQTT, OPC UA and Modbus connectors and a command-line tool.

| Part | State |
|---|---|
| Error-bounded and lossless storage per tag | Built |
| Crash recovery, late and out-of-order readings, quality codes | Built |
| Tags with settings and metadata | Built |
| Historian server with an HTTP query API | Built |
| MQTT connector (Unified Namespace topics, Sparkplug B) | Built |
| OPC UA connector (subscriptions, encrypted sessions, user login) | Built |
| Modbus connector (TCP and RTU, polling) | Built |
| Store-and-forward buffering in the connectors | Built |
| SQL over Arrow Flight SQL, command-line tool | Built |
| MCP endpoint for AI agents (queries; writes by role) | Built |
| Web page for browsing tags and their trends | Built |
| Monitoring: Prometheus metrics, connector health as tags, stale tags | Built |

VajraDB has not yet run in production: try it alongside your existing historian before relying on it, and expect changes between 0.x releases, each listed in its [release notes](https://github.com/vajradb/vajradb/releases). This guide describes what works now and marks what is planned.

## Where to go next

- [Install](user/install.md): from a release, as systemd services, as a container, or from source.
- [Getting started](user/getting-started.md): a first tag, its first readings and a first query, then compression measured on your own data.
- [Running the server](user/server.md): start the historian, write readings and query them over HTTP.
- [Grafana](user/grafana.md): trends and tables of the historian's data in Grafana, over SQL or the HTTP API.
- [AI agents (MCP)](user/mcp.md): let Claude Code or another MCP client query the historian, and [choose its model](user/models.md): one on site, or a provider's.
- [MQTT connector](user/mqtt.md): store readings published to an MQTT broker, as plain Unified Namespace topics or Sparkplug B.
- [OPC UA connector](user/opcua.md): store the values of nodes on an OPC UA server, with their status codes.
- [Modbus connector](user/modbus.md): poll the registers of Modbus TCP and RTU devices.
- [Tags and compression](user/tags.md): what the error bound guarantees and how to choose it.
- [Events](user/events.md): alarms, batches, trips and remarks, kept beside the readings they concern.
- [Quality codes](user/quality.md): how good, uncertain and bad readings are stored.
- [Data on disk](user/data-on-disk.md): the files VajraDB writes and how to read them with other tools.
- [Sizing disk and memory](user/sizing.md): how much disk and memory a server needs, and how to measure it on your data.
