"""T31 and the migration portion of F10. Run with HA_BINARY and the lab URLs."""

from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
import re
import signal
import threading
import time
from urllib.parse import urlsplit
from uuid import uuid4

import psycopg

if __package__:
    from .lab import Lab
    from .network import Gate
    from .registry import digest
else:
    from lab import Lab
    from network import Gate
    from registry import digest


def _backend(connection):
    connection.execute("SET LOCAL statement_timeout = '5s'")
    first = connection.execute("SELECT pg_backend_pid()").fetchone()[0]
    second = connection.execute("SELECT pg_backend_pid()").fetchone()[0]
    if first != second:
        raise AssertionError("backend changed inside a transaction")
    return first


def _check_pool(url):
    options = dict(autocommit=True, connect_timeout=5, prepare_threshold=None)
    admin = urlsplit(url)._replace(path="/pgbouncer").geturl()
    with psycopg.connect(admin, **options) as connection:
        settings = {row[0]: row[1] for row in connection.execute("SHOW CONFIG")}
        if settings.get("pool_mode") != "transaction" or settings.get("max_prepared_statements") != "0":
            raise AssertionError("expected transaction pooling with prepared statements disabled")
        print("F10 pool_mode=transaction max_prepared_statements=0", flush=True)
    with psycopg.connect(url, **options) as client, psycopg.connect(url, **options) as other:
        with client.transaction():
            previous = _backend(client)
        for attempt in range(10):
            with other.transaction():
                held = _backend(other)
                with client.transaction():
                    current = _backend(client)
            if held == current:
                raise AssertionError("overlapping transactions shared a backend")
            if previous != current:
                print(f"F10 same client, stable transaction PIDs {previous} -> {current}", flush=True)
                return
    raise AssertionError("transaction pool never switched the client's backend")


def _inject_failure(lab):
    lab.db("""
        CREATE SEQUENCE public.ddl_attempts;
        CREATE TABLE public.ddl_commits (backend integer, locked boolean);
        CREATE TABLE public.fail_ddl (enabled boolean);
        INSERT INTO public.fail_ddl VALUES (true);
        CREATE FUNCTION public.observe_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF EXISTS (
                SELECT FROM pg_event_trigger_ddl_commands()
                WHERE classid = 'pg_class'::regclass
                  AND objid = to_regclass('registryproxy.objects')
            ) THEN
                PERFORM nextval('public.ddl_attempts');
                INSERT INTO public.ddl_commits SELECT pg_backend_pid(), EXISTS (
                    SELECT FROM pg_locks WHERE pid = pg_backend_pid()
                    AND locktype = 'advisory' AND mode = 'ExclusiveLock' AND granted
                );
                IF (SELECT enabled FROM public.fail_ddl) THEN
                    RAISE EXCEPTION 'T31 injected failure after CREATE TABLE objects';
                END IF;
            END IF;
        END
        $$;
        CREATE EVENT TRIGGER observe_ddl ON ddl_command_end
            WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION public.observe_ddl();
    """)


def _request(registry, process, barrier, bypass):
    body = uuid4().bytes
    identifier = digest(body)
    path = f"/v2/{registry.prefix}/blobs/{identifier}"
    registry.add(path, body, {
        "Content-Type": "application/octet-stream", "Docker-Content-Digest": identifier,
    })
    connection = HTTPConnection(urlsplit(process.url).netloc, timeout=10)
    try:
        barrier.wait(timeout=5)
        connection.request("GET", path)
        response = connection.getresponse()
        if response.status != 200 or response.read() != body:
            raise AssertionError(f"pid={process.pid} invalid digest response, HTTP {response.status}")
    finally:
        connection.close()
    if bypass and registry.count("GET", path) != 1:
        raise AssertionError(f"pid={process.pid} expected one upstream GET during PG outage")


def _wave(lab, processes, *, bypass=False):
    barrier = threading.Barrier(len(processes))
    with ThreadPoolExecutor(max_workers=len(processes)) as workers:
        pending = [workers.submit(_request, lab.registry, process, barrier, bypass)
                   for process in processes]
        for future in pending:
            future.result(timeout=16)


def _drive(lab, processes, condition, stage):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        _wave(lab, processes)
        if condition():
            return
        time.sleep(0.2)
    raise TimeoutError(stage)


def _history(lab):
    rows = lab.db("""
        SELECT version, checksum, pg_typeof(version)::text, pg_typeof(checksum)::text
        FROM registryproxy.migrations
    """)
    if len(rows) != 1 or rows[0][2:] != ("integer", "text") or not rows[0][1]:
        raise AssertionError("expected one migration with integer version and nonempty text checksum")
    if lab.db("SELECT count(*) FROM registryproxy.maintenance_leases") != [(1,)]:
        raise AssertionError("migration did not seed exactly one maintenance row")
    if lab.db("SELECT locked FROM public.ddl_commits") != [(True,)]:
        raise AssertionError("expected exactly one committed objects DDL under advisory lock")
    return rows[0][:2]


def _version_reads(lab):
    return lab.db("""
        SELECT coalesce(sum(calls), 0) FROM public.pg_stat_statements
        WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
          AND query ~* 'FROM[[:space:]]+"?registryproxy"?[.]"?migrations"?'
    """)[0][0]


def _run(pooled):
    mode = "transaction" if pooled else "direct"
    with Lab() as lab:
        if pooled:
            _check_pool(lab.database_url)
        address = urlsplit(lab.database_url if pooled else lab.direct_url)
        _inject_failure(lab)
        with Gate(address.hostname, address.port or 5432) as gate:
            credentials, separator, host = address.netloc.rpartition("@")
            url = address._replace(netloc=f"{credentials}{separator}127.0.0.1:{gate.port}").geturl()
            gate.cut()
            processes = [lab.start(wait_for_schema=False, DATABASE_URL=url) for index in range(10)]
            pids = {process.pid for process in processes}
            if len(pids) != 10:
                raise AssertionError("expected ten independent registryproxy processes")
            _wave(lab, processes, bypass=True)
            print(f"T31 {mode} cold PG outage, ten proxies served verified blobs", flush=True)
            gate.restore()
            _drive(lab, processes, lambda: lab.db("SELECT is_called FROM public.ddl_attempts")[0][0],
                   "injected CREATE TABLE failure never reached")
            gate.cut()
            if lab.db("SELECT to_regnamespace('registryproxy')") != [(None,)] or lab.db(
                "SELECT * FROM public.ddl_commits"
            ):
                raise AssertionError("failed DDL left committed state")
            lab.db("UPDATE public.fail_ddl SET enabled = false")
            print(f"T31 {mode} injected DDL rolled back, retrying concurrently", flush=True)
            gate.restore()
            _drive(lab, processes, lambda: lab.db(
                "SELECT EXISTS (SELECT FROM public.ddl_commits)"
            )[0][0], "migration failed to recover")
            history = _history(lab)
            gate.cut()
            _wave(lab, processes, bypass=True)
            reads = _version_reads(lab)
            gate.restore()
            _drive(lab, processes, lambda: _version_reads(lab) > reads,
                   "no migration check after physical reconnect")
            if _history(lab) != history:
                raise AssertionError("migration history changed on reconnect")
            gate.cut()
            lab.db("UPDATE registryproxy.migrations SET checksum = 'invalid'")
            gate.restore()
            _wave(lab, processes, bypass=True)
            if lab.db("SELECT checksum FROM registryproxy.migrations") != [("invalid",)]:
                raise AssertionError("incompatible migration was modified")
            if not any(b"incompatible cache schema" in process.log.read_bytes() for process in processes):
                raise AssertionError("missing schema incompatibility event")
            for process in processes:
                process.stop()
                if re.search(rb"prepared statement .* (already exists|does not exist)|"
                             rb"protocol violation|\b(08P01|42P05|26000)\b", process.log.read_bytes(), re.I):
                    raise AssertionError(f"pid={process.pid} PostgreSQL protocol error")
            print(f"PASS T31 {mode} version={history[0]} one migration, PG reconnect verified", flush=True)
            return history


def _timeout(signum, frame):
    raise TimeoutError("T31 exceeded total time limit")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, _timeout)
    signal.alarm(240)
    try:
        if _run(False) != _run(True):
            raise AssertionError("direct and pooled migration histories differ")
    except (AssertionError, TimeoutError) as error:
        raise SystemExit(f"T31 {error}") from None
    except Exception as error:
        raise SystemExit(f"T31 failed: {type(error).__name__}") from None
    finally:
        signal.alarm(0)
