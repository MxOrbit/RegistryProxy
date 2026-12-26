"""T41 real S3 upload, resource limits and interrupted blob streams."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing, contextmanager
from dataclasses import dataclass, field
from http.client import HTTPConnection, IncompleteRead
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
from shutil import copyfileobj
from tempfile import TemporaryFile
from threading import Barrier, Event, Lock, Thread
import time
from urllib.parse import parse_qs, unquote, urlsplit

if __package__:
    from .lab import Lab
    from .network import Gate
    from .registry import digest
else:
    from lab import Lab
    from network import Gate
    from registry import digest


MIB = 1024 * 1024
LIMIT = 192 * MIB + 17
MPU_SIZE = 25 * MIB + 17


def _until(condition, stage, timeout=30):
    deadline = time.monotonic() + timeout
    while True:
        result = condition()
        if result:
            return result
        if time.monotonic() >= deadline:
            raise TimeoutError(stage)
        time.sleep(0.05)


def _operation(method, query):
    if method == "POST" and "uploads" in query:
        return "CreateMultipartUpload"
    if "uploadId" in query:
        return {"POST": "CompleteMultipartUpload", "PUT": "UploadPart",
                "DELETE": "AbortMultipartUpload", "GET": "ListParts"}[method]
    if "uploads" in query:
        return "ListMultipartUploads"
    if "list-type" in query:
        return "ListObjectsV2"
    return {"HEAD": "HeadObject", "GET": "GetObject", "PUT": "PutObject",
            "DELETE": "DeleteObject"}.get(method, method)


@dataclass
class _Barrier:
    hit: Event = field(default_factory=Event)
    resume: Event = field(default_factory=Event)

    def wait(self, timeout=20):
        if not self.hit.wait(timeout):
            raise TimeoutError("S3 barrier was not reached")


class S3Proxy:
    """Use lab.start(S3_ENDPOINT=proxy.endpoint). Keys exclude the bucket.

    With proxy.pause("UploadPart", key=key) as barrier, barrier.wait() waits
    for arrival. Exit the block or set barrier.resume to release all matches.
    response=True holds replies after MinIO processes the request. drop=True
    closes the connection on release. Direct lab.s3 calls bypass these faults.
    """

    def __init__(self):
        endpoint = urlsplit(os.environ["S3_ENDPOINT"])
        if endpoint.scheme != "http" or not endpoint.hostname:
            raise ValueError("S3Proxy requires an HTTP lab endpoint")
        self.address = endpoint.netloc
        self._lock = Lock()
        self._barriers = {}
        self._spools = {}
        self._calls = []

    def __enter__(self):
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), _S3Handler)
        self._server.proxy = self
        self.endpoint = f"http://127.0.0.1:{self._server.server_port}"
        self._thread = Thread(target=self._server.serve_forever, args=(0.05,))
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._server.shutdown()
        self._server.server_close()
        self._thread.join()

    def count(self, operation, key=None, *, prefix="", status=None):
        """Count arrivals, or backend responses with the given HTTP status."""
        with self._lock:
            return sum(name == operation and (key is None or target == key)
                       and target.startswith(prefix) and code == status
                       for name, target, code in self._calls)

    def spool_get(self, key):
        """Drain the next successful GET to disk before sending its headers.

        MinIO can then delete the object while the client is still reading.
        The returned event signals when the downstream transfer ends.
        """
        finished = Event()
        with self._lock:
            if key in self._spools:
                raise RuntimeError(f"GET already armed for {key}")
            self._spools[key] = finished
        return finished

    def _get_source(self, key, reply, stack):
        with self._lock:
            finished = self._spools.pop(key, None)
        if finished is None:
            return reply
        stack.callback(finished.set)
        saved = stack.enter_context(TemporaryFile())
        copyfileobj(reply, saved, 65536)
        if saved.tell() != int(reply.getheader("Content-Length")):
            raise ConnectionError("short S3 GET while spooling")
        saved.seek(0)
        return saved

    @contextmanager
    def pause(self, operation, key=None, *, response=False, drop=False):
        barrier = _Barrier()
        selector = operation, key, response
        with self._lock:
            if selector in self._barriers:
                raise RuntimeError(f"duplicate S3 barrier {selector}")
            self._barriers[selector] = barrier, drop
        try:
            yield barrier
        finally:
            with self._lock:
                del self._barriers[selector]
            barrier.resume.set()

    def _observe(self, operation, key, status=None):
        response = status is not None
        with self._lock:
            self._calls.append((operation, key, status))
            match = self._barriers.get((operation, key, response))
            if match is None:
                match = self._barriers.get((operation, None, response))
        if match is None:
            return False
        barrier, drop = match
        barrier.hit.set()
        if not barrier.resume.wait(120):
            raise TimeoutError(f"stalled S3 {operation}")
        return drop


class _S3Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 30

    def log_message(self, *args):
        pass

    def _copy(self, backend, length):
        while length:
            chunk = self.rfile.read(min(length, 65536))
            if not chunk:
                raise ConnectionError("short S3 request")
            backend.send(chunk)
            length -= len(chunk)

    def _request_body(self, backend):
        if self.headers.get("Transfer-Encoding", "").lower() != "chunked":
            self._copy(backend, int(self.headers.get("Content-Length", 0)))
            return
        while True:
            header = self.rfile.readline(65536)
            if not header:
                raise ConnectionError("missing S3 chunk")
            backend.send(header)
            length = int(header.partition(b";")[0], 16)
            if not length:
                while trailer := self.rfile.readline(65536):
                    backend.send(trailer)
                    if trailer == b"\r\n":
                        return
                raise ConnectionError("missing S3 trailers")
            self._copy(backend, length + 2)

    def _relay(self):
        self.close_connection = True
        proxy = self.server.proxy
        target = urlsplit(self.path)
        operation = _operation(self.command, parse_qs(target.query, keep_blank_values=True))
        key = unquote(target.path.lstrip("/").partition("/")[2])
        try:
            if proxy._observe(operation, key):
                return
            with closing(HTTPConnection(proxy.address, timeout=30)) as backend:
                backend.putrequest(self.command, self.path, skip_host=True, skip_accept_encoding=True)
                for name, value in self.headers.raw_items():
                    backend.putheader(name, value)
                backend.endheaders()
                self._request_body(backend)
                with backend.getresponse() as reply, ExitStack() as stack:
                    complete = reply.read() if operation == "CompleteMultipartUpload" else b""
                    if proxy._observe(operation, key, reply.status):
                        return
                    source = reply
                    if operation == "GetObject" and reply.status == 200:
                        source = proxy._get_source(key, reply, stack)
                    self.send_response_only(reply.status, reply.reason)
                    for name, value in reply.getheaders():
                        if name.lower() not in ("connection", "transfer-encoding"):
                            self.send_header(name, value)
                    self.send_header("Connection", "close")
                    self.end_headers()
                    if complete:
                        self.wfile.write(complete)
                    while chunk := source.read(65536):
                        self.wfile.write(chunk)
        except (ConnectionError, IncompleteRead):
            pass

    do_GET = do_HEAD = do_PUT = do_POST = do_DELETE = _relay


def _check(ok, message):
    if not ok:
        raise AssertionError(message)


def _payload(marker, length=MPU_SIZE):
    body = bytearray(marker) * length
    for offset in range(0, length, MIB):
        body[offset] = offset // MIB
    return body


def _read(stream, body, start=0, end=None):
    end = len(body) if end is None else end
    expected = memoryview(body)
    while start < end:
        chunk = stream.read(min(end - start, 256 * 1024))
        _check(chunk and chunk == expected[start:start + len(chunk)], f"invalid data at {start}")
        start += len(chunk)
    if end == len(body):
        _check(stream.read(1) == b"", "unexpected bytes after blob")


def _truncated(stream, received, length):
    try:
        while chunk := stream.read1(65536):
            received += len(chunk)
    except IncompleteRead as error:
        received += len(error.partial)
    except ConnectionResetError:
        pass
    _check(0 < received < length, f"expected truncation, received {received}/{length}")
    return received


def _tmp(process):
    files = {}
    for path in (process.directory / "tmp").iterdir():
        try:
            files[path.name] = path.stat().st_size
        except FileNotFoundError:
            pass
    return files


def _rss(process):
    status = Path(f"/proc/{process.pid}/status").read_text().splitlines()
    values = {line.split(":")[0]: int(line.split()[1]) * 1024
              for line in status if line.startswith(("VmRSS:", "VmHWM:"))}
    return values["VmRSS"], values["VmHWM"]


def _observe(lab, process, stage, size):
    def idle():
        return not lab.db("""
            SELECT pid FROM pg_stat_activity
            WHERE datname = current_database() AND pid <> pg_backend_pid()
              AND backend_type = 'client backend' AND xact_start IS NOT NULL
        """)

    _until(idle, f"{stage} held a PG transaction", timeout=2)
    files = _tmp(process)
    _check(list(files.values()) == [size], f"{stage} unexpected tmp {files}")
    rss, peak = _rss(process)
    print(f"{stage} transactions=0 tmp={size} RSS={rss} peak={peak}", flush=True)
    return peak


class _Blob:
    def __init__(self, lab, body, identifier=None):
        self.lab = lab
        self.body = body
        self.identifier = identifier or digest(body)
        self.hex = self.identifier.removeprefix("sha256:")
        self.path = f"/v2/{lab.registry.prefix}/blobs/{self.identifier}"
        self.prefix = f"{lab.prefix}blobs/sha256/{self.hex}/"
        self.route()

    def route(self, pause_at=None):
        return self.lab.registry.add(self.path, self.body, {
            "Content-Type": "application/octet-stream", "Docker-Content-Digest": self.identifier,
        }, pause_at=pause_at)

    @contextmanager
    def paused(self, offset):
        upstream = self.route(offset)
        try:
            yield upstream
        finally:
            upstream.resume.set()

    @contextmanager
    def open(self, process, status=200):
        with closing(HTTPConnection(urlsplit(process.url).netloc, timeout=30)) as client:
            client.request("GET", self.path)
            with client.getresponse() as stream:
                _check(stream.status == status, f"{self.path} expected {status}, got {stream.status}")
                if status == 200:
                    _check(stream.getheader("Content-Length") == str(len(self.body)),
                           f"{self.path} incorrect Content-Length")
                yield stream

    def fetch(self, process):
        with self.open(process) as stream:
            _read(stream, self.body)

    def gets(self):
        return self.lab.registry.count("GET", self.path)

    def leases(self):
        return self.lab.db("""
            SELECT object_id, owner, lease_until > clock_timestamp()
            FROM registryproxy.download_leases WHERE digest = %s
        """, (self.hex,))

    def owner(self, *processes):
        leases = self.leases()
        _check(len(leases) == 1 and leases[0][2] and
               leases[0][1] in {process.internal for process in processes},
               f"{self.path} unexpected ownership {leases}")
        return leases[0][0]

    def active(self):
        return self.lab.db("""
            SELECT object_id, size_bytes FROM registryproxy.objects
            WHERE kind = 'blob' AND digest = %s AND delete_after IS NULL
        """, (self.hex,))

    def unpublished(self, proxy):
        _check(not self.active(), f"{self.path} published unexpectedly")
        _check(proxy.count("CompleteMultipartUpload", prefix=self.prefix) == 0,
               f"{self.path} premature Complete")

    def no_writes(self, proxy):
        self.unpublished(proxy)
        for operation in ("PutObject", "CreateMultipartUpload", "UploadPart"):
            _check(not proxy.count(operation, prefix=self.prefix), f"{self.path} unexpected {operation}")
        _check(not self.uploads() and not self.objects(), f"{self.path} unexpected S3 data")

    def uploads(self):
        return [item["Key"] for item in self.lab.uploads() if item["Key"].startswith(self.prefix)]

    def objects(self):
        result = self.lab.s3.list_objects_v2(Bucket=self.lab.bucket, Prefix=self.prefix)
        return [item["Key"] for item in result.get("Contents", [])]

    def settled(self, process):
        _until(lambda: not self.leases() and not _tmp(process), f"{self.path} lease/tmp cleanup")

    def published(self, process, expected=None):
        rows = _until(self.active, f"{self.path} missing publication", timeout=60)
        object_id = rows[0][0]
        _check(rows == [(expected or object_id, len(self.body))], f"{self.path} invalid rows {rows}")
        key = self.prefix + str(object_id)
        self.settled(process)
        _check(self.objects() == [key], f"{self.path} incorrect S3 objects")
        result = self.lab.s3.get_object(Bucket=self.lab.bucket, Key=key)
        with closing(result["Body"]) as stream:
            _read(stream, self.body)
        return key


def _small(lab, proxy, owner):
    for body in (b"", b"registryproxy" * 137):
        blob = _Blob(lab, body)
        blob.fetch(owner)
        key = blob.published(owner)
        _check(proxy.count("PutObject", key, status=200) == 1 and not blob.uploads(),
               f"{key} expected one successful PutObject")
        _check(blob.gets() == 1, "duplicate upstream GET for small blob")
    print("PASS T41 empty and small PutObject", flush=True)


def _in_progress(blob, proxy, process, offset):
    object_id = blob.owner(process)
    key = blob.prefix + str(object_id)
    _until(lambda: list(_tmp(process).values()) == [offset], f"{key} tmp did not reach {offset}")
    _until(lambda: proxy.count("UploadPart", key, status=200), f"{key} no uploaded part")
    _check(blob.uploads() == [key] and not blob.objects(), f"{key} expected one pending MPU")
    blob.unpublished(proxy)
    return object_id


def _failed(blob, proxy, owner):
    blob.settled(owner)
    _until(lambda: not blob.uploads(), f"{blob.path} abandoned MPU")
    blob.unpublished(proxy)
    _check(not blob.objects(), f"{blob.path} left an S3 object")
    return proxy.count("AbortMultipartUpload", prefix=blob.prefix, status=204)


def _corrupt(lab, proxy, owner, peer):
    body = _payload(b"c")
    expected = digest(body)
    body[-1] ^= 1
    blob = _Blob(lab, body, expected)
    offset = len(body) - 1
    with blob.paused(offset) as upstream, ExitStack() as stack:
        original = stack.enter_context(blob.open(owner))
        _check(upstream.paused.wait(10), "F06 upstream did not pause")
        streams = [original, stack.enter_context(blob.open(owner)), stack.enter_context(blob.open(peer))]
        for stream in streams:
            _read(stream, body, end=offset - 1)
        _in_progress(blob, proxy, owner, offset)
        _check(blob.gets() == 1 and not _tmp(peer), "F06 peer did not join the same transfer")
        upstream.resume.set()
        lengths = [_truncated(stream, offset - 1, len(body)) for stream in streams]
    aborts = _failed(blob, proxy, owner)
    _check(blob.gets() == 1, "F06 retried a partially delivered stream")
    print(f"PASS F06 local, follower, peer bytes={lengths}/{len(body)} aborts={aborts}", flush=True)


def _bad_empty(lab, proxy, owner, peer, gate):
    blob = _Blob(lab, b"", digest(b"not empty"))

    def expect_error(process):
        with blob.open(process, 502) as response:
            response.read()

    with ThreadPoolExecutor(max_workers=1) as worker:
        paused = gate.pause("response")
        pending = worker.submit(expect_error, owner)
        try:
            _check(paused.wait(5), "F06 missing empty upstream response")
            blob.owner(owner)
            _check(not pending.done(), "F06 response before upstream headers")
            blob.no_writes(proxy)
        finally:
            gate.resume()
        pending.result(timeout=10)
    blob.settled(owner)
    expect_error(peer)
    blob.settled(peer)
    blob.no_writes(proxy)
    _check(blob.gets() == 2, "F06 expected one upstream request per invalid empty blob")
    print("PASS F06 invalid empty digest returned 502 on both replicas", flush=True)


def _budget(lab, proxy, owner):
    blob = _Blob(lab, _payload(b"q", LIMIT))
    overflow = _Blob(lab, b"b" * MIB)
    offset = 24 * MIB
    baseline, _ = _rss(owner)
    with proxy.pause("UploadPart") as stalled, blob.paused(offset) as upstream:
        with blob.open(owner) as stream:
            _read(stream, blob.body, end=offset - 1)
            _check(upstream.paused.wait(10), "Q6 upstream did not pause")
            stalled.wait()
            object_id = blob.owner(owner)
            key = blob.prefix + str(object_id)
            _check(blob.uploads() == [key], "Q6 expected pending MPU")
            blob.unpublished(proxy)
            overflow.fetch(owner)
            _until(lambda: not overflow.leases(), "Q6 overflow retained lease")
            overflow.no_writes(proxy)
            _observe(lab, owner, "Q6 upstream and S3 paused", offset)
            upstream.resume.set()
            _read(stream, blob.body, start=offset - 1)
        _check(blob.owner(owner) == object_id, "Q6 owner changed before S3 resumed")
        blob.unpublished(proxy)
        overflow.fetch(owner)
        _until(lambda: not overflow.leases(), "Q6 stalled upload overflow retained lease")
        overflow.no_writes(proxy)
        _check(overflow.gets() == 2, "Q6 expected one upstream GET per bypass")
        _observe(lab, owner, "Q6 client EOF with S3 paused", LIMIT)
    blob.published(owner, object_id)
    _check(proxy.count("UploadPart", key, status=200) >= 2 and
           proxy.count("CompleteMultipartUpload", key, status=200) == 1 and not blob.uploads(),
           "Q6 expected successful multipart upload")
    _, peak = _rss(owner)
    _check(peak - baseline < LIMIT // 2, f"Q6 RSS increased by {peak - baseline} for {LIMIT} bytes")
    overflow.fetch(owner)
    overflow.published(owner)
    recovery = _Blob(lab, _payload(b"r", LIMIT))
    recovery.fetch(owner)
    recovery.published(owner)
    _check(recovery.gets() == 1 and blob.gets() == 1, "Q6 unexpected upstream retry")
    print(f"PASS Q6 peak RSS growth={peak - baseline} full budget restored={LIMIT}", flush=True)


def _part_failure(lab, proxy, owner):
    blob = _Blob(lab, _payload(b"f"))
    with proxy.pause("UploadPart", response=True, drop=True) as part:
        part.resume.set()
        blob.fetch(owner)
        part.wait()
        aborts = _failed(blob, proxy, owner)
    _check(proxy.count("UploadPart", prefix=blob.prefix, status=200),
           "T41 no real part reached S3 before response loss")
    print(f"PASS T41 lost part response, verified client EOF, aborts={aborts} residual=0", flush=True)


def _uncertain(lab, proxy, owner, *, timeout):
    body = _payload(b"t" if timeout else b"d")
    blob = _Blob(lab, body)
    with proxy.pause("CompleteMultipartUpload", response=True, drop=True) as complete, \
            proxy.pause("HeadObject") as head:
        blob.fetch(owner)
        complete.wait()
        object_id = blob.owner(owner)
        key = blob.prefix + str(object_id)
        _check(proxy.count("CompleteMultipartUpload", key, status=200) == 1,
               "Complete failed before response loss")
        _check(blob.objects() == [key] and not blob.active(), "publication before Complete result")
        if not timeout:
            complete.resume.set()
        head.wait(timeout=15)
        _check(proxy.count("HeadObject", key) and not blob.active(),
               "expected HEAD for the same UUID before publication")
        _observe(lab, owner, "T41 HEAD paused", len(body))
    blob.published(owner, object_id)
    _check(proxy.count("HeadObject", key, status=200) and not blob.uploads(),
           "Complete recovery lacked successful HEAD")
    mode = "timeout" if timeout else "dropped reply"
    print(f"PASS T41 Complete {mode} recovered via HEAD {object_id}", flush=True)


def _takeover(blob, proxy, peer, contender):
    start = Barrier(2)
    following = Barrier(3)

    def compete(process):
        start.wait(timeout=5)
        with blob.open(process) as stream:
            _read(stream, blob.body, end=MIB)
            following.wait(timeout=10)
            _read(stream, blob.body, start=MIB)

    with ThreadPoolExecutor(max_workers=2) as workers, blob.paused(2 * MIB) as upstream:
        clients = [workers.submit(compete, process) for process in (peer, contender)]
        _check(upstream.paused.wait(10), "F03 missing takeover GET")
        following.wait(timeout=15)
        new_id = blob.owner(peer, contender)
        _check(blob.gets() == 3, "F03 expected one competing GET")
        blob.unpublished(proxy)
        upstream.resume.set()
        for client in clients:
            client.result(timeout=30)
    return new_id


def _kill_owner(lab, proxy, owner, peer, contender):
    blob = _Blob(lab, _payload(b"k"))
    offset = len(blob.body) * 99 // 100
    with blob.paused(offset) as upstream, blob.open(owner) as stream:
        _read(stream, blob.body, end=offset - 1)
        _check(upstream.paused.wait(10), "F03 upstream did not pause at 99%")
        old_id = _in_progress(blob, proxy, owner, offset)
        old_key = blob.prefix + str(old_id)
        _observe(lab, owner, "F03 99%", offset)
        owner.kill()
        _truncated(stream, offset - 1, len(blob.body))
    blob.unpublished(proxy)
    _check(blob.owner(owner) == old_id, "F03 lost original lease")
    blob.route()
    blob.fetch(peer)
    _check(blob.gets() == 2 and blob.owner(owner) == old_id, "F03 missing live-lease bypass")
    _check(not _tmp(peer) and proxy.count("CreateMultipartUpload", prefix=blob.prefix) == 1
           and not proxy.count("PutObject", prefix=blob.prefix), "F03 bypass tried to upload")
    blob.unpublished(proxy)
    expired = lab.db("""
        UPDATE registryproxy.download_leases
        SET lease_until = clock_timestamp() - interval '1 second'
        WHERE digest = %s AND object_id = %s AND lease_until > clock_timestamp()
        RETURNING object_id
    """, (blob.hex, old_id))
    _check(expired == [(old_id,)], "F03 failed to expire the killed owner's live lease")
    new_id = _takeover(blob, proxy, peer, contender)
    _check(new_id != old_id, "F03 reused the killed owner's UUID")
    new_key = blob.published(peer, new_id)
    blob.settled(contender)
    _check(not proxy.count("CompleteMultipartUpload", old_key), "F03 old owner attempted Complete")
    _check(proxy.count("CreateMultipartUpload", prefix=blob.prefix) == 2 and
           proxy.count("CompleteMultipartUpload", new_key, status=200) == 1 and
           blob.gets() == 3, "F03 duplicate takeover or failed Complete")
    _check(set(blob.uploads()) <= {old_key}, "F03 unexpected pending upload after takeover")
    print(f"PASS F03 99% old={old_id} Complete=0 bypass=1 takeover={new_id}", flush=True)


def main():
    with S3Proxy() as proxy, Lab() as lab:
        upstream = urlsplit(lab.registry.url)
        config = dict(S3_ENDPOINT=proxy.endpoint, CACHE_TEMP_MAX_SIZE=str(LIMIT))
        with Gate(upstream.hostname, upstream.port) as gate:
            owner = lab.start(**config, UPSTREAM=f"127.0.0.1:{gate.port}")
            peer = lab.start(**config)
            _small(lab, proxy, owner)
            _bad_empty(lab, proxy, owner, peer, gate)
            _budget(lab, proxy, owner)
            _corrupt(lab, proxy, owner, peer)
            _part_failure(lab, proxy, owner)
            _uncertain(lab, proxy, owner, timeout=False)
            _uncertain(lab, proxy, owner, timeout=True)
            _kill_owner(lab, proxy, owner, peer, lab.start(**config))


if __name__ == "__main__":
    main()
