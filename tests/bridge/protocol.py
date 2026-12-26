"""Exercise one-hop provenance, loop handling and identity isolation over TLS."""

from fixture import Fixture, basic
from lab import Lab


HOP = "X-RegistryProxy-Bridge"
RESULT = "X-RegistryProxy-Result"
CATALOG = "/v2/_catalog"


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


if __name__ == "__main__":
    provenance()
