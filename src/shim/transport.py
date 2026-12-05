"""Worker-owned upstream connections, shared by every model and protocol."""
import asyncio
import os

from aiohttp import ClientSession, ClientTimeout, DummyCookieJar, TCPConnector, web

UPSTREAM = web.AppKey("upstream_session", ClientSession)
STREAM_CHUNK_BYTES = 64 * 1024


async def upstream_connections(app):
    # aiohttp's default limit=100 queues long-lived streams before connecting.
    # Preserve the old unbounded admission policy unless explicitly configured.
    limit = int(os.environ.get("SHIM_UPSTREAM_CONNECTION_LIMIT", "0"))
    if limit < 0:
        raise ValueError("SHIM_UPSTREAM_CONNECTION_LIMIT must be nonnegative")
    async with ClientSession(
        connector=TCPConnector(limit=limit, limit_per_host=0, keepalive_timeout=30),
        timeout=ClientTimeout(total=None, sock_connect=10),
        cookie_jar=DummyCookieJar(), trust_env=False, auto_decompress=False,
    ) as session:
        # Never put tenant credentials/cookies in worker-wide session defaults.
        app[UPSTREAM] = session
        yield


async def stream_chunks(content):
    # read(n) returns available bytes immediately, without waiting to fill n.
    # Bound synchronous SSE work and yield even when reads/writes are ready:
    # an already-buffered stream must not starve new requests or their first token.
    async for chunk in content.iter_chunked(STREAM_CHUNK_BYTES):
        yield chunk
        await asyncio.sleep(0)
