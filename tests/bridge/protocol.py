"""Exercise one-hop provenance, loop handling and identity isolation over TLS."""

import json
import socket
import sys
from time import monotonic
from pathlib import Path
from urllib.parse import urlsplit

from fixture import Fixture, basic
from lab import Lab


HOP = "X-RegistryProxy-Bridge"
RESULT = "X-RegistryProxy-Result"
CATALOG = "/v2/_catalog"


def groups(*addresses):
    return json.dumps({"groups": [{"endpoints": [{"address": addr} for addr in addresses]}]})


def provenance():
    identities = {"peer": basic("remote", "pass")}
    with Lab() as lab, Fixture(identities=identities) as f:
        source = f.source("source")
        remote = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca), UPSTREAM=source.address,
                           AUTH_MODE="basic", AUTH_USER="remote", AUTH_PASS="pass")
        endpoint = f.endpoint("remote", remote.url)
        auth = {"Authorization": identities["peer"]}
        hop = {**auth, HOP: "1", RESULT: "entry"}
        source.add(CATALOG, b"denied", {RESULT: "unsupported", HOP: "1"}, 403)
        for header, suffix, status, result in [
            ({HOP: "1"}, "", 401, "entry"),
            (hop, "?ns=denied.test", 403, "unsupported"),
            (hop, "", 403, "origin"),
            (auth, "", 403, None),
        ]:
            code, headers, _ = f.request(endpoint, CATALOG + suffix, headers=header)
            assert (code, headers.get(RESULT)) == (status, result), (code, headers)
            assert HOP not in headers
        logs = remote.log.read_text()
        assert logs.count("target_not_allowed") == 1 and logs.count("upstream_denied") == 1
        assert "denied.test" not in logs
        source.add(CATALOG, b"failed", {RESULT: "entry"}, 503)
        code, headers, _ = f.request(endpoint, CATALOG, headers=hop)
        assert (code, headers[RESULT]) == (503, "origin")
        source.add(CATALOG, disconnect_at="headers")
        code, headers, _ = f.request(endpoint, CATALOG, headers=hop)
        assert (code, headers[RESULT]) == (502, "transport")
        rows = [r for r in f.trace if r["endpoint"] == "source"]
        assert len(rows) == 4 and all(r["identity"] == "anonymous" for r in rows)
        assert all(not {HOP.lower(), RESULT.lower()}.intersection(r["headers"]) for r in rows)
        print("PASS TLS provenance: entry=401 unsupported=403 origin=403/503 transport=502",
              "peer=6 origin=4 forwarded_internal=0")


def loops():
    with Lab() as lab, Fixture() as f:
        a = f.endpoint("A")
        b = f.endpoint("B")
        opts = dict(TEST_CA=str(f.ca), CACHE_MODE="none")
        first = lab.start(**opts, BRIDGE_CONFIG=groups(a.address))
        second = lab.start(**opts, BRIDGE_CONFIG=groups(a.address))
        a.backend = urlsplit(first.url).netloc
        b.backend = urlsplit(second.url).netloc
        a.forward(CATALOG)
        b.forward(CATALOG)
        for address in [a.address, b.address]:
            first.restart(BRIDGE_CONFIG=groups(address))
            before = len(f.trace)
            status, headers, _ = f.request(first, CATALOG)
            assert status == 502 and RESULT not in headers, status
            assert len(f.trace) == before + 1
        print("PASS self / mutual loops: 1 attempt each")


def isolation():
    identity = basic("bridge", "secret-marker")
    with Lab() as lab, Fixture(identities={"peer": identity}) as f:
        source = f.source("source")
        remote = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca), UPSTREAM=source.address,
                           AUTH_MODE="basic", AUTH_USER="bridge", AUTH_PASS="secret-marker")
        a = f.endpoint("A", remote.url)
        third = f.endpoint("third")
        client = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca), UPSTREAM=source.address,
                           BRIDGE_CONFIG=groups(a.address),
                           BRIDGE_AUTH=json.dumps({"default": {"username": "bridge",
                                                              "password": "secret-marker"}}))
        source.add(CATALOG, b"ok", {RESULT: "entry", HOP: "1"})
        status, headers, data = f.request(client, CATALOG, headers={"Authorization": "Bearer wrong"})
        assert status == 200 and data == b"ok" and RESULT not in headers and HOP not in headers
        assert [(r["endpoint"], r["identity"]) for r in f.trace] == [("A", "peer"), ("source", "anonymous")]
        for status, fields in [
            (307, {RESULT: "origin", "Location": third.url + "/other"}),
            (401, {"WWW-Authenticate": "Basic", RESULT: "entry"}),
            (502, {RESULT: "bogus"}),
            (503, {}),
            (403, [(RESULT, "unsupported"), (RESULT, "origin")]),
        ]:
            a.add(CATALOG, b"secret-marker", fields, status)
            code, headers, data = f.request(client, CATALOG)
            assert code == 502, (status, code)
            assert all(name not in headers for name in (RESULT, HOP, "Location", "WWW-Authenticate"))
            assert b"secret-marker" not in data
        assert third.connections == 0 and source.count("GET", CATALOG) == 1
        for process in (client, remote):
            logs = Path(process.log).read_text()
            assert "secret-marker" not in logs and identity not in logs
        print("PASS ignored redirects, untrusted markers, challenges and secrets; third=0")


def origin_stall():
    names = ["ghcr.io", "registry-1.docker.io"]
    with Lab() as lab, Fixture(extra_sans=names) as f:
        sources = [f.source("first"), f.source("second")]
        peers = []
        for source in sources:
            source.add(CATALOG, b"ok")
            app = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca),
                            TEST_RESOLVE=json.dumps(dict.fromkeys(names, source.address)))
            peers.append(f.endpoint("AB"[len(peers)], app.url))
        client = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca),
                           BRIDGE_CONFIG=groups(*(peer.address for peer in peers)))
        gate = sources[0].add(CATALOG, b"ok", pause_at="headers")
        start = monotonic()
        try:
            assert f.request(client, CATALOG + "?ns=docker.io", timeout=20)[2] == b"ok"
            assert gate.paused.is_set()
        finally:
            gate.resume.set()
        sources[0].add(CATALOG, b"ok")
        assert f.request(client, CATALOG + "?ns=ghcr.io")[2] == b"ok"
        order = [r["endpoint"] for r in f.trace]
        print("origin stall", round(monotonic() - start, 3), order, flush=True)
        assert order == ["A", "first", "B", "second", "A", "first"]


def origin_errors():
    names = ["ghcr.io", "quay.io"]
    with Lab() as lab, Fixture(extra_sans=names) as f:
        first, second = f.source("first"), f.source("second")
        peers = []
        for source in [first, second]:
            app = lab.start(CACHE_MODE="local", TEST_CA=str(f.ca),
                            TEST_RESOLVE=json.dumps(dict.fromkeys(names, source.address)))
            peers.append(f.endpoint("AB"[len(peers)], app.url))
        client = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca), UPSTREAM="ghcr.io",
                           BRIDGE_CONFIG=groups(*(peer.address for peer in peers)))
        path = "/v2/example/image/manifests/latest"
        error = b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}'
        first.add(path, error, {"Content-Type": "application/json", RESULT: "unsupported"}, 404)
        code, headers, data = f.request(client, path)
        assert (code, headers["Content-Type"], data) == (404, "application/json", error)
        assert RESULT not in headers
        first.add(path, b"corrupt", {"Content-Type": "application/json",
                                     "Docker-Content-Digest": "sha256:" + "0" * 64})
        second.add(path, b"ok")
        assert f.request(client, path)[2] == b"ok"
        first.add(path, b"other")
        assert f.request(client, path + "?ns=quay.io")[2] == b"other"
        assert [r["endpoint"] for r in f.trace if r["endpoint"] in "AB"] == list("AABA")
        print("PASS OCI error preserved, corrupt manifest failure scoped to registry")


def canonical_peers():
    with Lab() as lab, Fixture() as f, Fixture(bind="::1", extra_sans=["private.test"]) as v6:
        source = v6.source("source")
        source.add(CATALOG, b"allowed")
        remote = lab.start(CACHE_MODE="none", TEST_CA=str(v6.ca), UPSTREAM="PrIvAtE.Test:443",
                           TEST_RESOLVE=json.dumps({"private.test":source.address}),
                           BLOCKED_UA="excluded", ROUTES=json.dumps({
                               "v6":f"[0:0:0:0:0:0:0:1]:{source.server_port}"}))
        peer = f.endpoint("A", remote.url)
        backup = f.endpoint("B")
        config = json.loads(groups(peer.address, backup.address))
        config["groups"][0]["registries"] = ["private.test",source.address]
        local = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca), BRIDGE_CONFIG=json.dumps(config))
        assert f.request(local, "/v2/")[0] == 200
        assert f.request(local, CATALOG)[0] == 403
        assert f.request(local, CATALOG + "?ns=invalid%2Fprivate-marker")[0] == 403
        assert f.request(local, CATALOG)[0] == 403
        logs = local.log.read_text()
        assert logs.count("no_matching_bridge_group") == 1
        assert logs.count("invalid_registry_host") == 1 and "private-marker" not in logs
        assert not f.trace
        private = CATALOG+"?ns=PRIVATE.TEST:443"
        assert f.request(local, private, headers={"User-Agent":"excluded"})[0] == 404
        for ns in ["private.test", source.address]:
            assert f.request(local, CATALOG+"?ns="+ns)[2] == b"allowed"
        assert len(v6.trace) == 2 and backup.connections == 0
        print("PASS :443, IPv6, unscoped ping and remote UA rejection; backup=0")


def diagnostics():
    with Lab() as lab, Fixture() as f, socket.socket() as unused:
        unused.bind(("127.0.0.1",0))
        endpoint = f.endpoint("wrong-certificate")
        for address, reason in [
            ("wrong.test", "TLS handshake failed"),
            ("absent.invalid.", "DNS resolution or connection failed"),
            (f"127.0.0.1:{unused.getsockname()[1]}", "connection refused"),
        ]:
            # macOS drops SYNs to a bound, non-listening port. Release it to get ECONNREFUSED.
            if sys.platform == "darwin" and reason == "connection refused":
                unused.close()
            client = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca), RUST_LOG="warn",
                               TEST_RESOLVE=json.dumps({"wrong.test":endpoint.address}),
                               BRIDGE_AUTH=json.dumps({"default":{"username":"peer","password":"hidden-sentinel"}}),
                               BRIDGE_CONFIG=groups(address))
            code, headers, body = f.request(client, CATALOG)
            client.stop()
            logs = client.log.read_text()
            assert code == 502 and "bridge candidates exhausted" in logs and reason in logs, reason
            for secret in ("hidden-sentinel",basic("peer","hidden-sentinel")):
                assert secret not in logs + headers.as_string() and secret.encode() not in body
            print("PASS diagnostics",reason)


if __name__ == "__main__":
    canonical_peers()
    diagnostics()
    provenance()
    loops()
    isolation()
    origin_errors()
    origin_stall()
