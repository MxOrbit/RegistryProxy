"""Real-time Bridge failover and streaming checks against scripted TLS peers.

Run python3 tests/bridge/timing.py in the HA lab with HA_BINARY pointing to
ha-runner and PYTHONPATH=tests/ha:tests/bridge. Both --suite scheduler and
--suite body include the long download. The default runs each case once.
"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import closing, contextmanager
from email.utils import formatdate
from http.client import HTTPConnection, IncompleteRead
from io import BytesIO
import json
import ssl
from threading import Lock
from time import monotonic, sleep, time
from urllib.parse import parse_qsl, urlsplit

from fixture import Fixture, _Handler
from lab import Lab
from registry import digest


HOP = "x-registryproxy-bridge"
RESULT = "x-registryproxy-result"
HUB = "registry-1.docker.io"
GHCR = "ghcr.io"
TAG = "/v2/org/test/manifests/latest"
CHUNK = 65536
DATA = b"".join(bytes([i]) * CHUNK for i in range(9))
BLOB = "/v2/org/test/blobs/" + digest(DATA)
START_LOCK = Lock()


class PeerHandler(_Handler):
    def do_GET(self):
        # The fixture redacts the hop value in its trace. Check it on the wire.
        if self.headers.get_all(HOP) != ["1"] or RESULT in self.headers:
            self.server.bad_marker = True
        self.server.peer = self.connection
        super().do_GET()


class PacedBody(BytesIO):
    def read1(self, size):
        if 0 < self.tell() < len(DATA):
            sleep(4)
        return super().read1(size)


class PacedHandler(PeerHandler):
    def _send(self, rule, status, headers, body):
        super()._send(rule, status, headers, PacedBody(body.read()))


def check_time(actual, expected):
    # Allow for timer granularity and scheduling on a shared runner.
    assert expected - 0.3 <= actual <= expected + 1.25, (actual, expected)


def clean(headers):
    assert all(key not in headers for key in (RESULT, HOP, "WWW-Authenticate"))


class Scenario:
    def __init__(self, lab, f, label, groups, bad_cert, settings, blob_rate):
        self.f = f
        self.label = label
        self.upstream = urlsplit(lab.registry.url).netloc
        self.endpoints = {}
        self.checked = 0
        self.events = []
        self.no_http = Counter()
        self.trap = f.endpoint("direct")
        resolve = dict.fromkeys((HUB, "docker.io", GHCR, "auth.docker.io"), self.trap.address)
        addresses = {}
        for name in dict.fromkeys("".join(groups)):
            endpoint = f.endpoint(name)
            endpoint.RequestHandlerClass = PeerHandler
            endpoint.bad_marker = False
            self.endpoints[name] = endpoint
            addresses[name] = endpoint.address
            self.reply(name)
        if bad_cert:
            resolve["wrong.test"] = self.endpoints["A"].address
            addresses["A"] = f"wrong.test:{self.endpoints['A'].server_port}"
            self.no_http["A"] = 1
        settings["groups"] = [
            {"endpoints": [{"address": addresses[name]} for name in group]}
            for group in groups
        ]
        if blob_rate is not None:
            for group in settings["groups"]:
                group["minBlobBytesPerSecond"] = blob_rate
        # Serialize port selection and registration on the shared Lab exit stack.
        with START_LOCK:
            self.app = lab.start(CACHE_MODE="none", TEST_CA=str(f.ca), RUST_LOG="info",
                                 BRIDGE_CONFIG=json.dumps(settings),
                                 TEST_RESOLVE=json.dumps(resolve), AUTH_URL=self.trap.url)
        self.start = monotonic()
        assert not f.trace

    def reply(self, name, status=200, source="origin", *, retry=None, path=TAG, **fault):
        headers = [] if source is None else [(RESULT, source)]
        if retry is not None:
            headers.append(("Retry-After", str(retry)))
        if source == "entry":
            headers.append(("WWW-Authenticate", "Basic"))
        body = DATA if path == BLOB else name.encode()
        return self.endpoints[name].add(path, body, headers, status, **fault)

    def expect(self, order, ns=None, path=TAG):
        rows = self.f.trace[self.checked:]
        observed = "".join(row["endpoint"] for row in rows)
        assert observed == order, (self.label, order, observed, self.events)
        for row in rows:
            assert (row["method"], row["path"], row["identity"]) == ("GET", path, "anonymous")
            query = parse_qsl(row["query"], keep_blank_values=True)
            if query == [("ns", "docker.io")]:
                query = [("ns", HUB)]
            assert query == [("ns", ns or self.upstream)], (self.label, query)
        self.checked += len(rows)

    def get(self, order, status=200, ns=None, path=TAG, timeout=8):
        target = path if ns is None else f"{path}?ns={ns}"
        start = monotonic()
        code, headers, body = self.f.request(self.app.url, target, timeout=timeout)
        elapsed = monotonic() - start
        self.expect(order, ns, path)
        assert code == status, (self.label, order, status, code)
        if not order:
            assert elapsed < 1, (self.label, elapsed)
        clean(headers)
        if status == 200:
            assert body == (DATA if path == BLOB else order[-1].encode())
        retry = headers.get("Retry-After")
        event = f"{ns or 'default'}/{order or '-'}={code}@{elapsed:.3f}s"
        if retry is not None:
            event += f"(retry={retry})"
        self.events.append(event)
        return retry

    def finish(self):
        self.expect("")
        assert self.trap.connections == 0
        counts = Counter(row["endpoint"] for row in self.f.trace)
        for name, endpoint in self.endpoints.items():
            assert not endpoint.bad_marker, (self.label, name)
            assert endpoint.connections == counts[name] + self.no_http[name], (
                self.label, name, endpoint.connections, counts[name])
        trace = [f"{r['endpoint']}@{r['time'] - self.start:.3f}" for r in self.f.trace]
        print(f"PASS {self.label} elapsed={monotonic() - self.start:.3f}s",
              "GET=" + ",".join(trace), "TLS_only=" + str(dict(self.no_http)),
              *self.events, flush=True)


@contextmanager
def scenario(lab, label, groups=("AB",), *, bad_cert=False, blob_rate=None, **settings):
    with Fixture() as f:
        case = Scenario(lab, f, label, groups, bad_cert, settings, blob_rate)
        try:
            yield case
        except Exception as error:
            error.add_note(f"{label}: {case.events}, GET={[r['endpoint'] for r in f.trace]}")
            raise
        finally:
            case.app.stop()
        case.finish()


def endpoint_faults(lab):
    for label, status, source in [
        ("certificate", 200, "origin"), ("entry", 401, "entry"), ("proxy", 502, "proxy"),
        ("unmarked", 502, None), ("unknown", 502, "bogus"), ("duplicate", 403, "unsupported"),
    ]:
        bad_cert = label == "certificate"
        with scenario(lab, label, bad_cert=bad_cert, cooldown="2s") as s:
            if label == "duplicate":
                s.endpoints["A"].add(TAG, b"x", [(RESULT, source), (RESULT, "origin")], status)
            else:
                s.reply("A", status, source)
            s.get("B" if bad_cert else "AB")
            s.reply("A")
            s.get("B", ns=GHCR)
            if not bad_cert:
                sleep(2.15)
                s.get("A")


def default_cooldown(lab):
    with scenario(lab, "disconnect") as s:
        s.reply("A", disconnect_at="headers")
        s.get("AB")
        s.reply("A")
        s.get("B", ns=GHCR)
        sleep(29)
        s.get("B")
        sleep(1.25)
        s.get("A")


def route_faults(lab):
    for label, status, source in [
        ("transport", 502, "transport"), ("origin-5xx", 503, "origin"),
        ("ordinary-429", 429, "origin"),
    ]:
        with scenario(lab, label, cooldown="2s") as s:
            s.reply("A", status, source)
            s.get("AB", ns=HUB)
            s.reply("A")
            s.get("B", ns=HUB)
            s.get("A", ns=GHCR)
            sleep(2.15)
            s.get("A", ns=HUB)


def classifications(lab):
    with scenario(lab, "skip-group", ("AB", "C")) as s:
        s.reply("A", 403, "unsupported")
        s.get("AC")
        s.reply("A", 400, "request")
        s.get("B")
        s.get("A", 400, GHCR)
        s.reply("A")
        s.get("A", ns=GHCR)
    with scenario(lab, "gateway-only", ("AB", "AC")) as s:
        s.reply("A", 401, "entry")
        s.reply("B", 502, None)
        s.reply("C", 502, "bogus")
        s.get("ABC", 502)


def rate_limits(lab):
    with scenario(lab, "all-limited", ("A", "B")) as s:
        s.reply("A", 429, retry=3)
        s.reply("B", 429, retry=20)
        assert s.get("AB", 429) == "3"
        s.reply("A")
        s.get("A", ns=GHCR)
        sleep(1.25)
        assert s.get("", 429) == "2"
        sleep(1.9)
        s.get("A")
    with scenario(lab, "date-and-cap", ("A",)) as s:
        until = int(time()) + 45
        s.reply("A", 429, retry=formatdate(until, usegmt=True))
        retry = int(s.get("A", 429))
        assert abs(retry - (until - time())) <= 1.1, retry
        assert int(s.get("", 429)) in (retry, retry - 1)
        s.reply("A", 429, retry=86400)
        assert s.get("A", 429, GHCR) == "600"
        assert s.get("", 429, GHCR) == "600"
    for value in ("0", formatdate(time() - 120, usegmt=True), "broken"):
        with scenario(lab, f"ordinary-retry-{value}") as s:
            s.reply("A", 429, retry=value)
            s.get("AB")
            s.reply("A")
            s.reply("B", 503)
            s.get("B", 503)
            s.get("A")


def fail_open(lab):
    with scenario(lab, "global-fail-open", ("AB", "AC")) as s:
        s.reply("A", 500)
        s.reply("B", 502)
        s.get("ABC")
        s.reply("C", 503)
        s.get("C", 503)
        s.get("ABC", 503)
        s.reply("A", 429, retry=60)
        s.get("ABC", 503)
        s.reply("A")
        s.reply("C")
        s.get("BC")
        s.get("C")


def concurrent_limit(lab, old_status):
    # The older request already has A and B in its candidate list. The newer
    # request blocks both before A finishes the older response.
    with scenario(lab, f"late-{old_status}") as s, ThreadPoolExecutor(1) as pool:
        gate = s.reply("A", old_status, pause_at="headers")
        old = pool.submit(s.f.request, s.app.url, TAG, timeout=8)
        try:
            assert gate.paused.wait(3)
            s.expect("A")
            s.reply("A", 429, retry=60)
            s.reply("B", 429, retry=120)
            assert s.get("AB", 429) == "60"
            assert not old.done()
        finally:
            gate.resume.set()
        code, headers, body = old.result(4)
        s.expect("")
        clean(headers)
        if old_status == 200:
            assert (code, body) == (200, b"A")
        else:
            assert code == 429 and 59 <= int(headers["Retry-After"]) <= 60
        s.events.append(f"old={code}")
        s.reply("A")
        assert 59 <= int(s.get("", 429)) <= 60


def tls_timeout(lab):
    with scenario(lab, "connect-timeout") as s:
        gate = s.endpoints["A"].block_tls()
        s.no_http["A"] = 1
        start = monotonic()
        s.get("B", timeout=12)
        assert gate.paused.is_set()
        check_time(s.f.trace[0]["time"] - start, 5)
        gate.resume.set()
        s.get("B", ns=GHCR)


def header_timeout(lab):
    with scenario(lab, "headers-including-connect") as s, ThreadPoolExecutor(1) as pool:
        tls = s.endpoints["A"].block_tls()
        headers = s.reply("A", pause_at="headers")
        start = monotonic()
        pending = pool.submit(s.get, "AB", timeout=20)
        assert tls.paused.wait(3)
        sleep(2.5)
        tls.resume.set()
        assert headers.paused.wait(3)
        pending.result(18)
        check_time(s.f.trace[1]["time"] - start, 15)
        headers.resume.set()


def budget(lab, short=False):
    settings = {"retryBudget": "4s"} if short else {}
    groups = ("A", "AB", "C") if short else ("AB", "BC", "D")
    with scenario(lab, "budget-short" if short else "budget-default", groups, **settings) as s:
        with ThreadPoolExecutor(1) as pool:
            if not short:
                s.reply("A", pause_at="headers")
            delay = s.reply("A" if short else "B", 503, pause_at="headers")
            last = s.reply("B" if short else "C", pause_at="headers")
            start = monotonic()
            pending = pool.submit(s.get, "AB" if short else "ABC", 504, timeout=9 if short else 36)
            assert delay.paused.wait(3 if short else 18)
            sleep(1.75 if short else 6)
            delay.resume.set()
            assert last.paused.wait(3)
            pending.result(13)
            elapsed = monotonic() - start
            check_time(elapsed, 4 if short else 30)
            if not short:
                check_time(s.f.trace[1]["time"] - start, 15)
            remaining = elapsed - (s.f.trace[-1]["time"] - start)
            check_time(remaining, 2.25 if short else 9)
            s.events.append(f"deadline={elapsed:.3f}s final_wait={remaining:.3f}s")
            last.resume.set()


def cancelled(s, gate):
    # With the handler stopped at its gate, EOF must come from the proxy.
    peer = s.endpoints["A"].peer
    start = monotonic()
    peer.settimeout(2)
    try:
        assert peer.recv(1) == b""
    except (ConnectionResetError, ssl.SSLEOFError):
        pass
    finally:
        gate.resume.set()
    s.events.append(f"cancel_to_close={monotonic() - start:.3f}s")
    sleep(0.25)
    s.expect("")


def cancel_headers(lab):
    with scenario(lab, "cancel-headers") as s:
        gate = s.reply("A", 503, pause_at="headers")
        with closing(HTTPConnection(urlsplit(s.app.url).netloc, timeout=5)) as client:
            client.request("GET", TAG)
            assert gate.paused.wait(3)
            s.expect("A")
        cancelled(s, gate)
        s.reply("A")
        s.get("A")


def long_body(lab):
    with scenario(lab, "long-body") as s:
        s.endpoints["A"].RequestHandlerClass = PacedHandler
        s.reply("A", path=BLOB)
        start = monotonic()
        with s.f.stream(s.app.url, BLOB, timeout=9) as response:
            assert response.status == 200
            clean(response.headers)
            arrivals = []
            for offset in range(0, len(DATA), CHUNK):
                assert response.read(CHUNK) == DATA[offset:offset + CHUNK]
                arrivals.append(round(monotonic() - start, 3))
            assert response.read() == b""
        s.expect("A", path=BLOB)
        assert arrivals[0] < 3 and arrivals[-1] > 30
        assert s.app.log.read_text().count("bridge blob slow") == 1
        s.endpoints["A"].RequestHandlerClass = PeerHandler
        s.reply("B", path=BLOB)
        s.get("A", path=BLOB)
        s.events.append(f"bytes={len(DATA)} chunks_s={arrivals}")


@contextmanager
def slow_blob(s, name, prefix=""):
    before = s.app.log.read_text().count("bridge blob slow")
    gate = s.reply(name, path=BLOB, pause_at=CHUNK)
    with s.f.stream(s.app.url, BLOB, timeout=45) as response:
        try:
            assert response.status == 200 and gate.paused.wait(3)
            assert response.read(CHUNK) == DATA[:CHUNK]
            s.expect(prefix + name, path=BLOB)
            s.reply(name, path=BLOB)
            deadline = monotonic() + 18
            while s.app.log.read_text().count("bridge blob slow") == before:
                assert monotonic() < deadline, "missing slow-read diagnostic"
                sleep(0.05)
            yield
        finally:
            gate.resume.set()
        assert response.read() == DATA[CHUNK:]


def slow_pair(lab):
    with scenario(lab, "slow-pair", ("ABC", "D"), blob_rate=262144) as s:
        with slow_blob(s, "A"):
            s.get("A")  # Tag resolution retains the configured order.
            s.get("A", ns=GHCR, path=BLOB)
            with slow_blob(s, "B"):
                s.get("A", path=BLOB)
        s.get("A", path=BLOB)


def slow_backup_failure(lab):
    with scenario(lab, "slow-backup-failure", ("ABC",), blob_rate=262144) as s:
        with slow_blob(s, "A"):
            s.reply("B", 429, retry=60, path=BLOB)
            s.get("BA", path=BLOB)
            s.get("A", path=BLOB)


def slow_backup_cools_before_dispatch(lab):
    with scenario(lab, "slow-backup-cools", ("D", "ABC"), blob_rate=262144) as s:
        s.reply("D", 404, path=BLOB)
        with slow_blob(s, "A", prefix="D"), ThreadPoolExecutor(1) as pool:
            gate = s.reply("D", 404, path=BLOB, pause_at="headers")
            pending = pool.submit(s.f.request, s.app.url, BLOB)
            try:
                assert gate.paused.wait(3)
                s.expect("D", path=BLOB)
                s.reply("D", 404, path=BLOB)
                s.reply("B", 503, path=BLOB)
                s.get("DBA", path=BLOB)
            finally:
                gate.resume.set()
            status, _, body = pending.result(4)
            assert status == 200 and body == DATA
            s.expect("A", path=BLOB)


def interrupted_body(lab, fault):
    with scenario(lab, fault) as s:
        limit = CHUNK if fault == "truncated" else None
        gate = s.reply("A", path=BLOB, pause_at=CHUNK, disconnect_at=limit)
        s.reply("B", path=BLOB)
        with s.f.stream(s.app.url, BLOB, timeout=68) as response:
            assert response.status == 200 and int(response.headers["Content-Length"]) == len(DATA)
            clean(response.headers)
            assert gate.paused.wait(3)
            assert response.read(CHUNK) == DATA[:CHUNK]
            s.expect("A", path=BLOB)
            start = monotonic()
            if fault == "truncated":
                gate.resume.set()
            if fault != "cancel-body":
                try:
                    response.read()
                except IncompleteRead as error:
                    assert not error.partial
                except ConnectionResetError:
                    pass
                else:
                    raise AssertionError("incomplete body reported success")
                elapsed = monotonic() - start
                check_time(elapsed, 60 if fault == "idle" else 0)
                s.events.append(f"partial={CHUNK}/{len(DATA)} wait={elapsed:.3f}s")
        if fault == "cancel-body":
            cancelled(s, gate)
        gate.resume.set()
        s.expect("")
        s.reply("A", path=BLOB)
        s.get("A" if fault == "cancel-body" else "B", path=BLOB)


def run(suite):
    cases = [(long_body,)]
    if suite in ("all", "body"):
        cases.extend([(interrupted_body, "idle"), (interrupted_body, "truncated"),
                      (interrupted_body, "cancel-body"), (slow_pair,), (slow_backup_failure,),
                      (slow_backup_cools_before_dispatch,)])
    if suite in ("all", "scheduler"):
        cases.extend([(default_cooldown,), (budget,), (header_timeout,), (endpoint_faults,),
                      (route_faults,), (tls_timeout,), (budget, True), (cancel_headers,),
                      (rate_limits,), (fail_open,), (concurrent_limit, 200),
                      (concurrent_limit, 503), (classifications,)])
    failures = []
    with Lab() as lab, ThreadPoolExecutor(8) as pool:
        pending = {pool.submit(fn, lab, *args): (fn.__name__, *args) for fn, *args in cases}
        for future in as_completed(pending):
            try:
                future.result()
            except Exception as error:
                error.add_note(f"case={pending[future]}")
                failures.append(error)
        for path in (TAG, BLOB, "/v2/"):
            assert lab.registry.count("GET", path) == 0, path
    if failures:
        raise ExceptionGroup("Bridge timing failures", failures)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", choices=("all", "scheduler", "body"), default="all")
    run(parser.parse_args().suite)
