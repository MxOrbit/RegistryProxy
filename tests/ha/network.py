"""Loopback TCP fault gate for the HA lab (Python 3.11+).

Inside 'with Gate(host, port) as gate', use 127.0.0.1:gate.port.
hit = gate.pause("response", after=128) forwards 128 more bytes across the
gate in that direction, then stalls until resume() or cut(). At zero, hit
signals when data is waiting. Use hit.wait(timeout). For a per-flow offset,
give the flow its own gate.

For F04 use Gate(host, port, pg=True) with SSL and GSS encryption disabled
from startup. Arm drop_commit(object_id) before INSERT RETURNING object_id.
Its event signals the matching connection closed without forwarding the
COMMIT CommandComplete frame. Other connections and retries pass through.
"""

import asyncio
import os
import socket
import struct
import threading
from dataclasses import dataclass, field
from urllib.parse import unquote, urlsplit

_TIMEOUT = 5
_CHUNK = 65536


@dataclass
class _Pause:
    direction: str
    remaining: int
    hit: threading.Event = field(default_factory=threading.Event)
    release: asyncio.Event = field(default_factory=asyncio.Event)


class Gate:
    def __init__(self, host, port, *, pg=False):
        self._upstream = host, port
        self._pg = pg
        self.port = 0
        self._server = None
        self._clients = {}
        self._pause = None
        self._commit = None
        self._loop = None

    def __enter__(self):
        if self._loop is not None:
            raise RuntimeError("gate already open")
        self._loop = asyncio.new_event_loop()
        self._thread = threading.Thread(target=self._loop.run_forever, daemon=True)
        self._thread.start()
        try:
            self.restore()
        except BaseException:
            self.__exit__(None, None, None)
            raise
        return self

    def __exit__(self, *exc):
        try:
            self.cut()
        finally:
            self._loop.call_soon_threadsafe(self._loop.stop)
            self._thread.join(_TIMEOUT)
            if self._thread.is_alive():
                raise TimeoutError("gate failed to stop")
            self._loop.close()
            self._loop = None

    def _call(self, action, *args):
        if self._loop is None:
            raise RuntimeError("use Gate as a context manager")
        pending = asyncio.run_coroutine_threadsafe(action(*args), self._loop)
        try:
            return pending.result(_TIMEOUT)
        except TimeoutError:
            pending.cancel()
            raise

    def restore(self):
        """Listen on the original loopback port, including after a cut."""
        self._call(self._listen)

    async def _listen(self):
        if self._server is None:
            self._server = await asyncio.start_server(
                self._accept, "127.0.0.1", self.port, start_serving=False
            )
            self.port = self._server.sockets[0].getsockname()[1]
            await self._server.start_serving()

    def cut(self):
        """Disconnect all clients, refuse new ones and clear pending faults."""
        self._call(self._disconnect)

    async def _disconnect(self):
        server, self._server = self._server, None
        if server is not None:
            server.close()
        clients = list(self._clients)
        for task in clients:
            self._clients[task].transport.abort()
            task.cancel()
        self._commit = None
        self._pause = None
        await asyncio.gather(*clients, return_exceptions=True)
        if server is not None:
            await server.wait_closed()

    def pause(self, direction="response", *, after=0):
        """Arm a byte barrier on 'request' or 'response' and return its Event."""
        if direction not in ("request", "response"):
            raise ValueError("expected request or response")
        if not isinstance(after, int) or after < 0:
            raise ValueError("expected a nonnegative byte count")
        return self._call(self._arm, direction, after)

    async def _arm(self, direction, after):
        if self._pause is not None:
            raise RuntimeError("pause already armed")
        self._pause = _Pause(direction, after)
        return self._pause.hit

    def resume(self):
        """Release paused traffic or cancel a pending byte barrier."""
        self._call(self._resume)

    async def _resume(self):
        if self._pause is not None:
            self._pause.release.set()
            self._pause = None

    def drop_commit(self, object_id):
        """Drop COMMIT only on the transaction returning this publication UUID."""
        if not self._pg:
            raise ValueError("drop_commit requires pg=True")
        return self._call(self._arm_commit, object_id)

    async def _arm_commit(self, object_id):
        if self._commit is not None:
            raise RuntimeError("COMMIT drop already armed")
        event = threading.Event()
        self._commit = (object_id.bytes, event)
        return event

    def _accept(self, reader, writer):
        if self._server is None:
            writer.transport.abort()
            return
        task = asyncio.create_task(self._relay(reader, writer))
        self._clients[task] = writer
        task.add_done_callback(self._clients.pop)

    async def _relay(self, client, downstream):
        upstream = None
        request = None
        dropped = None
        try:
            async with asyncio.timeout(_TIMEOUT):
                backend, upstream = await asyncio.open_connection(*self._upstream)
            request = asyncio.create_task(self._request(client, upstream))
            if self._pg:
                dropped = await self._pg_response(backend, downstream)
            else:
                while data := await backend.read(_CHUNK):
                    await self._forward("response", downstream, data)
        except (OSError, asyncio.IncompleteReadError):
            pass
        finally:
            downstream.close()
            if upstream is not None:
                upstream.transport.abort()
            if dropped is not None:
                dropped.set()
            if request is not None:
                request.cancel()
                await asyncio.gather(request, return_exceptions=True)

    async def _request(self, client, upstream):
        try:
            while data := await client.read(_CHUNK):
                await self._forward("request", upstream, data)
            upstream.write_eof()
        except OSError:
            upstream.transport.abort()

    async def _pg_response(self, backend, downstream):
        publication = None
        while True:
            header = await backend.readexactly(5)
            remaining = int.from_bytes(header[1:], "big") - 4
            if remaining < 0:
                raise ConnectionError("invalid PostgreSQL frame length")
            if header[:1] == b"D" and remaining == 22:
                # SQLx returns one binary UUID: column count, byte length, value.
                row = await backend.readexactly(remaining)
                if self._commit and row == b"\x00\x01\x00\x00\x00\x10" + self._commit[0]:
                    publication = self._commit
                header += row
                remaining = 0
            elif header[:1] == b"Z" and remaining == 1:
                state = await backend.readexactly(remaining)
                if state == b"I":
                    publication = None
                header += state
                remaining = 0
            elif header[:1] == b"C" and remaining == 7:
                tag = await backend.readexactly(remaining)
                if tag == b"COMMIT\0" and publication is not None and publication is self._commit:
                    self._commit = None
                    return publication[1]
                header += tag
                remaining = 0
            await self._forward("response", downstream, header)
            while remaining:
                data = await backend.readexactly(min(_CHUNK, remaining))
                await self._forward("response", downstream, data)
                remaining -= len(data)

    async def _forward(self, direction, writer, data):
        while self._pause is not None and self._pause.direction == direction:
            pause = self._pause
            count = min(pause.remaining, len(data))
            if count:
                writer.write(data[:count])
                data = data[count:]
                pause.remaining -= count
            if pause.remaining:
                break
            pause.hit.set()
            await pause.release.wait()
            if not data:
                break
        if data:
            writer.write(data)
        await writer.drain()


def _connect(gate):
    return socket.create_connection(("127.0.0.1", gate.port), timeout=_TIMEOUT)


def _check(host, port, request, expected, *, pg):
    with Gate(host, port, pg=pg) as gate:
        with _connect(gate) as client:
            paused = gate.pause("response", after=1)
            client.sendall(request)
            if not paused.wait(_TIMEOUT) or client.recv(1) != expected[:1]:
                raise AssertionError(f"{host}: response barrier failed")
            gate.cut()
            try:
                if client.recv(1):
                    raise AssertionError(f"{host}: data leaked after cut")
            except ConnectionError:
                pass
        try:
            with _connect(gate):
                raise AssertionError(f"{host}: cut accepted connection")
        except ConnectionRefusedError:
            pass
        gate.restore()
        with _connect(gate) as client:
            paused = gate.pause("request")
            client.sendall(request)
            if not paused.wait(_TIMEOUT):
                raise TimeoutError(f"{host}: request barrier")
            gate.resume()
            with client.makefile("rb") as response:
                if response.read(len(expected)) != expected:
                    raise AssertionError(f"{host}: restore failed")
    print(f"{host}:{port} pause, cut, refuse, restore, resume OK")


def _check_pg(variable):
    url = urlsplit(os.environ[variable])
    if not url.hostname or not url.username:
        raise ValueError(f"{variable} requires a host and username")
    user = unquote(url.username)
    database = unquote(url.path.removeprefix("/")) or user
    startup = b"\x00\x03\x00\x00" + f"user\0{user}\0database\0{database}\0\0".encode()
    startup = struct.pack("!I", len(startup) + 4) + startup
    _check(url.hostname, url.port or 5432, startup, b"R\0\0\0", pg=True)


def _check_s3():
    url = urlsplit(os.environ["S3_ENDPOINT"])
    if url.scheme != "http" or not url.hostname:
        raise ValueError("S3_ENDPOINT requires an HTTP URL for this probe")
    authority = url.netloc.rsplit("@", 1)[-1]
    request = f"GET {url.path or '/'} HTTP/1.1\r\nHost: {authority}\r\n\r\n".encode()
    _check(url.hostname, url.port or 80, request, b"HTTP/1.", pg=False)


if __name__ == "__main__":
    _check_pg("DIRECT_DATABASE_URL")
    _check_pg("DATABASE_URL")
    _check_s3()
