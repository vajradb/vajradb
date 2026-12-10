"""A client for VajraDB, the time-series historian.

Queries over the server's HTTP API and SQL over Arrow Flight SQL, answered as
``pyarrow.Table`` (``.to_pandas()``, ``polars.from_arrow``); writing readings and defining
tags over HTTP. See https://vajradb.github.io/vajradb/user/python.html.
"""

import datetime
import importlib.metadata
import json
import ssl
import urllib.error
import urllib.parse
import urllib.request
import warnings

import pyarrow as pa

__all__ = ["Client", "Error"]
__version__ = importlib.metadata.version("vajradb")

# Readings per POST /points: well under the server's 2 MiB request limit.
WRITE_BATCH = 10_000
# Values one query may return (the server's bound), shared by the tags of a page.
MAX_VALUES = 1_000_000
NANOS = {"s": 10**9, "ms": 10**6, "us": 10**3, "ns": 1}
EPOCH = datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)


class Error(Exception):
    """A request the server refused: ``status`` is its HTTP status, the message its own."""

    def __init__(self, status, message):
        super().__init__(f"{status}: {message}")
        self.status = status
        self.message = message


class Client:
    """A VajraDB server at ``url`` (``http://127.0.0.1:8650``, or ``https://...``).

    ``token`` is an API token (the text, not a file), sent as a bearer token on every
    request; ``ca`` the path of a PEM file of the certificates to trust for HTTPS and Flight
    SQL over TLS (the system's if not given). ``flight`` is Flight SQL's address,
    ``HOST:PORT``; if not given, :meth:`sql` asks the server for its port and uses the URL's
    host.
    """

    def __init__(self, url, token=None, ca=None, flight=None):
        self.url = url.rstrip("/")
        self.token = token
        self.ca = ca
        self.flight = flight
        self._ssl = ssl.create_default_context(cafile=ca) if ca else None
        self._unit = None
        self._flight_client = None

    # ---- HTTP ----

    def _request(self, method, path, params=(), body=None):
        url = self.url + path
        if params:
            url += "?" + urllib.parse.urlencode(params)
        headers = {}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, context=self._ssl) as r:
                text = r.read()
                return (json.loads(text) if text else None), r.headers
        except urllib.error.HTTPError as e:
            raise Error(e.code, e.read().decode(errors="replace").strip()) from None

    def _get(self, path, params=()):
        return self._request("GET", path, params)[0]

    @property
    def unit(self):
        """The data directory's time unit: ``s``, ``ms``, ``us`` or ``ns``."""
        if self._unit is None:
            _, headers = self._request("GET", "/tags", [("limit", 1)])
            # A server from before units were recorded is in milliseconds.
            self._unit = headers.get("vajradb-time-unit", "ms")
        return self._unit

    def _timestamps(self, ts):
        ts = pa.array(ts, pa.int64())
        return ts.cast(pa.timestamp(self.unit, tz="UTC"))

    def _tags_table(self, tags, last=False):
        fields = [
            ("tag", pa.string()),
            ("codec", pa.string()),
            ("dev", pa.float64()),
            ("step", pa.float64()),
            ("max_gap", pa.int64()),
            ("description", pa.string()),
            ("unit", pa.string()),
            ("labels", pa.map_(pa.string(), pa.string())),
            ("stale_after", pa.int64()),
        ]
        rows = []
        for t in tags:
            t = dict(t)
            if "labels" in t:
                t["labels"] = list(t["labels"].items())
            rows.append(t)
        table = pa.Table.from_pylist(rows, pa.schema(fields))
        if last:
            table = table.append_column("last", self._timestamps([t.get("last") for t in tags]))
        return table

    def _points(self, answers):
        """A table of each tag's points: ``tag``, ``t``, ``v``, ``q``."""
        tags, ts, vs, qs = [], [], [], []
        for tag, points in answers.items():
            for p in points:
                tags.append(tag)
                ts.append(p["t"])
                vs.append(p["v"])
                qs.append(p["q"])
        return pa.table(
            {
                "tag": pa.array(tags, pa.string()),
                "t": self._timestamps(ts),
                "v": pa.array(vs, pa.float64()),
                "q": pa.array(qs, pa.int64()),
            }
        )

    def _range(self, path, tags, start, end, *extra):
        """``path``'s answer for ``tags`` by tag, one tag's answer wrapped like several."""
        tags = _list(tags)
        params = [("tag", t) for t in tags]
        params += [("start", _time(start)), ("end", _time(end)), *extra]
        answer = self._get(path, params)
        return {tags[0]: answer} if len(tags) == 1 else answer

    # ---- Catalog ----

    def tags(self):
        """Every tag in the catalog, with its settings and metadata, one row each."""
        return self._tags_table(self._get("/tags"))

    def find_tags(self, search=None, path=None, limit=None, stale=False, stale_after=None):
        """The tags whose name, description, unit or labels contain ``search`` (ignoring
        case), under ``path``; with ``stale``, only those that stopped updating (by their own
        ``stale_after``, or by ``stale_after`` given here, in the time unit), with ``last``,
        their current value's time. At most ``limit`` (default 100): if more match, a
        warning says some were left out."""
        params = [
            (k, v)
            for k, v in [("search", search), ("path", path), ("limit", limit)]
            if v is not None
        ]
        if stale:
            params.append(("stale", "true"))
        if stale_after is not None:
            params.append(("stale_after", stale_after))
        if not params:
            params = [("search", "")]
        found = self._get("/tags", params)
        if found["truncated"]:
            warnings.warn("find_tags: more tags match than limit; narrow the search or the path")
        return self._tags_table(found["tags"], last=stale)

    def browse(self, path=None, limit=None):
        """What is directly beneath ``path`` (the root if not given): a dict of ``paths`` (a
        table of ``path`` and ``tags``, the number of tags under it), ``tags`` (a table as
        :meth:`tags` gives) and ``truncated``, true if ``limit`` left some out."""
        params = [(k, v) for k, v in [("path", path), ("limit", limit)] if v is not None]
        b = self._get("/browse", params)
        paths = pa.Table.from_pylist(
            b["paths"], pa.schema([("path", pa.string()), ("tags", pa.int64())])
        )
        return {"paths": paths, "tags": self._tags_table(b["tags"]), "truncated": b["truncated"]}

    def define(
        self,
        tag,
        codec=None,
        dev=None,
        step=None,
        max_gap=None,
        description=None,
        unit=None,
        labels=None,
        stale_after=None,
    ):
        """Defines ``tag`` or changes it (``PUT /tags``, role ``admin``). With ``codec``
        (``swinging_door``, ``pla``, ``deadband`` or ``lossless``) its settings; metadata
        (``description``, ``unit``, its engineering unit, ``labels``, a dict, and
        ``stale_after``) left out stays as it is. ``max_gap`` and ``stale_after`` are in
        the time unit."""
        fields = dict(
            tag=tag,
            codec=codec,
            dev=dev,
            step=step,
            max_gap=max_gap,
            description=description,
            unit=unit,
            labels=labels,
            stale_after=stale_after,
        )
        self._request("PUT", "/tags", body={k: v for k, v in fields.items() if v is not None})

    def delete_tag(self, tag):
        """Deletes ``tag`` (``DELETE /tags``, role ``admin``): it leaves the catalog and every
        answer at once, its history unreachable until :meth:`purge` removes it. Raises
        :class:`Error` (404) if there is no such tag."""
        self._request("DELETE", "/tags", [("tag", tag)])

    def purge(self):
        """Removes deleted tags' history from disk for good (``POST /purge``, role ``admin``,
        not limited to tags), answering once done: a dict of ``tags``, the deleted tags
        purged, ``files``, the archive files removed, and ``bytes``, the bytes freed."""
        return self._request("POST", "/purge")[0]

    # ---- Queries ----

    def snapshot(self, tags):
        """Each tag's current value: ``tag``, ``t``, ``v`` (null where Bad), ``q``. Raises
        :class:`Error` (404) for a tag with none."""
        answers = {t: [self._get("/snapshot", [("tag", t), ("bad", "null")])] for t in _list(tags)}
        return self._points(answers)

    def recorded(self, tags, start, end):
        """The stored points of ``tags`` (one name or a list of up to 100) from ``start`` to
        ``end``, both included: ``tag``, ``t``, ``v`` (null where Bad), ``q``. Read in
        pages, so no bound on the points."""
        tags = _list(tags)
        limit = max(1, MAX_VALUES // len(tags))
        out = {t: [] for t in tags}
        pending = {t: start for t in tags}
        while pending:
            # Tags whose next page starts at the same time go in one request.
            groups = {}
            for t, s in pending.items():
                groups.setdefault(s, []).append(t)
            pending = {}
            for s, group in groups.items():
                pages = self._range("/recorded", group, s, end, ("limit", limit), ("bad", "null"))
                for t, page in pages.items():
                    out[t] += page["points"]
                    if page["next"] is not None:
                        pending[t] = page["next"]
        return self._points(out)

    def interpolated(self, tags, start, end, interval):
        """The value of each tag at ``start``, ``start + interval``, ... up to ``end``:
        ``tag``, ``t``, ``v``, ``q``. ``interval`` is a ``timedelta`` or a whole number in
        the time unit."""
        interval = self._duration(interval)
        return self._points(self._range("/interpolated", tags, start, end, ("interval", interval)))

    def plot(self, tags, start, end, intervals=None, interval=None):
        """The range cut into ``intervals`` parts, or parts at most ``interval`` wide (a
        ``timedelta`` or a whole number in the time unit); per part, the first, last,
        smallest and largest point: ``tag``, ``t``, ``v`` (null where Bad), ``q``."""
        extra = [("bad", "null")]
        if intervals is not None:
            extra.append(("intervals", intervals))
        if interval is not None:
            extra.append(("interval", self._duration(interval)))
        return self._points(self._range("/plot", tags, start, end, *extra))

    def time_weighted(self, tags, start, end):
        """One row per tag: ``average`` (null if no time is covered), ``integral`` (value ×
        time unit) and ``duration``, the time covered."""
        answers = self._range("/time-weighted", tags, start, end)
        return pa.table(
            {
                "tag": pa.array(list(answers), pa.string()),
                "average": pa.array([a["average"] for a in answers.values()], pa.float64()),
                "integral": pa.array([a["integral"] for a in answers.values()], pa.float64()),
                "duration": pa.array([a["duration"] for a in answers.values()], pa.int64()).cast(
                    pa.duration(self.unit)
                ),
            }
        )

    def wide(self, tags, start, end, interval):
        """``tags`` (one name or a list of up to 100) on one time grid, one row per time
        ``start``, ``start + interval``, ... up to ``end``, each read as :meth:`interpolated`
        reads it: ``t``, then per tag its value under its name (null where Bad) and its
        quality under the name with ``.q`` (both null outside its stored points).
        ``start`` and ``end`` are whole numbers in the time unit, ``datetime`` (naive is UTC)
        or RFC 3339 strings, ``interval`` a ``timedelta`` or a whole number; a time finer
        than the unit raises ``ValueError``. Read in pages, so no bound on the rows."""
        tags = _list(tags)
        start, end = _whole(start, self.unit), _whole(end, self.unit)
        interval = self._duration(interval)
        rows_per_page = max(1, MAX_VALUES // max(1, len(tags)))
        rows = []
        page = start
        while True:
            last = min(end, page + (rows_per_page - 1) * interval) if interval > 0 else end
            params = [("tag", t) for t in tags]
            params += [("start", page), ("end", last), ("interval", interval)]
            rows += self._get("/wide", params)
            if interval <= 0 or last + interval > end:
                break
            page = last + interval
        columns = {"t": self._timestamps([r["t"] for r in rows])}
        for tag in tags:
            columns[tag] = pa.array([r.get(tag) for r in rows], pa.float64())
            columns[tag + ".q"] = pa.array([r.get(tag + ".q") for r in rows], pa.int64())
        return pa.table(columns)

    # ---- Writing ----

    def write(self, readings):
        """Writes readings (role ``write``): a list of dicts with ``tag``, ``t``, ``v`` and
        optionally ``q`` (0, Good, if left out), or a table with those columns (a
        ``pyarrow.Table``, a pandas or Polars DataFrame). ``t`` is a whole number in the time
        unit, a ``datetime`` (naive is UTC) or an RFC 3339 string, or a timestamp column; one
        finer than the unit raises ``ValueError``. Sent in batches of 10,000 readings, each
        stored whole or refused whole."""
        if isinstance(readings, list):
            rows = [{k: v for k, v in r.items() if k != "q" or v is not None} for r in readings]
        else:
            table = pa.table(readings)
            if pa.types.is_timestamp(table.schema.field("t").type):
                # Exact, or ArrowInvalid if a time is finer than the unit.
                t = table["t"].cast(pa.timestamp(self.unit)).cast(pa.int64())
                table = table.set_column(table.schema.get_field_index("t"), "t", t)
            rows = table.to_pylist()
            for r in rows:
                if r.get("q") is None:
                    r.pop("q", None)
        for r in rows:
            r["t"] = _whole(r["t"], self.unit)
        for i in range(0, len(rows), WRITE_BATCH):
            self._request("POST", "/points", body=rows[i : i + WRITE_BATCH])

    # ---- SQL ----

    def sql(self, query):
        """``query``'s answer over Arrow Flight SQL, as a table: the historian queries are
        table functions, ``tags`` and ``snapshot`` tables (see the SQL guide)."""
        from pyarrow import flight

        if self._flight_client is None:
            address = self.flight
            if address is None:
                port = self._get("/server")["flight"]
                if port is None:
                    raise Error(None, "the server does not serve Flight SQL (no --flight)")
                host = urllib.parse.urlsplit(self.url).hostname
                address = f"[{host}]" if ":" in host else host
                address += ":" + port.rsplit(":", 1)[1]
            scheme = "grpc+tls" if self.url.startswith("https") else "grpc+tcp"
            kwargs = {}
            if self.ca:
                with open(self.ca, "rb") as f:
                    kwargs["tls_root_certs"] = f.read()
            self._flight_client = flight.FlightClient(f"{scheme}://{address}", **kwargs)
        headers = [(b"authorization", f"Bearer {self.token}".encode())] if self.token else []
        options = flight.FlightCallOptions(headers=headers)
        # A Flight SQL CommandStatementQuery in a protobuf Any, written by hand: two strings.
        command = _proto(1, query.encode())
        command = _proto(
            1, b"type.googleapis.com/arrow.flight.protocol.sql.CommandStatementQuery"
        ) + _proto(2, command)
        client = self._flight_client
        info = client.get_flight_info(flight.FlightDescriptor.for_command(command), options)
        # ponytail: every endpoint is read from this server; the server names no other.
        tables = [client.do_get(e.ticket, options).read_all() for e in info.endpoints]
        return pa.concat_tables(tables) if tables else info.schema.empty_table()

    def close(self):
        if self._flight_client is not None:
            self._flight_client.close()
            self._flight_client = None

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def _duration(self, d):
        """A ``timedelta`` (or a whole number) as a whole number in the time unit."""
        if isinstance(d, datetime.timedelta):
            nanos = ((d.days * 86400 + d.seconds) * 10**6 + d.microseconds) * 1000
            return _in_unit(nanos + getattr(d, "nanoseconds", 0), self.unit, d)
        return int(d)


def _list(tags):
    return [tags] if isinstance(tags, str) else list(tags)


def _time(t):
    """A query's start or end as the server takes it: a whole number, or RFC 3339."""
    if isinstance(t, datetime.datetime):
        if t.tzinfo is None:
            t = t.replace(tzinfo=datetime.timezone.utc)
        return t.isoformat()
    return str(t)


def _whole(t, unit):
    """A reading's time as a whole number in ``unit``, exactly."""
    if isinstance(t, str):
        t = datetime.datetime.fromisoformat(t.replace("Z", "+00:00"))
    if not isinstance(t, datetime.datetime):
        return int(t)
    if t.tzinfo is None:
        t = t.replace(tzinfo=datetime.timezone.utc)
    d = t - EPOCH
    nanos = ((d.days * 86400 + d.seconds) * 10**6 + d.microseconds) * 1000
    # A pandas Timestamp carries nanoseconds beyond the datetime's microseconds.
    return _in_unit(nanos + getattr(t, "nanosecond", 0), unit, t)


def _in_unit(nanos, unit, what):
    whole, rest = divmod(nanos, NANOS[unit])
    if rest:
        raise ValueError(f"{what} is finer than the server's time unit, {unit}")
    return whole


def _proto(field, data):
    """A length-delimited protobuf field."""
    out = bytearray([field << 3 | 2])
    n = len(data)
    while n >= 0x80:
        out.append(n & 0x7F | 0x80)
        n >>= 7
    out.append(n)
    return bytes(out) + data
