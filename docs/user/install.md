# Install

VajraDB is five programs: the historian server `vajradb-server`, the connectors `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`, and the command-line tool `vajradb-cli`. Each [release](https://github.com/vajradb/vajradb/releases) has them built for Linux on x86_64 and aarch64, and the server and connectors as container images.

Windows is planned, with the server and connectors as Windows services.

VajraDB is free to use under the [PolyForm Strict License 1.0.0](https://github.com/vajradb/vajradb/blob/main/LICENSE.md) with [additional permissions](https://github.com/vajradb/vajradb/blob/main/PERMISSIONS.md): in your own operations, production included, for personal use, learning or evaluation, or as a contractor for someone who does. Selling it, redistributing it, changing it or offering it to others as a service is not allowed. Each release carries these terms, its [notices](https://github.com/vajradb/vajradb/blob/main/NOTICE.md) and the licenses of the open-source components it contains.

## From a release

Each release has, per target, a `vajradb-VERSION-TARGET.tar.gz` holding the five programs, and its SHA-256 checksum in a `.sha256` file. The targets are `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (64-bit ARM, such as a Raspberry Pi 4 or 5 or most edge gateways). They need glibc 2.35 or newer: Ubuntu 22.04, Debian 12, Fedora 36 or newer. On an older system (RHEL 9 and its rebuilds have 2.34), use the [container images](#container-images).

```sh
VERSION=0.10.3
TARGET=$(uname -m)-unknown-linux-gnu
curl -LO https://github.com/vajradb/vajradb/releases/download/v$VERSION/vajradb-$VERSION-$TARGET.tar.gz
curl -LO https://github.com/vajradb/vajradb/releases/download/v$VERSION/vajradb-$VERSION-$TARGET.tar.gz.sha256
sha256sum -c vajradb-$VERSION-$TARGET.tar.gz.sha256
tar xzf vajradb-$VERSION-$TARGET.tar.gz
sudo install -m 755 vajradb-$VERSION-$TARGET/vajradb-* /usr/local/bin/
vajradb-server --version
```

`sha256sum -c` must print `OK`; if it does not, the download is damaged or not the one released, so do not install it. Install only the programs a machine needs: an edge gateway may run only a connector, the historian machine only the server and the tool.

To upgrade, stop the services, install the new programs the same way and start them again. Let a connector's buffer drain before upgrading the connector: the buffer is not promised to carry across versions.

**What a version number promises.** Releases follow [Semantic Versioning](https://semver.org) for the programs' options, the HTTP API, the SQL tables and table functions, and the data directory. While the version is 0.x, a release that breaks any of these raises the minor version (0.3 to 0.4) and says so in its notes; a patch release (0.3.0 to 0.3.1) can always be installed over the last one. A data directory written by 0.6 or later opens in every later release, with no migration step (0.6 does not open one written by 0.5 or earlier: export it and import it, see [Data on disk](data-on-disk.md)); going back to an older release after an upgrade is not promised. The MCP tools' names and answers, log messages and the output of `vajradb-cli inspect`, `bench` and `suggest` are not promised yet.

## As systemd services

Run each program as its own system user, with its directory under `/var/lib` made by systemd (`StateDirectory=`). Make the user once:

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin vajradb
```

Then put the server's unit in `/etc/systemd/system/vajradb.service`:

```ini
[Unit]
Description=VajraDB historian
After=network.target

[Service]
User=vajradb
StateDirectory=vajradb
ExecStart=/usr/local/bin/vajradb-server --dir /var/lib/vajradb
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure
# SIGTERM makes it seal before it exits; give a large seal time to finish.
TimeoutStopSec=120

[Install]
WantedBy=multi-user.target
```

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now vajradb
journalctl -u vajradb    # "listening on 127.0.0.1:8650"
```

The connectors go in units of their own, on the machine with the server or next to the broker or PLC, each with its own buffer directory. The MQTT connector, `/etc/systemd/system/vajradb-mqtt.service`:

```ini
[Unit]
Description=VajraDB MQTT connector
After=network-online.target
Wants=network-online.target

[Service]
User=vajradb
StateDirectory=vajradb-mqtt
ExecStart=/usr/local/bin/vajradb-mqtt --broker 127.0.0.1:1883 --server http://127.0.0.1:8650 \
  --topic plant/# --topic spBv1.0/# --buffer /var/lib/vajradb-mqtt
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

The OPC UA connector, `/etc/systemd/system/vajradb-opcua.service`, with its [node list](opcua.md#nodes) in `/etc/vajradb/nodes.tsv`:

```ini
[Unit]
Description=VajraDB OPC UA connector
After=network-online.target
Wants=network-online.target

[Service]
User=vajradb
StateDirectory=vajradb-opcua
ExecStart=/usr/local/bin/vajradb-opcua --endpoint opc.tcp://plc1:4840/ \
  --nodes /etc/vajradb/nodes.tsv --server http://127.0.0.1:8650 --buffer /var/lib/vajradb-opcua
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

The Modbus connector, `/etc/systemd/system/vajradb-modbus.service`, with its [register map](modbus.md#the-register-map) in `/etc/vajradb/map.tsv`; for a serial line, add the `vajradb` user to the group that may open it (`dialout` on most distributions):

```ini
[Unit]
Description=VajraDB Modbus connector
After=network-online.target
Wants=network-online.target

[Service]
User=vajradb
StateDirectory=vajradb-modbus
ExecStart=/usr/local/bin/vajradb-modbus --map /etc/vajradb/map.tsv \
  --server http://127.0.0.1:8650 --buffer /var/lib/vajradb-modbus
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Enable them as the server: `sudo systemctl enable --now vajradb-mqtt`. A connector need not start after the server: until the server answers, it keeps readings in its buffer.

These run without authentication, on `127.0.0.1` only. Before the server listens on any other address, give it tokens and a certificate ([Authentication and TLS](server.md#authentication-and-tls)): add `--tokens`, `--tls-cert` and `--tls-key` to its `ExecStart`, and `--server https://...`, `--server-ca` and `--token-file` to each connector's. Keep the token and key files readable by the `vajradb` user only (`chown vajradb: FILE; chmod 600 FILE`), never in the unit file.

## Container images

Each release publishes the server and the connectors as images, for x86_64 and aarch64, tagged with the version and `latest`: `ghcr.io/vajradb/vajradb`, `ghcr.io/vajradb/vajradb-mqtt`, `ghcr.io/vajradb/vajradb-opcua` and `ghcr.io/vajradb/vajradb-modbus`. Each runs as a non-root user (uid 65532) with its state in a volume: the server's data directory at `/data`, a connector's buffer at `/buffer`.

```sh
docker run -d --name vajradb -p 127.0.0.1:8650:8650 -v vajradb-data:/data ghcr.io/vajradb/vajradb:0.10.3
```

See [In a container](server.md#in-a-container) for tokens and TLS in a container.

A connector in a container is not on the server's machine as far as it can tell: give it `--server` (and `--broker` or `--endpoint`) explicitly, since the defaults, `127.0.0.1`, are the container itself. Here the server and the MQTT connector share a Docker network, so the connector reaches the server by its container name:

```sh
docker network create vajradb
docker run -d --name vajradb --network vajradb -p 127.0.0.1:8650:8650 -v vajradb-data:/data \
  ghcr.io/vajradb/vajradb:0.10.3
docker run -d --name vajradb-mqtt --network vajradb -v vajradb-mqtt-buffer:/buffer \
  ghcr.io/vajradb/vajradb-mqtt:0.10.3 --broker broker.plant:1883 --server http://vajradb:8650 \
  --topic 'plant/#' --topic 'spBv1.0/#'
```

The OPC UA connector reads its [node list](opcua.md#nodes) from `/config/nodes.tsv`: mount the directory holding it at `/config` (a directory rather than the file, so that an edited file is seen: editors replace a file rather than write it in place). After editing it, send SIGHUP to reload it, as `systemctl reload` does for the service:

```sh
docker run -d --name vajradb-opcua --network vajradb -v vajradb-opcua-buffer:/buffer \
  -v /etc/vajradb/opcua:/config:ro ghcr.io/vajradb/vajradb-opcua:0.10.3 \
  --endpoint opc.tcp://plc1:4840/ --server http://vajradb:8650
docker kill -s HUP vajradb-opcua    # after editing /etc/vajradb/opcua/nodes.tsv
```

The Modbus connector likewise reads its [register map](modbus.md#the-register-map) from `/config/map.tsv`. For a serial line, pass the device in and give the image's user its group, by number (the image has no `dialout` group of its own); its image comes with releases from 0.1.2:

```sh
docker run -d --name vajradb-modbus --network vajradb -v vajradb-modbus-buffer:/buffer \
  -v /etc/vajradb/modbus:/config:ro --device /dev/ttyUSB0 \
  --group-add "$(getent group dialout | cut -d: -f3)" \
  ghcr.io/vajradb/vajradb-modbus:0.10.3 --server http://vajradb:8650
```

Its OPC UA client keeps its certificates in `pki/` in the buffer volume. Options after the image name are added to the image's (`--buffer /buffer`, for OPC UA `--nodes /config/nodes.tsv` and for Modbus `--map /config/map.tsv`); a later one wins. For a server with tokens and TLS, mount the token and CA files read-only as for the server and add `--token-file` and `--server-ca`; the files must be readable by uid 65532. `docker stop` sends SIGTERM, on which a connector syncs its buffer and exits; what the server has not taken yet stays in the volume for the next start.
