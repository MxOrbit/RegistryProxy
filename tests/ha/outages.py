"""T44 / Q3. Isolate failures to a single replica's dependency connections."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.client import IncompleteRead
import os
from random import Random
import socket
import time
from urllib.parse import unquote, urlsplit

import psycopg

if __package__:
    from .http_matrix import MIB, OCTET, ReadProxy, active, eventually, object_headers, published, stream
    from .lab import Lab
    from .network import Gate
    from .registry import digest
else:
    from http_matrix import MIB, OCTET, ReadProxy, active, eventually, object_headers, published, stream
    from lab import Lab
    from network import Gate
    from registry import digest


SQL_WAIT = 4
S3_WAIT = 5
PEER_WAIT = 5
TOLERANCE = 1


class Blob:
    def __init__(self, lab, seed, size=65537):
        self.lab = lab
        self.body = Random(seed).randbytes(size)
        self.digest = digest(self.body)
        self.path = f"/v2/{lab.registry.prefix}/blobs/{self.digest}"
        self.route()

    def route(self, pause_at=None):
        return self.lab.registry.add(self.path, self.body, object_headers(self.body, OCTET),
                                     pause_at=pause_at)

    def count(self):
        return self.lab.registry.count("GET", self.path)

    def leases(self):
        return self.lab.db(
            "SELECT object_id, owner FROM registryproxy.download_leases "
            "WHERE digest = %s AND lease_until > clock_timestamp()", (self.digest[7:],)
        )

    def fill(self, writer):
        self.fetch(writer, "fill", 1, 15)
        self.identifier = published(self.lab, "blob", self.body)
        print(f"published {self.digest} id={self.identifier}", flush=True)

    def intact(self):
        current = active(self.lab, "blob", self.body)
        assert current == self.identifier, (self.identifier, current)

    @contextmanager
    def open(self, process, stage, expected, budget, status=200):
        before = self.count()
        start = time.monotonic()
        limit = budget + TOLERANCE
        first = None
        actual = None
        try:
            with stream(process, self.path, timeout=limit + 1) as response:
                first = time.monotonic() - start
                actual = response.status
                assert first <= limit, (stage, first, limit)
                assert actual == status, (stage, actual, status)
                if status == 200:
                    assert int(response.headers["Content-Length"]) == len(self.body), stage
                yield response
        finally:
            calls = self.count() - before
            elapsed = time.monotonic() - start
            print(f"Q3 {stage} pid={process.pid} status={actual} origin_GET={calls} "
                  f"headers_ms={round(first * 1000) if first is not None else '-'} "
                  f"limit_ms={limit * 1000} total_ms={elapsed * 1000:.1f}", flush=True)
        assert calls == expected, (stage, calls, expected)

    def fetch(self, process, stage, expected, budget):
        with self.open(process, stage, expected, budget) as response:
            data = response.read()
            assert data == self.body, (stage, len(data), digest(data))

    def truncate(self, process, gate, stage, budget):
        barrier = gate.pause("response", after=128 * 1024)
        try:
            with self.open(process, stage, 0, budget) as response:
                prefix = response.read(8192)
                assert prefix == self.body[:8192] and barrier.wait(5), stage
                start = time.monotonic()
                gate.cut()
                try:
                    response.read()
                except IncompleteRead as error:
                    prefix += error.partial
                except ConnectionResetError:
                    pass
                else:
                    raise AssertionError(f"{stage} completed after a mid-body disconnect")
                elapsed = time.monotonic() - start
                print(f"{stage} received={len(prefix)}/{len(self.body)} "
                      f"cut_to_eof_ms={elapsed * 1000:.1f}", flush=True)
                assert elapsed <= budget + TOLERANCE, stage
                assert len(prefix) < len(self.body) and self.body.startswith(prefix), stage
        finally:
            gate.restore()
            gate.resume()


def postgres(lab, writer, reader, gate, storage):
    hot, cold, stalled = (Blob(lab, seed) for seed in (1, 2, 3))
    for blob in (hot, cold, stalled):
        blob.fill(writer)
    hot.fetch(reader, "PG warm", 0, SQL_WAIT)
    probe = gate.pause("request")
    with ThreadPoolExecutor(1) as pool:
        try:
            read = pool.submit(hot.fetch, reader, "PG warm repeat", 0, SQL_WAIT)
            eventually("warm lookup", lambda: probe.is_set() or read.done(), timeout=SQL_WAIT)
            needs_pg = probe.is_set()
        finally:
            gate.resume()
        read.result()
    gate.cut()
    try:
        offset = len(storage.calls)
        hot.fetch(reader, "PG cut warm", int(needs_pg), SQL_WAIT)
        reads = sum(method == "GET" for method, _, _ in storage.calls[offset:])
        print(f"PG warm needs_pg={needs_pg} S3_GET={reads}", flush=True)
        assert bool(reads) == (not needs_pg)
        offset = len(storage.calls)
        cold.fetch(reader, "PG cut cold", 1, SQL_WAIT)
        assert not storage.calls[offset:], "cold read used S3 with PG disconnected"
    finally:
        gate.restore()
    cold.fetch(reader, "PG restored cold", 0, SQL_WAIT)
    barrier = gate.pause("response")
    try:
        stalled.fetch(reader, "PG stalled", 1, SQL_WAIT)
        assert barrier.is_set(), "PG stall was not exercised"
    finally:
        gate.cut()
        gate.restore()
    stalled.fetch(reader, "PG restored after stall", 0, SQL_WAIT)
    for blob in (hot, cold, stalled):
        blob.intact()


def object_store(lab, writer, reader, gate, storage):
    blob = Blob(lab, 4, 10 * MIB + 31)
    blob.fill(writer)
    offset = len(storage.calls)
    blob.fetch(reader, "S3 warm", 0, S3_WAIT)
    paths = {urlsplit(path).path for method, path, _ in storage.calls[offset:] if method == "GET"}
    assert len(paths) == 1, paths
    path = unquote(paths.pop())
    assert path.startswith(f"/{lab.bucket}/{lab.prefix}"), path
    key = path.removeprefix(f"/{lab.bucket}/")
    gate.cut()
    try:
        blob.fetch(reader, "S3 cut", 1, S3_WAIT)
        blob.intact()
    finally:
        gate.restore()
    blob.fetch(reader, "S3 restored", 0, S3_WAIT)
    barrier = gate.pause("response")
    try:
        blob.fetch(reader, "S3 stalled", 1, S3_WAIT)
        assert barrier.is_set(), "S3 response barrier missed"
        blob.intact()
    finally:
        gate.cut()
        gate.restore()
    blob.fetch(reader, "S3 restored after stall", 0, S3_WAIT)
    offset = len(storage.statuses)
    storage.unavailable = True
    try:
        blob.fetch(reader, "S3 503", 1, S3_WAIT)
        assert storage.statuses[offset:] == [503], storage.statuses[offset:]
        blob.intact()
    finally:
        storage.unavailable = False
    blob.fetch(reader, "S3 503 recovered", 0, S3_WAIT)
    blob.truncate(reader, gate, "S3 mid-body", S3_WAIT)
    blob.intact()
    blob.fetch(reader, "S3 stream recovered", 0, S3_WAIT)
    lab.s3.delete_object(Bucket=lab.bucket, Key=key)
    lab.registry.add(blob.path, b"unavailable", status=503)
    offset = len(storage.statuses)
    with blob.open(reader, "S3 404", 1, S3_WAIT + SQL_WAIT, status=503) as response:
        assert response.read() == b"unavailable"
    assert storage.statuses[offset:] == [404], storage.statuses[offset:]
    eventually("S3 404 invalidation", lambda: active(lab, "blob", blob.body) is None)
    eventually("failed refill lease release", lambda: not blob.leases())
    old = blob.identifier
    blob.route()
    blob.fill(writer)
    assert blob.identifier != old
    blob.fetch(reader, "S3 404 refilled", 0, S3_WAIT)


def circuits(lab, writer, reader, database, storage):
    hot, cold = Blob(lab, 61), Blob(lab, 62)
    hot.fill(writer)
    cold.fill(writer)
    hot.fetch(reader, "prime shared read", 0, SQL_WAIT + S3_WAIT)
    database.cut()
    try:
        for _ in range(3):
            cold.fetch(reader, "PG failure", 1, SQL_WAIT)
    finally:
        database.restore()
    # Even with the network restored a new cold lookup must bypass the database.
    cold.fetch(reader, "PG circuit open", 1, 1)
    hot.fetch(reader, "PG circuit open, hot metadata", 0, S3_WAIT)
    storage.unavailable = True
    offset = len(storage.statuses)
    try:
        for _ in range(3):
            hot.fetch(reader, "S3 failure", 1, S3_WAIT)
        hot.fetch(reader, "S3 circuit open", 1, 1)
        assert storage.statuses[offset:] == [503] * 3, storage.statuses[offset:]
    finally:
        storage.unavailable = False
    hot.fetch(reader, "S3 still cooling", 1, 1)
    time.sleep(10.1)
    cold.fetch(reader, "PG and S3 probe", 0, SQL_WAIT + S3_WAIT)
    hot.fetch(reader, "shared reads restored", 0, S3_WAIT)
    hot.intact()
    cold.intact()


def write_circuits(lab):
    endpoint = urlsplit(os.environ["S3_ENDPOINT"])
    with Gate(endpoint.hostname, endpoint.port) as gate:
        postgres = lab.start()
        s3 = lab.start(S3_ENDPOINT=f"http://127.0.0.1:{gate.port}")
        cached, pg_miss, s3_miss = (Blob(lab, seed) for seed in (63, 64, 65))
        cached.fill(postgres)
        with psycopg.connect(lab.direct_url) as lock:
            lock.execute("LOCK TABLE registryproxy.download_leases IN SHARE MODE")
            for _ in range(3):
                pg_miss.fetch(postgres, "claim lock timeout", 1, SQL_WAIT)
        assert "db_lock_timeout" in postgres.log.read_text()
        assert "cache circuit opened" in postgres.log.read_text()
        gate.cut()
        try:
            for _ in range(3):
                s3_miss.fetch(s3, "upload disconnected", 1, SQL_WAIT)
                eventually("failed upload released lease", lambda: not s3_miss.leases())
        finally:
            gate.restore()
        assert "cache circuit opened" in s3.log.read_text()
        for process, miss in [(postgres, pg_miss), (s3, s3_miss)]:
            cached.fetch(process, "read during write outage", 0, S3_WAIT)
            miss.fetch(process, "fill paused", 1, 1)
            assert not miss.leases() and active(lab, "blob", miss.body) is None
        time.sleep(10.1)
        for process, miss in [(postgres, pg_miss), (s3, s3_miss)]:
            miss.fill(process)
            miss.fetch(process, "write probe published", 0, S3_WAIT)
            assert "cache circuit recovered" in process.log.read_text()
        s3.stop()
        postgres.stop()


def peer(lab, writer, reader, gate, advertised):
    blob = Blob(lab, 5, 2 * MIB)
    route = blob.route(pause_at=MIB)
    start = time.monotonic()
    with stream(writer, blob.path, timeout=30) as owner:
        try:
            assert route.paused.wait(10), "owner did not reach the origin barrier"
            assert owner.status == 200 and owner.read(8192) == blob.body[:8192]
            assert blob.count() == 1
            leases = blob.leases()
            assert len(leases) == 1 and leases[0][1] == advertised, leases
            print(f"peer owner id={leases[0][0]} origin_GET={blob.count()} "
                  f"prefix_ms={(time.monotonic() - start) * 1000:.1f}", flush=True)
            blob.route()
            barrier = gate.pause("response")
            try:
                blob.fetch(reader, "peer stalled", 1, PEER_WAIT)
                assert barrier.is_set(), "peer response barrier missed"
            finally:
                gate.cut()
            blob.fetch(reader, "peer cut", 1, PEER_WAIT)
            assert blob.leases() == leases and active(lab, "blob", blob.body) is None
            gate.restore()
            blob.truncate(reader, gate, "peer mid-body", PEER_WAIT)
            assert blob.leases() == leases and blob.count() == 3
            with blob.open(reader, "peer restored", 0, PEER_WAIT) as response:
                prefix = response.read(8192)
                assert prefix == blob.body[:8192] and not route.resume.is_set()
                assert blob.count() == 3
                route.resume.set()
                assert prefix + response.read() == blob.body
        finally:
            route.resume.set()
            gate.restore()
        assert owner.read() == blob.body[8192:]
    identifier = published(lab, "blob", blob.body)
    assert identifier == leases[0][0] and blob.count() == 3
    blob.fetch(reader, "peer published", 0, S3_WAIT)


def run():
    with Lab() as lab, ReadProxy(os.environ["S3_ENDPOINT"]) as storage:
        address = urlsplit(lab.database_url)
        credentials, separator, _ = address.netloc.rpartition("@")
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            internal = listener.getsockname()[1]
            with (Gate("127.0.0.1", internal) as forwarding,
                  Gate(address.hostname, address.port or 6432) as database,
                  Gate("127.0.0.1", storage.server_port) as objects):
                advertised = f"http://127.0.0.1:{forwarding.port}"
                local = f"{credentials}{separator}127.0.0.1:{database.port}"
                listener.close()
                writer = lab.start(INTERNAL_PORT=str(internal), ADVERTISE_ADDR=advertised)
                reader = lab.start(DATABASE_URL=address._replace(netloc=local).geturl(),
                                   S3_ENDPOINT=f"http://127.0.0.1:{objects.port}")
                postgres(lab, writer, reader, database, storage)
                object_store(lab, writer, reader, objects, storage)
                peer(lab, writer, reader, forwarding, advertised)
                circuits(lab, writer, reader, database, storage)
                eventually("lease cleanup", lambda: not lab.db(
                    "SELECT digest FROM registryproxy.download_leases"))
                assert not storage.writes, storage.writes
                write_circuits(lab)
                print(f"PASS T44 Q3 writer={writer.pid} reader={reader.pid} "
                      f"reader_S3_reads={len(storage.calls)} reader_S3_writes={len(storage.writes)}",
                      flush=True)


if __name__ == "__main__":
    run()
