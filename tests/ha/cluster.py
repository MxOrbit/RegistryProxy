"""T42/T43 process, lease and publication tests for the isolated HA lab."""

from contextlib import ExitStack, closing, contextmanager
from http.client import HTTPConnection, IncompleteRead
import os
import re
import signal
import time
from urllib.parse import parse_qsl, urlencode, urlsplit
from uuid import uuid4

import psycopg

if __package__:
    from .lab import Lab
    from .network import Gate
    from .registry import digest
    from .upload import S3Proxy
else:
    from lab import Lab
    from network import Gate
    from registry import digest
    from upload import S3Proxy


FIRST = 64 * 1024
TIMEOUT = 15


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def until(probe, description, timeout=TIMEOUT):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(0.02)
    raise TimeoutError(description)


def send(stack, origin, path):
    connection = HTTPConnection(urlsplit(origin).netloc, timeout=TIMEOUT)
    stack.enter_context(closing(connection))
    connection.request("GET", path)
    return connection


def receive(stack, connection, status=200):
    response = stack.enter_context(connection.getresponse())
    check(response.status == status, f"port={connection.port} HTTP {response.status}, expected {status}")
    return response


def get(origin, path, expected=b"", status=200):
    with ExitStack() as stack:
        response = receive(stack, send(stack, origin, path), status)
        if status == 200:
            check(response.read() == expected, f"incorrect body from {origin}{path}")


def temporary(process, object_id):
    return process.directory / "tmp" / f"rp-{object_id}"


class Blob:
    def __init__(self, lab, case):
        self.lab = lab
        self.case = case
        self.started = time.monotonic()
        self.body = os.urandom(10 * FIRST)
        self.identifier = digest(self.body)
        self.hex = self.identifier.removeprefix("sha256:")
        self.path = f"/v2/{lab.registry.prefix}/blobs/{self.identifier}"
        self.headers = {"Content-Type": "application/octet-stream",
                        "Docker-Content-Digest": self.identifier}
        self.scope = {"Bucket": lab.bucket, "Prefix": lab.prefix}
        self.log(self.identifier)

    def log(self, message):
        elapsed = time.monotonic() - self.started
        count = self.lab.registry.count("GET", self.path)
        print(f"{self.case} +{elapsed:.3f}s upstream_GET={count} {message}", flush=True)

    def upstream(self, expected):
        count = self.lab.registry.count("GET", self.path)
        check(count == expected, f"{self.case} upstream GETs={count}, expected {expected}")

    def internal(self, object_id):
        return f"/internal/blobs/{self.identifier}/{object_id}"

    def key(self, object_id):
        return f"{self.lab.prefix}blobs/sha256/{self.hex}/{object_id}"

    def leases(self):
        return self.lab.db("""
            SELECT object_id, owner, lease_until > clock_timestamp()
            FROM registryproxy.download_leases WHERE digest = %s
        """, (self.hex,))

    def active(self):
        return self.lab.db("""
            SELECT object_id, size_bytes FROM registryproxy.objects
            WHERE kind = 'blob' AND digest = %s AND delete_after IS NULL
        """, (self.hex,))

    def expire(self, object_id):
        rows = self.lab.db("""
            UPDATE registryproxy.download_leases SET lease_until = clock_timestamp() - interval '1s'
            WHERE digest = %s AND object_id = %s AND lease_until > clock_timestamp()
            RETURNING object_id
        """, (self.hex, object_id))
        check(rows == [(object_id,)], f"failed to expire live lease {object_id}")
        self.log(f"expired lease={object_id}")

    def prefixes(self, stack, processes):
        connections = [send(stack, process.url, self.path) for process in processes]
        streams = [receive(stack, connection) for connection in connections]
        for stream in streams:
            check(stream.read(FIRST) == self.body[:FIRST], "incorrect first 10% before upstream EOF")
        return streams

    @contextmanager
    def paused(self, *processes):
        route = self.lab.registry.add(self.path, self.body, self.headers, pause_at=FIRST)
        with ExitStack() as stack:
            stack.callback(route.resume.set)
            streams = self.prefixes(stack, processes)
            check(route.paused.wait(TIMEOUT), "upstream did not pause")
            rows = self.leases()
            check(len(rows) == 1 and rows[0][2], f"expected one live lease, got {rows}")
            object_id, owner, _ = rows[0]
            check(owner in {process.internal for process in processes}, f"unexpected owner {owner}")
            self.log(f"paused at {FIRST} bytes owner={owner} UUID={object_id}")
            yield route, streams, object_id

    def finish(self, route, streams):
        route.resume.set()
        for stream in streams:
            check(stream.read() == self.body[FIRST:], "incorrect response after upstream resumed")
        self.log(f"verified complete responses={len(streams)}")

    def kill(self, process, stream, object_id):
        path = temporary(process, object_id)
        until(lambda: path.exists() and path.stat().st_size == FIRST, "writer did not reach 10%")
        process.kill()
        check(path.stat().st_size == FIRST, "writer advanced past kill barrier")
        try:
            extra = stream.read()
        except IncompleteRead as error:
            extra = error.partial
        except ConnectionResetError:
            extra = b""
        check(not extra, "killed client received data past the barrier")
        self.log(f"SIGKILL pid={process.pid} UUID={object_id} disk=client=10%")

    def keys(self):
        page = self.lab.s3.list_objects_v2(**self.scope)
        check(not page.get("IsTruncated"), "unexpectedly large object inventory")
        return sorted(item["Key"] for item in page.get("Contents", []))

    def verify_object(self, object_id):
        keys = self.keys()
        key = self.key(object_id)
        check(key in keys, f"missing S3 object {key}, got {keys}")
        response = self.lab.s3.get_object(Bucket=self.lab.bucket, Key=key)
        with closing(response["Body"]) as stream:
            check(stream.read() == self.body, f"incorrect S3 content for {object_id}")
        self.log(f"S3={keys} verified bytes={len(self.body)}")

    def published(self, object_id, expected_gets):
        rows = until(self.active, f"missing publication {object_id}")
        leases = self.leases()
        self.log(f"active={rows} leases={leases}")
        check(rows == [(object_id, len(self.body))] and not leases, "incorrect publication")
        self.verify_object(object_id)
        self.upstream(expected_gets)

    def hot_read(self, process, object_id, expected_gets):
        self.lab.registry.add(self.path, b"unexpected cache miss", status=503)
        process.restart()
        get(process.url, self.path, self.body)
        self.published(object_id, expected_gets)
        self.log(f"restarted pid={process.pid} HTTP 200 from shared cache")


def cold_fanout():
    with S3Proxy() as storage, Lab() as lab:
        blob = Blob(lab, "T42 Q1")
        replicas = [lab.start(S3_ENDPOINT=storage.endpoint) for _ in range(3)]
        owner = replicas[0]
        check(len({process.pid for process in replicas}) == 3, "expected three processes")
        with storage.pause("PutObject") as stalled:
            with blob.paused(owner) as (route, streams, object_id), ExitStack() as stack:
                streams.extend(blob.prefixes(stack, replicas * 33))
                blob.upstream(1)
                pids = [process.pid for process in replicas]
                blob.log(f"100 clients received first block before EOF on {pids}")
                blob.finish(route, streams)
            stalled.wait(TIMEOUT)
            check(not blob.active() and not blob.keys(), "published while upload blocked")
            check(temporary(owner, object_id).stat().st_size == len(blob.body), "missing full temp file")
            get(owner.internal, blob.internal(object_id), blob.body)
            get(replicas[1].url, blob.path, blob.body)
            blob.upstream(1)
            check(not storage.count("GetObject"), "late join attempted an S3 read")
            blob.log("late peer HTTP 200 after upstream EOF while S3 upload blocked")
        blob.published(object_id, 1)
        check(storage.count("PutObject") == 1, "duplicate upload under fanout")


def bypass(blob, process, storage, object_id, owner, expected_gets):
    get(process.url, blob.path, blob.body)
    process.stop()
    uploads = {operation: storage.count(operation) for operation in
               ("PutObject", "CreateMultipartUpload", "UploadPart", "CompleteMultipartUpload")}
    check(not any(uploads.values()), f"bypass attempted upload: {uploads}")
    leases = blob.leases()
    check(leases == [(object_id, owner, True)], f"bypass changed live lease: {leases}")
    check(not blob.active() and not blob.keys(), "bypass created an object")
    blob.upstream(expected_gets)
    blob.log(f"bypass HTTP 200 leases={leases} uploads={uploads} active=[]")


def redirect():
    with S3Proxy() as storage, Lab() as lab:
        blob = Blob(lab, "T42/T43 redirect")
        peer = lab.start(S3_ENDPOINT=storage.endpoint)
        object_id = uuid4()
        owner = lab.registry.url
        lab.db("""
            INSERT INTO registryproxy.download_leases (digest, object_id, owner, lease_until)
            VALUES (%s, %s, %s, clock_timestamp() + interval '60s')
        """, (blob.hex, object_id, owner))
        path = blob.internal(object_id)
        target = "/redirect-target"
        lab.registry.add(path, b"", {"Location": owner + target}, status=307)
        lab.registry.add(target, blob.body, blob.headers)
        lab.registry.add(blob.path, blob.body, blob.headers)
        bypass(blob, peer, storage, object_id, owner, 1)
        check(lab.registry.count("GET", path) == 1, "expected one internal GET")
        check(lab.registry.count("GET", target) == 0, "followed internal redirect")
        blob.log("internal HTTP 307 attempts=1 redirect target GETs=0")


def crash_takeover():
    with S3Proxy() as storage, Lab() as lab:
        blob = Blob(lab, "T43 F01")
        owner = lab.start()
        peer = lab.start(S3_ENDPOINT=storage.endpoint)
        other = lab.start(S3_ENDPOINT=storage.endpoint)
        with blob.paused(owner) as (_, streams, old):
            blob.kill(owner, streams[0], old)
        lab.registry.add(blob.path, blob.body, blob.headers)
        bypass(blob, peer, storage, old, owner.internal, 2)
        peer.restart()
        blob.expire(old)
        with blob.paused(peer, other) as (route, streams, new):
            check(new != old, "takeover reused killed writer UUID")
            blob.upstream(3)
            blob.finish(route, streams)
        blob.published(new, 3)
        check(storage.count("PutObject") == 1 and blob.keys() == [blob.key(new)],
              "takeover did not produce exactly one upload")


def same_address():
    with Lab() as lab:
        blob = Blob(lab, "T42 F09")
        owner = lab.start()
        address = owner.internal
        with blob.paused(owner) as (_, streams, old), ExitStack() as stack:
            get(owner.url, blob.internal(old), status=404)
            get(address, blob.internal(uuid4()), status=404)
            get(address, blob.path, status=404)
            original = receive(stack, send(stack, address, blob.internal(old)))
            check(original.read(FIRST) == blob.body[:FIRST], "original internal stream unreadable")
            blob.log(f"original UUID={old} internal HTTP 200 public HTTP 404 unknown UUID HTTP 404")
            blob.kill(owner, streams[0], old)
        owner.restart()
        check(owner.internal == address, "internal address changed across restart")
        get(address, blob.internal(old), status=404)
        blob.expire(old)
        with blob.paused(owner) as (route, streams, new), ExitStack() as stack:
            check(old != new, "same-address restart reused UUID")
            get(address, blob.internal(old), status=404)
            removed = lab.db("""
                DELETE FROM registryproxy.download_leases WHERE digest = %s AND object_id = %s
                RETURNING object_id
            """, (blob.hex, old))
            check(not removed and blob.leases() == [(new, address, True)], "stale cleanup won")
            stream = receive(stack, send(stack, address, blob.internal(new)))
            check(stream.read(FIRST) == blob.body[:FIRST], "new internal stream unreadable")
            streams.append(stream)
            blob.log(f"restart pid={owner.pid} old={old} HTTP 404 deleted=0 new={new} HTTP 200")
            blob.finish(route, streams)
        blob.published(new, 2)


def stale_writer():
    with S3Proxy() as storage, Lab() as lab:
        blob = Blob(lab, "T43 Q2")
        writer = lab.start(S3_ENDPOINT=storage.endpoint)
        successor = lab.start()

        def version():
            return lab.db("""
                SELECT object_id, xmin::text FROM registryproxy.objects
                WHERE kind = 'blob' AND digest = %s AND delete_after IS NULL
            """, (blob.hex,))

        with storage.pause("PutObject", response=True) as stalled:
            with blob.paused(writer) as (route, streams, old):
                blob.finish(route, streams)
            stalled.wait(TIMEOUT)
            check(storage.count("PutObject", blob.key(old), status=200) == 1, "old upload failed")
            check(not blob.active(), "old writer published before receiving S3 response")
            os.kill(writer.pid, signal.SIGSTOP)
            try:
                stopped = until(lambda: os.waitpid(writer.pid, os.WUNTRACED | os.WNOHANG)[1],
                                "old writer did not stop")
                check(os.WIFSTOPPED(stopped), "old writer exited")
                blob.log(f"SIGSTOP pid={writer.pid} uploaded={old}")
                blob.expire(old)
                with blob.paused(successor) as (route, streams, new):
                    check(old != new, "successor reused old UUID")
                    blob.finish(route, streams)
                before = until(version, "successor did not publish")
                check(len(before) == 1 and before[0][0] == new, f"wrong successor row {before}")
                blob.log(f"published before SIGCONT (UUID, xmin)={before}")
            finally:
                os.kill(writer.pid, signal.SIGCONT)
        blob.log(f"SIGCONT pid={writer.pid} stale publish UUID={old}")
        until(lambda: not temporary(writer, old).exists(), "old writer did not finish")
        check(storage.count("DeleteObject", blob.key(old)) == 1, "missing stale writer cleanup")
        check(not storage.count("DeleteObject", blob.key(new)), "stale writer deleted successor")
        check(blob.keys() == [blob.key(new)], "unexpected S3 inventory after stale cleanup")
        check(before == version(), "stale writer modified the successor row")
        blob.log(f"unchanged (UUID, xmin)={before} stale DELETE=1 successor DELETE=0")
        blob.hot_read(writer, new, 2)


def commit_loss():
    with S3Proxy() as storage, Lab() as lab:
        blob = Blob(lab, "T43 F04")
        address = urlsplit(lab.database_url)
        with Gate(address.hostname, address.port, pg=True) as gate:
            credentials, separator, _ = address.netloc.rpartition("@")
            query = dict(parse_qsl(address.query))
            query.update(sslmode="disable", gssencmode="disable")
            url = address._replace(netloc=f"{credentials}{separator}127.0.0.1:{gate.port}",
                                   query=urlencode(query)).geturl()
            writer = lab.start(DATABASE_URL=url, RUST_LOG="warn", S3_ENDPOINT=storage.endpoint)
            with blob.paused(writer) as (route, streams, object_id):
                with psycopg.connect(lab.direct_url, connect_timeout=5) as barrier:
                    barrier.execute("SET LOCAL statement_timeout = '5s'")
                    barrier.execute("LOCK TABLE registryproxy.objects IN SHARE MODE")
                    route.resume.set()
                    waiting = until(lambda: barrier.execute("""
                        SELECT pending.pid FROM pg_locks pending
                        JOIN pg_locks held USING (pid, database)
                        WHERE pending.database = (SELECT oid FROM pg_database
                                                  WHERE datname = current_database())
                          AND pending.relation = 'registryproxy.objects'::regclass
                          AND pending.mode = 'RowExclusiveLock' AND NOT pending.granted
                          AND held.relation = 'registryproxy.download_leases'::regclass
                          AND held.mode = 'RowExclusiveLock' AND held.granted
                    """).fetchall(), "publication never blocked after lease DELETE")
                    check(len(waiting) == 1, f"unexpected publishing backends {waiting}")
                    dropped = gate.drop_commit(object_id)
                    with psycopg.connect(url, connect_timeout=5) as unrelated:
                        unrelated.execute("SELECT 1")
                    check(not dropped.is_set(), "unrelated COMMIT consumed publication fault")
                check(dropped.wait(TIMEOUT), "publication COMMIT response was not dropped")
                blob.log(f"backend={waiting[0][0]} dropped COMMIT UUID={object_id}")
                blob.finish(route, streams)

            def confirmed():
                log = re.sub(r"\x1b\[[0-9;]*m", "", writer.log.read_text())
                return any(str(object_id) in line and "confirmed=true" in line
                           for line in log.splitlines())

            until(confirmed, "writer did not confirm the committed UUID after response loss")
            until(lambda: not temporary(writer, object_id).exists(), "publication did not finish")
            blob.published(object_id, 1)
            blob.hot_read(writer, object_id, 1)
            key = blob.key(object_id)
            check(storage.count("PutObject", key, status=200) == 1, "unexpected F04 upload count")
            check(storage.count("GetObject", key) >= 1, "no shared read after restart")
            writer.stop()
            witness = blob.key(uuid4())
            lab.s3.put_object(Bucket=lab.bucket, Key=witness, Body=blob.body)
            modified = lab.s3.head_object(Bucket=lab.bucket, Key=witness)["LastModified"]
            until(lambda: time.time() > modified.timestamp() + 2, "witness still protected")
            until(lambda: lab.db("""
                UPDATE registryproxy.maintenance_leases SET next_run_at = 'epoch', next_scan_at = 'epoch'
                WHERE name = 'gc' AND (owner_id IS NULL OR lease_until <= clock_timestamp())
                RETURNING name
            """), "scheduler still busy")
            reader = lab.start(S3_ENDPOINT=storage.endpoint, HA_TEST_PROTECTION_SECS="1",
                               CACHE_GC_INTERVAL="1s", CACHE_RECONCILE_INTERVAL="1s")
            until(lambda: storage.count("DeleteObject", witness, status=204), "scan missed witness")
            until(lambda: lab.db("""
                SELECT 1 FROM registryproxy.maintenance_leases
                WHERE name = 'gc' AND next_scan_at > 'epoch' AND owner_id IS NULL
            """), "reconciliation did not finish")
            get(reader.url, blob.path, blob.body)
            blob.published(object_id, 1)
            check(not storage.count("DeleteObject", key), "published object targeted for deletion")
            blob.log("writer confirmed=true S3 inventory and shared read verified DeleteObject=0")


if __name__ == "__main__":
    for test in (cold_fanout, redirect, same_address, crash_takeover, stale_writer, commit_loss):
        test()
        print(f"PASS {test.__name__}", flush=True)
