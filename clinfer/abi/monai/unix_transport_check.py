"""Unix transport check: the client reaches the socket the daemon binds.

T4's defect was a LAYOUT one: the daemon binds `monai_worker.sock` beside
`monai_worker.py`, and the client looks for it beside ITSELF. When the two
files share a directory the names meet; when the client sits in a `client/`
subdirectory it dials a path nothing ever binds.

Usage, from the directory holding this script (WSL):
    python3 unix_transport_check.py <dir with monai_worker.py> <dir with worker_client.py>
"""

import os
import pathlib
import socket
import stat
import sys

SOCKET_NAME = "monai_worker.sock"

daemon_dir = pathlib.Path(sys.argv[1]).resolve()
client_dir = pathlib.Path(sys.argv[2]).resolve()

daemon_source = (daemon_dir / "monai_worker.py").read_text(encoding="utf-8")
client_source = (client_dir / "worker_client.py").read_text(encoding="utf-8")
assert 'SOCKET_PATH = pathlib.Path(__file__).with_name("monai_worker.sock")' in daemon_source, (
    "the daemon binds the socket beside itself"
)
assert "pathlib.Path(__file__).with_name(SOCKET_NAME)" in client_source, (
    "the client looks for the socket beside itself"
)

# The socket the fake daemon binds, and the one the CLIENT would dial: both
# follow from `__file__` in their own directory.
bound = daemon_dir / SOCKET_NAME
dialled = client_dir / SOCKET_NAME

# Refuse to run against a directory that already holds a socket. `unlink()`
# here would delete a LIVE daemon's socket, and every subsequent client would
# dial a path nothing is listening on - this check would have broken the very
# transport it exists to verify. A stale socket left by a crash is the
# operator's to remove, so the refusal is unconditional rather than trying to
# tell the two apart.
if bound.exists():
    raise SystemExit(
        f"{bound} already exists; refusing to unlink it, because a running "
        "daemon may own it. Run this check in a directory that has no socket, "
        "or stop the daemon and remove the stale socket yourself."
    )

listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(str(bound))
os.chmod(bound, stat.S_IRUSR | stat.S_IWUSR)
listener.listen(1)
listener.settimeout(5.0)
try:
    assert stat.S_IMODE(bound.stat().st_mode) == 0o600, "the socket is owner-only"
    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    client.settimeout(5.0)
    client.connect(str(dialled))
    accepted, _ = listener.accept()
    accepted.close()
    client.close()
    print(f"unix transport: client dialled {dialled}, daemon bound {bound} - one socket")
finally:
    listener.close()
    # The existence check above refused every directory that already held a
    # socket, so whatever is here is the one this check bound.
    if bound.exists():
        bound.unlink()
sys.exit(0)
