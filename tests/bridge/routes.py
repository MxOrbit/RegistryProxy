"""Exercise two candidate RegistryProxy layers through loopback TLS fronts.

Run python3 tests/bridge/routes.py with the HA lab environment, HA_BINARY
pointing to ha-runner and PYTHONPATH=tests/ha:tests/bridge.
"""

from collections import Counter
import json
from time import sleep
from urllib.parse import parse_qsl, unquote_plus, urlencode

from fixture import Fixture, basic
from lab import Lab
from registry import MANIFEST, digest


HOP = "x-registryproxy-bridge"
RESULT = "x-registryproxy-result"
HUB = "registry-1.docker.io"
GHCR = "ghcr.io"
QUAY = "quay.io"
NAMES = (HUB, "docker.io", "auth.docker.io", GHCR, QUAY, "harbor.test", "outside.test")
INDEX = "application/vnd.oci.image.index.v1+json"
IMAGE = b'{"schemaVersion":2,"config":{},"layers":[]}'
LIST = b'{"schemaVersion":2,"manifests":[]}'
PEER_LOGINS = {"A": "default", "B": "second", "C": "third", "D": "fourth", "E": "anonymous"}
ORDER = (("AB", None), ("C", ["docker.io", GHCR]), ("D", ["*"]))


def credential(name):
    return {"username": name, "password": "sentinel-" + name}


def entry(name):
    if name == "anonymous":
        return {"AUTH_MODE": "noauth"}
    return {"AUTH_MODE": "basic", "AUTH_USER": name, "AUTH_PASS": credential(name)["password"]}


def check_query(raw, registry, business):
    selectors = []
    fields = []
    for field in raw.split("&"):
        key, _, value = field.partition("=")
        if unquote_plus(key) == "ns":
            selectors.append(unquote_plus(value))
        else:
            fields.append(field)
    if registry == HUB and selectors == ["docker.io"]:
        selectors = [HUB]
    assert selectors == [registry] and "&".join(fields) == business, (registry, business, raw)


class Routes:
    def __init__(self, lab, f, identities):
        self.f = f
        self.identities = identities
        self.private = f.source("harbor")
        self.harbor = f"harbor.test:{self.private.server_port}"
        self.trap = f.endpoint("forbidden")
        self.sources = {}
        self.peers = {}
        for name, login in PEER_LOGINS.items():
            source = f.source("source-" + name)
            self.sources[name] = source
            account = credential("origin-" + name)
            account["trustedrealms"] = [source.url]
            auth_file = f.ca.parent / f"upstream-{name}.json"
            accounts = {HUB: account, QUAY: account, self.harbor: account}
            # Keep A anonymous on GHCR for unmodified registry denials.
            if name in "BC":
                accounts[GHCR] = account
            auth_file.write_text(json.dumps(accounts))
            for token_path in ("/token", "/exchange"):
                source.add(token_path, status=403)
                source.add(token_path, json.dumps({"token": "sentinel-token-" + name}),
                           identity="origin-" + name)
            routes = {} if name == "B" else {"private": self.harbor}
            remote = lab.start(**self.settings(source), **entry(login), UPSTREAM=QUAY,
                               ROUTES=json.dumps(routes), UPSTREAM_AUTH_FILE=str(auth_file))
            self.peers[name] = f.endpoint(name, remote.url)

        # A local registry request or Docker token exchange must be observable even
        # if a regression accidentally bypasses the configured bridge.
        self.app = lab.start(**self.settings(self.trap), **entry("client"), UPSTREAM=GHCR,
                             ROUTES=json.dumps({"custom": QUAY}), **self.config(*ORDER))
        self.local = f.endpoint("local", self.app.url)
        assert not f.trace

    def settings(self, source):
        addresses = dict.fromkeys(NAMES, source.address)
        addresses["harbor.test"] = self.private.address
        addresses["outside.test"] = addresses["auth.docker.io"] = self.trap.address
        return dict(TEST_CA=str(self.f.ca), TEST_RESOLVE=json.dumps(addresses),
                    AUTH_URL=source.url, CACHE_MODE="none", MODE="route")

    def config(self, *groups, cooldown="30s"):
        # Without a default, E is anonymous and every other endpoint is explicit.
        anonymous = any("E" in names for names, _ in groups)
        auth = {}
        entries = []
        for names, registries in groups:
            group = {"endpoints": []}
            if registries is not None:
                group["registries"] = registries
            for name in names:
                endpoint = {"address": self.peers[name].address}
                login = PEER_LOGINS[name]
                if login != "anonymous":
                    ref = name if anonymous else login
                    auth[ref] = credential(login)
                    if ref != "default":
                        endpoint["authRef"] = ref
                group["endpoints"].append(endpoint)
            entries.append(group)
        return dict(BRIDGE_CONFIG=json.dumps({"groups": entries, "cooldown": cooldown}),
                    BRIDGE_AUTH=json.dumps(auth))

    def request(self, target, route, *, registry=GHCR, stopped="", business="", method="GET",
                headers=None, login="client", status=200, body=None, expect=None,
                bearer=False, redirect=False):
        sent = dict(headers or {})
        if login != "anonymous":
            sent["Authorization"] = self.identities[login]
        start = len(self.f.trace)
        code, response, data = self.f.request(self.local, target, method, sent)
        trace = self.f.trace[start:]
        observed = [(r["endpoint"], r["identity"], r["method"], r["path"]) for r in trace]
        label = (method, target, code, observed)
        assert code == status, label
        assert HOP not in response and RESULT not in response and "Location" not in response, label
        assert ("WWW-Authenticate" in response) == (code == 401), label
        wire = response.as_bytes() + data
        assert b"sentinel-" not in wire and all(v.encode() not in wire for v in self.identities.values())
        if body is not None:
            assert data == body, label
        for key, value in (expect or {}).items():
            assert response.get_all(key) == [value], (key, label)

        path = target.partition("?")[0]
        expected = [("local", login, method, path)]
        if registry == HUB and path.count("/") == 4:
            path = path.replace("/v2/", "/v2/library/", 1)
        for name in route:
            expected.append((name, PEER_LOGINS[name], method, path))
            if name in stopped:
                continue
            source = "harbor" if registry == self.harbor else "source-" + name
            if registry != HUB and path != "/v2/_catalog":
                expected.append((source, "anonymous", "GET", "/v2/"))
            if registry != HUB:
                expected.append((source, "anonymous", method, path))
            if registry == self.harbor:
                expected.append((source, "origin-" + name, method, path))
            if registry == HUB or bearer:
                token = "/token" if registry == HUB else "/exchange"
                expected.append((source, "origin-" + name, "GET", token))
                expected.append((source, "bearer-" + name, method, path))
            if redirect:
                expected.append(("cdn", "anonymous", method, "/layer"))
        assert observed == expected, (label, expected)
        self.check_forwarding(trace[1:], path, registry, business, sent)
        hops = " -> ".join(f"{name}({identity})" for name, identity, _, _ in observed)
        print(method, target, code, hops, f"bytes={len(data)}", flush=True)
        return response

    def check_forwarding(self, rows, path, registry, business, sent):
        for row in rows:
            fields = row["headers"]
            name = row["endpoint"]
            label = (name, registry, row["method"], row["path"])
            assert RESULT not in fields and "cookie" not in fields, label
            assert (HOP in fields) == (name in self.peers), label
            if name in self.peers:
                assert fields["host"] == self.peers[name].address, label
                check_query(row["query"], registry, business)
            elif row["path"] in ("/token", "/exchange"):
                service = "registry.docker.io" if registry == HUB else registry
                repo = path.removeprefix("/v2/").rsplit("/", 2)[0]
                assert parse_qsl(row["query"]) == [
                    ("service", service), ("scope", f"repository:{repo}:pull")
                ], label
                assert fields["host"] == self.sources[name.removeprefix("source-")].address, label
            elif name != "cdn":
                assert fields["host"] == registry, label
                assert row["query"] == (business if row["path"] == path else ""), label
            if row["path"] == path:
                for key, value in sent.items():
                    if key.lower() in ("accept", "range") or key.lower().startswith("if-"):
                        assert fields.get(key.lower()) == value, (key, label)

    def order(self):
        path = "/v2/team/order/manifests/main"
        for source in self.sources.values():
            source.add(path, IMAGE)
        self.request(path, "A", body=IMAGE)
        self.request(path, "A", registry=QUAY, headers={"Host": "custom.test"}, body=IMAGE)
        # Reset passive cooldown between independent outage depths.
        for route in ("AB", "ABC", "ABCD"):
            self.peers[route[-2]].add(path, disconnect_at="headers")
            self.app.restart(**self.config(*ORDER, cooldown="1s"))
            self.request(path, route, stopped=route[:-1], body=IMAGE)
        self.app.restart(**self.config(*ORDER))
        self.request(path + "?hubhost=quay.test", "ABD", registry=QUAY,
                     headers={"Host": "ghcr.test"}, stopped="AB", body=IMAGE)
        for name in "ABC":
            self.peers[name].clear(path)
        self.app.restart(**self.config(*ORDER, cooldown="1s"))
        hub = "/v2/library/sample/manifests/latest"
        for name, source in self.sources.items():
            source.add(hub, IMAGE, identity="bearer-" + name)
        for name in "ABC":
            self.peers[name].add(hub, disconnect_at="headers")
        self.request("/v2/sample/manifests/latest?ns=DOCKER.IO", "ABCD", registry=HUB,
                     stopped="ABC", body=IMAGE)
        for name in "ABC":
            self.peers[name].clear(hub)
        idle = len(self.f.trace)
        sleep(2.1)
        assert len(self.f.trace) == idle
        print("cooldown=1s idle=2.1s new_requests=0", flush=True)
        self.request("/v2/sample/manifests/latest?ns=" + HUB, "A", registry=HUB, body=IMAGE)
        self.private.add(path, headers={"WWW-Authenticate": 'Basic realm="private"'}, status=401)
        self.private.add(path, IMAGE, identity="origin-D")
        self.request(path + "?" + urlencode({"ns": self.harbor}), "D", registry=self.harbor,
                     body=IMAGE)

    def credentials(self):
        self.app.restart(**self.config(("AB", None), ("C", [HUB, QUAY]), ("D", ["*"])))
        hub = "/v2/library/cross/manifests/v1"
        self.sources["A"].add(hub, status=403, identity="bearer-A")
        self.sources["C"].add(hub, IMAGE, identity="bearer-C")
        self.request("/v2/cross/manifests/v1?ns=docker.io", "AC", registry=HUB, body=IMAGE)

        path = "/v2/team/secure/manifests/main"
        for registry, first in ((QUAY, "A"), (GHCR, "B")):
            self.app.restart(**self.config((first, None), ("C", [registry])))
            for name in (first, "C"):
                source = self.sources[name]
                challenge = f'Bearer realm="{source.url}/exchange",service="{registry}"'
                source.add(path, headers={"WWW-Authenticate": challenge}, status=401)
                source.add(path, IMAGE, status=403 if name == first else 200, identity="bearer-" + name)
            self.request(path + "?ns=" + registry, first + "C", registry=registry,
                         headers={"Host": "custom.test"}, bearer=True, body=IMAGE)

        self.app.restart(**self.config(("AB", [self.harbor]), ("D", ["*"])))
        self.private.add(path, headers={"WWW-Authenticate": 'Basic realm="private"'}, status=401)
        self.private.add(path, status=403, identity="origin-A")
        self.private.add(path, IMAGE, identity="origin-D")
        self.request(path + "?ns=" + self.harbor, "AD", registry=self.harbor, body=IMAGE)
        self.app.restart(**self.config(("BA", [self.harbor]), ("D", ["*"])))
        self.request(path + "?ns=" + self.harbor, "BD", stopped="B", registry=self.harbor, body=IMAGE)

        self.app.restart(**self.config(("E", None)))
        self.sources["E"].add(path, IMAGE)
        self.request(path, "E", body=IMAGE)
        self.app.restart(MODE="single")
        self.request(path + "?hubhost=quay.test", "E", headers={"Host": "quay.test"}, body=IMAGE)

    def permissions(self):
        self.app.restart(MODE="route", **self.config(("AB", None), ("C", [QUAY]), ("D", ["*"])))
        other = "/v2/team/other/manifests/latest"
        self.sources["A"].add(other, IMAGE)
        for code in (401, 403, 404):
            for ref in ("latest", digest(IMAGE)):
                path = f"/v2/team/deny{code}/manifests/{ref}"
                forged = {HOP: "1", RESULT: "entry", "WWW-Authenticate": 'Basic realm="origin"'}
                self.sources["A"].add(path, b"denied", forged, status=code)
                self.sources["D"].add(path, IMAGE)
                self.request(path + "?ns=GHCR.IO&hubhost=quay.test", "AD", body=IMAGE)
                self.request(other, "A", body=IMAGE)

        self.app.restart(**self.config(("AB", None)))
        for code in (401, 403, 404):
            path = f"/v2/team/deny{code}/manifests/latest"
            self.request(path, "A", status=403 if code == 401 else code)

        self.app.restart(**self.config(("ABC", None), ("DE", ["*"])))
        path = "/v2/team/mixed/manifests/v2"
        self.peers["A"].add(path, disconnect_at="headers")
        self.sources["B"].add(path, status=403)
        self.sources["D"].add(path, status=429, headers={"Retry-After": "15"})
        self.sources["E"].add(path, IMAGE)
        self.request(path, "ABDE", stopped="A", body=IMAGE)
        assert self.peers["C"].count("GET", path) == 0

    def http(self):
        self.app.restart(**self.config(("AB", None), ("D", ["*"])))
        source = self.sources["A"]
        self.request("/v2/", "", body=b"{}")
        self.request("/v2/", "", method="HEAD", body=b"")
        for ref, media, content in (("latest", MANIFEST, IMAGE), (digest(IMAGE), MANIFEST, IMAGE),
                                    ("multi", INDEX, LIST), (digest(LIST), INDEX, LIST)):
            path = "/v2/team/image/manifests/" + ref
            fields = {"Content-Type": media, "Docker-Content-Digest": digest(content)}
            source.add(path, content, {**fields, HOP: "1", RESULT: "unsupported"})
            for method in ("GET", "HEAD"):
                self.request(path, "A", method=method, headers={"Accept": media},
                             body=content if method == "GET" else b"",
                             expect={**fields, "Content-Length": str(len(content))})

        blob = b"0123456789"
        path = "/v2/team/image/blobs/" + digest(blob)
        etag = '"layer"'
        source.add(path, blob, {"ETag": etag})
        self.request(path, "A", method="HEAD", body=b"", expect={"Content-Length": "10"})
        source.add(path, blob[2:6], {"Content-Range": "bytes 2-5/10"}, status=206)
        self.request(path, "A", headers={"Range": "bytes=2-5", "If-Range": etag}, status=206,
                     body=blob[2:6], expect={"Content-Range": "bytes 2-5/10"})
        multipart = (b"--test\r\nContent-Range: bytes 0-1/10\r\n\r\n01\r\n"
                     b"--test\r\nContent-Range: bytes 6-7/10\r\n\r\n67\r\n--test--\r\n")
        fields = {"Content-Type": "multipart/byteranges; boundary=test"}
        source.add(path, multipart, fields, status=206)
        self.request(path, "A", headers={"Range": "bytes=0-1,6-7"}, status=206,
                     body=multipart, expect=fields)
        date = "Sun, 06 Nov 1994 08:49:37 GMT"
        for key, value, code in (("If-Match", etag, 412), ("If-None-Match", etag, 304),
                                 ("If-Modified-Since", date, 304), ("If-Unmodified-Since", date, 412)):
            source.add(path, headers={"ETag": etag}, status=code)
            self.request(path, "A", headers={key: value}, status=code, body=b"", expect={"ETag": etag})

        path = "/v2/team/image/referrers/" + digest(IMAGE)
        query = "artifactType=application%2fvnd.example.sbom%2Bjson"
        source.add(path, LIST)
        self.request(path + "?ns=ghcr.io&" + query, "A", business=query, body=LIST)
        for path in ("/v2/team/image/tags/list", "/v2/_catalog"):
            query = "n=2&last=a%2fb+%26%3D&n=1"
            link = f'<{self.trap.url}{path}?n=1&last=org%2Fapp&ns=quay.io&hubhost=quay>; rel="next"'
            source.add(path, b"page1", {"Link": link})
            target = path + "?%6Es=GHCR.IO&hubhost=quay.test&" + query + "&ns=quay.io"
            response = self.request(target, "A", business=query, body=b"page1", headers={"Host": "quay.test"})
            assert response.get_all("Link") == [f'<{path}?n=1&last=org%2Fapp&ns=ghcr.io>; rel="next"']
            next_page = response["Link"].split(">")[0].removeprefix("<")
            source.add(path, b"page2")
            self.request(next_page, "A", business="n=1&last=org%2Fapp", body=b"page2",
                         headers={"Host": "quay.test"})

        # Docker Hub adds library/ on both outbound legs only.
        path = "/v2/library/pages/tags/list"
        source.add(path, b"page1", {"Link": f'<{path}?n=1&last=v1>; rel="next"'},
                   identity="bearer-A")
        response = self.request("/v2/pages/tags/list?ns=docker.io&n=1", "A", registry=HUB,
                                business="n=1", body=b"page1")
        link = response.get_all("Link")
        assert link and len(link) == 1
        assert link[0] in (f'</v2/pages/tags/list?n=1&last=v1&ns={HUB}>; rel="next"',
                           '</v2/pages/tags/list?n=1&last=v1&ns=docker.io>; rel="next"')

    def boundaries(self):
        self.app.restart(**self.config(("A", [GHCR])))
        source = self.sources["A"]
        blob = b"bridge cached layer" * 4096
        path = "/v2/team/cache/blobs/" + digest(blob)
        cdn = self.f.endpoint("cdn")
        cdn.add("/layer", blob, identity="anonymous")
        source.add(path, headers={"Location": cdn.url + "/layer"}, status=307)
        self.request(path, "A", redirect=True, body=blob)
        self.peers["A"].add(path, headers={"Location": self.trap.url + "/layer"}, status=307)
        self.request(path, "A", stopped="A", status=502)
        self.peers["A"].clear(path)

        self.app.restart(CACHE_MODE="local")
        source.add(path, blob, {"Docker-Content-Digest": digest(blob)})
        self.request(path, "A", headers={RESULT: "entry", "Cookie": "sentinel-client"}, body=blob)
        self.app.stop()
        assert (self.app.directory / "sha256" / digest(blob)[7:]).read_bytes() == blob
        self.app.restart()
        self.request(path, "", body=blob)
        self.request(path, "", login="anonymous", headers={HOP: "1"}, status=401)
        self.request(path, "", login="anonymous", headers={HOP: "unknown"}, status=401)
        self.request(path, "", login="second", headers={RESULT: "origin"}, status=401)
        self.request(path, "", headers={"User-Agent": "Netcraft"}, status=404)
        self.request(path, "", headers={HOP: "1", RESULT: "origin"}, status=502)
        self.request(path + "?ns=quay.io", "", status=403)
        self.request(path + "?ns=outside.test", "", headers={RESULT: "unknown"}, status=403)
        self.request(path + "?ns=%GG", "", status=400)
        self.request(path + "?unknown=1", "", status=400)

        self.app.restart(**self.config(("A", ["*"])))
        self.request(path + "?ns=outside.test", "", body=blob)
        self.request(path + "?ns=outside.test%2Fbad", "", status=403)
        self.request(path + "?ns=user%40outside.test", "", status=403)
        self.request(path + "?ns=outside.test", "", headers={HOP: "1"}, status=502)
        self.request("/v2/team/miss/manifests/v1?ns=outside.test", "A",
                     stopped="A", registry="outside.test", status=403)
        # An unknown hop on a direct endpoint is an ordinary, unprivileged request.
        for login, expected in (("anonymous", 401), ("default", 403)):
            headers = {HOP: "unknown", RESULT: "origin"}
            if login != "anonymous":
                headers["Authorization"] = self.identities[login]
            before = len(self.f.trace)
            code, response, _ = self.f.request(self.peers["A"], path + "?ns=outside.test", headers=headers)
            assert code == expected and HOP not in response and RESULT not in response
            assert len(self.f.trace) == before + 1
        assert self.trap.connections == 0
        print("warm_digest", digest(blob), "unknown_hop=401/403 forbidden_connections=0", flush=True)


def run():
    users = {"client", *PEER_LOGINS.values()} - {"anonymous"}
    users.update("origin-" + name for name in PEER_LOGINS)
    identities = {name: basic(**credential(name)) for name in users}
    identities.update({"bearer-" + name: "Bearer sentinel-token-" + name for name in PEER_LOGINS})
    with Lab() as lab, Fixture(identities=identities, extra_sans=NAMES) as f:
        matrix = Routes(lab, f, identities)
        for case in (matrix.order, matrix.credentials, matrix.permissions, matrix.http, matrix.boundaries):
            offset = len(f.trace)
            case()
            counts = Counter((r["endpoint"], r["method"]) for r in f.trace[offset:])
            print("PASS", case.__name__, dict(counts), flush=True)


if __name__ == "__main__":
    run()
