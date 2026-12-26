"""T51 / Q4. Run three independent readers against one published blob."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import os
from pathlib import Path
from threading import Barrier
import time
from urllib.parse import unquote, urlsplit

if __package__:
    from .http_matrix import ReadProxy, active, eventually, request
    from .lab import Lab
    from .network import Gate
    from .outages import Blob, S3_WAIT, SQL_WAIT
else:
    from http_matrix import ReadProxy, active, eventually, request
    from lab import Lab
    from network import Gate
    from outages import Blob, S3_WAIT, SQL_WAIT


HITS = 1000
REFRESH = 30
TTL = 60
LOOKUP = """
    SELECT object_id,size_bytes,content_type FROM registryproxy.objects
    WHERE kind=$1 AND digest=$2 AND delete_after IS NULL
"""


def lookups(lab):
    return lab.db("""
        SELECT coalesce(sum(calls), 0)::bigint FROM public.pg_stat_statements
        WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
          AND toplevel AND regexp_replace(lower(query), '[[:space:]]+', '', 'g') = %s
    """, ("".join(LOOKUP.lower().split()),))[0][0]


def audit(lab):
    lab.db("""
        CREATE TABLE public.refresh_log (
            reader text DEFAULT current_setting('application_name'),
            written_at timestamptz DEFAULT clock_timestamp(),
            object_id uuid,
            previous timestamptz,
            accessed timestamptz
        );
        CREATE FUNCTION public.record_refresh() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF TG_LEVEL = 'STATEMENT' THEN
                INSERT INTO public.refresh_log DEFAULT VALUES;
            ELSE
                INSERT INTO public.refresh_log (object_id, previous, accessed)
                VALUES (NEW.object_id, OLD.last_accessed_at, NEW.last_accessed_at);
            END IF;
            RETURN NULL;
        END $$;
        CREATE TRIGGER refresh_batch AFTER UPDATE OF last_accessed_at ON registryproxy.objects
            FOR EACH STATEMENT EXECUTE FUNCTION public.record_refresh();
        CREATE TRIGGER refresh_object AFTER UPDATE OF last_accessed_at ON registryproxy.objects
            FOR EACH ROW EXECUTE FUNCTION public.record_refresh();
    """)


def check_cycles(lab, readers, identifier, epoch, cycles):
    rows = lab.db("""
        SELECT reader, extract(epoch FROM written_at - %s)::float8,
               object_id, previous, accessed
        FROM public.refresh_log ORDER BY written_at
    """, (epoch,))
    batches = {name: [] for name in readers}
    updates = {name: [] for name in readers}
    advanced = set()
    for name, elapsed, target, previous, accessed in rows:
        assert name in readers, (name, rows)
        cycle = round(elapsed / REFRESH)
        assert 1 <= cycle <= cycles and abs(elapsed - cycle * REFRESH) <= 5, rows
        if target is None:
            batches[name].append(cycle)
        else:
            assert target == identifier and accessed >= previous, rows
            updates[name].append(cycle)
            if accessed > previous:
                advanced.add(cycle)
    expected = list(range(1, cycles + 1))
    for name, (process, _) in readers.items():
        assert batches[name] == expected, (name, rows)
        assert len(updates[name]) == len(set(updates[name])), (name, rows)
        print(f"Q4 pid={process.pid} uuid={identifier} cycle={cycles} "
              f"batches={batches[name].count(cycles)} updates={updates[name].count(cycles)}",
              flush=True)
    assert advanced == set(expected), rows


def wait_refresh(lab, readers, cycle):
    def complete():
        batches = lab.db("SELECT count(*) FROM public.refresh_log WHERE object_id IS NULL")
        return batches[0][0] >= cycle * len(readers)

    eventually(f"refresh cycle {cycle}", complete, timeout=6)


def observe(lab, readers, stage):
    connections, transactions = lab.db("""
        SELECT count(*), count(xact_start) FROM pg_stat_activity
        WHERE datname = current_database() AND pid <> pg_backend_pid()
          AND backend_type = 'client backend'
    """)[0]
    print(f"Q4 {stage} db_backends={connections} db_transactions={transactions}", flush=True)
    for process, _ in readers.values():
        root = Path(f"/proc/{process.pid}")
        status = {line.split(":")[0]: int(line.split()[1])
                  for line in (root / "status").read_text().splitlines()
                  if line.startswith(("VmRSS:", "VmHWM:", "Threads:"))}
        print(f"Q4 {stage} pid={process.pid} RSS_KiB={status['VmRSS']} "
              f"peak_RSS_KiB={status['VmHWM']} fd={len(list((root / 'fd').iterdir()))} "
              f"threads={status['Threads']}", flush=True)


def key(blob):
    return f"{blob.lab.prefix}blobs/sha256/{blob.digest[7:]}/{blob.identifier}"


def check_reads(storage, offset, blob, count, status=200):
    calls = storage.calls[offset:]
    path = f"/{blob.lab.bucket}/{key(blob)}"
    assert len(calls) == count, (len(calls), count)
    for method, target, _ in calls:
        assert method == "GET" and unquote(urlsplit(target).path) == path, (method, target)
    assert storage.statuses[offset:] == [status] * count, storage.statuses[offset:][:10]
    assert not storage.writes, storage.writes


def hit_series(process, storage, blob, barrier):
    offset = len(storage.calls)
    barrier.wait(timeout=10)
    start = time.monotonic()
    for index in range(HITS):
        status, headers, body = request(process, blob.path)
        assert status == 200 and body == blob.body, (process.pid, index, status, len(body))
        assert headers.get("Docker-Content-Digest") == blob.digest, (process.pid, index)
    elapsed = time.monotonic() - start
    check_reads(storage, offset, blob, HITS)
    print(f"Q4 pid={process.pid} hits={HITS} S3_GET={HITS} elapsed_ms={elapsed * 1000:.1f}",
          flush=True)


def probe(lab, readers, blob, stage, expected):
    before = lookups(lab)
    for process, storage in readers.values():
        offset = len(storage.calls)
        blob.fetch(process, stage, 0, S3_WAIT)
        check_reads(storage, offset, blob, 1)
        after = lookups(lab)
        assert after - before == expected, (stage, process.pid, before, after)
        before = after
    return before


def exercise(lab, readers, blob, epoch):
    start = time.monotonic()
    before = probe(lab, readers, blob, "Q4 warm", 1)
    warmed = time.monotonic()
    observe(lab, readers, "warm")
    origin = blob.count()
    barrier = Barrier(len(readers))
    with ThreadPoolExecutor(len(readers)) as pool:
        runs = [pool.submit(hit_series, process, storage, blob, barrier)
                for process, storage in readers.values()]
        for run in runs:
            run.result()
    elapsed = time.monotonic() - start
    after = lookups(lab)
    calls = blob.count() - origin
    print(f"Q4 window_s={elapsed:.3f} lookups={before}->{after} origin_GET={calls}", flush=True)
    observe(lab, readers, "after_hits")
    assert elapsed < TTL and after == before and calls == 0, (elapsed, before, after, calls)

    eventually("first refresh due", lambda: time.monotonic() >= start + REFRESH, timeout=REFRESH + 1)
    wait_refresh(lab, readers, 1)
    eventually("late hot reads", lambda: time.monotonic() >= start + TTL - 5, timeout=REFRESH)
    check_cycles(lab, readers, blob.identifier, epoch, 1)
    late = probe(lab, readers, blob, "Q4 before expiry", 0)
    assert late == before, (late, before)
    eventually("metadata expiry", lambda: time.monotonic() >= warmed + TTL, timeout=15)
    wait_refresh(lab, readers, 2)
    check_cycles(lab, readers, blob.identifier, epoch, 2)
    expired = probe(lab, readers, blob, "Q4 expired", 1)
    assert expired - before == len(readers), (before, expired)
    print(f"Q4 TTL={TTL}s expiry_lookups={expired - before}", flush=True)


def faults(lab, hot, cold, reader, storage, gate):
    before = lookups(lab)
    offset = len(storage.calls)
    storage.unavailable = True
    try:
        hot.fetch(reader, "hot S3 503", 1, S3_WAIT)
        check_reads(storage, offset, hot, 1, 503)
        hot.intact()
    finally:
        storage.unavailable = False
    assert lookups(lab) == before
    gate.cut()
    try:
        offset = len(storage.calls)
        hot.fetch(reader, "PG cut hot after 503", 0, S3_WAIT)
        check_reads(storage, offset, hot, 1)
        offset = len(storage.calls)
        cold.fetch(reader, "PG cut cold", 1, SQL_WAIT)
        check_reads(storage, offset, cold, 0)
    finally:
        gate.restore()
    cold.fetch(reader, "PG restored cold", 0, S3_WAIT)
    cold.intact()

    lab.s3.delete_object(Bucket=lab.bucket, Key=key(hot))
    lab.registry.add(hot.path, b"unavailable", status=503)
    offset = len(storage.calls)
    with hot.open(reader, "hot S3 404", 1, S3_WAIT + SQL_WAIT, status=503) as response:
        assert response.read() == b"unavailable"
    check_reads(storage, offset, hot, 1, 404)
    eventually("404 invalidation", lambda: active(lab, "blob", hot.body) is None)
    eventually("failed refill release", lambda: not hot.leases())
    gate.cut()
    try:
        offset = len(storage.calls)
        hot.route()
        hot.fetch(reader, "PG cut after 404", 1, SQL_WAIT)
        check_reads(storage, offset, hot, 0)
    finally:
        gate.restore()
    print("T51 PG cut hot_S3_GET=1 cold_S3_GET=0 503=retained 404=evicted", flush=True)


def run():
    with Lab() as lab, ExitStack() as stack:
        writer = lab.start()
        hot, cold = Blob(lab, 51, 4096), Blob(lab, 52, 4096)
        hot.fill(writer)
        cold.fill(writer)
        writer.stop()
        audit(lab)
        address = urlsplit(lab.database_url)
        gate = stack.enter_context(Gate(address.hostname, address.port or 6432))
        credentials, separator, _ = address.netloc.rpartition("@")
        local = f"{credentials}{separator}127.0.0.1:{gate.port}"
        readers = {}
        epoch = lab.db("SELECT clock_timestamp()")[0][0]
        for name in ("hot1", "hot2", "hot3"):
            storage = stack.enter_context(ReadProxy(os.environ["S3_ENDPOINT"]))
            query = "&".join(filter(None, [address.query, f"application_name={name}"]))
            url = address._replace(netloc=local, query=query).geturl()
            process = lab.start(DATABASE_URL=url, S3_ENDPOINT=storage.url)
            stack.callback(process.stop)
            readers[name] = process, storage
        exercise(lab, readers, hot, epoch)
        reader, storage = readers["hot1"]
        faults(lab, hot, cold, reader, storage, gate)
        observe(lab, readers, "after_faults")
        print("PASS T51 Q4", flush=True)


if __name__ == "__main__":
    run()
