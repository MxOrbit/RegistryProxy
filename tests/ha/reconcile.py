"""T53 scheduled HA reconciliation, interrupted uploads and publication races."""

import argparse
from contextlib import closing
import time
from urllib.parse import urlsplit
from uuid import uuid4

import psycopg

if __package__:
    from .lab import Lab
    from .network import Gate
    from .upload import (
        MIB, S3Proxy, _Blob, _check, _in_progress, _payload, _read, _takeover,
        _tmp, _truncated, _until,
    )
else:
    from lab import Lab
    from network import Gate
    from upload import (
        MIB, S3Proxy, _Blob, _check, _in_progress, _payload, _read, _takeover,
        _tmp, _truncated, _until,
    )


PAGE = 3
PROTECTION = 2
CONFIG = dict(
    CACHE_GC_INTERVAL="1s", CACHE_RECONCILE_INTERVAL="1s",
    HA_TEST_PAGE_SIZE=str(PAGE), HA_TEST_GRACE_SECS="5",
    HA_TEST_PROTECTION_SECS=str(PROTECTION), HA_TEST_LEASE_SECS="6",
)


def log(message):
    print(f"{time.monotonic():.3f} {message}", flush=True)


def scan_time(lab):
    return lab.db("""
        SELECT next_scan_at FROM registryproxy.maintenance_leases WHERE name = 'gc'
    """)[0][0]


def finished(lab, previous):
    _until(lambda: scan_time(lab) > previous, "scheduler did not finish reconciliation", timeout=60)


def hot_read(blob, process, proxy, key):
    before = blob.gets()
    reads = proxy.count("GetObject", key)
    blob.fetch(process)
    _check(blob.gets() == before and proxy.count("GetObject", key) > reads,
           f"{key} expected a verified S3 hit")


def interrupted_upload():
    with S3Proxy() as proxy, Lab() as lab:
        config = dict(CONFIG, S3_ENDPOINT=proxy.endpoint, HA_TEST_PROTECTION_SECS="8",
                      HA_TEST_LEASE_SECS="15")
        owner = lab.start(**config)
        peer = lab.start(**config)
        blob = _Blob(lab, _payload(b"k", 32 * MIB))
        half = len(blob.body) // 2
        with blob.paused(half) as upstream, blob.open(owner) as stream:
            _read(stream, blob.body, end=half - 1)
            _check(upstream.paused.wait(10), "F02 missing 50% barrier")
            old = _in_progress(blob, proxy, owner, half)
            key = blob.prefix + str(old)
            _until(lambda: proxy.count("UploadPart", key, status=200) == 2, "F02 second part")
            upload, = lab.uploads()
            parts = lab.s3.list_parts(Bucket=lab.bucket, Key=key, UploadId=upload["UploadId"])
            _check(sum(part["Size"] for part in parts["Parts"]) == half, "F02 wrong MPU progress")
            owner.kill()
            received = _truncated(stream, half - 1, len(blob.body))
            log(f"F02 killed {old} MPU={half} client truncated={received}")
        _check(list(_tmp(owner).values()) == [half], "F02 missing abandoned file")
        blob.route()
        blob.fetch(peer)
        _check(blob.gets() == 2 and blob.owner(owner) == old and not _tmp(peer),
               "F02 expected a live-lease bypass")
        blob.unpublished(proxy)
        owner.restart()
        _check(not _tmp(owner), "F02 restart retained the partial file")
        expired = lab.db("""
            UPDATE registryproxy.download_leases SET lease_until = clock_timestamp() - interval '1s'
            WHERE object_id = %s AND lease_until > clock_timestamp() RETURNING object_id
        """, (old,))
        _check(expired == [(old,)], "F02 lost the original lease before takeover")
        new = _takeover(blob, proxy, peer, owner)
        _check(new != old, "F02 reused the dead owner's UUID")
        published = blob.published(peer, new)
        blob.settled(owner)
        _check(proxy.count("CreateMultipartUpload", prefix=blob.prefix) == 2 and
               proxy.count("CompleteMultipartUpload", published, status=200) == 1 and
               not proxy.count("CompleteMultipartUpload", key), "F02 duplicate or stale publication")
        _until(lambda: not blob.uploads(), "F02 abandoned MPU was not reaped", timeout=60)
        _check(time.time() >= upload["Initiated"].timestamp() + 8, "F02 premature abort")
        _check(proxy.count("AbortMultipartUpload", key, status=204) and
               blob.objects() == [published], "F02 missing scheduled abort or lost publication")
        hot_read(blob, owner, proxy, published)
        log(f"PASS F02 bypass=1 restart tmp=0 takeover={new} MPU=0 cache GET=200")


def put(lab, key, body):
    lab.s3.put_object(Bucket=lab.bucket, Key=key, Body=body)


def objects(lab):
    pages = lab.s3.get_paginator("list_objects_v2")
    return {item["Key"]: item["LastModified"] for page in pages.paginate(
        Bucket=lab.bucket, Prefix=lab.prefix
    ) for item in page.get("Contents", [])}


def age_inventory(lab):
    stamps = list(objects(lab).values()) + [item["Initiated"] for item in lab.uploads()]
    cutoff = max(stamps).timestamp() + PROTECTION + 1
    _until(lambda: time.time() > cutoff, "S3 fixtures did not age past protection")


def lease(lab, blob, object_id, seconds):
    lab.db("""
        INSERT INTO registryproxy.download_leases (digest, object_id, owner, lease_until)
        VALUES (%s, %s, 'publisher', clock_timestamp() + %s * interval '1 second')
    """, (blob.hex, object_id, seconds))


def publish(connection, blob, object_id):
    row = connection.execute("""
        DELETE FROM registryproxy.download_leases
        WHERE digest = %s AND object_id = %s AND lease_until > clock_timestamp()
        RETURNING object_id
    """, (blob.hex, object_id)).fetchone()
    _check(row == (object_id,), f"F05 publisher lost lease {object_id}")
    connection.execute("""
        INSERT INTO registryproxy.objects (object_id, kind, digest, size_bytes, content_type)
        VALUES (%s, 'blob', %s, %s, 'application/octet-stream')
    """, (object_id, blob.hex, len(blob.body)))


def publication_race():
    with S3Proxy() as proxy, Lab() as lab:
        committed = _Blob(lab, b"committed")
        rolled_back = _Blob(lab, b"rolled back")
        witness = _Blob(lab, b"unreferenced")
        saved, abandoned = uuid4(), uuid4()
        keep = committed.prefix + str(saved)
        discard = rolled_back.prefix + str(abandoned)
        orphan = witness.prefix + str(uuid4())
        put(lab, keep, committed.body)
        put(lab, discard, rolled_back.body)
        put(lab, orphan, witness.body)
        age_inventory(lab)
        with (psycopg.connect(lab.direct_url, connect_timeout=5) as first,
              psycopg.connect(lab.direct_url, connect_timeout=5) as second):
            with proxy.pause("ListObjectsV2", response=True) as listing:
                worker = lab.start(**CONFIG, S3_ENDPOINT=proxy.endpoint)
                listing.wait()
                previous = scan_time(lab)
                for connection, blob, object_id in (
                    (first, committed, saved), (second, rolled_back, abandoned)
                ):
                    lease(lab, blob, object_id, 1)
                    publish(connection, blob, object_id)
                _until(lambda: lab.db("""
                    SELECT count(*) FROM registryproxy.download_leases
                    WHERE lease_until <= clock_timestamp()
                """) == [(2,)], "F05 both publisher clocks must expire", timeout=3)
                _check(not committed.active() and not rolled_back.active(), "F05 publication visible")
                log(f"F05 expired in flight commit={saved} rollback={abandoned}")
            _until(lambda: lab.db("""
                SELECT 1 FROM registryproxy.maintenance_leases
                WHERE name = 'gc' AND (mpu_key_cursor IS NOT NULL OR next_scan_at > %s)
            """, (previous,)), "F05 scheduler did not finish the object page")
            _check(set(objects(lab)) == {keep, discard} and proxy.count("DeleteObject", orphan),
                   "F05 wrong same-page deletion while publishers were uncommitted")
            blockers = [first.info.backend_pid, second.info.backend_pid]
            _until(lambda: lab.db("""
                SELECT pid FROM pg_stat_activity
                WHERE datname = current_database() AND wait_event_type = 'Lock'
                  AND pg_blocking_pids(pid) && %s::int[]
            """, (blockers,)), "F05 expired lease cleanup did not serialize with publication")
            _check(not proxy.count("DeleteObject", keep) and not proxy.count("DeleteObject", discard),
                   "F05 attempted to delete an uncommitted object")
            first.commit()
            second.rollback()
            log("F05 observed cleanup lock wait, committed first and rolled back second")
        finished(lab, scan_time(lab))
        _until(lambda: set(objects(lab)) == {keep}, "F05 rollback orphan retained")
        _check(not rolled_back.active() and not rolled_back.leases() and not committed.leases(),
               "F05 leftover leases or rollback row")
        _check(not proxy.count("DeleteObject", keep) and proxy.count("DeleteObject", discard),
               "F05 wrong final delete targets")
        committed.published(worker, saved)
        hot_read(committed, worker, proxy, keep)
        log(f"PASS F05 retained={saved} GET=200 removed={abandoned} leases=0")


def create_upload(lab, key):
    return lab.s3.create_multipart_upload(Bucket=lab.bucket, Key=key)["UploadId"]


def maintenance_owner(lab):
    rows = lab.db("""
        SELECT owner_id, object_cursor FROM registryproxy.maintenance_leases
        WHERE name = 'gc' AND lease_until > clock_timestamp()
    """)
    _check(len(rows) == 1, "expected live maintenance owner")
    return rows[0]


def disconnect(lab, proxy, gate, response):
    response.wait(timeout=60)
    owner, _ = maintenance_owner(lab)
    before = proxy.count("DeleteObject"), proxy.count("AbortMultipartUpload")
    gate.cut()
    response.resume.set()
    _until(lambda: lab.db("""
        SELECT 1 FROM registryproxy.maintenance_leases
        WHERE name = 'gc' AND owner_id = %s AND lease_until <= clock_timestamp()
    """, (owner,)), f"maintenance {owner} did not expire during PG outage")
    _check(before == (proxy.count("DeleteObject"), proxy.count("AbortMultipartUpload")),
           f"maintenance {owner} continued deleting without PG")
    log(f"T53 PG cut until expiry owner={owner} delete/abort delta=0")
    return owner


def pagination():
    with S3Proxy() as proxy, Lab() as lab:
        garbage = _Blob(lab, b"orphan")
        count = PAGE * 2 + 2
        stale = sorted(garbage.prefix + str(uuid4()) for _ in range(count))
        stale_uploads = sorted(garbage.prefix + str(uuid4()) for _ in range(count))
        for key in stale:
            put(lab, key, garbage.body)
        for key in stale_uploads:
            create_upload(lab, key)
        pending = _Blob(lab, b"pending")
        live = _Blob(lab, b"live")
        pending_id, live_id = uuid4(), uuid4()
        pending_key = pending.prefix + str(pending_id)
        live_key = live.prefix + str(live_id)
        unknown = lab.prefix + "unknown/sha256/" + garbage.hex + "/" + str(uuid4())
        protected = {pending_key: pending.body, live_key: live.body, unknown: b"unmanaged"}
        uploads = {}
        for key, body in protected.items():
            put(lab, key, body)
            uploads[key] = create_upload(lab, key)
        part = lab.s3.upload_part(Bucket=lab.bucket, Key=live_key, UploadId=uploads[live_key],
                                  PartNumber=1, Body=live.body)
        age_inventory(lab)
        ordered = sorted(objects(lab))
        _check(len(ordered) == count + len(protected) == len(list(lab.uploads())),
               "T53 incomplete fixture inventory")
        second_page = [key for key in ordered[PAGE:2 * PAGE] if key in stale]
        _check(len(second_page) >= 2, "T53 needs another deletion in the same batch")
        target = second_page[0]
        with proxy.pause("DeleteObject", target, drop=True) as deletion:
            with proxy.pause("ListObjectsV2", response=True) as listing:
                worker = lab.start(**CONFIG, S3_ENDPOINT=proxy.endpoint)
                listing.wait()
                previous = scan_time(lab)
                lease(lab, live, live_id, 3600)
                lab.db("""
                    INSERT INTO registryproxy.objects
                        (object_id, kind, digest, size_bytes, content_type, delete_after)
                    VALUES (%s, 'blob', %s, %s, 'application/octet-stream',
                            clock_timestamp() + interval '1 hour')
                """, (pending_id, pending.hex, len(pending.body)))
            deletion.wait()
            old, cursor = maintenance_owner(lab)
            _check(cursor and proxy.count("ListObjectsV2") >= 2, "T53 missing page checkpoint")
            worker.kill()
            log(f"T53 killed maintenance owner={old} during DELETE {target}")
        remaining = set(objects(lab))
        _check(target in remaining and 0 < len(remaining.intersection(stale)) < count,
               "T53 expected partial cleanup at kill")
        expired = lab.db("""
            UPDATE registryproxy.maintenance_leases
            SET lease_until = clock_timestamp() - interval '1s', next_run_at = clock_timestamp()
            WHERE name = 'gc' AND owner_id = %s AND object_cursor = %s RETURNING owner_id
        """, (old, cursor))
        _check(expired == [(old,)], "T53 lost persisted checkpoint")
        address = urlsplit(lab.database_url)
        with Gate(address.hostname, address.port) as gate:
            credentials, separator, _ = address.netloc.rpartition("@")
            pooled = address._replace(netloc=f"{credentials}{separator}127.0.0.1:{gate.port}")
            with proxy.pause("DeleteObject", target, response=True) as deletion:
                successor = lab.start(**CONFIG, DATABASE_URL=pooled.geturl(),
                                      S3_ENDPOINT=proxy.endpoint)
                new = disconnect(lab, proxy, gate, deletion)
                _check(old != new and set(objects(lab)) == remaining - {target},
                       "T53 invalid takeover or extra object deletion")
            upload_target = stale_uploads[PAGE]
            with proxy.pause("AbortMultipartUpload", upload_target, response=True) as abort:
                gate.restore()
                disconnect(lab, proxy, gate, abort)
                marker = lab.db("""
                    SELECT mpu_key_cursor FROM registryproxy.maintenance_leases WHERE name = 'gc'
                """)[0][0]
                active = {item["Key"] for item in lab.uploads()}
                _check(upload_target not in active and set(stale_uploads[PAGE + 1:]) <= active,
                       "T53 expected the MPU batch to stop after the first abort")
            gate.restore()
            finished(lab, previous)
            object_pages = proxy.count("ListObjectsV2", status=200)
            upload_pages = proxy.count("ListMultipartUploads", status=200)
            successor.stop()
            _check(set(objects(lab)) == set(protected), "T53 wrong object inventory")
            _check({item["Key"]: item["UploadId"] for item in lab.uploads()} == uploads,
                   "T53 wrong MPU inventory")
            for key, body in protected.items():
                _check(not proxy.count("DeleteObject", key) and
                       not proxy.count("AbortMultipartUpload", key), f"T53 touched {key}")
                result = lab.s3.get_object(Bucket=lab.bucket, Key=key)
                with closing(result["Body"]) as stream:
                    _check(stream.read() == body, f"T53 damaged {key}")
            parts = lab.s3.list_parts(Bucket=lab.bucket, Key=live_key, UploadId=uploads[live_key])
            _check([item["ETag"] for item in parts["Parts"]] == [part["ETag"]],
                   "T53 damaged live multipart upload")
            _check(lab.db("""
                SELECT object_id FROM registryproxy.objects WHERE delete_after > clock_timestamp()
            """) == [(pending_id,)] and live.leases() == [(live_id, "publisher", True)],
                   "T53 pending row or live lease lost")
            _check(lab.db("""
                SELECT object_cursor, mpu_key_cursor, mpu_id_cursor
                FROM registryproxy.maintenance_leases WHERE name = 'gc'
            """) == [(None, None, None)], "T53 completed scan retained cursors")
        log(f"T53 owner={old}->{new} stale objects/MPUs={count} each residual=0 "
            f"protected={list(protected)}")
        required = (len(ordered) + PAGE - 1) // PAGE
        _check(marker and object_pages >= required and upload_pages >= required,
               f"T53 expected at least {required} pages each, got object requests={object_pages} "
               f"MPU requests={upload_pages} persisted MPU marker={bool(marker)}")
        log(f"PASS T53 native pagination object requests={object_pages} MPU requests={upload_pages}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    scenarios = parser.add_mutually_exclusive_group()
    scenarios.add_argument("--pagination", action="store_true",
                           help="run only native pagination, takeover and PG outages")
    scenarios.add_argument("--faults", action="store_true", help="run only F02 and F05")
    args = parser.parse_args()
    if not args.pagination:
        interrupted_upload()
        publication_race()
    if not args.faults:
        pagination()


if __name__ == "__main__":
    main()
