# Backup and restore

A historian is rarely stopped, so VajraDB backs up a running server: writes, queries and the server's own tidying of its files go on while a backup is taken. A backup can also be taken of a stopped data directory.

## What a backup holds

A backup is a folder, named by the time it was taken in UTC (`20261220T101500Z`), inside a target folder you choose:

```text
backups/
  20261220T101500Z/
    manifest        every file below, with a hash of its bytes and its size
    catalog.redb    the tags, their settings and metadata
    archive/        the sealed readings
    events.redb     recent events, and events/ older ones, if there are any
    license         the license file the server runs under
    with/           the extra files given with --with
```

It holds every tag's history, settings and metadata, deleted tags awaiting a [purge](server.md#purging-deleted-tags) included, as of the moment it was taken: the server seals first, so every reading acknowledged before the backup started is in it. A backup folder with its name is complete; one stopped part way (by a crash, or a full disk) is left as `<name>.tmp` and removed by the next backup into the same target.

**What is at risk** is what was written after the last backup. A connector resends only the readings the server has not acknowledged, so readings acknowledged after the last backup are not resent after a restore: back up often. A backup copies only what earlier backups in its target do not hold ([below](#backing-up-often-and-keeping-a-few)), so a frequent one is cheap.

### The license

A backup holds the [license](license.md) file the server runs under, whether it is the data directory's or one given with `--license`, so a server restored from it runs under the same license with nothing to install. A backup of a stopped directory (`--dir`) holds the directory's own `license` file; if the server is started with `--license FILE`, add that file with `--with`. A license file that cannot be used is not backed up.

### Beyond the data directory

The data directory is not all a site needs to come back. Back up with it:

- the server's tokens file (`--tokens`) and its TLS certificate and key (`--tls-cert`, `--tls-key`);
- each connector's configuration: the OPC UA node list and discovery rules, the Modbus register map, the MQTT connector's options and certificates;
- the systemd units or container definitions that start them.

Give them to the backup with `--with` (files or folders, each under `with/` by its name), or back them up with the machine's own configuration.

## Backing up with the tool

```sh
vajradb-cli backup --server https://historian:8650 --with /etc/vajradb/tokens /srv/backups
# backed up to /srv/backups/20261220T101500Z: 186 files, 4183920412 bytes (0 files from earlier backups, 0 bytes copied, the rest hard-linked)
vajradb-cli backup --dir /var/lib/vajradb /srv/backups      # a stopped data directory
```

Through a server, the backup is written by the server, so the target folder and the `--with` paths are on the server's machine (a relative path is taken from the folder the command runs in), and the token needs the `admin` role; the same is `POST /backup` ([Running the server](server.md#backing-up)). With `--dir`, the directory must be stopped, as for every `--dir` command.

Where the target is on the same filesystem as the data directory, the backup's files are hard links to the data's, so a backup there takes almost no space or time; anywhere else they are copied. The data directory's files are never changed once written, so a hard-linked backup keeps its contents whatever the server does next, but it shares the disk: it protects against a mistake, not against losing the disk or the machine. **Keep backups off the machine**: back up to another disk or a network share, or copy the backup folders elsewhere afterwards (`rsync -a --hard-links` keeps the links between them), and keep them encrypted where they are stored, since a backup holds every reading, your license file and, with `--with`, the server's keys.

A backup takes about as long as reading the files it copies; writes, queries and the server's tidying go on throughout, and one backup runs at a time (a second answers `409`). `GET /server` and `/metrics` report the last backup since the server started ([Monitoring](server.md#monitoring)).

Do not open a backup folder in place with the server or `--dir`: that changes its files. Restore it into a new data directory instead, or serve it in place with [`--read-only`](#looking-at-a-backup-without-restoring-it), which changes nothing.

## Backing up often, and keeping a few

Back up into the same target folder each time. A backup there takes from the earlier backups every file they already hold, linking it rather than copying it again, and copies only what is new since; yet each backup is complete on its own: restoring or verifying one needs no other, and removing one never takes anything from the others. Most of a historian's files do not change once written, so after the first, a backup copies about what was written since the last one. The tags (`catalog.redb`) are copied again only when one was defined, changed, renamed or deleted, or the retention set, since the newest backup in the target: with no tag changed, a backup copies only the new readings. The command prints how many files it took from earlier backups:

```text
backed up to /srv/backups/20261220T111500Z: 190 files, 4191226104 bytes (183 files from earlier backups, 7311752 bytes copied, the rest hard-linked)
```

Remove old backups with `prune`, keeping the newest few, those younger than an age, or both (a backup either keeps stays):

```sh
vajradb-cli backup prune --keep 7 /srv/backups          # the 7 newest
vajradb-cli backup prune --keep-for 30d /srv/backups    # those taken in the last 30 days
```

The newest backup is always kept. Ages are given as `30d`, `12h`, `90m` or `3600s`, measured by the clock of the machine running the command against each backup's time. `prune` works on the target folder where the command runs, so run it on the machine that holds the backups. Only backup folders are removed; other files in the target are left alone.

### On a schedule

A systemd timer on the server's machine, backing up hourly and keeping two days of backups and the last 30 whatever their age:

```ini
# /etc/systemd/system/vajradb-backup.service
[Unit]
Description=Back up VajraDB

[Service]
Type=oneshot
ExecStart=/usr/local/bin/vajradb-cli backup --server https://historian:8650 --token-file /etc/vajradb/backup.token --with /etc/vajradb /srv/backups
ExecStartPost=/usr/local/bin/vajradb-cli backup prune --keep 30 --keep-for 2d /srv/backups
```

```ini
# /etc/systemd/system/vajradb-backup.timer
[Unit]
Description=Back up VajraDB hourly

[Timer]
OnCalendar=hourly
RandomizedDelaySec=5m
Persistent=true

[Install]
WantedBy=timers.target
```

```sh
systemctl enable --now vajradb-backup.timer
```

Or with cron, the same each hour:

```text
15 * * * *  vajradb-cli backup --server https://historian:8650 --token-file /etc/vajradb/backup.token --with /etc/vajradb /srv/backups && vajradb-cli backup prune --keep 30 --keep-for 2d /srv/backups
```

A failed backup exits non-zero (systemd marks the unit failed; cron mails its output), and the server's `/metrics` gives the last backup's time and outcome to alert on ([Monitoring](server.md#monitoring)). Copy each new backup off the machine after it, and verify the copies there from time to time.

A backup stopped part way (a crash, a full disk, a killed command) leaves a `<name>.tmp` folder and never a folder that looks complete; the next backup into the target removes it, and a prune stopped part way leaves the same.

## Backing up with a snapshot

Sites that back up with filesystem or volume snapshots (LVM, ZFS, a VM snapshot) or an enterprise backup product with pre- and post-snapshot scripts can hold the data directory still while the snapshot is taken:

```sh
vajradb-cli backup hold --server https://historian:8650 --timeout 300
# held until 1766225700000 at most
#   ... take the snapshot ...
vajradb-cli backup release --server https://historian:8650
# released
```

`hold` seals, then keeps the files in the data directory from changing: the server's tidying, purges, deletions and seals wait, and writes go only to the write-ahead log, which a copy taken while it grows reads back up to the last whole write. It answers once the directory is held, after any tidying already running has finished. Writes and queries go on throughout. `release` lets the server carry on; the hold also ends on its own after `--timeout` seconds (600 by default), so a script that dies before releasing cannot stop the server's maintenance for good. Keep the hold short: readings pile up in the log while it lasts, and a very long one makes writes wait for the seal held back. A hold ended by its timeout makes `release` print `no hold was on`; check that the snapshot finished within the timeout. Through the API they are `POST /backup/hold` (with `{"timeout": 300}`, optional) and `POST /backup/release`, both role `admin` ([Running the server](server.md#holding-the-directory-for-a-snapshot)); `GET /server` gives `held_until` while a hold is on.

Don't define, rename or delete tags during the hold: the catalog file changes with them.

A snapshot holds the whole directory, `lock` and the write-ahead log included. To restore from one, copy its data directory to where the server will run and start the server on it: it replays the readings the log holds.

With LVM (the data directory on its own logical volume, here `vg0/vajradb`, mounted at `/var/lib/vajradb`):

```sh
vajradb-cli backup hold --timeout 120
lvcreate --snapshot --size 10G --name vajradb-snap vg0/vajradb
vajradb-cli backup release
mount -o ro /dev/vg0/vajradb-snap /mnt/vajradb-snap      # add nouuid for XFS
rsync -a /mnt/vajradb-snap/ backup-host:/srv/vajradb/$(date -u +%Y%m%dT%H%M%S)Z/
umount /mnt/vajradb-snap && lvremove -y vg0/vajradb-snap
```

With ZFS (the data directory a dataset, here `tank/vajradb`):

```sh
vajradb-cli backup hold --timeout 120
zfs snapshot tank/vajradb@$(date -u +%Y%m%dT%H%M%S)Z
vajradb-cli backup release
zfs send -i tank/vajradb@previous tank/vajradb@20261220T101500Z | ssh backup-host zfs receive pool/vajradb
```

For a backup product, run `backup hold` as its pre-snapshot script and `backup release` as its post-snapshot script, with a timeout longer than the snapshot takes.

## Verifying a backup

```sh
vajradb-cli verify /srv/backups/20261220T101500Z
# /srv/backups/20261220T101500Z: 186 files, 4183920412 bytes, each as backed up (VajraDB 0.8.0, at 1766225700000 ms)
```

reads every file of the backup and checks it against the hash and size its manifest gives, without changing anything. It fails, naming the files, if one is missing or not as it was backed up (a disk error, a copy cut short), and refuses a backup taken by a release this one does not open (below). Verify a backup after copying it elsewhere, and from time to time where it is kept.

## Restoring

```sh
vajradb-cli restore --with /srv/restored-config /srv/backups/20261220T101500Z /var/lib/vajradb-new
```

writes the backup into a new or empty data directory (it may hold a [license](#the-license)), on this machine or another, checking every file against its manifest as `verify` does, then checks that the directory opens. Start the server on it and it answers as the server did when the backup was taken. A file not as backed up stops the restore, naming it, and nothing is left in the directory. The extra files backed up with `--with` go into the folder `--with` names, never back over the paths they came from; without `--with` they are not restored, and the restore says so. Compare them with what is in place and copy back what you need.

Where the backup is on the same filesystem as the new directory, the restored archive files are hard links to the backup's, so a restore takes little time or space. The server never changes such a file in place, so serving the restored directory leaves the backup as it was.

A backup restores in the release that took it and every later one that opens its data directories (0.6 or later). A backup taken by a release this one does not open (0.5 or earlier, or a newer release than this one) is refused, naming the release: restore it with that release, then carry the data across with `vajradb-cli export --dir` and `import --dir` ([The command-line tool](cli.md#export)).

The backup's [license](#the-license) is restored with it. The new directory may already hold a `license` file, and nothing else; which of the two it has after the restore:

| The backup's license | A license already in the directory | Result |
|---|---|---|
| The free edition's | Any, whatever its state | The one there stays; the restore says so |
| Another, valid now (it covers this release, and has not been expired for more than 30 days) | Any | The backup's replaces it; the one replaced is kept beside it as `license.before-restore`, and the restore says so |
| Another, not valid now | Any | The one there stays; the restore says so |
| Any | None | The backup's is written |

If the two files are identical, nothing changes. If the license you put there is the one you want, such as a newer one, install it again after the restore. A backup taken before backups held the license restores without one, and the server starts with the free edition's.

### Looking at a backup without restoring it

Serve it where it lies with [`vajradb-server --read-only`](server.md#read-only): it answers every query as the server did when the backup was taken and changes none of its files, so the backup still verifies after.

```sh
vajradb-server --dir /srv/backups/20261220T101500Z --read-only --listen 127.0.0.1:8660
```

### Putting it in place

To put a restored directory in place of a broken one: stop the server, restore into a new directory, point the server's `--dir` at it (or move it into the old path), start it, then let the connectors catch up: they send what they buffered and the server never acknowledged.

## A restore drill

A backup is only known to work once it has been restored. A few times a year, and after changing how backups are taken:

1. Pick the newest backup where it is kept (off the machine), and `vajradb-cli verify` it there.
2. Restore it on another machine, or into a new folder: `vajradb-cli restore --with /tmp/drill-config BACKUP /tmp/drill`.
3. Start a server on it, read-only and on another port: `vajradb-server --dir /tmp/drill --read-only --listen 127.0.0.1:8660`.
4. Compare it with the live server: `GET /tags` lists the same tags; a few tags' `/recorded` up to the backup's time (the time `verify` prints) give the same readings; the web page shows the same trends.
5. Check the extra files (`/tmp/drill-config`) hold the tokens, certificates and connector configuration a rebuilt machine would need.
6. Note how long the restore took: that, plus starting the server, is how long the historian would be down. Then remove the drill's folders.
