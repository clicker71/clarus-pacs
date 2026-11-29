#!/usr/bin/env python3
"""Thin client: makes a resident daemon look like an ordinary processor.

clinfer runs this file exactly as it runs any processor - one process per
study, `<interpreter> worker_client.py <workdir>` - so timeout, process-tree
kill and the exit-status rule apply to the CLIENT. The client forwards the
work directory to the daemon that already holds the model in memory and
blocks until the daemon says what happened.

Request (`workdir` is the absolute path clinfer passed in `argv[1]`):

    WORKDIR <workdir>\n
    KEEPALIVE\n            <- every HEARTBEAT_SECS while waiting
    KEEPALIVE\n
    ...

Reply (one line, then the daemon closes the connection):

    OK\n                   -> exit 0
    ERROR <reason>\n       -> exit 1, reason on stderr

`result.json` is written by the DAEMON, under a temporary name and renamed
into place; this process never writes it. `OK` therefore means "the daemon
has put a complete result in the work directory", not "the transfer ended".

Exit status: 0 only after `OK`. A connect failure, a dropped connection
before the reply, or `ERROR` is a non-zero exit, which clinfer turns into
`external processor failed (exit N)`. The daemon's own words go to stderr,
where clinfer already forwards them with the model's prefix.

No environment: clinfer clears the child's environment (abi/README.md 2), so
the address comes from `worker.conf` beside this file.

See README.md in this directory for the pattern and its operational rules.
"""

import json
import os
import pathlib
import socket
import sys
import time

# Address of the daemon, overridden by `worker.conf` beside this file.
DEFAULT_HOST = "127.0.0.1"
# High, and outside the ranges clinical software habitually occupies: this is
# a loopback-only demo endpoint, and a port that collides with another
# service on the same station would look like a daemon that never answers.
DEFAULT_PORT = 8757

# Seconds between keepalives. The daemon aborts a task whose client has been
# silent for longer than this, so the two numbers have to agree; a unit test
# in tests/monai_roundtrip.rs pins them against each other.
HEARTBEAT_SECS = 2.0

# Seconds to wait for the daemon's final line after it has accepted the task.
# The inference itself is bounded by clinfer's `timeout_secs`, which kills
# this client's whole process tree; this is only a guard against a daemon
# that answers nothing at all.
REPLY_TIMEOUT_SECS = 3600.0


def load_address():
    """Return `(host, port)`, preferring `worker.conf` beside this file."""
    config = pathlib.Path(__file__).with_name("worker.conf")
    address = (DEFAULT_HOST, DEFAULT_PORT)
    if not config.is_file():
        return address
    try:
        settings = json.loads(config.read_text(encoding="utf-8"))
        host = str(settings.get("host", address[0]))
        port = int(settings.get("port", address[1]))
        if port == 0:
            # Port 0 asks the daemon which port it took. The daemon writes the
            # number into `monai_worker.port` beside this file, so the two
            # processes agree without either one guessing.
            published = pathlib.Path(__file__).with_name("monai_worker.port")
            port = int(published.read_text(encoding="utf-8").strip())
        return (host, port)
    except (OSError, ValueError) as error:
        # A config that cannot be read is reported by the caller's own
        # connect failure; falling back to the default here would reach a
        # different daemon than the operator configured.
        print(f"worker_client: {config}: {error}", file=sys.stderr)
        return address


def run(workdir):
    host, port = load_address()
    try:
        sock = socket.create_connection((host, port), timeout=30.0)
    except OSError as error:
        print(f"worker_client: cannot reach the daemon at {host}:{port}: {error}", file=sys.stderr)
        return 3
    try:
        sock.sendall(b"WORKDIR " + os.fsencode(workdir) + b"\n")
        # Nothing but keepalives travels until the daemon is done: each one
        # carries no data, it only restarts the daemon's silence timer.
        sock.settimeout(HEARTBEAT_SECS)
        reply = b""
        while not reply.endswith(b"\n"):
            try:
                chunk = sock.recv(4096)
            except socket.timeout:
                try:
                    sock.sendall(b"KEEPALIVE\n")
                except OSError:
                    print("worker_client: the daemon closed the connection", file=sys.stderr)
                    return 4
                if time.monotonic() - start > REPLY_TIMEOUT_SECS:
                    print("worker_client: no reply from the daemon", file=sys.stderr)
                    return 5
                continue
            if not chunk:
                print("worker_client: the daemon closed the connection before replying", file=sys.stderr)
                return 4
            reply += chunk
    finally:
        sock.close()
    line = reply.split(b"\n", 1)[0].decode("utf-8", "replace")
    if line == "OK":
        return 0
    if line.startswith("ERROR"):
        print(f"worker_client: {line}", file=sys.stderr)
        return 1
    print(f"worker_client: unexpected reply {line!r}", file=sys.stderr)
    return 6


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <workdir>", file=sys.stderr)
        raise SystemExit(2)
    start = time.monotonic()
    raise SystemExit(run(sys.argv[1]))
