"""Shared-socket HTTP workers with graceful, supervised shutdown."""
import asyncio
import multiprocessing
import os
import signal
import socket
import ssl
import time

from aiohttp import web

from .response_history import PEER_PATH


def worker_count():
    value = int(os.environ.get("SHIM_WORKERS", "1"))
    if not 1 <= value <= 128:
        raise ValueError("SHIM_WORKERS must be between 1 and 128")
    return value


def validate_history(rules):
    if worker_count() > 1 and any(
        binding.get("history_store") == "local"
        for binding in rules.get("backend_bindings", {}).values()
    ):
        raise ValueError("multiple workers require shared Responses history, not history_store=local")


@web.middleware
async def hide_peer(request, handler):
    if request.path == PEER_PATH:
        raise web.HTTPNotFound()
    return await handler(request)


async def serve(public_socket, peer_socket=None):
    from . import shim

    app = shim.create_app()
    if peer_socket is not None:
        if app[shim.HISTORY] is None:
            raise ValueError("the separate peer listener requires SHIM_HISTORY_ENABLE=1")
        app.middlewares.append(hide_peer)
    shutdown = float(os.environ.get("SHIM_SHUTDOWN_SECONDS", "60"))
    backlog = int(os.environ.get("SHIM_BACKLOG", "4096"))
    public = web.AppRunner(app, access_log=None, handler_cancellation=True,
                           shutdown_timeout=shutdown)
    peer = None
    done = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, done.set)
    try:
        await public.setup()
        await web.SockSite(public, public_socket, backlog=backlog).start()
        if peer_socket is not None:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(os.environ["SHIM_PEER_TLS_CERT"], os.environ["SHIM_PEER_TLS_KEY"])
            peer_app = web.Application(client_max_size=65 * 1024**2)
            peer_app.router.add_post(PEER_PATH, app[shim.HISTORY].peer_request)
            peer = web.AppRunner(peer_app, access_log=None, handler_cancellation=True,
                                 shutdown_timeout=shutdown)
            await peer.setup()
            await web.SockSite(peer, peer_socket, ssl_context=context, backlog=backlog).start()
        shim.log(f"worker ready pid={os.getpid()} workers={worker_count()}")
        await done.wait()
    finally:
        if peer is not None:
            await peer.cleanup()
        await public.cleanup()


def _worker(public_socket, peer_socket):
    try:
        asyncio.run(serve(public_socket, peer_socket))
    finally:
        public_socket.close()
        if peer_socket is not None:
            peer_socket.close()


def _listen(host, port):
    addresses = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM,
                                  flags=socket.AI_PASSIVE)
    family, kind, proto, _, address = addresses[0]
    sock = socket.socket(family, kind, proto)
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind(address)
        sock.listen(int(os.environ.get("SHIM_BACKLOG", "4096")))
        sock.setblocking(False)
        return sock
    except BaseException:
        sock.close()
        raise


def main():
    from . import shim

    count = worker_count()
    validate_history(shim.rules())
    host = os.environ.get("SHIM_HOST", "127.0.0.1")
    peer_port = int(os.environ.get("SHIM_PEER_PORT", "0"))
    public, peer = None, None
    children = []
    stopping = False

    def stop(_sig, _frame):
        nonlocal stopping
        stopping = True

    try:
        public = _listen(host, int(os.environ.get("SHIM_PORT", "8080")))
        if peer_port:
            peer = _listen(os.environ.get("SHIM_PEER_HOST", host), peer_port)
        if count == 1:
            return _worker(public, peer)
        for sig in (signal.SIGINT, signal.SIGTERM):
            signal.signal(sig, stop)
        # Spawn avoids inheriting event loops, client pools or SQLite connections.
        # All children accept from the same sockets; session routing stays based
        # on the existing tenant/model-scoped HMAC, independent of worker identity.
        ctx = multiprocessing.get_context("spawn")
        for _ in range(count):
            process = ctx.Process(target=_worker, args=(public, peer))
            process.start()
            children.append(process)
        failed = False
        while not stopping:
            if any(p.exitcode is not None for p in children):
                failed = True
                break
            time.sleep(.1)
        if failed:
            # The service manager restarts the whole group. Do not silently
            # operate at reduced capacity after a worker startup/crash failure.
            raise SystemExit(1)
    finally:
        for sock in (public, peer):
            if sock is not None:
                sock.close()
        for p in children:
            if p.is_alive():
                p.terminate()
        deadline = time.monotonic() + float(os.environ.get("SHIM_SHUTDOWN_SECONDS", "60")) + 5
        for p in children:
            p.join(timeout=max(0, deadline - time.monotonic()))
        for p in children:
            if p.is_alive():
                p.kill()
                p.join()


if __name__ == "__main__":
    main()
