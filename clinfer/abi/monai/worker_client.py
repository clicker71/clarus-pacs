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

Transport. Unix connects the daemon's filesystem socket (`monai_worker.sock`
beside this file), whose 0600 permissions are the access control; Windows
connects loopback TCP, where the port comes from `worker.conf` (or the
documented default when that file is absent). A `worker.conf` that EXISTS but
cannot be read, parsed or completed is exit 7 - never a silent fallback, which
would report a study done against an endpoint the operator did not choose.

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

# The daemon's filesystem socket on Unix. `listen()` binds exactly this path
# beside the daemon's own file, so the client must look for it there: a client
# that always dialled TCP got ECONNREFUSED against a perfectly healthy daemon.
SOCKET_NAME = "monai_worker.sock"

# Seconds between keepalives. The daemon aborts a task whose client has been
# silent for longer than this, so the two numbers have to agree; a unit test
# in tests/monai_roundtrip.rs pins them against each other.
HEARTBEAT_SECS = 2.0

# Seconds to wait for the daemon's final line after it has accepted the task.
# The inference itself is bounded by clinfer's `timeout_secs`, which kills
# this client's whole process tree; this is only a guard against a daemon
# that answers nothing at all.
REPLY_TIMEOUT_SECS = 3600.0

# Largest reply line accepted, the same ceiling the daemon gives a request
# line. A daemon that drips fragments without a newline can otherwise grow
# the reply buffer without a bound.
MAX_REPLY_BYTES = 4096


def load_address():
    """Return `("unix", path)` or `("tcp", (host, port))`.

    The default applies ONLY when `worker.conf` is absent. A config that exists
    but cannot be read, parsed or completed is fatal to the caller: falling
    back would contact a different daemon than the operator configured, and the
    study would be reported as done against an endpoint nobody chose.

    Every shape error is a `ConfigError`, which is exit 7. A document that is
    not a JSON object, or a `port` that is not an integer (`null`, a string,
    a float), used to raise `AttributeError`/`TypeError` out of this function
    and reach the operator as a traceback - a configuration problem reported
    as a crash, with no exit status to explain it.
    """
    if os.name != "nt":
        # `MONAI_SOCKET_DIR` points at a writable runtime directory when the
        # script's own directory is read-only (the systemd unit's
        # ProtectSystem=strict); the daemon honours the same variable. The
        # default stays beside this file.
        socket_dir = os.environ.get("MONAI_SOCKET_DIR")
        if socket_dir:
            return ("unix", pathlib.Path(socket_dir) / SOCKET_NAME)
        return ("unix", pathlib.Path(__file__).with_name(SOCKET_NAME))
    config = pathlib.Path(__file__).with_name("worker.conf")
    # `Path.exists()` follows symlinks, so a DANGLING worker.conf link reads
    # as absent and fell through to the default endpoint and contacted a
    # daemon the operator never configured. `os.path.lexists` reports the
    # directory entry itself, not its target: absence is the only case that
    # earns the default, and a dangling link is attempted so the read below
    # turns it into a ConfigError.
    if not os.path.lexists(config):
        return ("tcp", (DEFAULT_HOST, DEFAULT_PORT))
    try:
        settings = json.loads(config.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise ConfigError(f"{config}: {error}") from None
    if not isinstance(settings, dict):
        raise ConfigError(f"{config}: the document is a {type(settings).__name__}, not an object")
    host = settings.get("host", DEFAULT_HOST)
    if not isinstance(host, str):
        raise ConfigError(f"{config}: host is {host!r}, not a string")
    # The daemon refuses to bind anything but loopback (monai_worker.listen);
    # the client must apply the same rule BEFORE connecting, because an
    # off-host endpoint that answers TCP would receive the study's workdir
    # path from this process.
    if host not in ("127.0.0.1", "localhost"):
        raise ConfigError(
            f"{config}: host {host!r} is not loopback; the daemon only "
            "listens on 127.0.0.1 or localhost"
        )
    port = settings.get("port", DEFAULT_PORT)
    # `bool` is an `int` in Python, and `true` is not a port number.
    if not isinstance(port, int) or isinstance(port, bool):
        raise ConfigError(f"{config}: port is {port!r}, not an integer")
    if not 0 <= port <= 65535:
        raise ConfigError(f"{config}: port {port} is not in 0..65535")
    if port == 0:
        # Port 0 asks the daemon which port it took. The daemon writes the
        # number into `monai_worker.port` beside this file, so the two
        # processes agree without either one guessing.
        published = pathlib.Path(__file__).with_name("monai_worker.port")
        try:
            port = int(published.read_text(encoding="utf-8").strip())
        except (OSError, ValueError) as error:
            raise ConfigError(f"{published}: {error}") from None
        # The published number is read fresh, so the range the config path
        # already applied (0..65535) does not cover it: a port file holding
        # 70000 would overflow address resolution into a traceback instead of
        # the exit-7 a bad configuration owes the operator.
        if not 1 <= port <= 65535:
            raise ConfigError(f"{published}: port {port} is not in 1..65535")
    return ("tcp", (host, port))


class ConfigError(Exception):
    """A configuration that exists but cannot be used."""


def connect(address):
    """Open the connection to the daemon for the address `load_address` gave."""
    family, where = address
    if family == "unix":
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(30.0)
        sock.connect(str(where))
        return sock
    return socket.create_connection(where, timeout=30.0)


def describe(address):
    """The endpoint, for a message an operator can act on."""
    family, where = address
    return str(where) if family == "unix" else f"{where[0]}:{where[1]}"


def run(workdir):
    # Owned here rather than read from the `__main__` block: `run()` is
    # importable, and a caller that imported it got a NameError as soon as the
    # first reply timed out. The budget below is measured from this moment.
    start = time.monotonic()
    raw_workdir = os.fsencode(workdir)
    # The daemon decodes the WORKDIR line as UTF-8 with replacement, so a
    # path that cannot survive that encoding reaches it as a DIFFERENT
    # directory. Refuse it here (exit 7, the configuration-error code)
    # rather than silently handing the daemon a path the operator did not
    # name: a non-UTF-8 byte on Unix arrives via a surrogate escape, and an
    # embedded newline would split the line into two requests.
    if os.name != "nt" and any("\udc80" <= char <= "\udcff" for char in workdir):
        print(
            "worker_client: the work directory does not survive the wire "
            "encoding (non-UTF-8 bytes)",
            file=sys.stderr,
        )
        return 7
    if b"\n" in raw_workdir:
        print(
            "worker_client: the work directory contains a newline and cannot "
            "be sent",
            file=sys.stderr,
        )
        return 7
    try:
        address = load_address()
    except ConfigError as error:
        print(f"worker_client: {error}", file=sys.stderr)
        return 7
    try:
        sock = connect(address)
    except OSError as error:
        print(f"worker_client: cannot reach the daemon at {describe(address)}: {error}", file=sys.stderr)
        return 3
    try:
        try:
            sock.sendall(b"WORKDIR " + raw_workdir + b"\n")
        except OSError as error:
            # Accepted then dropped before the request completed: the daemon
            # is GONE, not refusing (a refusal arrives as an ERROR line). A
            # traceback and exit 1 would read as a failed task, which only
            # the daemon's own words may say.
            print(
                f"worker_client: the daemon closed the connection before the "
                f"request completed: {error}",
                file=sys.stderr,
            )
            return 4
        # Nothing but keepalives travels until the daemon is done: each one
        # carries no data, it only restarts the daemon's silence timer.
        sock.settimeout(HEARTBEAT_SECS)
        reply = b""
        while not reply.endswith(b"\n"):
            # The deadline is checked at the TOP of every iteration, not only
            # in the timeout branch: a local listener that drips fragments
            # without ever sending a newline never raises socket.timeout, so
            # the old check never fired and `reply` grew without a bound.
            if time.monotonic() - start > REPLY_TIMEOUT_SECS:
                print("worker_client: no reply from the daemon", file=sys.stderr)
                return 5
            try:
                chunk = sock.recv(4096)
            except socket.timeout:
                try:
                    sock.sendall(b"KEEPALIVE\n")
                except OSError:
                    print("worker_client: the daemon closed the connection", file=sys.stderr)
                    return 4
                continue
            except OSError as error:
                # A reset, or a daemon that was killed, is the DROPPED case the
                # contract names - not a crash. Letting it escape produced a
                # traceback and exit 1, which reads as a failed task rather
                # than a lost connection.
                print(f"worker_client: the daemon closed the connection: {error}", file=sys.stderr)
                return 4
            if not chunk:
                print("worker_client: the daemon closed the connection before replying", file=sys.stderr)
                return 4
            reply += chunk
            # A reply larger than any legitimate line is a peer that will not
            # finish: bound the buffer so the client cannot be made to hold
            # unbounded data from a local listener.
            if len(reply) > MAX_REPLY_BYTES:
                print("worker_client: the daemon sent an oversized reply", file=sys.stderr)
                return 6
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
    raise SystemExit(run(sys.argv[1]))
