"""T62 / Q7 process drain, F09 restart and startup/error log checks."""

from contextlib import ExitStack, closing
from http.client import HTTPConnection, IncompleteRead
import os
from select import select
import signal
import socket
import subprocess
import time
from urllib.parse import urlsplit
from uuid import uuid4

if __package__:
    from .cluster import FIRST, Blob, check, get, receive, send, until
    from .lab import Lab, Process
    from .network import Gate
    from .upload import S3Proxy
else:
    from cluster import FIRST, Blob, check, get, receive, send, until
    from lab import Lab, Process
    from network import Gate
    from upload import S3Proxy


DEADLINE = 30
TOLERANCE = 1


def status(process, path, headers=None):
    with closing(HTTPConnection(urlsplit(process.url).netloc, timeout=2)) as connection:
        connection.request("GET", path, headers=headers or {})
        with connection.getresponse() as response:
            return response.status


def probes(process, ready=200):
    for path, expected in (("/readyz", ready), ("/healthz", 200)):
        actual = status(process, path)
        check(actual == expected, f"pid={process.pid} {path} HTTP {actual}, expected {expected}")


def terminate(lab, process: Process):
    probes(process)
    rejected = Blob(lab, "T62 admission")
    lab.registry.add(rejected.path, rejected.body, rejected.headers)
    started = time.monotonic()
    os.kill(process.pid, signal.SIGTERM)
    until(lambda: status(process, "/readyz") == 503, "missing drain marker", timeout=3)
    probes(process, 503)
    for path in (rejected.path, "/v2/"):
        check(status(process, path) == 503, f"accepted {path} during drain")
    rejected.upstream(0)
    check(not rejected.leases() and not rejected.active(), "new fill during drain")
    print(f"T62 pid={process.pid} SIGTERM ready=503 health=200 admission=503", flush=True)
    return started


def wait_exit(process: Process, started, *, stalled=False):
    limit = DEADLINE + TOLERANCE if stalled else 15
    try:
        code = process._child.wait(timeout=max(0, started + limit - time.monotonic()))
    except subprocess.TimeoutExpired:
        process.kill()
        raise TimeoutError(f"pid={process.pid} exceeded {limit}s after SIGTERM") from None
    elapsed = time.monotonic() - started
    print(f"T62 pid={process.pid} exit={code} elapsed={elapsed:.3f}s limit={limit}s", flush=True)
    check(code == 0 and elapsed <= limit, "unclean or late shutdown")
    if stalled:
        check(elapsed >= DEADLINE - TOLERANCE, "abandoned stalled tasks before the deadline")


def internal_reader(stack, process, blob, object_id):
    stream = receive(stack, send(stack, process.internal, blob.internal(object_id)))
    check(stream.read(FIRST) == blob.body[:FIRST], "incorrect internal prefix")
    return stream


def short_download():
    with Lab() as lab:
        owner = lab.start()
        blob = Blob(lab, "T62 short")
        with blob.paused(owner) as (route, streams, object_id), ExitStack() as stack:
            streams.append(internal_reader(stack, owner, blob, object_id))
            connection = stack.enter_context(closing(HTTPConnection(urlsplit(owner.url).netloc, timeout=5)))
            connection.request("GET", "/v2/")
            with connection.getresponse() as response:
                check(response.status == 200 and response.read() == b"{}", "initial ping failed")
            original = connection.sock
            check(original is not None, "connection was not reusable")
            socket_copy = stack.enter_context(closing(original.dup()))
            started = terminate(lab, owner)
            last = Blob(lab, "T62 keepalive")
            lab.registry.add(last.path, last.body, last.headers)
            connection.request("GET", last.path)
            check(connection.sock is original, "client opened a second connection")
            with connection.getresponse() as response:
                check(response.status == 200 and response.read() == last.body, "draining keepalive failed")
                check(response.getheader("Connection", "").lower() == "close", "missing connection close")
            check(socket_copy.recv(1) == b"", "drained connection remained open")
            last.upstream(1)
            check(not last.leases() and not last.active() and not last.keys(),
                  "draining request triggered a fill")
            print("T62 keepalive HTTP 200 Connection: close, fills=0", flush=True)
            streams.append(internal_reader(stack, owner, blob, object_id))
            blob.finish(route, streams)
            wait_exit(owner, started)
        blob.published(object_id, 1)
        blob.hot_read(owner, object_id, 1)
        get(owner.internal, blob.internal(object_id), status=404)


def disconnected_clients():
    with S3Proxy() as storage, Lab() as lab:
        owner = lab.start(S3_ENDPOINT=storage.endpoint)
        blob = Blob(lab, "T62 disconnected")
        route = lab.registry.add(blob.path, blob.body, blob.headers, pause_at=FIRST)
        try:
            with ExitStack() as clients:
                blob.prefixes(clients, [owner, owner])
                check(route.paused.wait(5), "origin did not pause before disconnect")
                leases = blob.leases()
                check(len(leases) == 1 and leases[0][1:] == (owner.internal, True),
                      "missing owner lease before disconnect")
                object_id = leases[0][0]
            with storage.pause("PutObject", key=blob.key(object_id)) as upload:
                started = terminate(lab, owner)
                route.resume.set()
                upload.wait(10)
                probes(owner, 503)
                check(not blob.active(), "published before PUT completed")
            wait_exit(owner, started)
        finally:
            route.resume.set()
        blob.published(object_id, 1)
        check(storage.count("PutObject", blob.key(object_id), status=200) == 1,
              "expected one successful background PUT")


def replay(owner, blob, old):
    address = owner.internal
    owner.restart()
    probes(owner)
    check(owner.internal == address, "internal origin changed across restart")
    get(address, blob.internal(old), status=404)
    leases = blob.leases()
    if leases:
        check(leases[0][:2] == (old, address), "unexpected lease after restart")
        if leases[0][2]:
            blob.expire(old)
    with blob.paused(owner) as (route, streams, new), ExitStack() as stack:
        check(new != old, "reused UUID after SIGTERM")
        get(address, blob.internal(old), status=404)
        removed = blob.lab.db("""
            DELETE FROM registryproxy.download_leases WHERE digest = %s AND object_id = %s
            RETURNING object_id
        """, (blob.hex, old))
        check(not removed and blob.leases() == [(new, address, True)], "stale cleanup won")
        streams.append(internal_reader(stack, owner, blob, new))
        blob.log(f"F09 address={address} old={old} HTTP 404 new={new} HTTP 200")
        blob.finish(route, streams)
    blob.published(new, 2)


def stalled_downloads():
    with Lab() as lab:
        owner = lab.start()
        first = Blob(lab, "T62 stalled A")
        second = Blob(lab, "T62 stalled B")
        with ExitStack() as stack:
            _, streams, old = stack.enter_context(first.paused(owner))
            _, other, _ = stack.enter_context(second.paused(owner))
            streams.extend(other)
            streams.append(internal_reader(stack, owner, first, old))
            idle = stack.enter_context(closing(HTTPConnection(urlsplit(owner.url).netloc, timeout=3)))
            idle.request("GET", "/v2/")
            with idle.getresponse() as ping:
                check(ping.status == 200 and ping.read() == b"{}", "idle connection setup failed")
            check(idle.sock is not None, "expected a persistent connection")
            started = terminate(lab, owner)
            remaining = started + DEADLINE - TOLERANCE - time.monotonic()
            readable, _, _ = select(streams, [], [], max(0, remaining))
            check(not readable, "public or internal stream closed before the shared deadline")
            wait_exit(owner, started, stalled=True)
            check(idle.sock.recv(1) == b"", "idle connection stayed open after deadline")
            for stream in streams:
                try:
                    extra = stream.read()
                except IncompleteRead as error:
                    extra = error.partial
                except ConnectionResetError:
                    extra = b""
                check(not extra, "received bytes beyond the origin barrier")
            for blob in (first, second):
                blob.upstream(1)
                check(not blob.active() and not blob.keys(), "published a partial download")
        replay(owner, first, old)


def check_log(process, marker, offset=0):
    output = process.log.read_bytes()[offset:]
    check(marker.encode() not in output, f"credential sentinel in pid={process.pid} output")
    check(output, f"missing output from pid={process.pid}")
    return output


def dependency_failures():
    with Lab() as lab:
        database = urlsplit(lab.database_url)
        endpoint = urlsplit(os.environ["S3_ENDPOINT"])
        marker = uuid4().hex
        with Gate(database.hostname, database.port) as gate:
            gate.cut()
            dsn = database._replace(netloc=f"user:{marker}@127.0.0.1:{gate.port}").geturl()
            proxy = lab.start(wait_for_schema=False, DATABASE_URL=dsn, RUST_LOG="warn")
            probes(proxy)
            blob = Blob(lab, "T62 PG unavailable")
            lab.registry.add(blob.path, blob.body, blob.headers)
            get(proxy.url, blob.path, blob.body)
            blob.upstream(1)
            probes(proxy)
            proxy.stop()
            check_log(proxy, marker)

        with Gate(endpoint.hostname, endpoint.port) as gate:
            gate.cut()
            proxy = lab.start(
                S3_ENDPOINT=f"http://127.0.0.1:{gate.port}", RUST_LOG="warn",
                AWS_ACCESS_KEY_ID="key" + marker, AWS_SECRET_ACCESS_KEY="secret" + marker,
            )
            probes(proxy)
            blob = Blob(lab, "T62 S3 unavailable")
            with blob.paused(proxy) as (route, streams, object_id):
                blob.finish(route, streams)
            until(lambda: not blob.leases(), "failed PUT retained lease")
            check(not blob.active(), "published after failed PUT")
            blob.upstream(1)
            probes(proxy)
            check(str(object_id).encode() in check_log(proxy, marker), "missing upload error UUID")
            offset = proxy.log.stat().st_size
            location = f"http://127.0.0.1:{gate.port}/object?X-Amz-Signature={marker}"
            lab.registry.add(blob.path, b"", {"Location": location}, status=307)
            with closing(HTTPConnection(urlsplit(proxy.url).netloc, timeout=5)) as client:
                client.request("GET", blob.path, headers={"Authorization": "Bearer " + marker})
                with client.getresponse() as response:
                    check(response.status == 502, "failed redirect should return 502")
                    check(marker.encode() not in response.read(), "signed URL in gateway response")
            blob.upstream(2)
            probes(proxy)
            check_log(proxy, marker, offset)
            proxy.stop()
            check_log(proxy, marker)


def modes_and_errors():
    with Lab() as lab:
        for mode in ("none", "local"):
            proxy = lab.start(CACHE_MODE=mode)
            probes(proxy)
            get(proxy.url, "/v2/", b"{}")
            try:
                with socket.create_connection(("127.0.0.1", urlsplit(proxy.internal).port), timeout=2):
                    raise AssertionError(f"{mode} opened the internal listener")
            except ConnectionRefusedError:
                pass
            proxy.stop()
            print(f"T62 {mode} internal connection refused", flush=True)

        marker = uuid4().hex
        defaults = dict(
            CACHE_MODE="ha", DATABASE_URL=lab.database_url, ADVERTISE_ADDR=proxy.internal,
            INTERNAL_PORT=str(urlsplit(proxy.internal).port), S3_ENDPOINT=os.environ["S3_ENDPOINT"],
        )
        invalid = {
            "CACHE_MODE": "invalid",
            "INTERNAL_PORT": str(urlsplit(proxy.url).port),
            "ADVERTISE_ADDR": f"http://user:{marker}@127.0.0.1",
            "DATABASE_URL": f"postgres://user:{marker}@127.0.0.1:0/db",
            "S3_ENDPOINT": f"http://user:{marker}@127.0.0.1",
        }
        for field, value in invalid.items():
            offset = proxy.log.stat().st_size
            try:
                proxy.restart(**(defaults | {field: value}))
            except RuntimeError:
                code = proxy._child.returncode
                check(code is not None and code > 0, f"{field} did not exit with a startup error")
            else:
                raise AssertionError(f"accepted invalid {field}")
            output = check_log(proxy, marker, offset)
            check(field.encode() in output, f"startup error did not identify {field}")
            print(f"T62 invalid {field} exit={code} sentinel absent", flush=True)


if __name__ == "__main__":
    for test in (modes_and_errors, short_download, disconnected_clients, stalled_downloads,
                 dependency_failures):
        test()
        print(f"PASS T62/Q7 {test.__name__}", flush=True)
