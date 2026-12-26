"""Bridge cache integration. Run with the HA lab environment, HA_BINARY set
to ha-runner and PYTHONPATH=tests/ha:tests/bridge.
"""

from contextlib import ExitStack, contextmanager
from http.client import IncompleteRead
import json
import os
import socket
from time import monotonic
from urllib.parse import parse_qsl, urlsplit

from cluster import Blob, FIRST, TIMEOUT, get, until
from fixture import Fixture
from http_matrix import IMAGE, INDEX, LIST, object_headers, published, stream
from lab import Lab
from network import Gate
from outages import PEER_WAIT, S3_WAIT, SQL_WAIT, TOLERANCE
from registry import MANIFEST, digest


class Bridge:
    def __init__(self, lab, fixture):
        self.lab = lab
        self.fixture = fixture
        self.remote = lab.start(CACHE_MODE="none")
        self.primary = fixture.endpoint("A", self.remote.url)
        backup = fixture.endpoint("B", self.remote.url)
        self.config = json.dumps({
            "groups": [{"registries": ["*"], "endpoints": [
                {"address": self.primary.address}, {"address": backup.address},
            ]}],
            "cooldown": "10m",
        })

    def start(self, mode, **env):
        return self.lab.start(CACHE_MODE=mode, TEST_CA=str(self.fixture.ca),
                              BRIDGE_CONFIG=self.config, **env)

    @contextmanager
    def traffic(self, stage, path, route="", origin=0, *, ns=None):
        registry = self.lab.registry
        offset = len(self.fixture.trace)
        before = registry.count("GET", path)
        probes = registry.count("GET", "/v2/")
        started = monotonic()
        try:
            yield
        finally:
            rows = self.fixture.trace[offset:]
            actual = [(r["endpoint"], r["method"], r["path"]) for r in rows]
            calls = registry.count("GET", path) - before
            pings = registry.count("GET", "/v2/") - probes
            print(f"{stage} bridge_GET={len(rows)} order={[r[0] for r in actual]} "
                  f"origin_GET={calls} origin_ping={pings} "
                  f"elapsed_ms={(monotonic() - started) * 1000:.1f}", flush=True)
        assert actual == [(name, "GET", path) for name in route], (stage, actual, route)
        assert calls == origin, (stage, calls, origin)
        if not origin:
            assert not pings, (stage, pings)
        for row in rows:
            assert parse_qsl(row["query"]) == [("ns", ns or urlsplit(registry.url).netloc)], row

    def bypass(self, reader, blob, budget):
        self.primary.add(blob.path, disconnect_at="headers")
        with self.traffic(blob.case + " cut", blob.path, "AB", 1):
            started = monotonic()
            with stream(reader, blob.path, timeout=budget + TOLERANCE + 1) as response:
                elapsed = monotonic() - started
                blob.log(f"bypass pid={reader.pid} HTTP={response.status} headers_ms={elapsed * 1000:.1f}")
                assert response.status == 200 and elapsed <= budget + TOLERANCE, blob.case
                assert response.read() == blob.body, blob.case


@contextmanager
def paused(blob, owner, body=None):
    route = blob.lab.registry.add(blob.path, blob.body if body is None else body,
                                  blob.headers, pause_at=FIRST)
    with ExitStack() as stack:
        stack.callback(route.resume.set)
        streams = blob.prefixes(stack, [owner])
        assert route.paused.wait(TIMEOUT)
        yield route, streams, stack


def settled(writer):
    until(lambda: not any((writer.directory / "tmp").iterdir()), "temporary file retained")


def publication(blob, mode, writer, gets, expected_id=None):
    if mode == "local":
        path = writer.directory / "sha256" / blob.hex
        until(path.is_file, "missing local publication")
        assert path.read_bytes() == blob.body
        blob.upstream(gets)
    else:
        identifier = expected_id or published(blob.lab, "blob", blob.body)
        blob.published(identifier, gets)
        assert blob.keys() == [blob.key(identifier)]
    settled(writer)


def unpublished(blob, leases):
    assert blob.leases() == leases, blob.case
    assert not blob.active() and not blob.keys(), blob.case
    blob.log(f"leases={leases} publications=0 S3_objects=0")


def tags(bridge, mode, writer):
    lab = bridge.lab
    tag = f"/v2/{lab.registry.prefix}/manifests/latest"
    for body, media in ((IMAGE, MANIFEST), (LIST, INDEX)):
        lab.registry.add(tag, body, object_headers(body, media))
        with bridge.traffic(f"{mode} tag {digest(body)}", tag, "A", 1):
            get(writer.url, tag, body)
        if mode == "ha":
            published(lab, "manifest", body)
        else:
            path = writer.directory / "manifests" / "sha256" / digest(body)[7:]
            until(path.is_file, "missing local manifest")


def fanout(mode):
    with Lab() as lab, Fixture() as fixture:
        bridge = Bridge(lab, fixture)
        replicas = [bridge.start(mode) for _ in range(2 if mode == "ha" else 1)]
        writer = replicas[0]
        blob = Blob(lab, mode + " fanout")
        wildcard = blob.path + "?ns=outside.test"
        with bridge.traffic(mode + " wildcard cold", blob.path, "A", 0, ns="outside.test"):
            get(writer.url, wildcard, status=403)
        if mode == "ha":
            until(lambda: not blob.leases(), "rejected wildcard request retained lease")
        clients = replicas * (100 // len(replicas))
        identifier = None
        with bridge.traffic(blob.case, blob.path, "A", 1):
            with paused(blob, writer) as (route, streams, stack):
                streams.extend(blob.prefixes(stack, clients[1:]))
                assert len(streams) == 100 and not route.resume.is_set()
                blob.upstream(1)
                if mode == "ha":
                    [(identifier, owner, live)] = blob.leases()
                    assert live and owner == writer.internal and not blob.active()
                else:
                    assert not (writer.directory / "sha256" / blob.hex).exists()
                blob.log(f"pids={[p.pid for p in replicas]} first_bytes={FIRST} "
                         f"clients_before_EOF={len(streams)}")
                blob.finish(route, streams)
        publication(blob, mode, writer, 1, identifier)
        tags(bridge, mode, writer)
        bridge.remote.stop()
        for reader in replicas:
            with bridge.traffic(f"{mode} offline pid={reader.pid}", blob.path):
                get(reader.url, blob.path, blob.body)
            with bridge.traffic(f"{mode} wildcard hot pid={reader.pid}", blob.path):
                get(reader.url, wildcard, blob.body)
            for body in (IMAGE, LIST):
                path = f"/v2/{lab.registry.prefix}/manifests/{digest(body)}"
                with bridge.traffic(f"{mode} offline manifest pid={reader.pid}", path):
                    get(reader.url, path, body)


def lifecycle(mode):
    with Lab() as lab, Fixture() as fixture:
        bridge = Bridge(lab, fixture)
        writer = bridge.start(mode)
        blob = Blob(lab, mode + " integrity")
        # Keep the first block intact so the digest failure follows HTTP 200.
        bad = blob.body[:-1] + bytes([blob.body[-1] ^ 1])
        with bridge.traffic(blob.case, blob.path, "A", 1):
            with paused(blob, writer, bad) as (route, streams, _):
                route.resume.set()
                try:
                    streams[0].read()
                except (IncompleteRead, ConnectionResetError):
                    pass
                else:
                    raise AssertionError("corrupt blob delivered as complete")
        settled(writer)
        if mode == "ha":
            until(lambda: not blob.leases(), "failed fill retained lease")
            unpublished(blob, [])
        else:
            assert not (writer.directory / "sha256" / blob.hex).exists()

        with bridge.traffic(mode + " retry and detach", blob.path, "A", 1):
            # ExitStack closes the only client before releasing the origin.
            with paused(blob, writer) as (route, streams, _):
                assert not route.resume.is_set() and len(streams) == 1
            publication(blob, mode, writer, 2)
        with bridge.traffic(mode + " detached fill hit", blob.path):
            get(writer.url, blob.path, blob.body)


def independent_remote():
    with Lab() as lab, Fixture() as fixture:
        bridge = Bridge(lab, fixture)
        local = bridge.start("none")
        blob = Blob(lab, "none")
        lab.registry.add(blob.path, blob.body, blob.headers)
        with bridge.traffic("none -> none", blob.path, "AA", 2):
            for _ in range(2):
                get(local.url, blob.path, blob.body)
        bridge.remote.restart(CACHE_MODE="local")
        with bridge.traffic("none -> local cold", blob.path, "A", 1):
            get(local.url, blob.path, blob.body)
        publication(blob, "local", bridge.remote, 3)
        lab.registry.add(blob.path, b"origin offline", status=503)
        with bridge.traffic("none -> local hot", blob.path, "A", 0):
            get(local.url, blob.path, blob.body)


def storage_outage(dependency):
    with Lab() as lab, Fixture() as fixture:
        bridge = Bridge(lab, fixture)
        blob = Blob(lab, dependency)
        pg = dependency == "PG"
        address = urlsplit(lab.database_url if pg else os.environ["S3_ENDPOINT"])
        with Gate(address.hostname, address.port or (5432 if pg else 80)) as gate:
            credentials, sep, _ = address.netloc.rpartition("@")
            target = address._replace(netloc=f"{credentials}{sep}127.0.0.1:{gate.port}").geturl()
            settings = {"DATABASE_URL" if pg else "S3_ENDPOINT": target}
            reader = bridge.start("ha", **settings)
            lab.registry.add(blob.path, blob.body, blob.headers)
            gate.cut()
            if pg:
                bridge.bypass(reader, blob, SQL_WAIT)
            else:
                # A cold miss can acquire a lease and serve verified bytes even
                # when the upload fails. Keep S3 down through lease release.
                bridge.primary.add(blob.path, disconnect_at="headers")
                with bridge.traffic("S3 cold write cut", blob.path, "AB", 1):
                    with blob.paused(reader) as (route, streams, _):
                        blob.finish(route, streams)
                until(lambda: not blob.leases(), "failed upload retained lease")
                settled(reader)
            unpublished(blob, [])
            gate.restore()
            with bridge.traffic(dependency + " refill", blob.path, "B", 1):
                get(reader.url, blob.path, blob.body)
            publication(blob, "ha", reader, 2)
            with bridge.traffic(dependency + " restored", blob.path):
                get(reader.url, blob.path, blob.body)
            if not pg:
                # A fresh replica must bypass an unreadable shared object
                # without invalidating it or starting a second upload.
                other = bridge.start("ha", **settings)
                [(identifier, size)] = blob.active()
                gate.cut()
                bridge.bypass(other, blob, S3_WAIT)
                assert blob.active() == [(identifier, size)] and not blob.leases()
                gate.restore()
                with bridge.traffic("S3 read restored", blob.path):
                    get(other.url, blob.path, blob.body)
                publication(blob, "ha", other, 3, identifier)


def peer_outage():
    with Lab() as lab, Fixture() as fixture, socket.socket() as listener:
        bridge = Bridge(lab, fixture)
        blob = Blob(lab, "peer")
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
        with Gate("127.0.0.1", port) as gate:
            advertised = f"http://127.0.0.1:{gate.port}"
            listener.close()
            writer = bridge.start("ha", INTERNAL_PORT=str(port), ADVERTISE_ADDR=advertised)
            reader = bridge.start("ha")
            with paused(blob, writer) as (route, streams, stack):
                [(identifier, owner, live)] = blob.leases()
                assert live and owner == advertised
                assert [row["endpoint"] for row in fixture.trace] == ["A"]
                blob.upstream(1)
                # Replace only future requests while the owner's response stays blocked.
                lab.registry.add(blob.path, blob.body, blob.headers)
                gate.cut()
                bridge.bypass(reader, blob, PEER_WAIT)
                unpublished(blob, [(identifier, advertised, True)])
                gate.restore()
                with bridge.traffic("peer restored before EOF", blob.path):
                    streams.extend(blob.prefixes(stack, [reader]))
                    assert not route.resume.is_set()
                    blob.finish(route, streams)
            publication(blob, "ha", writer, 2, identifier)
            with bridge.traffic("peer published hit", blob.path):
                get(reader.url, blob.path, blob.body)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Enable Python assertions")
    independent_remote()
    for mode in ("local", "ha"):
        fanout(mode)
        lifecycle(mode)
    for dependency in ("PG", "S3"):
        storage_outage(dependency)
    peer_outage()
    print("PASS Bridge cache", flush=True)
