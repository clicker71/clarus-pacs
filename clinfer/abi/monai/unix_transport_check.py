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

# The source-text asserts only prove the code SAYS the right thing; an
# override (MONAI_SOCKET_DIR) or a changed default can still send the two
# programs to different paths. Resolve the EFFECTIVE address each program
# uses and assert they meet, instead of trusting this check's own arithmetic.
sys.path.insert(0, str(daemon_dir))
sys.path.insert(0, str(client_dir))
import monai_worker
import worker_client

bound = pathlib.Path(monai_worker.SOCKET_PATH).resolve()
family, dialled = worker_client.load_address()
assert family == "unix", f"the client resolved a non-unix address: {family!r}"
dialled = pathlib.Path(dialled).resolve()
assert bound == dialled, (
    f"the daemon binds {bound} but the client dials {dialled}"
)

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
try:
    os.chmod(bound, stat.S_IRUSR | stat.S_IWUSR)
    listener.listen(1)
    listener.settimeout(5.0)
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
