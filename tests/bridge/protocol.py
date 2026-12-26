"""Exercise one-hop provenance, loop handling and identity isolation over TLS."""

import json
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


if __name__ == "__main__":
    provenance()
    loops()
    isolation()
