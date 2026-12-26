"""Isolated process fixtures for the shared HA development container."""

from contextlib import ExitStack
from http.client import HTTPConnection, HTTPException
import os
from pathlib import Path
import signal
import socket
import subprocess
from tempfile import TemporaryDirectory
import time
from urllib.parse import urlsplit
from uuid import uuid4

import boto3
from botocore.config import Config
import psycopg
from psycopg import sql

if __package__:
    from .registry import Registry
else:
    from registry import Registry


def _service(variable, schemes):
    address = urlsplit(os.environ[variable])
    if address.scheme not in schemes or not address.hostname or address.port == 0:
        raise ValueError(f"invalid URL in {variable}")
    return address


def _execute(url, statement, params=()):
    with psycopg.connect(url, autocommit=True, connect_timeout=5,
                         options="-c statement_timeout=15000 -c lock_timeout=5000") as connection:
        cursor = connection.execute(statement, params or None)
        return cursor.fetchall() if cursor.description is not None else []


class Lab:
    """One database, object prefix and upstream shared by all its processes."""

    def __enter__(self):
        direct = _service("DIRECT_DATABASE_URL", ("postgres", "postgresql"))
        pooled = _service("DATABASE_URL", ("postgres", "postgresql"))
        endpoint = _service("S3_ENDPOINT", ("http", "https"))
        suffix = uuid4().hex
        name = "ha_" + suffix
        database = sql.Identifier(name)
        self.direct_url = direct._replace(path="/" + name).geturl()
        self.database_url = pooled._replace(path="/" + name).geturl()
        self.prefix = f"registryproxy/{suffix}/"
        self.bucket = os.environ["S3_BUCKET"]
        with ExitStack() as stack:
            self.registry = stack.enter_context(Registry())
            self._root = Path(stack.enter_context(TemporaryDirectory(prefix="rp-ha-")))
            self.s3 = boto3.client(
                "s3", endpoint_url=endpoint.geturl(), region_name=os.environ["S3_REGION"],
                config=Config(s3={"addressing_style": "path"}, connect_timeout=5,
                              read_timeout=10, retries={"total_max_attempts": 2}),
            )
            stack.callback(self.s3.close)
            _execute(direct.geturl(), sql.SQL("CREATE DATABASE {}").format(database))
            stack.callback(_execute, direct.geturl(),
                           sql.SQL("DROP DATABASE {} WITH (FORCE)").format(database))
            stack.callback(self._clean_prefix)
            self._stack = stack.pop_all()
        return self

    def __exit__(self, *exc):
        self._stack.close()

    def uploads(self):
        uploads = self.s3.get_paginator("list_multipart_uploads")
        for page in uploads.paginate(Bucket=self.bucket):
            for upload in page.get("Uploads", []):
                if upload["Key"].startswith(self.prefix):
                    yield upload

    def _clean_prefix(self):
        scope = {"Bucket": self.bucket, "Prefix": self.prefix}
        for upload in list(self.uploads()):
            self.s3.abort_multipart_upload(
                Bucket=self.bucket, Key=upload["Key"], UploadId=upload["UploadId"]
            )
        objects = self.s3.get_paginator("list_objects_v2")
        for page in objects.paginate(**scope):
            keys = [{"Key": item["Key"]} for item in page.get("Contents", [])]
            if keys:
                result = self.s3.delete_objects(Bucket=self.bucket, Delete={"Objects": keys})
                if result.get("Errors"):
                    raise RuntimeError("failed to delete HA lab objects")

    def db(self, sql, params=()):
        return _execute(self.direct_url, sql, params)

    def start(self, *, wait_for_schema=True, **env):
        directory = self._root / uuid4().hex
        directory.mkdir()
        config = dict(
            os.environ,
            CACHE_MODE="ha",
            CACHE_DIR=str(directory),
            DATABASE_URL=self.database_url,
            S3_PREFIX=self.prefix,
            S3_PATH_STYLE="true",
            UPSTREAM=urlsplit(self.registry.url).netloc,
        )
        config.update(env)
        process = Process(directory, config)
        self._stack.callback(process.stop)
        process.restart()
        if wait_for_schema and config["CACHE_MODE"] == "ha":
            deadline = time.monotonic() + 10
            while not self.db("SELECT to_regclass('registryproxy.download_leases') IS NOT NULL")[0][0]:
                if time.monotonic() >= deadline:
                    raise TimeoutError("shared cache schema did not initialize")
                time.sleep(0.05)
        return process


class Process:
    def __init__(self, directory, env):
        self.directory = directory
        self.log = directory.with_suffix(".log")
        self._env = env
        self._child = None
        self._binary = Path(env["HA_BINARY"]).resolve(strict=True)
        with ExitStack() as ports:
            for key in ("PORT", "INTERNAL_PORT"):
                listener = ports.enter_context(socket.socket())
                listener.bind(("127.0.0.1", int(env.get(key, 0))))
                env[key] = str(listener.getsockname()[1])
        self.url = "http://127.0.0.1:" + env["PORT"]
        self.internal = "http://127.0.0.1:" + env["INTERNAL_PORT"]
        env.setdefault("ADVERTISE_ADDR", self.internal)

    @property
    def pid(self):
        return self._child.pid

    def restart(self, **env):
        self.stop()
        self._env.update(env)
        with self.log.open("ab") as output:
            self._child = subprocess.Popen(
                [self._binary], cwd=self.directory, env=self._env,
                stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT,
            )
        try:
            self._wait_ready()
        except BaseException:
            self.kill()
            raise
        return self

    def _wait_ready(self):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            status = self._child.poll()
            if status is not None:
                raise RuntimeError(f"registryproxy exited during startup ({status})")
            connection = HTTPConnection("127.0.0.1", int(self._env["PORT"]), timeout=1)
            try:
                connection.request("GET", "/healthz")
                if connection.getresponse().status == 200:
                    return
            except (OSError, HTTPException):
                pass
            finally:
                connection.close()
            time.sleep(0.05)
        raise TimeoutError("registryproxy startup timed out")

    def stop(self):
        if self._child is None or self._child.poll() is not None:
            return
        self._child.terminate()
        try:
            status = self._child.wait(timeout=40)
        except subprocess.TimeoutExpired:
            self.kill()
            raise TimeoutError("registryproxy did not drain in time") from None
        if status not in (0, -signal.SIGTERM):
            raise RuntimeError(f"registryproxy exited with status {status}")

    def kill(self):
        if self._child is not None and self._child.poll() is None:
            self._child.kill()
            self._child.wait(timeout=5)
