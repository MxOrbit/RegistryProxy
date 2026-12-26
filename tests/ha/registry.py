"""Loopback OCI upstream for HA tests. Run this file directly for a self-check."""

from collections import Counter
from dataclasses import dataclass, field
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
import tarfile
from threading import Condition, Event, Thread
from uuid import uuid4


MANIFEST = "application/vnd.oci.image.manifest.v1+json"
CONFIG = "application/vnd.oci.image.config.v1+json"
LAYER = "application/vnd.oci.image.layer.v1.tar"


def digest(body):
    return "sha256:" + sha256(body).hexdigest()


def tar_layer(filename, content):
    """Build a reproducible, uncompressed OCI layer containing one regular file."""
    output = BytesIO()
    with tarfile.open(fileobj=output, mode="w") as archive:
        info = tarfile.TarInfo(filename)
        info.size = len(content)
        archive.addfile(info, BytesIO(content))
    return output.getvalue()


@dataclass
class _Response:
    body: bytes
    headers: dict
    status: int
    pause_at: int | None = None
    disconnect_at: int | None = None
    paused: Event = field(default_factory=Event)
    resume: Event = field(default_factory=Event)


class _Server(ThreadingHTTPServer):
    daemon_threads = False
    request_queue_size = 128


class _Handler(BaseHTTPRequestHandler):
    timeout = 10

    def log_message(self, *args):
        pass

    def do_HEAD(self):
        self._respond()

    def do_GET(self):
        self._respond()

    def _respond(self):
        response = self.server.registry._lookup(self.command, self.path)
        if response is None:
            self.send_error(404)
            return
        try:
            self.send_response(response.status)
            for name, value in response.headers.items():
                self.send_header(name, value)
            self.end_headers()
            if self.command == "HEAD" or response.status in (204, 304):
                return
            body = memoryview(response.body)[:response.disconnect_at]
            if response.pause_at is not None:
                self.wfile.write(body[:response.pause_at])
                response.paused.set()
                response.resume.wait()
                body = body[response.pause_at:]
            self.wfile.write(body)
        except (ConnectionError, TimeoutError):
            pass


class Registry:
    """Each instance owns an isolated repository prefix and request counters."""

    def __init__(self):
        self.prefix = "ha/" + uuid4().hex
        self._changed = Condition()
        self._counts = Counter()
        self._routes = {}
        self._gates = []
        self.add("/v2/", b"{}", {"Docker-Distribution-Api-Version": "registry/2.0"})

    def __enter__(self):
        self._server = _Server(("127.0.0.1", 0), _Handler)
        self._server.registry = self
        self.url = f"http://127.0.0.1:{self._server.server_port}"
        self._thread = Thread(target=self._server.serve_forever, args=(0.05,))
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._server.shutdown()
        for gate in self._gates:
            gate.set()
        self._server.server_close()
        self._thread.join()

    def add(self, path, body, headers=None, status=200, pause_at=None, disconnect_at=None):
        """Replace a route for future requests. GET offsets count bytes after headers.

        A pause affects all GETs on this route until resume.set(). A disconnect
        closes the connection early while advertising the original body length.
        """
        if isinstance(body, str):
            body = body.encode()
        if disconnect_at is not None and not 0 <= disconnect_at < len(body):
            raise ValueError("disconnect_at must precede the end of the body")
        limit = len(body) if disconnect_at is None else disconnect_at
        if pause_at is not None and not 0 <= pause_at <= limit:
            raise ValueError("pause_at must be within the transmitted body")
        headers = dict(headers or {})
        names = {name.lower() for name in headers}
        if status not in (204, 304) and "content-length" not in names:
            headers["Content-Length"] = str(len(body))
        response = _Response(body, headers, status, pause_at, disconnect_at)
        with self._changed:
            self._routes[path] = response
            if pause_at is not None:
                self._gates.append(response.resume)
        return response

    def _lookup(self, method, target):
        path = target.partition("?")[0]
        with self._changed:
            self._counts[method, path] += 1
            self._changed.notify_all()
            return self._routes.get(path)

    def count(self, method, path):
        with self._changed:
            return self._counts[method.upper(), path]

    def wait_count(self, method, path, minimum, timeout=5):
        """Wait for request arrivals, including paused requests and misses."""
        key = method.upper(), path
        with self._changed:
            return self._changed.wait_for(lambda: self._counts[key] >= minimum, timeout)

    def add_image(self, repository, tag, layers):
        """Publish uncompressed tar layers and return the OCI manifest digest."""
        base = f"/v2/{repository}"

        def publish(media_type, body):
            identifier = digest(body)
            headers = {"Docker-Content-Digest": identifier, "Content-Type": "application/octet-stream"}
            if media_type == MANIFEST:
                headers["Content-Type"] = MANIFEST
                self.add(f"{base}/manifests/{identifier}", body, headers)
                self.add(f"{base}/manifests/{tag}", body, headers)
            else:
                self.add(f"{base}/blobs/{identifier}", body, headers)
            return {"mediaType": media_type, "digest": identifier, "size": len(body)}

        descriptors = [publish(LAYER, layer) for layer in layers]
        config = {
            "architecture": "amd64",
            "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": [item["digest"] for item in descriptors]},
        }
        manifest = {
            "schemaVersion": 2,
            "mediaType": MANIFEST,
            "config": publish(CONFIG, json.dumps(config).encode()),
            "layers": descriptors,
        }
        return publish(MANIFEST, json.dumps(manifest).encode())["digest"]


def _self_check():
    from http.client import HTTPConnection, IncompleteRead
    from urllib.parse import urlsplit

    with Registry() as registry:
        address = urlsplit(registry.url).netloc

        def request(path, method="GET", status=200):
            connection = HTTPConnection(address, timeout=5)
            connection.request(method, path)
            response = connection.getresponse()
            assert response.status == status, (path, response.status)
            return response

        assert request("/v2/").read() == b"{}"
        base = f"/v2/{registry.prefix}"
        tag = f"{base}/manifests/latest"
        shared = tar_layer("shared", registry.prefix.encode())
        images = []
        for version in (b"one", b"two"):
            layers = [shared, tar_layer("version", version)]
            identifier = registry.add_image(registry.prefix, "latest", layers)
            images.append(identifier)
            with request(tag) as response:
                assert response.getheader("Docker-Content-Digest") == identifier
                assert response.getheader("Content-Type") == MANIFEST
                body = response.read()
            assert digest(body) == identifier
            assert request(f"{base}/manifests/{identifier}").read() == body
            manifest = json.loads(body)
            assert [item["digest"] for item in manifest["layers"]] == list(map(digest, layers))
            for descriptor in [*manifest["layers"], manifest["config"]]:
                blob = request(f"{base}/blobs/{descriptor['digest']}").read()
                assert len(blob) == descriptor["size"] and digest(blob) == descriptor["digest"]
                if descriptor["mediaType"] == CONFIG:
                    assert json.loads(blob)["rootfs"]["diff_ids"] == list(map(digest, layers))
        assert images[0] != images[1]
        assert digest(request(f"{base}/manifests/{images[0]}").read()) == images[0]

        path = f"{base}/blobs/{digest(shared)}"
        gate = registry.add(path, shared, pause_at=3)
        with request(path + "?ns=example.org") as stream:
            assert gate.paused.wait(5) and stream.read(3) == shared[:3]
            assert registry.wait_count("GET", path, 3)
            with request(path, "HEAD") as head:
                assert int(head.getheader("Content-Length")) == len(shared)
                assert head.read() == b""
            registry.add(path, b"busy", {"Retry-After": "2"}, status=503)
            with request(path, status=503) as error:
                assert error.getheader("Retry-After") == "2" and error.read() == b"busy"
            gate.resume.set()
            assert stream.read() == shared[3:]
        registry.add(path, shared, disconnect_at=7)
        with request(path) as stream:
            try:
                stream.read()
            except IncompleteRead as error:
                assert error.partial == shared[:7]
            else:
                raise AssertionError("expected a truncated response")
        assert registry.count("GET", path) == 5 and registry.count("HEAD", path) == 1
    print(f"PASS {registry.url} {registry.prefix} images=2 shared=1 GET=5 HEAD=1")


if __name__ == "__main__":
    _self_check()
