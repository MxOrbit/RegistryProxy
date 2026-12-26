"""Isolated TLS registry fronts, scripted origins and a pull client (Python 3.11)."""

from base64 import b64encode
from collections import Counter
from contextlib import closing, contextmanager, ExitStack
from dataclasses import dataclass, field
from http.client import HTTPConnection, HTTPException, HTTPSConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
from ipaddress import ip_address
from pathlib import Path
import re
import socket
import ssl
import subprocess
from tempfile import TemporaryDirectory
from threading import Condition, Event, Thread
from time import monotonic
from urllib.parse import unquote_plus, urlsplit


def basic(username, password):
    return "Basic " + b64encode(f"{username}:{password}".encode()).decode()


def _certificates(root, names):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True)

    sans = []
    for name in sorted(names):
        try:
            sans.append(f"IP:{ip_address(name)}")
        except ValueError:
            if not re.fullmatch(r"[a-zA-Z0-9.-]+", name):
                raise ValueError("expected a DNS name or IP address without a port")
            sans.append(f"DNS:{name}")
    (root / "server.ext").write_text(
        "basicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n"
        "subjectAltName=" + ",".join(sans) + "\n"
    )
    key = ("-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes")
    openssl("req", "-x509", *key, "-days", "2", "-subj", "/CN=Bridge Test CA",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-new", *key, "-subj", "/CN=localhost",
            "-keyout", "server.key", "-out", "server.csr")
    openssl("x509", "-req", "-in", "server.csr", "-days", "2", "-CA", "ca.pem",
            "-CAkey", "ca.key", "-CAcreateserial", "-extfile", "server.ext",
            "-out", "server.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "server.pem", root / "server.key")
    return context


class Fixture:
    """One CA and ordered trace per run. identities maps labels to Authorization values.

    extra_sans adds hostnames to the temporary leaf certificate. The candidate
    must resolve them to this fixture using its own test-only resolver.
    """

    def __init__(self, bind="127.0.0.1", host=None, identities=None, *, extra_sans=()):
        self.bind = bind
        self.host = host or ("127.0.0.1" if bind == "0.0.0.0" else bind)
        if isinstance(extra_sans, str):
            extra_sans = (extra_sans,)
        self._names = {"localhost", "127.0.0.1", self.host, *extra_sans}
        if identities and {"anonymous", "unknown"}.intersection(identities):
            raise ValueError("anonymous and unknown are reserved identity labels")
        self._identities = {value: label for label, value in (identities or {}).items()}
        if len(self._identities) != len(identities or {}):
            raise ValueError("use a single identity label for each Authorization value")
        self._changed = Condition()
        self._trace = []
        self._stack = ExitStack()
        self._gates = []

    def __enter__(self):
        with ExitStack() as stack:
            root = Path(stack.enter_context(TemporaryDirectory(prefix="bridge-")))
            self._tls = _certificates(root, self._names)
            self.ca = root / "ca.pem"
            self._client = ssl.create_default_context(cafile=self.ca)
            self._stack = stack.pop_all()
        return self

    def __exit__(self, *exc):
        for gate in self._gates:
            gate.resume.set()
        self._stack.close()

    @property
    def trace(self):
        with self._changed:
            return list(self._trace)

    def endpoint(self, name, backend=None, *, port=0, tls=True):
        """Forward unmatched requests to a fixed HTTP origin, or return 404."""
        endpoint = Endpoint(self, name, backend, tls, port)
        self._stack.callback(endpoint.server_close)
        thread = Thread(target=endpoint.serve_forever, args=(0.05,))
        thread.start()
        self._stack.callback(thread.join)
        self._stack.callback(endpoint.shutdown)
        return endpoint

    def source(self, name, *, port=0, tls=True):
        source = self.endpoint(name, port=port, tls=tls)
        source.add("/v2/", b"{}", {"Docker-Distribution-Api-Version": "registry/2.0"})
        return source

    @contextmanager
    def stream(self, target, path, method="GET", headers=None, timeout=15):
        """target is an endpoint or a candidate's base URL. Never follow redirects."""
        url = urlsplit(getattr(target, "url", target))
        if url.scheme == "https":
            conn = HTTPSConnection(url.netloc, context=self._client, timeout=timeout)
        elif url.scheme == "http":
            conn = HTTPConnection(url.netloc, timeout=timeout)
        else:
            raise ValueError("expected an HTTP(S) origin")
        with closing(conn):
            conn.request(method, path, headers={"Connection": "close", **(headers or {})})
            with conn.getresponse() as response:
                yield response

    def request(self, *args, **kwargs):
        with self.stream(*args, **kwargs) as response:
            return response.status, response.headers, response.read()


@dataclass
class Gate:
    paused: Event = field(default_factory=Event)
    resume: Event = field(default_factory=Event)

    def _wait(self):
        self.paused.set()
        self.resume.wait()


@dataclass
class _Rule:
    status: int | None = None  # None forwards the request.
    body: bytes = field(default=b"", repr=False)
    headers: tuple = field(default=(), repr=False)
    pause_at: int | str | None = None
    disconnect_at: int | str | None = None
    gate: Gate = field(default_factory=Gate)


_QUERY = {"ns", "hubhost", "n", "last", "artifactType", "service", "scope"}
_HEADERS = {"host", "accept", "range", "if-range", "if-match", "if-none-match",
            "if-modified-since", "if-unmodified-since", "accept-encoding"}


def _safe_query(query):
    # Preserve order, duplicates and original percent encoding of business parameters.
    fields = []
    for item in query.split("&"):
        key, _, value = item.partition("=")
        if unquote_plus(key) in _QUERY and not any(c in unquote_plus(value) for c in "?@"):
            fields.append(item)
        elif item:
            fields.append("[redacted]")
    return "&".join(fields)


class Endpoint(ThreadingHTTPServer):
    daemon_threads = False
    request_queue_size = 128

    def __init__(self, fixture, name, backend, tls, port):
        self.fixture = fixture
        self.name = name
        self._rules = {}
        self._counts = Counter()
        self.connections = 0
        self._handshake = None
        self._tls = fixture._tls if tls else None
        self.backend = None
        if backend is not None:
            url = urlsplit(backend)
            if url.scheme != "http" or not url.hostname or url.path not in ("", "/"):
                raise ValueError("expected a plain HTTP backend origin")
            self.backend = url.netloc
        self._default = _Rule() if backend else _Rule(404)
        if ":" in fixture.bind:
            self.address_family = socket.AF_INET6
        super().__init__((fixture.bind, port), _Handler)
        host = f"[{fixture.host}]" if ":" in fixture.host else fixture.host
        self.address = f"{host}:{self.server_port}"
        self.url = ("https://" if tls else "http://") + self.address

    def block_tls(self):
        """Hold new connections before the handshake, independently of other workers."""
        with self.fixture._changed:
            self._handshake = Gate()
            self.fixture._gates.append(self._handshake)
            return self._handshake

    def finish_request(self, request, client_address):
        with self.fixture._changed:
            self.connections += 1
            gate = self._handshake
        request.settimeout(10)
        try:
            if self._tls is None:
                return super().finish_request(request, client_address)
            if gate:
                gate._wait()
            with self._tls.wrap_socket(request, server_side=True) as stream:
                super().finish_request(stream, client_address)
        except (ConnectionError, TimeoutError, ssl.SSLError):
            pass  # A failed handshake or a cancelled pull is a normal test input.

    def add(self, path, body=b"", headers=None, status=200, pause_at=None,
            disconnect_at=None, *, identity=None, method=None):
        """Replace a response for future requests. Offsets count bytes after headers.

        "headers" pauses or disconnects before the status line. Use "*" as a fallback.
        identity and method optionally select e.g. an anonymous challenge or HEAD.
        """
        if isinstance(body, str):
            body = body.encode()
        if isinstance(disconnect_at, int) and disconnect_at >= len(body):
            raise ValueError("disconnect_at must precede EOF")
        items = list(headers.items() if hasattr(headers, "items") else headers or ())
        names = {k.lower() for k, _ in items}
        if status not in (204, 304) and names.isdisjoint({"content-length", "transfer-encoding"}):
            items.append(("Content-Length", str(len(body))))
        rule = _Rule(status, body, tuple(items), pause_at, disconnect_at)
        return self._install(path, rule, identity, method)

    def forward(self, path, *, pause_at=None, disconnect_at=None):
        """Inject a barrier or short read into the actual backend response."""
        if not self.backend:
            raise ValueError("no backend configured")
        return self._install(path, _Rule(pause_at=pause_at, disconnect_at=disconnect_at))

    def _install(self, path, rule, identity=None, method=None):
        limit = rule.disconnect_at
        if limit == "headers":
            limit = -1
        elif limit is not None and (not isinstance(limit, int) or limit < 0):
            raise ValueError("disconnect_at must be 'headers' or a byte offset")
        if limit is None and rule.status is not None:
            limit = len(rule.body)
        pause = rule.pause_at
        if pause not in (None, "headers"):
            if not isinstance(pause, int) or pause < 0 or (limit is not None and pause > limit):
                raise ValueError("pause_at must be within the transmitted body")
        if method is not None:
            method = method.upper()
        with self.fixture._changed:
            self._rules[path, identity, method] = rule
            if rule.pause_at is not None:
                self.fixture._gates.append(rule.gate)
        return rule.gate

    def clear(self, path):
        with self.fixture._changed:
            for key in list(self._rules):
                if key[0] == path:
                    del self._rules[key]

    def count(self, method, path):
        with self.fixture._changed:
            return self._counts[method.upper(), path]

    def wait_count(self, method, path, minimum, timeout=5):
        with self.fixture._changed:
            return self.fixture._changed.wait_for(
                lambda: self._counts[method.upper(), path] >= minimum, timeout
            )

    def _lookup(self, method, target, headers):
        path, _, query = target.partition("?")
        auth = headers.get_all("Authorization", [])
        identity = "unknown" if auth else "anonymous"
        if len(auth) == 1:
            identity = self.fixture._identities.get(auth[0], "unknown")
        safe = {k.lower(): v if k.lower() in _HEADERS else "[redacted]"
                for k, v in headers.items() if k.lower() != "authorization"}
        with self.fixture._changed:
            self.fixture._trace.append(dict(endpoint=self.name, method=method, path=path,
                                            query=_safe_query(query), identity=identity,
                                            headers=safe, time=monotonic()))
            self._counts[method, path] += 1
            self.fixture._changed.notify_all()
            for route in (path, "*"):
                for label in (identity, None):
                    for verb in (method, None):
                        rule = self._rules.get((route, label, verb))
                        if rule is not None:
                            return rule
            return self._default


def _end_to_end(headers):
    excluded = {"connection", "proxy-connection", "keep-alive", "transfer-encoding",
                "te", "trailer", "upgrade", "proxy-authorization", "proxy-authenticate"}
    for value in headers.get_all("Connection", []):
        excluded.update(name.strip().lower() for name in value.split(","))
    return [(k, v) for k, v in headers.items() if k.lower() not in excluded]


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 120

    def log_message(self, *args):
        pass

    def do_GET(self):
        rule = self.server._lookup(self.command, self.path, self.headers)
        self.close_connection = True
        if rule.status is not None:
            self._send(rule, rule.status, rule.headers, BytesIO(rule.body))
            return
        with closing(HTTPConnection(self.server.backend, timeout=self.timeout)) as backend:
            try:
                backend.putrequest(self.command, self.path, skip_host=True, skip_accept_encoding=True)
                for name, value in _end_to_end(self.headers):
                    backend.putheader(name, value)
                backend.putheader("Connection", "close")
                backend.endheaders()
                response = backend.getresponse()
            except (OSError, HTTPException):
                self.send_error(502)
                return
            with response:
                try:
                    self._send(rule, response.status, _end_to_end(response.headers), response)
                except (OSError, HTTPException):
                    pass  # Never send a replacement status after committing headers.

    do_HEAD = do_GET

    def _send(self, rule, status, headers, body):
        if rule.pause_at == "headers":
            rule.gate._wait()
        if rule.disconnect_at == "headers":
            return
        self.send_response_only(status)
        names = {name.lower() for name, _ in headers}
        for name, value in headers:
            if name.lower() != "connection":
                self.send_header(name, value)
        has_body = self.command != "HEAD" and status not in (204, 304)
        chunked = has_body and "content-length" not in names
        if chunked and "transfer-encoding" not in names:
            self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Connection", "close")
        self.end_headers()
        if not has_body:
            return

        sent = 0
        while True:
            size = 65536
            if sent == rule.pause_at:
                rule.gate._wait()
            elif isinstance(rule.pause_at, int) and sent < rule.pause_at:
                size = min(size, rule.pause_at - sent)
            if rule.disconnect_at is not None:
                if sent >= rule.disconnect_at:
                    return
                size = min(size, rule.disconnect_at - sent)
            # read() can wait for the whole buffer while the source is paused.
            data = body.read1(size)
            if not data:
                if chunked:
                    self.wfile.write(b"0\r\n\r\n")
                return
            if chunked:
                data_frame = f"{len(data):x}\r\n".encode() + data + b"\r\n"
                self.wfile.write(data_frame)
            else:
                self.wfile.write(data)
            sent += len(data)
