"""T44. Run the same HTTP contract against Local and shared HA replicas."""

from base64 import b64encode
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from random import Random
from threading import Thread
import time
from urllib.parse import urlsplit

if __package__:
    from .lab import Lab
    from .registry import MANIFEST, digest
else:
    from lab import Lab
    from registry import MANIFEST, digest


INDEX = "application/vnd.oci.image.index.v1+json"
OCTET = "application/octet-stream"
IMAGE = b'{ "schemaVersion": 2, "config": {}, "layers": [] }\n'
LIST = b'{ "schemaVersion": 2, "manifests": [] }\r\n'
AUTH = "Basic " + b64encode(b"user:pass").decode()
MIB = 1024 * 1024


def eventually(label, check, timeout=15):
    deadline = time.monotonic() + timeout
    while True:
        result = check()
        if result:
            return result
        if time.monotonic() >= deadline:
            raise TimeoutError(label)
        time.sleep(0.05)


def active(lab, kind, body):
    rows = lab.db(
        "SELECT object_id, size_bytes FROM registryproxy.objects "
        "WHERE kind = %s AND digest = %s AND delete_after IS NULL",
        (kind, digest(body)[7:]),
    )
    if rows:
        assert len(rows) == 1 and rows[0][1] == len(body), rows
        return rows[0][0]


def published(lab, kind, body):
    return eventually(f"{kind} publication {digest(body)}", lambda: active(lab, kind, body))


@contextmanager
def stream(process, path, method="GET", headers=None, timeout=15):
    connection = HTTPConnection(urlsplit(process.url).netloc, timeout=timeout)
    try:
        connection.request(method, path, headers={"Connection": "close", **(headers or {})})
        with connection.getresponse() as response:
            yield response
    finally:
        connection.close()


def request(process, path, method="GET", headers=None, timeout=15):
    with stream(process, path, method, headers, timeout) as response:
        body = response.fp.read() if method == "HEAD" else response.read()
        return response.status, response.headers, body


class _Forward(BaseHTTPRequestHandler):
    timeout = 15

    def log_message(self, *args):
        pass

    def parse_request(self):
        if not super().parse_request():
            return False
        self.server.calls.append((self.command, self.path, self.headers))
        return True

    def do_GET(self):
        proxy = self.server
        if proxy.unavailable:
            proxy.statuses.append(503)
            body = b"<Error><Code>ServiceUnavailable</Code></Error>"
            self.send_response(503)
            self.send_header("Content-Type", "application/xml")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command == "GET":
                self.wfile.write(body)
            return
        backend = HTTPConnection(proxy.target, timeout=self.timeout)
        try:
            headers = dict(self.headers)
            headers["Connection"] = "close"
            backend.request(self.command, self.path, headers=headers)
            with backend.getresponse() as response:
                proxy.statuses.append(response.status)
                self.send_response_only(response.status)
                for name, value in response.getheaders():
                    if name.lower() in ("connection", "transfer-encoding"):
                        continue
                    if name.lower() == "content-length" and self.path == proxy.unknown_length:
                        continue
                    self.send_header(name, value)
                self.end_headers()
                if self.command == "GET":
                    while chunk := response.read1(65536):
                        self.wfile.write(chunk)
        except (ConnectionError, TimeoutError):
            pass
        finally:
            backend.close()

    do_HEAD = do_GET

    def do_PUT(self):
        self.server.writes.append(self.command)
        self.send_error(405)

    do_POST = do_DELETE = do_PUT


class ReadProxy(ThreadingHTTPServer):
    """Observe HTTP reads on loopback, preserving the signed Host for S3."""

    def __init__(self, url):
        address = urlsplit(url)
        assert address.scheme == "http" and address.path in ("", "/")
        super().__init__(("127.0.0.1", 0), _Forward)
        self.target = address.netloc
        self.authority = f"127.0.0.1:{self.server_port}"
        self.url = "http://" + self.authority
        self.calls = []
        self.writes = []
        self.statuses = []
        self.unknown_length = None
        self.unavailable = False

    def __enter__(self):
        self.thread = Thread(target=self.serve_forever, args=(0.05,))
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.shutdown()
        self.server_close()
        self.thread.join()


def object_headers(body, media):
    return {"Content-Type": media, "Docker-Content-Digest": digest(body)}


class Matrix:
    def __init__(self, lab, mode, upstream, storage):
        self.lab = lab
        self.registry = lab.registry
        self.base = "/v2/" + self.registry.prefix
        self.tag = self.base + "/manifests/latest"
        self.mode = mode
        self.upstream = upstream
        self.checked_calls = 0
        self.probes = 0
        self.storage = storage
        config = dict(CACHE_MODE=mode, AUTH_MODE="basic", AUTH_USER="user", AUTH_PASS="pass",
                      UPSTREAM=upstream.authority)
        self.writer = lab.start(**config)
        self.reader = self.writer
        self.writers = [self.writer]
        if mode == "ha":
            self.writers.append(lab.start(**config))
            self.reader = lab.start(**config, S3_ENDPOINT=storage.url)
        self.expected = {}

    def path(self, kind, body):
        return f"{self.base}/{kind}s/{digest(body)}"

    def check_origin(self, method, target, headers=None):
        calls = self.upstream.calls[self.checked_calls:]
        actual = [(verb, path) for verb, path, _ in calls]
        expected = [("GET", "/v2/"), (method, target)] if target else []
        assert actual == expected, (self.mode, actual, expected)
        if not target:
            return
        for verb, path, fields in calls:
            for name in ("Authorization", "Proxy-Authorization", "Cookie"):
                assert name not in fields, (self.mode, verb, path, name)
        probe = calls[0][2]
        content = calls[1][2]
        for name in ("Range", "If-Range", "If-None-Match", "Accept-Encoding"):
            assert name not in probe, (self.mode, target, "probe", name)
        for name, value in (headers or {}).items():
            assert content.get(name) == value, (self.mode, target, name, content.get(name))
        self.probes += 1
        assert self.registry.count("GET", "/v2/") == self.probes
        self.checked_calls += len(calls)

    def check(self, path, body, *, method="GET", status=200, origin=0, headers=None,
              auth=AUTH, process=None, expect=None, forwarded=None):
        target = path.partition("?")[0]
        before = self.registry.count(method, target)
        sent = dict(headers or {})
        if auth:
            sent["Authorization"] = auth
        actual, received, data = request(process or self.reader, path, method, sent)
        label = (self.mode, method, path, headers)
        assert actual == status, (label, actual, status, data[:128])
        if body is not None:
            assert data == body, (label, len(data), len(body), digest(data))
        for name, value in (expect or {}).items():
            assert received.get(name) == value, (label, name, received.get(name), value)
        delta = self.registry.count(method, target) - before
        assert delta == origin, (label, delta, origin)
        self.check_origin(method, (forwarded or target) if origin else None, headers)
        return received, data

    def inventory(self):
        if self.mode == "ha":
            rows = self.lab.db(
                "SELECT kind, digest, object_id FROM registryproxy.objects WHERE delete_after IS NULL"
            )
            result = {(kind, key): identifier for kind, key, identifier in rows}
            assert len(result) == len(rows), rows
            return result
        return {
            (kind, path.name): path.stat().st_ino
            for kind, folder in (("blob", "sha256"), ("manifest", "manifests/sha256"))
            for path in (self.writer.directory / folder).iterdir() if path.is_file()
        }

    def remember(self, kind, body):
        key = kind, digest(body)[7:]
        identifier = eventually(f"{self.mode} publish {key}", lambda: self.inventory().get(key))
        self.expected[key] = identifier

    def hit(self, kind, body, media):
        expected = object_headers(body, media)
        expected.update({"Content-Length": str(len(body)), "Accept-Ranges": "bytes",
                         "ETag": f'"{digest(body)}"'})
        self.check(self.path(kind, body), body, expect=expected)

    def fill(self, kind, body, media):
        path = self.path(kind, body)
        self.registry.add(path, body, {"Content-Type": media})
        self.check(path, body, process=self.writer, origin=1)
        self.remember(kind, body)
        self.hit(kind, body, media)

    def generations(self):
        for media, body in ((MANIFEST, IMAGE), (INDEX, LIST)):
            fields = object_headers(body, media)
            self.registry.add(self.tag, body, fields)
            self.check(self.tag, body, process=self.writer, origin=1, expect=fields)
            self.remember("manifest", body)
        self.hit("manifest", IMAGE, MANIFEST)
        self.hit("manifest", LIST, INDEX)
        self.fill("blob", IMAGE, OCTET)
        self.fill("blob", b"", OCTET)
        print(f"{self.mode} tag GET={self.registry.count('GET', self.tag)} "
              f"published={len(self.expected)}", flush=True)

    def negotiation(self):
        path = self.path("manifest", IMAGE)
        self.registry.add(path, b"negotiated", status=406)
        for value in (MANIFEST, "*/*", "application/*", f"{INDEX}, {MANIFEST}",
                      f"application/*;q=0, {MANIFEST};q=0.5"):
            self.check(path, IMAGE, headers={"Accept": value})
        for value in (INDEX, "*/*;q=0", "*/*;q=1, application/*;q=0",
                      f"*/*, {MANIFEST};q=0", f"{MANIFEST};profile=custom", f"{MANIFEST};q=bogus"):
            self.check(path, b"negotiated", status=406, origin=1, headers={"Accept": value})
        self.hit("manifest", IMAGE, MANIFEST)

    def no_fill(self):
        offset = len(self.storage.calls)
        missing = IMAGE + b"  "
        path = self.path("manifest", missing)
        fields = object_headers(missing, MANIFEST)
        for target in (path, self.tag, self.tag):
            self.registry.add(target, missing, fields)
            self.check(target, b"", method="HEAD", origin=1,
                       expect={**fields, "Content-Length": str(len(missing))})
            self.check(target, missing, origin=1, headers={"Range": "bytes=0-2"})
        blob = self.path("blob", missing)
        self.registry.add(blob, missing)
        self.check(blob, b"", method="HEAD", origin=1)
        self.check(blob, missing, origin=1, headers={"Range": "bytes=-2"})
        for target, extra in ((self.tag, {}), (path, {"Content-Encoding": "gzip"})):
            self.registry.add(target, missing, {"Content-Type": MANIFEST, **extra})
            for _ in range(2):
                self.check(target, missing, origin=1,
                           expect={"Docker-Content-Digest": None, **extra})
        wrong = IMAGE + b"\t"
        wrong_path = self.path("manifest", wrong)
        for target, advertised in ((wrong_path, None), (wrong_path, missing),
                                   (path, wrong), (self.tag, wrong)):
            fields = {"Content-Type": MANIFEST}
            if advertised is not None:
                fields["Docker-Content-Digest"] = digest(advertised)
            self.registry.add(target, missing, fields)
            _, data = self.check(target, None, status=502, origin=1)
            assert data != missing, target
        for known in (True, False):
            tail = b"\r\n\t\n  \t\r\n" if known else b"\t\n\r\n \t\n"
            large = IMAGE.ljust(8 * MIB - 3, b" ") + tail
            target = self.path("manifest", large)
            self.registry.add(target, large, object_headers(large, MANIFEST))
            self.upstream.unknown_length = None if known else target
            for _ in range(2):
                self.check(target, large, origin=1)
        self.upstream.unknown_length = None
        assert not self.storage.writes, self.storage.writes
        assert all(method != "GET" for method, _, _ in self.storage.calls[offset:])
        assert self.inventory() == self.expected

    def metadata_and_routing(self):
        start = len(self.storage.calls)
        selector = "ns=" + self.upstream.authority
        for kind, media in (("manifest", MANIFEST), ("blob", OCTET)):
            path = self.path(kind, IMAGE)
            fields = object_headers(IMAGE, media)
            self.check(path, b"", method="HEAD", headers={"Accept": media},
                       expect={**fields, "Content-Length": str(len(IMAGE))})
            for method, headers, auth in (("GET", {}, None), ("HEAD", {}, None),
                                          ("GET", {"Range": "bytes=0-1"}, "Basic dXNlcjp3cm9uZw==")):
                response, _ = self.check(path, b"" if method == "HEAD" else None, method=method,
                                         headers=headers, auth=auth, status=401,
                                         expect={"Docker-Content-Digest": None})
                assert response.get("WWW-Authenticate")
        path = self.path("manifest", IMAGE)
        self.registry.add(path, LIST, object_headers(LIST, INDEX))
        self.check(path, b"", method="HEAD", headers={"Accept": INDEX},
                   origin=1, expect={"Content-Type": INDEX})
        self.check(path, LIST, headers={"Accept": INDEX, "Range": "bytes=0-2"}, origin=1)
        reads = self.storage.calls[start:]
        assert all(method != "GET" for method, _, _ in reads), "HEAD/auth read object body"
        print(f"{self.mode} HEAD/auth/incompatible S3 requests={len(reads)} GET=0", flush=True)
        for target in (path, self.path("blob", IMAGE), self.tag):
            if target != self.tag:
                self.check(f"{target}?{selector}", IMAGE)
            for query in (selector + "&sig=abc", selector + ";sig=abc", "ns=%GG"):
                self.check(f"{target}?{query}", None, status=400)
        referrers = f"{self.base}/referrers/{digest(IMAGE)}"
        self.registry.add(referrers, b"referrers")
        query = "artifactType=application%2Fexample"
        self.check(f"{referrers}?{selector}&{query}", b"referrers", origin=1,
                   forwarded=f"{referrers}?{query}")

    def interval(self, kind, body, media, spec, start, end):
        offset = len(self.storage.calls)
        self.check(self.path(kind, body), body[start:end], headers={"Range": "bytes=" + spec},
                   status=206, expect={"Content-Type": media, "Content-Length": str(end - start),
                                       "Content-Range": f"bytes {start}-{end - 1}/{len(body)}"})
        if self.mode == "ha" and (start or end != len(body)):
            ranges = [fields.get("Range") for method, _, fields in self.storage.calls[offset:]
                      if method == "GET"]
            assert ranges, spec
            cursor = start
            for value in ranges:
                assert value and value.startswith("bytes="), (spec, ranges)
                first, last = value[6:].split("-")
                assert int(first) == cursor, (spec, ranges)
                cursor = int(last) + 1 if last else len(body)
                assert int(first) < cursor <= end, (spec, ranges)
            assert cursor == end, (spec, ranges)
            if len(body) > MIB:
                print(f"S3 {spec} GET={len(ranges)} ranges={ranges}", flush=True)

    def ranges(self):
        length = len(IMAGE)
        for kind, media in (("blob", OCTET), ("manifest", MANIFEST)):
            path = self.path(kind, IMAGE)
            for spec, start, end in (("0-0", 0, 1), ("4-12", 4, 13), ("15-", 15, length),
                                     ("-7", length - 7, length), ("0-", 0, length),
                                     ("-9999", 0, length), ("2-18446744073709551615", 2, length)):
                self.interval(kind, IMAGE, media, spec, start, end)
            for spec in (f"{length}-", "9999-10000", "-0"):
                self.check(path, b"", status=416, headers={"Range": "bytes=" + spec},
                           expect={"Content-Range": f"bytes */{length}"})
            fields = {"Content-Range": "bytes 0-3/9"}
            self.registry.add(path, b"from", fields, status=206)
            for headers in ({"Range": "bytes=0-1,4-5"}, {"Range": "bytes=invalid"},
                            {"Range": "items=0-3"}, {"Range": "bytes=0-3", "If-Range": '"old"'},
                            {"Range": "bytes=0-3", "If-None-Match": '"other"'}):
                self.check(path, b"from", status=206, origin=1, headers=headers, expect=fields)
        for spec in ("0-", "-1"):
            self.check(self.path("blob", b""), b"", status=416, headers={"Range": "bytes=" + spec},
                       expect={"Content-Range": "bytes */0"})
        large = Random(44).randbytes(10 * MIB + 37)
        self.fill("blob", large, OCTET)
        for start, end in ((137, 65539), (8 * MIB - 17, 8 * MIB + 29), (97, len(large) - 13)):
            self.interval("blob", large, OCTET, f"{start}-{end - 1}", start, end)

    def in_flight(self):
        body = Random(23).randbytes(65536)
        path = self.path("blob", body)
        route = self.registry.add(path, body, pause_at=8192)
        with stream(self.writer, path, headers={"Authorization": AUTH}) as response:
            try:
                assert route.paused.wait(5) and response.status == 200
                self.check_origin("GET", path)
                assert response.read(8192) == body[:8192]
                fields = {"Content-Range": "bytes 0-2/65536"}
                self.registry.add(path, body[:3], fields, status=206)
                self.check(path, body[:3], status=206, headers={"Range": "bytes=0-2"},
                           process=self.writer, origin=1, expect=fields)
                assert ("blob", digest(body)[7:]) not in self.inventory()
            finally:
                route.resume.set()
            assert response.read() == body[8192:]
        assert self.registry.count("GET", path) == 2
        self.remember("blob", body)
        self.hit("blob", body, OCTET)

    def concurrent(self):
        body = LIST + b" "
        path = self.path("manifest", body)
        route = self.registry.add(path, body, object_headers(body, INDEX), pause_at=1)
        with ThreadPoolExecutor(4) as pool:
            try:
                futures = []
                for index in range(4):
                    writer = self.writers[index % len(self.writers)]
                    futures.append(pool.submit(request, writer, path, headers={"Authorization": AUTH}))
                    assert self.registry.wait_count("GET", path, index + 1), "manifest miss blocked"
                    self.check_origin("GET", path)
                assert route.paused.wait(5)
                if self.mode == "ha":
                    assert not self.lab.db("SELECT digest FROM registryproxy.download_leases")
                assert ("manifest", digest(body)[7:]) not in self.inventory()
            finally:
                route.resume.set()
            for future in futures:
                status, fields, data = future.result(timeout=15)
                assert status == 200 and data == body and fields["Content-Type"] == INDEX
        self.remember("manifest", body)
        self.hit("manifest", body, INDEX)
        print(f"{self.mode} concurrent GET={self.registry.count('GET', path)} "
              f"published={self.expected['manifest', digest(body)[7:]]}", flush=True)

    def run(self):
        self.generations()
        self.negotiation()
        self.no_fill()
        self.metadata_and_routing()
        if self.mode == "ha":
            objects = self.lab.s3.list_objects_v2(Bucket=self.lab.bucket, Prefix=self.lab.prefix)
            keys = {item["Key"] for item in objects.get("Contents", [])}
            expected = {f"{self.lab.prefix}{kind}s/sha256/{key}/{identifier}"
                        for (kind, key), identifier in self.expected.items()}
            assert keys == expected and not objects["IsTruncated"], keys ^ expected
            print(f"HA published={len(keys)} unexpected S3 objects={len(keys - expected)}", flush=True)
        self.ranges()
        self.in_flight()
        self.concurrent()
        for process in self.writers:
            process.stop()
        if self.mode == "ha":
            self.reader.stop()
            assert not self.lab.db("SELECT digest FROM registryproxy.download_leases")
            assert not self.storage.writes, self.storage.writes
        assert self.inventory() == self.expected
        assert self.checked_calls == len(self.upstream.calls), "unexpected trailing upstream request"
        print(f"PASS T44 {self.mode} upstream={len(self.upstream.calls)} probes={self.probes} "
              f"objects={len(self.expected)} reader_S3_reads={len(self.storage.calls)} "
              f"reader_S3_writes={len(self.storage.writes)}", flush=True)


if __name__ == "__main__":
    for mode in ("local", "ha"):
        with (Lab() as lab, ReadProxy(lab.registry.url) as upstream,
              ReadProxy(os.environ["S3_ENDPOINT"]) as storage):
            Matrix(lab, mode, upstream, storage).run()
