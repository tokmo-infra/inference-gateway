"""Prevent enabling untrusted URL decodes on the legacy shared-UID 64-slot unit."""
import errno
import os
from pathlib import Path
import pwd
import socket


def verify_linux_sandbox():
    status = dict(line.split(':', 1) for line in Path('/proc/self/status').read_text().splitlines() if ':' in line)
    try:
        gateway = pwd.getpwnam('shim')
    except KeyError:
        gateway = None
    if (os.geteuid() == 0 or (gateway and (os.geteuid() == gateway.pw_uid or gateway.pw_gid in {*os.getgroups(), os.getegid()}))
            or status['NoNewPrivs'].strip() != '1' or int(status['CapEff'], 16)
            or not os.statvfs('/').f_flag & os.ST_RDONLY):
        raise RuntimeError('remote images require a separate unprivileged worker in a read-only sandbox')
    for family in (socket.AF_INET, socket.AF_INET6):
        try:
            sock = socket.socket(family, socket.SOCK_STREAM)
        except OSError as exc:
            if exc.errno not in (errno.EPERM, errno.EACCES, errno.EAFNOSUPPORT):
                raise
        else:
            sock.close()
            raise RuntimeError('remote image worker must permit only local Unix sockets')
