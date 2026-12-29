"""T52 / Q5 / F08. Run with python3 tests/ha/gc.py in the HA lab."""

from contextlib import contextmanager
from http.client import IncompleteRead
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import urlsplit
from uuid import UUID

if __package__:
    from .lab import Lab
    from .network import Gate
    from .registry import digest
    from .upload import MIB, S3Proxy, _Blob, _check, _payload, _read, _until
else:
    from lab import Lab
    from network import Gate
    from registry import digest
    from upload import MIB, S3Proxy, _Blob, _check, _payload, _read, _until


LARGE = 48 * MIB + 17
CONFIG = dict(
    CACHE_GC_INTERVAL="1s", CACHE_RECONCILE_INTERVAL="1s",
    HA_TEST_GRACE_SECS="90", HA_TEST_PROTECTION_SECS="60",
    HA_TEST_PAGE_SIZE="3", HA_TEST_LEASE_SECS="15",
)


def _hold(lab):
    """Park the next run only after the scheduler has released its lease."""
    try:
        _until(lambda: lab.db("""
            UPDATE registryproxy.maintenance_leases
            SET next_run_at = clock_timestamp() + interval '1 day'
            WHERE name = 'gc' AND owner_id IS NULL AND next_run_at > 'epoch'
            RETURNING name
        """), "GC did not finish and release its lease", timeout=20)
    except TimeoutError as error:
        state = lab.db("""
            SELECT owner_id, lease_until, next_run_at, clock_timestamp()
            FROM registryproxy.maintenance_leases WHERE name = 'gc'
        """)
        raise TimeoutError(f"{error}, gc lease={state}") from error


def _cycle(lab, barrier=None):
    scheduled = lab.db("""
        UPDATE registryproxy.maintenance_leases SET next_run_at = 'epoch'
        WHERE name = 'gc' AND owner_id IS NULL RETURNING name
    """)
    _check(scheduled == [("gc",)], "GC lease was not idle")
    if barrier is not None:
        barrier.wait()
    _hold(lab)


def _reschedule():
    with Lab() as lab:
        lab.start(CACHE_GC_INTERVAL="30m", HA_TEST_LEASE_SECS="3")
        _until(lambda: lab.db("""
            SELECT 1 FROM registryproxy.maintenance_leases
            WHERE name = 'gc' AND owner_id IS NULL AND next_run_at > clock_timestamp()
        """), "first collection did not schedule the next run")
        # Simulate a restored schedule while the only collector is idle.
        _cycle(lab)
        print("PASS T52 advanced idle schedule", flush=True)


def _age(lab, identifier, seconds):
    updated = lab.db("""
        UPDATE registryproxy.objects
        SET last_accessed_at = clock_timestamp() - %s * interval '1 second'
        WHERE object_id = %s AND delete_after IS NULL RETURNING object_id
    """, (seconds, identifier))
    _check(updated == [(identifier,)], f"missing active object {identifier}")


def _policy(name, *, ttl, threshold):
    with Lab() as lab:
        config = CONFIG.copy()
        if ttl:
            config["CACHE_TTL"] = "1h"
        if threshold:
            config["CACHE_GC_THRESHOLD"] = "2Ki:4Ki"
        process = lab.start(**config)
        _hold(lab)
        objects = {}

        def publish(marker, age, size=1024):
            blob = _Blob(lab, marker * size)
            blob.fetch(process)
            key = blob.published(process)
            identifier = UUID(key.split("/")[-1])
            objects[identifier] = (key, size)
            _age(lab, identifier, age)
            return identifier

        def collect(expected):
            _cycle(lab)
            rows = lab.db("""
                SELECT object_id, size_bytes, delete_after IS NULL,
                       delete_after > clock_timestamp() FROM registryproxy.objects
            """)
            active = {identifier for identifier, _, live, _ in rows if live}
            pending = {identifier for identifier, _, _, protected in rows if protected}
            usage = sum(size for _, size, live, _ in rows if live)
            _check(active == expected and pending == objects.keys() - expected
                   and usage == sum(objects[item][1] for item in expected),
                   f"{name} unexpected GC result {rows}")
            listing = lab.s3.list_objects_v2(Bucket=lab.bucket, Prefix=lab.prefix)
            keys = {(item["Key"], item["Size"]) for item in listing.get("Contents", [])}
            _check(keys == set(objects.values()), f"{name} incorrect grace inventory {keys}")
            print(f"T52 {name} active_bytes={usage} pending={len(pending)} S3={len(keys)}",
                  flush=True)

        recent = publish(b"a", 60)
        oldest = publish(b"b", 7200)
        middle = publish(b"c", 600, 1536)
        warm = publish(b"d", 120, 512)
        if ttl:
            newest = publish(b"e", 30)
            collect({recent, middle, warm, newest})
        else:
            collect({recent, oldest, middle, warm})
        if threshold:
            fresh = publish(b"f", 10)
            if ttl:
                publish(b"g", 5400)
                collect({newest, fresh})
            else:
                collect({recent, fresh})
        print(f"PASS T52 {name}", flush=True)


@contextmanager
def _slow(blob, process):
    address = urlsplit(process.url)
    with Gate(address.hostname, address.port) as gate:
        paused = gate.pause("response", after=128 * 1024)
        client = SimpleNamespace(url=f"http://127.0.0.1:{gate.port}")
        with blob.open(client) as stream:
            _check(paused.wait(10), "slow reader did not reach the body barrier")
            prefix = stream.read(65536)
            _check(prefix == blob.body[:65536], "invalid slow reader prefix")
            yield gate, stream, prefix


def _finish_read(blob, gate, stream, prefix):
    gate.resume()
    try:
        body = prefix + stream.read()
    except IncompleteRead as error:
        received = prefix + error.partial
        _check(len(received) < len(blob.body) and received == blob.body[:len(received)],
               "invalid prefix before incomplete read")
        return f"IncompleteRead at {len(received)}"
    except ConnectionResetError:
        return "connection reset"
    _check(len(body) == len(blob.body) and digest(body) == blob.identifier,
           f"silent truncation or corruption after DELETE, bytes={len(body)}")
    return f"complete bytes={len(body)} digest={blob.identifier}"


def _generations():
    with S3Proxy() as proxy, Lab() as lab:
        config = dict(CONFIG, S3_ENDPOINT=proxy.endpoint, CACHE_TTL="1h")
        writer = lab.start(**config)
        _hold(lab)
        reader = lab.start(**config)
        refill = lab.start(**config)
        blob = _Blob(lab, _payload(b"s", LARGE))
        blob.fetch(writer)
        old_key = blob.published(writer)
        old = UUID(old_key.split("/")[-1])
        sent = proxy.spool_get(old_key)
        with _slow(blob, reader) as (gate, stream, prefix):
            _check(proxy.count("GetObject", old_key, status=200) == 1 and blob.gets() == 1,
                   "slow reader did not open the old S3 object")
            _age(lab, old, 7200)
            _cycle(lab)
            pending = lab.db("""
                SELECT object_id FROM registryproxy.objects
                WHERE delete_after > clock_timestamp()
            """)
            _check(pending == [(old,)] and not blob.active(), f"invalid grace rows {pending}")
            blob.fetch(reader)
            _check(proxy.count("GetObject", old_key, status=200) == 2 and blob.gets() == 1,
                   "hot reader lost the old object during grace")
            blob.fetch(refill)
            new, size = _until(blob.active, "refill was not published", timeout=60)[0]
            new_key = blob.prefix + str(new)
            _check(new != old and size == LARGE and blob.gets() == 2,
                   f"expected a fresh UUID, old={old} new={new} bytes={size}")
            _cycle(lab)
            _check(not proxy.count("DeleteObject") and set(blob.objects()) == {old_key, new_key},
                   "premature physical deletion during grace")
            due = lab.db("""
                UPDATE registryproxy.objects SET delete_after = clock_timestamp() - interval '1s'
                WHERE object_id = %s AND delete_after > clock_timestamp() RETURNING object_id
            """, (old,))
            _check(due == [(old,)], "old UUID did not survive through grace")

            def verify_retry(keys):
                rows = lab.db("""
                    SELECT object_id FROM registryproxy.objects
                    WHERE delete_after <= clock_timestamp()
                """)
                _check(rows == [(old,)] and blob.active() == [(new, LARGE)],
                       f"failed DELETE lost pending row or replacement {rows}")
                _check(set(blob.objects()) == keys, f"incorrect S3 inventory, expected {keys}")

            with proxy.pause("DeleteObject", old_key, drop=True) as failed:
                failed.resume.set()
                _cycle(lab, failed)
                verify_retry({old_key, new_key})
            with proxy.pause("DeleteObject", old_key, response=True, drop=True) as lost:
                _cycle(lab, lost)
                verify_retry({new_key})
                _check(proxy.count("DeleteObject", old_key, status=204) == 1,
                       "missing successful DELETE before response timeout")
                _check(not sent.is_set(), "slow S3 transfer ended before physical deletion")
            outcome = _finish_read(blob, gate, stream, prefix)
            _check(sent.wait(10), "S3 transfer did not finish after releasing slow reader")
        _cycle(lab)
        rows = lab.db("SELECT object_id, delete_after FROM registryproxy.objects")
        _check(rows == [(new, None)] and proxy.count("DeleteObject", old_key, status=204) >= 2
               and not proxy.count("DeleteObject", new_key), f"incorrect retry outcome {rows}")
        blob.published(refill, new)
        blob.fetch(refill)
        _check(blob.gets() == 2 and proxy.count("GetObject", new_key, status=200) == 1,
               "replacement was not served from S3")
        print(f"PASS Q5/F08 old={old} new={new} DELETE={proxy.count('DeleteObject', old_key)} "
              f"upstream_GET={blob.gets()} slow={outcome}", flush=True)


def _open_tmp(process, identifier):
    target = str(process.directory / "tmp" / f"rp-{identifier}") + " (deleted)"
    for descriptor in Path(f"/proc/{process.pid}/fd").iterdir():
        try:
            if str(descriptor.readlink()) == target:
                return True
        except FileNotFoundError:
            continue
    return False


def _budget():
    with S3Proxy() as proxy, Lab() as lab:
        owner = lab.start(**CONFIG, S3_ENDPOINT=proxy.endpoint, CACHE_TEMP_MAX_SIZE=str(LARGE))
        blob = _Blob(lab, _payload(b"t", LARGE))
        probe = _Blob(lab, b"x")

        def reserved(readers):
            probe.fetch(owner)
            probe.settled(owner)
            probe.no_writes(proxy)
            _check(_open_tmp(owner, identifier), f"temporary handle lost with {readers} readers")
            print(f"F08 unlinked={identifier} readers={readers} reserved={LARGE}", flush=True)

        with blob.paused(MIB) as upstream, blob.open(owner) as first:
            _check(upstream.paused.wait(10), "upstream did not pause for follower")
            identifier = blob.owner(owner)
            with _slow(blob, owner) as (gate, last, prefix):
                upstream.resume.set()
                blob.published(owner, identifier)
                _check(blob.gets() == 1 and not proxy.count("GetObject", prefix=blob.prefix),
                       "readers did not share the temporary file")
                reserved(2)
                _read(first, blob.body)
                reserved(1)
                gate.resume()
                _read(last, blob.body, start=len(prefix))
        _until(lambda: not _open_tmp(owner, identifier), "last reader retained temporary file")
        recovery = _Blob(lab, _payload(b"u", LARGE))
        recovery.fetch(owner)
        recovery.published(owner)
        _check(probe.gets() == 2 and recovery.gets() == 1 and not list(lab.uploads()),
               "unexpected bypass, recovery GET count or leftover MPU")
        print(f"PASS F08 last reader released full budget={LARGE}", flush=True)


if __name__ == "__main__":
    _reschedule()
    _policy("TTL", ttl=True, threshold=False)
    _policy("watermarks", ttl=False, threshold=True)
    _policy("TTL + watermarks", ttl=True, threshold=True)
    _generations()
    _budget()
