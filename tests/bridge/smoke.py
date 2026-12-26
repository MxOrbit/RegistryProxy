"""Run with python3 tests/bridge/smoke.py. Only opens ephemeral loopback ports."""

from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
from http.client import IncompleteRead, RemoteDisconnected
import socket
import ssl

if __package__:
    from .fixture import Fixture, basic
else:
    from fixture import Fixture, basic


REGISTRY_NAMES = ("registry-1.docker.io", "ghcr.io", "quay.io", "auth.docker.io")


def check_tls(f, front, pool, extra_sans):
    gate = front.block_tls()
    pending = pool.submit(f.request, front, "/v2/")
    assert gate.paused.wait(5) and front.connections == 1
    assert not pending.done() and not f.trace
    gate.resume.set()
    assert pending.result(5)[2] == b"{}"
    context = ssl.create_default_context(cafile=f.ca)
    # Connect to loopback even when validating a public hostname as the SNI.
    for name in ("localhost", *extra_sans):
        with socket.create_connection(("127.0.0.1", front.server_port), timeout=5) as sock:
            with context.wrap_socket(sock, server_hostname=name) as tls:
                names = {value for _, value in tls.getpeercert()["subjectAltName"]}
                assert names == {"localhost", "127.0.0.1", *extra_sans}


def check_auth(f, source, identities):
    challenge = f'Bearer realm="{source.url}/token",service="registry"'
    source.add("/v2/", headers={"WWW-Authenticate": challenge}, status=401)
    source.add("/token", status=403)
    source.add("/token", b'{"token":"test-only"}', identity="exchange")
    status, headers, _ = f.request(source, "/v2/")
    assert status == 401 and headers["WWW-Authenticate"] == challenge
    assert f.request(source, "/token", headers={"Authorization": "Basic unexpected"})[0] == 403
    status, _, data = f.request(source, "/token?service=registry&sig=sentinel", headers={
        "Authorization": identities["exchange"], "Cookie": "secret=sentinel",
    })
    assert status == 200 and data == b'{"token":"test-only"}'
    source.add("/private", b"ok", identity="origin")
    assert f.request(source, "/private", headers={"Authorization": identities["origin"]})[2] == b"ok"
    assert [r["identity"] for r in f.trace[-4:]] == ["anonymous", "unknown", "exchange", "origin"]


def check_proxy(f, a, b, backend, pool, auth):
    body = b"0123456789"
    path = "/v2/test/blobs/sha256:" + sha256(body).hexdigest()
    query = "ns=registry.test%3A5000&n=1&last=a%2fb&ns=second"
    gate = backend.add(path, body, {"ETag": '"abc"'}, pause_at=3)
    headers = {"Authorization": auth, "Range": "bytes=0-9", "If-Range": '"abc"'}
    with f.stream(a, path + "?" + query, headers=headers) as response:
        assert gate.paused.wait(5) and backend.wait_count("GET", path, 1)
        assert response.status == 200 and response.read(3) == body[:3]
        assert [r["endpoint"] for r in f.trace[-2:]] == ["A", "backend"]
        for row in f.trace[-2:]:
            assert row["query"] == query and row["identity"] == "bridge"
            assert row["headers"]["range"] == "bytes=0-9" and row["headers"]["if-range"] == '"abc"'
        assert b.count("GET", path) == 0
        status, head, data = f.request(a, path, "HEAD")
        assert status == 200 and head["ETag"] == '"abc"' and data == b""
        gate.resume.set()
        assert response.read() == body[3:]

    delayed = b.add(path, b"busy", {"Retry-After": "2"}, status=429, pause_at="headers")
    pending = pool.submit(f.request, b, path)
    assert delayed.paused.wait(5) and not pending.done()
    b.add(path, b"ready", {"Transfer-Encoding": "chunked"})
    assert f.request(b, path)[2] == b"ready"
    delayed.resume.set()
    status, headers, data = pending.result(5)
    assert status == 429 and headers["Retry-After"] == "2" and data == b"busy"

    a.add(path, disconnect_at="headers")
    try:
        f.request(a, path)
    except RemoteDisconnected:
        pass
    else:
        raise AssertionError("expected disconnect before status line")
    a.clear(path)

    for hop in (a, backend):
        if hop is a:
            a.forward(path, disconnect_at=4)
        else:
            backend.add(path, body, disconnect_at=4)
        try:
            f.request(a, path)
        except IncompleteRead as error:
            assert error.partial == body[:4]
        else:
            raise AssertionError("truncated transfer reported success")
        hop.clear(path)
    assert a.count("HEAD", path) == backend.count("HEAD", path) == 1
    assert a.count("GET", path) == 4 and backend.count("GET", path) == 3
    assert b.count("GET", path) == 2


def run(extra_sans=()):
    identities = {"bridge": basic("front", "sentinel"), "exchange": basic("source", "sentinel"),
                  "origin": "Bearer test-only"}
    with ThreadPoolExecutor(2) as pool, Fixture(identities=identities, extra_sans=extra_sans) as f:
        ca = f.ca
        fingerprint = sha256(ca.read_bytes()).hexdigest()
        backend = f.source("backend", tls=False)
        a = f.endpoint("A", backend.url)
        b = f.endpoint("B")
        source = f.source("source")
        check_tls(f, a, pool, extra_sans)
        check_auth(f, source, identities)
        check_proxy(f, a, b, backend, pool, identities["bridge"])
        for secret in (*identities.values(), "sentinel", "unexpected", "test-only"):
            assert secret not in repr(f.trace)
        assert len(f.trace) == 17
    assert not ca.exists()
    print(f"PASS ca={fingerprint[:12]} extra_sans={len(extra_sans)} requests={len(f.trace)} truncated=2")
    return fingerprint


if __name__ == "__main__":
    first = run(REGISTRY_NAMES)
    second = run()
    assert first != second
