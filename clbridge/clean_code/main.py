# Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.
# pyright: reportAttributeAccessIssue=false, reportCallIssue=false, reportArgumentType=false, reportOptionalCall=false

"""Clarus Bridge - DIMSE to DICOMweb adapter.

Configuration: clbridge.conf (nginx-style)
Sections: [server], [dicomweb], [dimse], [logging], [metrics], [advanced]

CLI:
  --config <path>   Path to config file (default: ./clbridge.conf)
  --version          Print version and exit
  --help             Print this help
"""

import ctypes
import functools
import logging
import os
import signal
import socket
import sys
import threading
import time

try:
    import yaml
except ImportError:
    yaml = None  # type: ignore

from http.server import ThreadingHTTPServer

from pydicom.uid import ImplicitVRLittleEndian
from pynetdicom import AE, _config, evt
from pynetdicom.sop_class import (
    ModalityPerformedProcedureStep,
    ModalityWorklistInformationFind,
    PatientRootQueryRetrieveInformationModelFind,
    PatientRootQueryRetrieveInformationModelMove,
    StorageCommitmentPushModel,
    StudyRootQueryRetrieveInformationModelFind,
    StudyRootQueryRetrieveInformationModelMove,
)

# pass-through C-STORE - raw bytes from temp file.
# pynetdicom reads file_meta only, sends dataset bytes directly from disk.
# No dcmread(), no encode(), no re-serialization. One line.
_config.STORE_SEND_CHUNKED_DATASET = True

# TS-order constants (IMAGE_TS EVRLE-first etc.) live in clean_code.protocol
# (single definition - the bundle warns on duplicate module-level names).

from clean_code.assoc_tracker import (
    register_assoc_accepted,
    register_assoc_released,
)
from clean_code.commit_tracker import CommitTracker
from clean_code.config import (
    VERSION,
    ConfParser,
    resolve_config_path,
    validate_clarus_url,
)
from clean_code.handlers.cfind import handle_c_find
from clean_code.handlers.cmove import (
    _cmove_cleanup_worker,
    _cmove_worker,
    _extract_dataset_ui,
    _extract_meta_ui,
    handle_c_move,
)
from clean_code.handlers.cstore import (
    handle_c_echo,
    handle_c_store,
    set_max_concurrent_cstore,
)
from clean_code.handlers.mpps import handle_n_create, handle_n_set
from clean_code.handlers.naction import _sop_confirm, handle_n_action
from clean_code.health_checker import HealthChecker
from clean_code.http_helpers import (
    STC_NO_RESOURCE,
    STC_PENDING,
    STOW_UNVERIFIED,
    _stc_commit_request,
)
from clean_code.http_server import make_bridge_handler
from clean_code.inbound_guard import (
    install_guarded_dul,
    make_calling_ae_guard,
    make_pdu_ceiling_handler,
    normalise_ae_title,
)
from clean_code.metrics import (
    ae_label,
    associations_total,
    bridge_up,
    bytes_total,
    cstore_outbound_duration,
    forward_delivered_total,
    forward_failed_total,
    forward_last_success_timestamp,
    forward_pending,
    forward_pending_files,
    forward_undelivered_total,
    outbox_disk_bytes,
    outbox_last_success_timestamp,
    outbox_pending,
    outbox_pending_files,
    outbox_recovery_total,
)
from clean_code.move_jobs import MoveJobManager
from clean_code.nevent import send_n_event_report
from clean_code.outbox import OutboxQueue
from clean_code.protocol import (
    IMAGE_TS,
    IMAGE_TS_INCOMING,
    JPEGLS_LOSSLESS_TS,  # noqa: F401  # owner decision: main exposes it (test_bridge_ts_order)
    NON_IMAGE_TS,
)  # 31.08 TS order
from clean_code.registry import (
    RegistryConfigError,
    _get_sop_registry_uids,
    _load_printer_registry,
    _load_sop_registry,
)
from clean_code.sop_index import SopIndexManager
from clean_code.utils import (
    _setup_logging,
    _shutdown_requested,
    _signal_handler,
    mask_patient_id,
    set_mask_key_dir,
    set_pid_path,
)

# Bridge: C-PRINT driver framework - optional, graceful fallback
try:
    from drivers.base import AbstractPrintDriver, PrintResult
    from drivers.generic_dicom import GenericDicomPrintDriver

    _CPRINT_AVAILABLE = True
except ImportError:
    _CPRINT_AVAILABLE = False
    AbstractPrintDriver = None  # type: ignore
    PrintResult = None  # type: ignore
    GenericDicomPrintDriver = None  # type: ignore


import argparse

# SCP peer auto-remove threshold: an auto-registered move destination is
# dropped from the peer list after this many CONSECUTIVE association
# failures.
_SCP_FAILURES_BEFORE_REMOVE = 3

# Watchdog stall threshold. The idle worker refreshes its heartbeat once per
# pass, so this is how long a SINGLE pass (a blocked dequeue, a stuck
# filesystem call) must run before the worker is treated as stalled. The idle
# wait itself is bounded by next_retry_wait_sec() (5s), so a healthy loop stays
# far below this. Named so a test can drive the branch without waiting 120s.
_OUTBOX_STALL_SEC = 120.0


# ---------------------------------------------------------------------------
# ---------------------------------------------------------------------------
# _parse_args - CLI: only --version and --config
# ---------------------------------------------------------------------------
def _parse_args():
    """Parse CLI arguments. Returns argparse.Namespace with --config path only."""
    parser = argparse.ArgumentParser(
        description="Clarus Bridge - DICOM Bridge (C-STORE/C-FIND/C-MOVE/N-ACTION/C-PRINT)"
    )
    parser.add_argument("--version", action="version", version=f"clbridge v{VERSION}")
    # Default config path: next to the .exe (PyInstaller) or .py script.
    # PyInstaller one-file: sys.executable - actual .exe location.
    # Regular Python: __file__ - script location.
    if getattr(sys, "frozen", False):
        _script_dir = os.path.dirname(os.path.abspath(sys.executable))
    else:
        _script_dir = os.path.dirname(os.path.abspath(__file__))
    _default_config = os.path.join(_script_dir, "clbridge.conf")
    parser.add_argument(
        "--config",
        default=_default_config,
        help="Path to configuration file (default: clbridge.conf "
        "in the SCRIPT/EXECUTABLE directory, NOT the current working "
        "directory - pass --config ./clbridge.conf to read the one here)",
    )
    # --regenerate-uids for tests/anonymization (NOT in config - too dangerous for prod)
    parser.add_argument(
        "--regenerate-uids",
        action="store_true",
        default=False,
        help="Regenerate Study/Series/SOP UIDs (tests/anonymization only)",
    )
    return parser.parse_args()


# ---------------------------------------------------------------------------
# CONFIG-DISCIPLINE: _populate_args - read ALL settings from clbridge.conf
# ---------------------------------------------------------------------------
def _populate_args(cfg):
    """Read all configuration values into a namespace. No CLI defaults - config is authoritative.

    Returns argparse.Namespace with all settings populated.
    """
    args = argparse.Namespace()

    # [server]
    args.bridge_host = cfg.get("server", "host", default="127.0.0.1")
    args.bridge_port = cfg.get_int("server", "port", default=8104)
    args.ae_title = cfg.get("server", "ae_title", default="CLBRIDGE")
    # QA / Expose Rejected Instances AE (AIRA 57.2.1). A DIMSE association has
    # no per-query "show rejected" flag, so the standard mechanism is a second
    # AE Title whose queries go to a separately configured QA webservice
    # endpoint. Empty port = off, which leaves the bridge with exactly one AE.
    args.expose_port = cfg.get_int("server", "expose_port", default=None)
    args.expose_ae_title = cfg.get("server", "expose_ae_title", default="CLBRIDGE_QA")
    # [server] require_known_peers: refuse an inbound association whose
    # Calling AE Title is not listed in peers.conf. Default ON - the allowlist
    # is the deployment's own peer list, and an unknown caller is either a
    # typo or an unauthorised peer. A deployment whose modalities cannot be
    # enumerated in the file turns it off; nothing else changes.
    args.require_known_peers = cfg.get_bool(
        "server", "require_known_peers", default=True
    )

    # [dicomweb]
    # 2908: single clarus_url knob (replaces host/clarus_port, NO fallback).
    clarus_url, tls_cert, tls_key = validate_clarus_url(cfg)
    args.clarus_url = clarus_url
    # The QA webservice endpoint AIRA 57.2.1 calls "specifically configured to
    # provide access to hidden instances". It is a SEPARATE BASE URL, not a
    # query parameter: the bridge must work against any DICOMweb server, and a
    # Clarus-only parameter would make it useless elsewhere.
    args.qa_url = cfg.get("dicomweb", "qa_url", default="").strip().rstrip("/")
    # A relative mTLS path in the config file means "next to that file". Passing
    # it through verbatim made the certificate resolvable only from the working
    # directory the service manager happened to choose, so a restart from a
    # different cwd silently failed to load the key pair.
    _cfg_path = getattr(cfg, "path", None) or getattr(cfg, "config_path", None)
    tls_cert = resolve_config_path(tls_cert, _cfg_path)
    tls_key = resolve_config_path(tls_key, _cfg_path)
    args.tls_client_cert = tls_cert
    args.tls_client_key = tls_key
    args.tls_pair = (tls_cert, tls_key) if tls_cert and tls_key else None
    args.health_check_mode = cfg.get(
        "dicomweb", "health_check_mode", default="probe"
    ).lower()

    # [dicomweb] storage_commitment_presence: does the ORIGIN have a
    # Storage Commitment resource (PS3.18 13.4/13.5)? true => commitment
    # verdicts come from the origin's own honest check; false (default) =>
    # today's local heuristic. Unrelated to [dimse] no_storage_commit.
    args.storage_commitment_presence = cfg.get_bool(
        "dicomweb", "storage_commitment_presence", default=False
    )

    # [dimse]
    args.c_find_max_responses = cfg.get_int(
        "dimse", "c_find_max_responses", default=200
    )
    # c_move_workers: auto-scale - I/O-bound workers (TCP to viewer + HTTP from Clarus).
    # min(16, max(2, cpu_count()//2)): the lower bound keeps at least one
    # reader and one writer, the 16 ceiling keeps the pool bounded even on
    # many-core hosts (the valid config range caps at 16; an unbounded
    # cpu//2 gave 32 workers on 64 cores, outside the validated maximum).
    # 2-2, 4-2, 8-4, 16-8 ... 64-16. Admin can override in config.
    _default_cmove = min(16, max(2, (os.cpu_count() or 2) // 2))
    args.c_move_workers = cfg.get_int("dimse", "c_move_workers", default=_default_cmove)
    args.no_storage_commit = cfg.get_bool("dimse", "no_storage_commit", default=False)
    # peers_file: path to peers.conf (chmod 644, public peer list)
    args.peers_file = cfg.get("peers", "peers_file", default="./peers.conf")
    # [peers] - peer auto-registration
    args.lazyload = cfg.get_bool("peers", "lazyload", default=True)
    args.lazyload_interval = cfg.get_int("peers", "lazyload_interval", default=30)
    # - DIMSE timeouts (inbound - outbound) -
    # Inbound: bridge as SCP (C-STORE from modality, C-FIND from viewer)
    args.inbound_dimse_timeout = cfg.get_int(
        "dimse", "inbound_dimse_timeout", default=60
    )
    # inbound_network_timeout: 0 = disabled (SCP waits for client - ).
    # Viewers keep associations open during C-MOVE (PS3.4 -C.4.2.2).
    # Non-zero: kill idle associations after N seconds.
    args.inbound_network_timeout = cfg.get_int(
        "dimse", "inbound_network_timeout", default=0
    )
    args.inbound_acse_timeout = cfg.get_int("dimse", "inbound_acse_timeout", default=15)
    # Outbound: bridge as SCU (C-MOVE - C-STORE to viewer)
    args.outbound_dimse_timeout = cfg.get_int(
        "dimse", "outbound_dimse_timeout", default=60
    )
    args.outbound_network_timeout = cfg.get_int(
        "dimse", "outbound_network_timeout", default=60
    )
    args.outbound_acse_timeout = cfg.get_int(
        "dimse", "outbound_acse_timeout", default=15
    )
    # Total outbound A-ASSOCIATE attempts (main AND fallback) with
    # immediate retries, default 3, range 1..5 (spec sec.12.2 single knob).
    args.outbound_assoc_attempts = cfg.get_int(
        "dimse", "outbound_assoc_attempts", default=3
    )
    # C-MOVE progress poll timeout (2608): the bridge holds the viewer's
    # association and polls job progress in the DB. If a worker dies mid-job
    # the poll must not run forever - on expiry unfinished jobs are failed
    # and 0xB000 is returned. Range: 30..3600.
    args.move_poll_timeout = cfg.get_int("dimse", "move_poll_timeout", default=600)
    # [dimse] inbound association cap (0509 capacity): pynetdicom default
    # is 8 simultaneous inbound associations per AE. One C-MOVE holds its
    # association for the whole study transfer, and TS-fallback opens a
    # SECOND association, so 8 caps concurrent C-MOVE viewers at ~5
    # (measured 05.09: "Local limit exceeded" at step 6). Each held
    # association costs one pynetdicom thread, idle while the study
    # transfers. Default is DELIBERATELY 8 (pynetdicom parity): on weak
    # boxes the bridge then fails SOFT at the cap instead of going deep
    # into memory pressure (05.09 zram RCA: small hosts die of memory,
    # not of thread count). The bench measured 6-7 viewers clean at 32
    # with c_move_workers=2 - raise deliberately. Admin rule:
    # max_associations >= 2 x concurrent C-MOVE viewers + 4 headroom.
    # Range: 4..256.
    args.max_associations = cfg.get_int("dimse", "max_associations", default=16)

    # [bridge] - DICOM field coercion
    args.fix_empty_patient_id = cfg.get_bool(
        "bridge", "fix_empty_patient_id", default=True
    )
    args.fix_empty_patient_name = cfg.get_bool(
        "bridge", "fix_empty_patient_name", default=True
    )
    args.bridge_id_prefix = cfg.get("bridge", "id_prefix", default="AUTOPAT_")
    args.bridge_name_prefix = cfg.get("bridge", "name_prefix", default="Anonymous^")

    # [logging]
    args.log_level = cfg.get("logging", "log_level", default="INFO").upper()
    args.log_file = cfg.get("logging", "log_file", default=None)

    # [metrics]
    args.http_port = cfg.get_int("metrics", "health_port", default=8105)
    args.http_print_bind = cfg.get("metrics", "http_bind", default="127.0.0.1")

    # [advanced]
    args.sop_registry = cfg.get(
        "advanced", "sop_registry", default="clbridge/sop_classes.yaml"
    )
    args.printers_yaml = cfg.get(
        "advanced", "printers_yaml", default="clbridge/printers.yaml"
    )
    args.sop_index_dir = cfg.get(
        "advanced", "sop_index_dir", default="./clbridge/sop_index"
    )
    args.max_store_mb = cfg.get_int("advanced", "max_store_mb", default=0)
    args.http_timeout = cfg.get_int("advanced", "http_timeout", default=30)
    args.health_check_interval = cfg.get_float(
        "advanced", "health_check_interval_sec", default=5.0
    )
    args.stow_queue_max_mb = cfg.get_int("advanced", "stow_queue_max_mb", default=500)
    args.stow_queue_size = cfg.get_int("advanced", "stow_queue_size", default=20000)
    args.outbox_dir = cfg.get("outbox", "outbox_dir", default="clbridge/outbox")
    args.outbox_cleanup = cfg.get_bool("outbox", "cleanup", default=True)
    args.outbox_max_retries = cfg.get_int("outbox", "max_retries", default=10)
    args.outbox_retry_interval = cfg.get_int("outbox", "retry_interval", default=0)
    # Outbox STOW batching: flush a study-batch when any trigger fires.
    args.outbox_batch_max_sop = cfg.get_int("outbox", "batch_max_sop", default=100)
    args.outbox_batch_max_bytes = cfg.get_int(
        "outbox", "batch_max_bytes", default=96 * 1024 * 1024
    )
    args.outbox_batch_idle_sec = cfg.get_float("outbox", "batch_idle_sec", default=5.0)
    # STORE-FORWARD: when on, a C-STORE against a dead server (>=30s)
    # is PARKED (0x0000; blob already atomically on disk) instead of 0xC000.
    args.outbox_store_forward = cfg.get_bool("outbox", "store_forward", default=False)

    # [forward] - 0409: best-effort DIMSE->DIMSE mirror to a second archive.
    # Absent or enabled=false keeps behaviour byte-identical to pre-0409.
    args.forward_enabled = cfg.get_bool("forward", "enabled", default=False)
    args.forward_dest_ae = cfg.get("forward", "dest_ae", default=None)
    args.forward_dest_host = cfg.get("forward", "dest_host", default=None)
    args.forward_dest_port = cfg.get_int("forward", "dest_port", default=0)
    args.forward_max_queue = cfg.get_int("forward", "forward_max_queue", default=20000)

    # Backpressure: max concurrent C-STORE handlers
    max_cstore = cfg.get_int("advanced", "max_concurrent_cstore", default=None)
    if max_cstore is not None:
        max_cstore = max(1, min(50, max_cstore))
        set_max_concurrent_cstore(max_cstore)
        logging.info("[CONFIG] max_concurrent_cstore = %d", max_cstore)

    return args


# ---------------------------------------------------------------------------
# CONFIG-DISCIPLINE: _validate_config - validate all config values
# ---------------------------------------------------------------------------
def _validate_config(cfg):
    """Validate config values are within allowed ranges. Raises ValueError on violation."""
    errors = []

    def check(cond, msg):
        if not cond:
            errors.append(msg)

    # Server
    port = cfg.get_int("server", "port", default=8104)
    check(1 <= port <= 65535, f"server.port {port} out of range [1..65535]")
    # The QA AE listens on its own socket, and binding a port outside 1..65535
    # raises OverflowError - which is NOT an OSError and so escaped the bind
    # error handling as a traceback. Range-check it here, with `server.port`,
    # and leave 0 (the "QA AE disabled" default) alone.
    eport = cfg.get_int("server", "expose_port", default=0)
    check(
        eport == 0 or 1 <= eport <= 65535,
        f"server.expose_port {eport} out of range [0 or 1..65535]",
    )
    check(
        eport != port,
        f"server.expose_port {eport} must differ from server.port",
    )
    # [server] require_known_peers: a boolean knob. get_bool maps anything it
    # does not recognise to False, which would silently DISARM the inbound
    # allowlist - so a value that is neither a known truthy nor a known falsy
    # spelling is a startup error rather than a quiet downgrade.
    _knob = cfg.get("server", "require_known_peers")
    if _knob is not None and _knob.strip().lower() not in (
        "true",
        "1",
        "yes",
        "on",
        "false",
        "0",
        "no",
        "off",
    ):
        check(
            False,
            f"server.require_known_peers {_knob!r} is not a boolean "
            "(true/false, 1/0, yes/no, on/off)",
        )

    # DICOMweb
    # 2908: clarus_url validated fail-fast (scheme, host, legacy-key removal,
    # mTLS pair symmetry). Raises ValueError with a clear message.
    validate_clarus_url(cfg)

    # Dimse
    cmove = cfg.get_int("dimse", "c_move_workers", default=2)
    check(0 <= cmove <= 16, f"dimse.c_move_workers {cmove} out of range [0..16]")
    cfind = cfg.get_int("dimse", "c_find_max_responses", default=200)
    check(
        0 <= cfind <= 10000,
        f"dimse.c_find_max_responses {cfind} out of range [0..10000]",
    )
    # Inbound DIMSE timeouts (bridge as SCP)
    idt = cfg.get_int("dimse", "inbound_dimse_timeout", default=60)
    check(10 <= idt <= 300, f"dimse.inbound_dimse_timeout {idt} out of range [10..300]")
    int_ = cfg.get_int("dimse", "inbound_network_timeout", default=0)
    check(
        int_ == 0 or (10 <= int_ <= 600),
        f"dimse.inbound_network_timeout {int_} out of range [0 or 10..600]",
    )
    iat = cfg.get_int("dimse", "inbound_acse_timeout", default=15)
    check(5 <= iat <= 60, f"dimse.inbound_acse_timeout {iat} out of range [5..60]")
    # Outbound DIMSE timeouts (bridge as SCU, C-MOVE)
    odt = cfg.get_int("dimse", "outbound_dimse_timeout", default=60)
    check(
        10 <= odt <= 600, f"dimse.outbound_dimse_timeout {odt} out of range [10..600]"
    )
    ont = cfg.get_int("dimse", "outbound_network_timeout", default=60)
    check(
        10 <= ont <= 600, f"dimse.outbound_network_timeout {ont} out of range [10..600]"
    )
    oat = cfg.get_int("dimse", "outbound_acse_timeout", default=15)
    check(5 <= oat <= 60, f"dimse.outbound_acse_timeout {oat} out of range [5..60]")
    # Outbound association attempts (main + fallback), range 1..5.
    oaa = cfg.get_int("dimse", "outbound_assoc_attempts", default=3)
    check(1 <= oaa <= 5, f"dimse.outbound_assoc_attempts {oaa} out of range [1..5]")
    # C-MOVE progress poll timeout (2608): bounds the held reactor's poll of
    # job progress. On expiry unfinished jobs are failed and 0xB000 returned.
    mpt = cfg.get_int("dimse", "move_poll_timeout", default=600)
    check(30 <= mpt <= 3600, f"dimse.move_poll_timeout {mpt} out of range [30..3600]")
    mas = cfg.get_int("dimse", "max_associations", default=16)
    check(4 <= mas <= 256, f"dimse.max_associations {mas} out of range [4..256]")

    # Logging
    level = cfg.get("logging", "log_level", default="INFO").upper()
    check(
        level in ("DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"),
        f"logging.log_level '{level}' must be DEBUG|INFO|WARNING|ERROR|CRITICAL",
    )

    # Metrics
    hp = cfg.get_int("metrics", "health_port", default=8105)
    check(1 <= hp <= 65535, f"metrics.health_port {hp} out of range [1..65535]")

    # Advanced
    ms = cfg.get_int("advanced", "max_store_mb", default=0)
    check(ms >= 0, f"advanced.max_store_mb {ms} must be >= 0")
    ht = cfg.get_int("advanced", "http_timeout", default=30)
    check(1 <= ht <= 300, f"advanced.http_timeout {ht} out of range [1..300]")
    sqm = cfg.get_int("advanced", "stow_queue_max_mb", default=500)
    check(
        10 <= sqm <= 2000, f"advanced.stow_queue_max_mb {sqm} out of range [10..2000]"
    )
    sqs = cfg.get_int("advanced", "stow_queue_size", default=20000)
    check(
        100 <= sqs <= 100000,
        f"advanced.stow_queue_size {sqs} out of range [100..100000]",
    )
    hi = cfg.get_float("advanced", "health_check_interval_sec", default=5.0)
    check(
        1.0 <= hi <= 60.0,
        f"advanced.health_check_interval_sec {hi} out of range [1.0..60.0]",
    )

    # DICOMweb health check mode
    hcm = cfg.get("dicomweb", "health_check_mode", default="probe").lower()
    check(
        hcm in ("probe", "always", "never"),
        f"dicomweb.health_check_mode '{hcm}' must be probe|always|never",
    )

    # Outbox STOW batching
    bs = cfg.get_int("outbox", "batch_max_sop", default=100)
    check(1 <= bs <= 500, f"outbox.batch_max_sop {bs} out of range [1..500]")
    bb = cfg.get_int("outbox", "batch_max_bytes", default=96 * 1024 * 1024)
    check(
        1 <= bb <= 2048 * 1024 * 1024,
        f"outbox.batch_max_bytes {bb} out of range [1..2048MB]",
    )
    bi = cfg.get_float("outbox", "batch_idle_sec", default=5.0)
    check(0.1 <= bi <= 60.0, f"outbox.batch_idle_sec {bi} out of range [0.1..60]")

    # [forward] - 0409: best-effort DIMSE->DIMSE second-archive mirror.
    # When enabled, the destination modality/host/port are REQUIRED and the
    # port/queue-size ranges are enforced. When disabled (or the section
    # absent), nothing is required - an upgrade changes no behaviour.
    if cfg.get_bool("forward", "enabled", default=False):
        if not cfg.get("forward", "dest_ae", default=None):
            errors.append("forward.dest_ae is required when forward.enabled=true")
        if not cfg.get("forward", "dest_host", default=None):
            errors.append("forward.dest_host is required when forward.enabled=true")
        fdp = cfg.get_int("forward", "dest_port", default=0)
        check(1 <= fdp <= 65535, f"forward.dest_port {fdp} out of range [1..65535]")
        fqm = cfg.get_int("forward", "forward_max_queue", default=20000)
        check(
            1 <= fqm <= 100000,
            f"forward.forward_max_queue {fqm} out of range [1..100000]",
        )

    if errors:
        raise ValueError("Configuration errors:\n  " + "\n  ".join(errors))

    logging.info("[CONFIG] All values validated - OK")


# _init_components - initialize managers and registries
# ---------------------------------------------------------------------------
class _LockedDb:
    """The `SharedDb.locked()` context: one connection, one lock."""

    def __init__(self, lock, conn):
        self._lock = lock
        self._conn = conn

    def __enter__(self):
        self._lock.acquire()
        return self._conn

    def __exit__(self, *args):
        self._lock.release()


class _MoveJobsDb:
    """Minimal SharedDb-compatible wrapper.

    One file, one connection, one lock. Two consumers share the shape - the
    C-MOVE state machine (`move_jobs.db`) and the Storage Commitment
    tracker's outstanding batches (`commit_jobs.db`) - and a single
    serialized writer is what keeps both free of SQLite busy-handler
    tuning. They get separate FILES, not separate classes: a tracker write
    that cannot proceed must not be able to block a C-MOVE claim.
    """

    def __init__(self, path):
        import sqlite3 as _sqlite3

        self._conn = _sqlite3.connect(path, check_same_thread=False)
        self._conn.execute("PRAGMA journal_mode=WAL")
        self._lock = threading.Lock()

    def locked(self):
        return _LockedDb(self._lock, self._conn)

    def close(self):
        with self._lock:
            try:
                self._conn.close()
            except Exception:
                pass


def _init_components(args):
    """Initialize SopIndexManager, MoveJobManager, printer_registry, driver_registry.

    Returns (sop_index, move_jobs, printer_registry, driver_registry).
    """
    sop_index = SopIndexManager(index_dir=args.sop_index_dir)
    # move_jobs keeps its own SQLite - it's the right tool for state machine + multi-worker claim.
    move_jobs_db_path = os.path.join(
        os.path.dirname(args.sop_index_dir), "move_jobs.db"
    )
    # SCP peer auto-remove threshold is a fixed constant.
    move_jobs = MoveJobManager(
        shared_db=_MoveJobsDb(move_jobs_db_path),
        max_workers=args.c_move_workers,
        scp_remove_failures=_SCP_FAILURES_BEFORE_REMOVE,
    )
    move_jobs.lazyload_peers_interval = args.lazyload_interval if args.lazyload else 0

    # Bridge: recover in-progress jobs from previous crash
    recovered = move_jobs.recover_in_progress_jobs()
    if recovered > 0:
        logging.warning(
            "[C-MOVE] Recovered %d in-progress job(s) from previous session. "
            "They are now available for retry by the C-MOVE worker.",
            recovered,
        )

    # Bridge: peers are loaded on first C-MOVE, not at startup.
    # Weasis/OHIF/modality will NEVER be running before the bridge.
    # Lazy registration via lookup_scp miss - reload_peers_from_file.

    # Bridge: load printer registry
    printer_registry = _load_printer_registry(args.printers_yaml)

    # Bridge: register C-PRINT drivers - only if drivers/ folder is present
    driver_registry = {}
    if _CPRINT_AVAILABLE:
        # pyright: ignore[reportOptionalCall] - guarded by _CPRINT_AVAILABLE
        driver_registry["generic_dicom"] = GenericDicomPrintDriver()
        logging.info("[C-PRINT] Generic DICOM Print driver loaded")
    else:
        logging.info(
            "[C-PRINT] drivers/ folder not found - print support disabled. "
            "Download drivers/ from https://github.com/clarus-pacs/clarus to enable."
        )

    return sop_index, move_jobs, printer_registry, driver_registry


# ---------------------------------------------------------------------------
# BR-P31: SOP index periodic cleanup worker - prevents unbounded :memory: growth
# ---------------------------------------------------------------------------
def _sop_index_cleanup_worker(sop_index, max_age_hours=24):
    """Background thread: remove SOP index entries older than max_age_hours.

    Without periodic cleanup, the SopIndexManager's :memory: SQLite B-tree grows
    unbounded - 55K objects = ~15-25 MB, millions of objects after weeks of 24/7
    operation = hundreds of MB of RSS - Python GC gen2 pauses - GIL stalls.

    Runs once per hour. Stops when _shutdown_requested is set.
    """
    from clean_code.utils import _shutdown_requested

    max_age_seconds = max_age_hours * 3600
    logging.info(
        "[SOP-INDEX] Cleanup worker started (max age: %dh)",
        max_age_hours,
    )

    while not _shutdown_requested.is_set():
        _shutdown_requested.wait(timeout=3600.0)  # Every hour
        if _shutdown_requested.is_set():
            break
        try:
            before = sop_index.count()
            sop_index.cleanup(max_age_seconds)
            after = sop_index.count()
            if before != after:
                logging.info(
                    "[SOP-INDEX] Cleanup: %d entries removed, %d remain",
                    before - after,
                    after,
                )
        except Exception as e:
            logging.error("[SOP-INDEX] Cleanup error: %s", e)

    logging.info("[SOP-INDEX] Cleanup worker stopped")


# ---------------------------------------------------------------------------
# Duplicate instance detection - three layers
# ---------------------------------------------------------------------------


def _check_port_available(port: int, bind_addr: str, name: str) -> None:
    """Layer 1: TCP bind() with the listener's own reuse semantics.

    The check must match how the real listeners bind, or it reports a free
    port as taken: a listener that closes leaves the port in TIME_WAIT for
    about a minute on Linux, and a probe without SO_REUSEADDR fails with
    EADDRINUSE for that whole window - which turns an ordinary restart into a
    manual wait.

    Windows is the exception in the other direction: there SO_REUSEADDR lets a
    second socket bind a port that is ACTIVELY listening, so it would weaken
    exactly the duplicate-instance guard this function exists for.
    SO_EXCLUSIVEADDRUSE is its counterpart - it refuses a port another socket
    holds, including one in TIME_WAIT.
    """
    import socket

    # The family must match the address, not the platform default: `[server]
    # host = ::` is a legitimate IPv6 listener choice, and binding an AF_INET
    # socket to `::` raises, which turned a valid configuration into
    # "[FATAL] ... Refusing to start".
    family = socket.AF_INET6 if ":" in str(bind_addr) else socket.AF_INET
    sock = socket.socket(family, socket.SOCK_STREAM)
    try:
        if sys.platform == "win32":
            exclusive = getattr(socket, "SO_EXCLUSIVEADDRUSE", None)
            if exclusive is not None:
                sock.setsockopt(socket.SOL_SOCKET, exclusive, 1)
        else:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((bind_addr, port))
    except OSError as e:
        logging.error(
            "[FATAL] bind() to %s:%d (%s) failed: %s - "
            "another process may be using this port. Refusing to start.",
            bind_addr,
            port,
            name,
            e,
        )
        sys.exit(1)
    finally:
        sock.close()


def _qa_port_will_bind(args):
    """True when the Expose Rejected Instances listener will actually bind.

    The QA AE is constructed only under `args.expose_port AND args.qa_url`;
    either half alone is dead config and is reported as a warning instead of
    started. The startup port probe asks this so it can never refuse to start
    on a port this configuration never binds.
    """
    return bool(args.expose_port) and bool(args.qa_url)


def _check_dimse_unique(host: str, port: int, my_ae_title: str) -> None:
    """Layer 2: C-ECHO probe against the DICOMweb server via pynetdicom.

    Probes the Clarus Bridge AE over DIMSE; a live association proves
    the configured server address and AE settings are reachable.
    - AE Title is echoed back by the server (Clarus Bridge).
    - AE Title mismatch is reported without aborting the DICOMweb path.
    """
    from pynetdicom import AE as ProbeAE
    from pynetdicom.sop_class import Verification

    # Resolve 0.0.0.0 / :: to loopback - can't connect to bind-any address.
    probe_host = host
    if host in ("0.0.0.0", "::"):
        probe_host = "127.0.0.1"

    probe_ae_title = (f"{my_ae_title}_PROBE")[:16]  # DICOM AE: max 16 chars
    probe_ae = ProbeAE(ae_title=probe_ae_title)
    probe_ae.add_requested_context(Verification)
    probe_ae.network_timeout = 2
    probe_ae.acse_timeout = 2

    # Suppress pynetdicom internal logging during probe - connection
    # refusal is expected (means we're the only process on this port).
    _probe_logger = logging.getLogger("pynetdicom")
    _probe_prev_level = _probe_logger.level
    _probe_logger.setLevel(logging.CRITICAL + 1)

    assoc = None
    try:
        # Call as the bridge's own AE title - with require_called_aet=True a
        # running bridge instance rejects the generic probe title.
        assoc = probe_ae.associate(probe_host, port, ae_title=my_ae_title)
        if assoc.is_established:
            remote_ae = (
                assoc.acceptor.ae_title
                if hasattr(assoc, "acceptor") and assoc.acceptor
                else "unknown"
            )
            if remote_ae == my_ae_title:
                logging.error(
                    "[FATAL] C-ECHO: another Clarus Bridge (AE=%s) already "
                    "listening on %s:%d. Refusing to start.",
                    remote_ae,
                    host,
                    port,
                )
            else:
                logging.error(
                    "[FATAL] C-ECHO: DIMSE port %s:%d already in use "
                    "by AE=%s. Refusing to start.",
                    host,
                    port,
                    remote_ae,
                )
            sys.exit(1)
    except (ConnectionRefusedError, ConnectionResetError, TimeoutError, OSError) as e:
        # These mean "nothing is listening on that port", which is the clean
        # answer this probe exists to produce. Any other exception is a FAILED
        # probe, and reporting it as clean is the optimistic default: the check
        # would pass without ever having looked.
        logging.debug("[STARTUP] C-ECHO probe on %s:%d: %s", host, port, e)
    except Exception as e:
        logging.warning(
            "[STARTUP] C-ECHO probe on %s:%d could not complete (%s: %s) - "
            "duplicate-instance state is UNKNOWN, continuing",
            host,
            port,
            type(e).__name__,
            e,
        )
    finally:
        _probe_logger.setLevel(_probe_prev_level)
        try:
            if assoc is not None and assoc.is_established:
                assoc.release()
        except Exception:
            pass


def _default_pid_path(port: int) -> str:
    """Platform default path for the bridge PID file.

    Linux: `/var/run/clbridge-{port}.pid`. A PID file is a system-level
    thing on Unix; the FHS location is what an operator's init scripts
    expect. It is NOT guaranteed writable (that needs root), which is
    exactly why `_write_pid_file` degrades instead of dying - see below.

    Elsewhere (Windows, macOS): next to the executable/script, which is
    the historical location and always writable by the user who can start
    the process in the first place.
    """
    if sys.platform.startswith("linux"):
        return os.path.join("/var/run", f"clbridge-{port}.pid")
    script_dir = os.path.dirname(
        os.path.abspath(sys.executable if getattr(sys, "frozen", False) else __file__)
    )
    return os.path.join(script_dir, f"clbridge-{port}.pid")


def _fallback_pid_path(port: int) -> str:
    """Fallback PID path when the default is not writable.

    Next to the script/executable. This is the pre-04.09 behaviour and it
    worked everywhere except when the install directory itself was read-only.
    """
    script_dir = os.path.dirname(
        os.path.abspath(sys.executable if getattr(sys, "frozen", False) else __file__)
    )
    return os.path.join(script_dir, f"clbridge-{port}.pid")


def _pid_is_alive(pid: int) -> bool:
    """True when `pid` names a running process.

    `os.kill(pid, 0)` is the POSIX idiom, but on Windows it does NOT probe:
    CPython implements it with TerminateProcess, so signal 0 KILLS the process
    it was asked to check. The bridge's own PID file then took down whatever
    held that pid - which on a recycled pid is an unrelated program.
    """
    if pid <= 0:
        return False
    if os.name == "nt":
        # Windows: ask for the process handle and its exit code instead.
        import ctypes
        from ctypes import wintypes

        PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        STILL_ACTIVE = 259
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            err = ctypes.get_last_error()
            # 5 = ACCESS_DENIED: the process exists but is not ours to inspect.
            return err == 5
        try:
            code = wintypes.DWORD()
            if not kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return True  # cannot tell: assume alive and refuse to steal
            return code.value == STILL_ACTIVE
        finally:
            kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        # The process exists but belongs to another user.
        return True


def _write_pid_file(path: str) -> bool:
    """Layer 3: atomic PID file via O_EXCL. Returns True when the file is OURS.

    Order: platform default (/var/run on Linux, next to the script
    elsewhere); if not writable, fall back next to the script; if
    neither is writable, WARN and run WITHOUT a PID file. FATAL only
    when a live foreign pid occupies the path.

    The FATAL path exits via os._exit(1) because _write_pid_file is
    called from _fatal_pid_error.

    A False return is the only signal that the create failed for a reason the
    caller can work around (a permission or space error, NOT a live foreign
    pid). The old signature returned None on every path, so the caller could
    not tell "written" from "gave up" and reported a path it did not own to
    the shutdown path, which then deleted a file it had never created.
    """
    pid = str(os.getpid())
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
    except FileExistsError:
        # Reading the stale file is the next thing that can fail, and it is
        # NOT the same class as the create above: permission-denied or a file
        # deleted between the two calls raised straight out of process start.
        try:
            with open(path) as f:
                old_pid = f.read().strip()
        except OSError as e:
            logging.warning(
                "[WARN] Existing PID file %s cannot be read: %s. Removing it "
                "and continuing.",
                path,
                e,
            )
            try:
                os.remove(path)
                fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
            except OSError as e2:
                logging.warning(
                    "[WARN] Cannot rewrite PID file %s: %s. Continuing without it.",
                    path,
                    e2,
                )
                return False
        else:
            try:
                old_pid_int = int(old_pid)
            except ValueError:
                old_pid_int = None
            # Our OWN pid is not a competing instance. After a crash / SIGKILL the
            # file survives, and in a container with a stable filesystem across
            # `docker restart` the new process gets the same pid (1 or 7 is common
            # when /var/run is unwritable and the fallback path is used) - the
            # liveness probe then answered "alive" for the current process and the
            # bridge refused to start on every restart. Layers 1 and 2 already
            # detect a live second instance, so this check only has to reject a
            # FOREIGN live pid.
            alive = (
                old_pid_int is not None
                and old_pid_int != os.getpid()
                and _pid_is_alive(old_pid_int)
            )
            if alive:
                logging.error(
                    "[FATAL] PID file %s exists and pid=%s is ALIVE. "
                    "Another instance is running. Remove %s manually if stale.",
                    path,
                    old_pid,
                    path,
                )
                # os._exit: immediate process termination, works on Win+*nix.
                # sys.exit only raises SystemExit - non-daemon threads prevent exit.
                os._exit(1)
            else:
                logging.warning(
                    "[WARN] Stale PID file %s (pid=%s is dead). Overwriting.",
                    path,
                    old_pid,
                )
                try:
                    os.remove(path)
                    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
                except OSError as e:
                    logging.warning(
                        "[WARN] Cannot rewrite stale PID file %s: %s. Continuing without it.",
                        path,
                        e,
                    )
                    return False
    except OSError as e:
        # PermissionError is an OSError. NOT fatal: the service must start.
        logging.warning(
            "[WARN] Cannot create PID file %s: %s. Continuing without it.",
            path,
            e,
        )
        return False
    # The write and the close can fail too, and a buffered write reports its
    # error from `close()` inside the `with` block, not from `os.open`. An
    # exception escaping here aborted startup instead of falling back to the
    # next candidate location. The record this call created is removed on the
    # way out so a later instance does not read a truncated pid as stale-but-
    # live; `True` is returned only once the full record is on disk.
    #
    # The file object is gone BEFORE the unlink: on Windows an open handle
    # makes `os.remove` fail with a sharing violation, which is how the first
    # version of this guard left the very record it meant to delete.
    try:
        with os.fdopen(fd, "w") as f:
            f.write(pid)
            f.flush()
            os.fsync(f.fileno())
    except (OSError, ValueError) as e:
        logging.warning(
            "[WARN] Cannot write PID file %s: %s. Continuing without it.",
            path,
            e,
        )
        try:
            os.remove(path)
        except OSError:
            pass
        return False
    logging.info("[PID] %s written (pid=%s)", path, pid)
    return True


def _acquire_pid_file(port: int) -> str:
    """Resolve, write and register the PID file. Returns the path in use.

    There is deliberately NO configuration for this: no config key, no CLI
    flag, no environment variable. The PID file is an internal artefact and
    the operator never needs to know about it.

    Order (owner directive, incident 04.09):
      1. platform default (`/var/run/...` on Linux, next to the script
         elsewhere);
      2. if that is not writable - fall back next to the script;
      3. if neither is writable - WARN and run WITHOUT a PID file.

    A live foreign pid is fatal, because two instances must not silently
    coexist.
    """
    candidates = []
    default = _default_pid_path(port)
    fallback = _fallback_pid_path(port)
    candidates.append(default)
    if fallback != default:
        candidates.append(fallback)

    for candidate in candidates:
        directory = os.path.dirname(candidate) or "."
        if not os.path.isdir(directory):
            logging.warning(
                "[WARN] PID directory %s does not exist; skipping %s.",
                directory,
                candidate,
            )
            continue
        if not os.access(directory, os.W_OK):
            logging.warning(
                "[WARN] PID directory %s is not writable; skipping %s.",
                directory,
                candidate,
            )
            continue
        # A live foreign pid inside _write_pid_file exits the process; a stale
        # one is overwritten and True is returned. A False means THIS candidate
        # could not be taken, so the next one is tried instead of reporting a
        # path the process does not own.
        if _write_pid_file(candidate):
            return candidate
        logging.warning(
            "[WARN] PID file %s could not be acquired; trying the next location.",
            candidate,
        )

    logging.warning(
        "[WARN] No writable PID file location found (tried: %s). "
        "Continuing without a PID file.",
        ", ".join(candidates),
    )
    return ""


# ---------------------------------------------------------------------------
# Startup ownership lock - one instance per DIMSE port, OS-backed
# ---------------------------------------------------------------------------
# The PID file is a RECORD, not a lock: it is created empty and filled two
# lines later, so a second process that reads it in that window sees an empty
# file, calls it stale, and replaces it. Both then reach
# `_init_components()` - and its `recover_in_progress_jobs()` rewrites the
# shared database - before either listener binds. The port probes do not close
# that window either: they are separate checks, and both processes can pass
# them.
#
# The lock below is the OS's own answer to "who owns this name", held for the
# life of the process and released by the kernel if the process dies. It is
# taken BEFORE recovery and released only at exit, so no second instance can
# reach the database while the first is starting up.
_startup_lock_handle = None


def _acquire_startup_lock(port: int) -> bool:
    """Take the exclusive per-port startup lock. False when another instance holds it.

    POSIX: `flock(LOCK_EX | LOCK_NB)` on a lock file beside the PID file.
    Windows: `msvcrt.locking` on the first byte, which is exclusive and
    non-blocking.

    Non-blocking on purpose: a second instance must FAIL FAST with a clear
    message rather than queue behind the first and start when it stops.

    The handle is kept in a module global so it stays open for the process
    lifetime; the kernel drops it on any exit, including SIGKILL, which is what
    makes a crash self-healing where a plain PID file is not.
    """
    global _startup_lock_handle
    candidates = []
    default = _default_pid_path(port)
    fallback = _fallback_pid_path(port)
    candidates.append(default + ".lock")
    if fallback != default:
        candidates.append(fallback + ".lock")

    for lock_path in candidates:
        directory = os.path.dirname(lock_path) or "."
        if not os.path.isdir(directory) or not os.access(directory, os.W_OK):
            continue
        try:
            handle = open(lock_path, "a+b")
        except OSError as e:
            logging.debug("[STARTUP-LOCK] cannot open %s: %s", lock_path, e)
            continue
        try:
            if os.name == "nt":
                import msvcrt

                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            handle.close()
            logging.error(
                "[FATAL] Another clbridge instance owns %s - refusing to "
                "start a second one on this DIMSE port.",
                lock_path,
            )
            return False
        except Exception as e:  # pragma: no cover - platform oddity
            handle.close()
            logging.debug("[STARTUP-LOCK] %s unusable: %s", lock_path, e)
            continue
        _startup_lock_handle = handle
        logging.info("[STARTUP-LOCK] %s acquired", lock_path)
        return True

    # No writable location: the PID-file policy already WARNs and runs without
    # it, and refusing to start would break deployments that run from a
    # read-only image. The lock is the stronger guard; say clearly that it is
    # not in use.
    logging.warning(
        "[STARTUP-LOCK] no writable lock location - starting WITHOUT the "
        "exclusive startup guard"
    )
    return True


# ---------------------------------------------------------------------------
# Persistent-state lock - one owner per STATE DIRECTORY, whatever the ports
# ---------------------------------------------------------------------------
# The startup lock above is keyed by DIMSE port, which answers "who serves this
# port". It does NOT answer "who owns this database": two instances can take
# different ports - and therefore different locks - while pointing at the same
# `sop_index_dir`, and `_init_components` then calls
# `recover_in_progress_jobs()` on the SAME move_jobs.db. The second instance
# resets the first's in-progress jobs to pending, both claim them, and the same
# instances are delivered twice.
#
# This lock is keyed by the resolved state directory and is held only across
# startup, which is the window where recovery rewrites shared state. It is
# deliberately separate from the port lock: running two bridges with distinct
# ports AND distinct state stays supported.
_state_lock_handle = None


def _acquire_state_lock(state_dir: str) -> bool:
    """Take a non-blocking exclusive lock on `state_dir`. False when held.

    Held for the process lifetime, like the port lock: the OS drops it on any
    exit, so a crash cannot leave the state directory permanently locked.
    """
    global _state_lock_handle
    lock_path = os.path.join(state_dir, ".clbridge-state.lock")
    try:
        handle = open(lock_path, "a+b")
    except OSError as e:
        logging.warning(
            "[STATE-LOCK] cannot open %s: %s - starting WITHOUT the state "
            "lock; two instances sharing this directory could reset each "
            "other's in-progress jobs",
            lock_path,
            e,
        )
        return True
    try:
        if os.name == "nt":
            import msvcrt

            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        handle.close()
        logging.error(
            "[FATAL] Another clbridge instance owns the state directory %s - "
            "refusing to start a second one against the same move_jobs.db.",
            state_dir,
        )
        return False
    _state_lock_handle = handle
    logging.info("[STATE-LOCK] %s acquired", lock_path)
    return True


# ---------------------------------------------------------------------------
# _start_background_services - HTTP server, C-MOVE workers, cleanup
# ---------------------------------------------------------------------------
def _start_background_services(
    args, driver_registry, printer_registry, move_jobs, sop_index, sop_registry
):
    """Start HTTP server, C-MOVE workers, cleanup thread.

    Returns (http_server, http_thread, cmove_thread, cleanup_thread, sop_cleanup_thread,
             outbox, outbox_workers, health_checker, commit_tracker, commit_thread,
             forward_outbox, forward_worker_thread).
    """
    # Outbox Queue - filesystem-backed reliable DICOM persistence + delivery
    max_queue = args.stow_queue_size
    outbox = OutboxQueue(
        outbox_dir=args.outbox_dir,
        max_queue=max_queue,
        max_retries=args.outbox_max_retries,
        cleanup=args.outbox_cleanup,
        retry_interval=args.outbox_retry_interval,
        # R7: the documented RAM budget becomes a real limit. Backpressure
        # takes the worse of the slot ratio and this byte ratio, so a queue
        # that is 2% full by count but 400% over its memory budget still
        # refuses.
        max_queue_bytes=int(args.stow_queue_max_mb) * 1024 * 1024,
    )
    recovered, undelivered = outbox.recover_stuck(force=True)
    outbox_pending.set(outbox.pending_count())
    if recovered > 0:
        outbox_recovery_total.inc(recovered)
    # Update disk bytes metric
    try:
        total = sum(
            os.path.getsize(os.path.join(root, f))
            for root, _, files in os.walk(args.outbox_dir)
            for f in files
        )
        outbox_disk_bytes.set(total)
    except OSError:
        pass

    # Forwarder: SECOND OutboxQueue instance pointed at its own
    # directory (<outbox_dir>/forward). Only constructed when forward is
    # enabled - an upgrade without the config block creates NO new dirs and
    # changes NO metric behaviour. Feeding it forward_pending (not
    # outbox_pending) keeps the two queues' gauges isolated. The drain worker
    # that consumes this queue is the drain worker; reception-only wiring lives here.
    forward_outbox = None
    if getattr(args, "forward_enabled", False):
        forward_dir = os.path.join(args.outbox_dir, "forward")
        forward_outbox = OutboxQueue(
            outbox_dir=forward_dir,
            max_queue=args.forward_max_queue,
            max_retries=10,  # 0409: forward-queue retry budget (like outbox)
            cleanup=args.outbox_cleanup,
            pending_gauge=forward_pending,
            undelivered_total=forward_undelivered_total,
        )
        # Same startup sweep as the primary queue: a fresh in_progress/ item
        # from a crashed drain worker must be visible immediately.
        forward_outbox.recover_stuck(force=True)
        logging.info(
            "[FORWARD] secondary queue enabled -> %s (max_queue=%d, max_retries=10)",
            forward_dir,
            args.forward_max_queue,
        )

    # HealthChecker - background poller + pre-flight gate
    hc_mode = getattr(args, "health_check_mode", "probe")
    hc_interval = getattr(args, "health_check_interval", 5.0)
    health_checker = HealthChecker(
        clarus_url=args.clarus_url,
        mode=hc_mode,
        interval=hc_interval,
        http_timeout=args.http_timeout,
        tls=args.tls_pair,
    )
    health_checker.start()

    # Bridge: start HTTP server in daemon thread
    bridge_up.set(1)  # mark bridge as running

    # P2.10: ThreadingHTTPServer - each request handled in its own thread.
    # Single-threaded HTTPServer serialized /health behind heavy /metrics
    # (Prometheus rendering), causing >5s response times under load.
    HandlerCls = make_bridge_handler(
        driver_registry,
        printer_registry,
        args.ae_title,
        outbox=outbox,
        health_checker=health_checker,
        move_jobs=move_jobs,
    )
    # HTTPServer defaults to AF_INET, so an IPv6 http_bind (e.g. "::1" or
    # "::") dies at bind time with a name-resolution error and takes the whole
    # bridge down - a site that only has IPv6 management connectivity gets no
    # health/metrics endpoint at all. Pick the family from the literal address;
    # DualStack keeps "::" reachable over IPv4 too.
    bind_host = args.http_print_bind
    family = socket.AF_INET
    if ":" in bind_host:
        family = socket.AF_INET6
    elif bind_host:
        try:
            family = socket.getaddrinfo(
                bind_host, args.http_port, 0, socket.SOCK_STREAM
            )[0][0]
        except OSError:
            family = socket.AF_INET

    class _BridgeHTTPServer(ThreadingHTTPServer):
        address_family = family
        daemon_threads = True

    http_server = _BridgeHTTPServer(
        (bind_host, args.http_port),
        HandlerCls,
    )
    http_thread = threading.Thread(
        target=http_server.serve_forever,
        name="http-bridge-server",
        daemon=False,
    )
    http_thread.start()
    logging.info(
        "[HTTP] Bridge server listening on %s:%d (/print, /metrics, /health)",
        args.http_print_bind,
        args.http_port,
    )

    # Start single outbox background worker (KISS: one worker, N SOPs per STOW-RS)
    outbox_workers = _start_outbox_workers(
        outbox,
        args.clarus_url,
        args.http_timeout,
        sop_index,
        move_jobs,
        batch_max_sop=args.outbox_batch_max_sop,
        batch_max_bytes=args.outbox_batch_max_bytes,
        batch_idle_sec=args.outbox_batch_idle_sec,
        health_checker=health_checker,
        tls=args.tls_pair,
        bridge_ae_title=args.ae_title,
    )
    logging.info(
        "[OUTBOX-WORKER] Started 1 worker, outbox: %s "
        "(batch: sop<=%d bytes<=%d idle<=%.0fs)",
        args.outbox_dir,
        args.outbox_batch_max_sop,
        args.outbox_batch_max_bytes,
        args.outbox_batch_idle_sec,
    )

    # Bridge: start C-MOVE background worker pool
    cmove_thread = threading.Thread(
        target=_cmove_worker,
        args=(
            move_jobs,
            args.clarus_url,
            args.http_timeout,
            args.ae_title,
        ),
        kwargs={
            "num_workers": args.c_move_workers,
            "sop_registry": sop_registry,
            "storage_commit_after_move": not args.no_storage_commit,
            "sop_index": sop_index,
            "peers_file": args.peers_file,
            "outbound_network_timeout": args.outbound_network_timeout,
            "outbound_dimse_timeout": args.outbound_dimse_timeout,
            "outbound_acse_timeout": args.outbound_acse_timeout,
            "outbound_assoc_attempts": args.outbound_assoc_attempts,
            "tls": args.tls_pair,
            "qa_url": args.qa_url,
        },
        name="cmove-worker-pool",
        daemon=False,
    )
    cmove_thread.start()
    logging.info(
        "[C-MOVE] Background worker pool started (%d workers)", args.c_move_workers
    )

    # Bridge: start C-MOVE cleanup worker
    #
    # R10: it also expires abandoned Storage Commitment batches, so the
    # retention sweep rides this existing hourly cycle rather than adding a
    # thread. The tracker is built later in this function, so the worker
    # receives a holder it reads each cycle instead of the object itself.
    cleanup_thread_tracker = [None]
    cleanup_thread = threading.Thread(
        target=_cmove_cleanup_worker,
        args=(move_jobs, 24),
        kwargs={"commit_tracker_holder": cleanup_thread_tracker},
        name="cmove-cleanup",
        daemon=False,
    )
    cleanup_thread.start()

    # BR-P31: start SOP index cleanup worker - prevents unbounded :memory: growth
    sop_cleanup_thread = threading.Thread(
        target=_sop_index_cleanup_worker,
        args=(sop_index, 24),
        name="sop-index-cleanup",
        daemon=False,
    )
    sop_cleanup_thread.start()

    # Async Storage Commitment report loop (N-EVENT-REPORT). Fire-and-
    # forget: N-ACTION registers a batch; this worker resolves it and sends
    # ONE report back.
    #
    # Two modes (2409), selected once here by storage_commitment_presence:
    #   false (default) - the readiness gate is the local probe: all SOPs
    #     confirmed via WADO-RS, or the 300s deadline, then the local
    #     heuristic's verdict (unconfirmed -> 0x0110).
    #   true - the readiness gate is the bridge's OWN outbox delivery state
    #     (a C-STORE returns before its STOW completes, so an immediate
    #     origin-side ask would report false "not stored" verdicts), then
    #     ONE POST to the origin's Commit resource and its verdict verbatim.
    def _verify_cb(sop_class, sop_uid):
        return (
            _sop_confirm(
                sop_uid,
                sop_index,
                args.clarus_url,
                args.http_timeout,
                tls=args.tls_pair,
            )
            == 0
        )

    stc_presence = bool(getattr(args, "storage_commitment_presence", False))

    class _CommitStillPending(Exception):
        """The origin accepted the commitment request and has not decided yet.

        Raised from `_resolve_stc` so the tracker treats this tick as "nothing
        delivered": the batch stays in its working set and is asked again,
        rather than reporting a verdict the origin never produced (PS3.18
        13.4.3).
        """

    def _resolve_stc(job):
        """Ask the origin ONCE and report its verdict verbatim (true-mode).

        Only wired in true-mode; false-mode leaves `resolve` unset so the
        tracker runs its own heuristic, byte-for-byte as before.

        Raises `_CommitStillPending` when the origin answers 202: PS3.18 13.4.3
        says that means "accepted, not yet decided", so there is no verdict to
        report and the batch must stay in the tracker. `_resolve` treats a
        raised exception as "not delivered", which is exactly the desired
        outcome here - the next tick asks again - whereas reporting would have
        invented an answer the origin never gave.
        """
        committed, failed, sentinel = _stc_commit_request(
            args.clarus_url,
            job.tx_uid,
            job.sops,
            http_timeout=args.http_timeout,
            tls=args.tls_pair,
        )
        if sentinel == STC_PENDING:
            raise _CommitStillPending(job.tx_uid)
        if sentinel == STC_NO_RESOURCE:
            # The WARN already named the misconfiguration; there is
            # deliberately no fallback to the local path.
            logging.warning(
                "[N-EVENT] tx=%s: origin has no Commit resource - reporting "
                "every SOP failed (0x0110)",
                job.tx_uid,
            )
        event_type = 1 if not failed else 2
        send_n_event_report(
            job.host,
            job.port,
            job.calling_ae,
            job.tx_uid,
            event_type,
            committed,
            failed,
            args.ae_title,
        )

    # Storage Commitment batches are a promise to the modality (PS3.4
    # J.3.3.1: the N-EVENT-REPORT IS the result), so an outstanding batch has
    # to survive a restart. It gets its OWN database file rather than a table
    # alongside move_jobs: a tracker write must not contend with a C-MOVE
    # claim, and the two have nothing to join on.
    commit_db_path = os.path.join(os.path.dirname(args.sop_index_dir), "commit_jobs.db")

    if stc_presence:
        # Origin-owned commitment: the readiness signal is the bridge's OWN
        # delivery state, not a probe (a C-STORE returns before its STOW
        # completes, so an immediate origin-side ask would report false "not
        # stored" verdicts). `delivered` is the outbox's read-side query.
        commit_tracker = CommitTracker(
            verify=lambda sop_class, sop_uid: outbox.delivered(sop_uid),
            report=functools.partial(
                send_n_event_report, bridge_ae_title=args.ae_title
            ),
            resolve=_resolve_stc,
            deadline_sec=300.0,
            db=_MoveJobsDb(commit_db_path),
        )
    else:
        # Unchanged local heuristic: the tracker's own _resolve owns it.
        commit_tracker = CommitTracker(
            verify=_verify_cb,
            report=functools.partial(
                send_n_event_report, bridge_ae_title=args.ae_title
            ),
            deadline_sec=300.0,
            db=_MoveJobsDb(commit_db_path),
        )
    commit_thread = threading.Thread(
        target=commit_tracker.run,
        name="commit-tracker",
        daemon=False,
    )
    commit_thread.start()
    # R10: hand the tracker to the cleanup worker started earlier, which
    # expires abandoned batches once an hour.
    try:
        cleanup_thread_tracker[0] = commit_tracker
    except NameError:
        pass
    # Expose the tracker to the /metrics scrape (pending-batch gauges). The
    # HTTP server is already serving, so the ref is attached to its handler
    # class once the tracker exists.
    try:
        HandlerCls._commit_tracker_ref = commit_tracker
    except Exception:
        pass
    logging.info(
        "Storage Commitment: %s",
        "origin STC" if stc_presence else "local heuristic",
    )

    # Forwarder: separate DIMSE drain thread for the second,
    # NON-authoritative archive. Started ONLY when the forward queue exists
    # (enabled). It shares NO state with the primary STOW drain thread and
    # runs on its own queue, so a dead second server can only pause its own
    # batch - never the primary reception/delivery (isolation).
    forward_worker_thread = None
    if forward_outbox is not None:
        forward_worker_thread = threading.Thread(
            target=_forward_worker,
            args=(
                forward_outbox,
                args.forward_dest_ae,
                args.ae_title,
                args.forward_dest_host,
                args.forward_dest_port,
            ),
            kwargs={
                "network_timeout": args.outbound_network_timeout,
                "dimse_timeout": args.outbound_dimse_timeout,
                "acse_timeout": args.outbound_acse_timeout,
            },
            name="forward-worker",
            daemon=False,
        )
        forward_worker_thread.start()
        logging.info(
            "[FORWARD] drain worker started: %s@%s:%d (best-effort DIMSE mirror)",
            args.forward_dest_ae,
            args.forward_dest_host,
            args.forward_dest_port,
        )

    return (
        http_server,
        http_thread,
        cmove_thread,
        cleanup_thread,
        sop_cleanup_thread,
        outbox,
        outbox_workers,
        health_checker,
        commit_tracker,
        commit_thread,
        forward_outbox,
        forward_worker_thread,
    )


# ---------------------------------------------------------------------------
# Outbox Queue: background STOW workers (replaces sync STOW-RS in handler)
# ---------------------------------------------------------------------------


def _outbox_worker(
    outbox,
    clarus_url,
    http_timeout,
    sop_index,
    move_jobs,
    batch_max_sop=100,
    batch_max_bytes=96 * 1024 * 1024,
    batch_idle_sec=5.0,
    health_checker=None,
    tls=None,
    bridge_ae_title="CLBRIDGE",
):
    """Background worker: drains outbox, batches same-study SOPs into one STOW-RS.

    Fieldtest: 1 SLICE = 1 POST -> N SLICES = 1 POST (1063 -> ~20).
    Flush triggers, whoever fires first:
      - count  >= batch_max_sop
      - bytes  >= batch_max_bytes (buffer cap; on-disk blob size as proxy)
      - idle   >= batch_idle_sec  (study tail, non-empty buffer)
      - study boundary: SWITCH to another study flushes the tail IMMEDIATELY.
    Studies never mix in one batch. Single worker drains sequentially; each
    flush is independent (no cross-study waiting). P8 raw pass-through kept
    per part (byte-identical content for CAS dedup).

    Stage 5 (store_forward): while the server is down (health_checker reports
    unhealthy), the worker PAUSES instead of burning STOW retries
    (MAX_RETRIES=10 -> undelivered -> manual intervention). No HTTP on this
    hot path - it only reads the health checker's cached event.

    nginx-way: one worker drains STOW. Outbox decouples C-STORE from
    delivery: C-STORE ACKs once the blob is on disk, worker forwards later.
    """
    import os

    import httpx

    from clean_code.http_helpers import stow_batch_instances
    from clean_code.outbox import STUCK_ITEM_CHECK_INTERVAL, STUCK_ITEM_TIMEOUT

    # P30: persistent HTTP client -- Keep-Alive. One handshake for the whole
    # queue drain instead of one per instance (x2 throughput).
    # 2908: cert=tls enables mTLS when configured; verify is ALWAYS on
    # (httpx default) - there is no knob to disable it.
    _http = httpx.Client(
        timeout=httpx.Timeout(http_timeout + 10),
        limits=httpx.Limits(max_keepalive_connections=1, max_connections=1),
        cert=tls,
    )

    _last_stuck_check = time.time()  # periodic reaper timer
    # P8: watchdog -- last successful delivery for liveness monitoring
    _last_progress = time.time()
    _progress_lock = threading.Lock()
    # Log "paused"/"resumed" once per transition, not every 5s poll.
    _was_paused = False
    # 2908: 507 backpressure state (Retry-After pause, files stay pending).
    _pause_until = 0.0
    _was_507_paused = False

    # Delivery summary ("432/432 delivered", not 432 "201 Created").
    _delivered_total = 0
    _delivered_failed = 0
    _last_summary_log = time.time()  # throttle progress logs to every 30s
    _queue_was_empty = True  # detect queue-empty -> summary transition
    # Per-study tracking: {study_uid -> {delivered, failed, patient, modalities}}
    _study_stats: dict[str, dict] = {}
    _current_study: str | None = None

    # Batching state: current same-study buffer + its byte total.
    _batch: list = []  # (sop_uid, ds, blob_path, raw_bytes, dataset_modified)
    _batch_study: str | None = None
    _batch_bytes = 0
    # R3: monotonic instant the FIRST item of the open batch was buffered.
    # The idle flush only fires on a dequeue gap, so a source trickling one
    # instance every `batch_idle_sec - 1` s keeps the batch open indefinitely;
    # past STUCK_ITEM_TIMEOUT the reaper returns the oldest claimed item to
    # pending, and the next dequeue sends it a SECOND time (delivered twice,
    # mark_delivered twice, backpressure and metrics wrong).
    _batch_started_at = 0.0

    # R3: hard cap on how long ONE batch may stay open. It must stay well
    # below the stuck-item timeout (300 s), because past that instant the
    # reaper hands the oldest CLAIMED item back to pending while this batch
    # still owns it - and the next dequeue sends it a second time. A quarter
    # of the reaper window leaves three intervals of slack for one flush to
    # finish before the item could be reclaimed, and 60 s bounds it anyway.
    _batch_max_age_sec = min(60.0, STUCK_ITEM_TIMEOUT / 4)

    def _log_study_start(sop_uid, ds, study_uid):
        """First SOP of a study: log and seed per-study stats."""
        if study_uid not in _study_stats:
            try:
                _patient_id = mask_patient_id(str(getattr(ds, "PatientID", "?")))
            except Exception:
                _patient_id = "?"
            try:
                _modality = str(getattr(ds, "Modality", "??"))
            except Exception:
                _modality = "??"
            _study_stats[study_uid] = {
                "delivered": 0,
                "failed": 0,
                "patient": _patient_id,
                "modalities": {_modality} if _modality and _modality != "??" else set(),
            }
        else:
            # Track all modalities seen (studies often mix DX + SR etc.)
            try:
                _modality = str(getattr(ds, "Modality", "??"))
                if _modality and _modality != "??":
                    _study_stats[study_uid].setdefault("modalities", set()).add(
                        _modality
                    )
            except Exception:
                pass

    def _deliver_batch():
        """Send the accumulated same-study batch, mark per-SOP outcomes."""
        nonlocal _batch, _batch_study, _batch_bytes
        nonlocal _delivered_total, _delivered_failed, _last_summary_log
        nonlocal _queue_was_empty, _current_study
        nonlocal _pause_until
        nonlocal _last_progress
        nonlocal _batch_started_at
        if not _batch:
            return
        batch_study = _batch_study
        mods = (
            ", ".join(
                sorted(_study_stats.get(batch_study, {}).get("modalities", set()))
            )
            or "??"
        )
        logging.info(
            "[OUTBOX] Flushing batch: study=%s %d SOP(s) %d bytes %s",
            (batch_study or "")[:50],
            len(_batch),
            _batch_bytes,
            mods,
        )
        payloads = [
            (uid, ds, (None if modified else raw))
            for uid, ds, _bp, raw, modified in _batch  # P8: raw stays as-is unless modified
        ]
        try:
            results, backoff = stow_batch_instances(
                payloads,
                clarus_url,
                http_timeout=http_timeout,
                client=_http,
                tls=tls,
            )
        except Exception as e:
            logging.error("[OUTBOX-WORKER] stow_batch_instances raised: %s", e)
            logging.debug("[OUTBOX-WORKER] traceback:", exc_info=True)
            results, backoff = None, None

        if results is None:
            # Total transport failure not mapped per-SOP: fail the whole batch.
            for uid, ds, blob_path, raw_bytes, modified in _batch:
                outbox.mark_failed(uid, "Batch transport error")
            _batch = []
            _batch_study = None
            _batch_bytes = 0
            _batch_started_at = 0.0
            with _progress_lock:
                _last_progress = time.time()
            return

        # 2908: 507 Insufficient Storage -> backpressure, NOT a failure.
        # Files go back to pending without a retry bump; the worker pauses
        # for Retry-After seconds (clamped 5..300, default 30).
        if backoff is not None:
            batch_len = len(_batch)
            for uid, ds, blob_path, raw_bytes, modified in _batch:
                outbox.requeue(uid, f"Server 507 - retry after {backoff}s")
            _batch = []
            _batch_study = None
            _batch_bytes = 0
            _batch_started_at = 0.0
            with _progress_lock:
                _last_progress = time.time()
            outbox_pending_files.set(outbox.pending_count())
            logging.warning(
                "[OUTBOX-WORKER] Server 507 - %d SOP(s) returned to pending, "
                "pausing %.0fs (Retry-After)",
                batch_len,
                backoff,
            )
            _pause_until = time.time() + backoff
            return

        results_by_uid = {uid: (st, hs, msg) for uid, st, hs, msg in results}
        batch_ok = 0

        for uid, ds, blob_path, raw_bytes, modified in _batch:
            status, http_status, msg = results_by_uid.get(
                uid, (0xC000, None, "No outcome")
            )
            # P1-4: watchdog heartbeat after each STOW round.
            with _progress_lock:
                _last_progress = time.time()

            study_uid = str(getattr(ds, "StudyInstanceUID", "")) or ""
            if status == 0x0000:
                # sidecar no longer needed (audit trail embedded in
                # payload). Delete BEFORE mark_delivered so retry keeps it.
                if modified:
                    outbox.delete_mods_sidecar(blob_path)
                outbox.mark_delivered(uid)
                batch_ok += 1
                _delivered_total += 1
                if study_uid and study_uid in _study_stats:
                    _study_stats[study_uid]["delivered"] += 1
                if sop_index is not None:
                    try:
                        series_uid = str(getattr(ds, "SeriesInstanceUID", ""))
                        if uid and study_uid and series_uid:
                            sop_index.insert_sop(uid, study_uid, series_uid)
                    except Exception:
                        pass
            else:
                # PS3.18 10.5.2: a 2xx that the bridge could not read states
                # nothing about the instance - the origin may hold it. That is
                # not a refusal and must not consume a retry, or a delivery
                # nothing proved wrong reaches undelivered/. Requeue and let
                # the next pass re-send it.
                if msg and STOW_UNVERIFIED in msg:
                    outbox.requeue(uid, msg)
                    logging.warning(
                        "[OUTBOX-WORKER] SOP %s: STOW verdict unreadable - "
                        "returned to pending without a retry bump",
                        uid,
                    )
                    continue
                outbox.mark_failed(uid, msg or "Unknown error")
                _delivered_total += 1
                _delivered_failed += 1
                if study_uid and study_uid in _study_stats:
                    _study_stats[study_uid]["delivered"] += 1
                    _study_stats[study_uid]["failed"] += 1
                retries = outbox._get_retry_count(uid)
                # mark_failed already parked the item when it hit MAX_RETRIES;
                # a second unconditional move double-decrements the pending
                # counter and double-bumps undelivered_total.
                if retries >= outbox.MAX_RETRIES and not outbox._is_undelivered(uid):
                    outbox.move_to_undelivered(uid)

        logging.info(
            "[OUTBOX] Batch delivered %d/%d OK",
            batch_ok,
            len(_batch),
        )
        _batch = []
        _batch_study = None
        _batch_bytes = 0
        _batch_started_at = 0.0

        # 2908: observability - last successful STOW flush (unix time).
        if batch_ok > 0:
            outbox_last_success_timestamp.set(time.time())
        outbox_pending_files.set(outbox.pending_count())

        # P30: delivery summary -- progress every 100 SOPs or 30s.
        _now = time.time()
        pending = outbox.pending_count()
        if _delivered_total > 0 and (
            _delivered_total % 100 == 0 or _now - _last_summary_log >= 30.0
        ):
            _last_summary_log = _now
            _study_label = f"study={_current_study[:40]}" if _current_study else ""
            logging.info(
                "[OUTBOX] %d delivered, %d failed - %s",
                _delivered_total - _delivered_failed,
                _delivered_failed,
                _study_label,
            )

        # Queue drained: log per-study summaries and reset counters.
        if pending == 0 and not _queue_was_empty:
            _queue_was_empty = True
            _last_summary_log = _now
            for study_uid, s in list(_study_stats.items()):
                mods = ", ".join(sorted(s.get("modalities", set()))) or "??"
                logging.info(
                    "[OUTBOX] Study delivered: study=%s patient=%s modality=%s %d/%d OK",
                    study_uid[:50],
                    s.get("patient", "?"),
                    mods,
                    s.get("delivered", 0) - s.get("failed", 0),
                    s.get("delivered", 0),
                )
            _study_stats.clear()
            _current_study = None
            _delivered_total = 0
            _delivered_failed = 0
        elif pending > 0:
            _queue_was_empty = False

    def _dequeue_safe():
        try:
            return outbox.dequeue()
        except Exception as e:
            logging.error("[OUTBOX-WORKER] dequeue() failed: %s", e)
            logging.debug("[OUTBOX-WORKER] dequeue traceback:", exc_info=True)
            _shutdown_requested.wait(timeout=1.0)
            return (None, None, None, None)

    while not _shutdown_requested.is_set():
        # STORE-FORWARD: if the server is down, pause instead of
        # burning STOW retries (MAX_RETRIES=10 -> undelivered -> manual).
        # Reads the health checker's cached event - no HTTP on the hot path.
        if health_checker is not None and not health_checker.is_healthy():
            if _batch:
                # The paused batch's items are already CLAIMED (dequeue moved
                # them to in_progress/), and only `_deliver_batch` gives them
                # back. Pausing with a non-empty `_batch` therefore left a
                # partially built batch owned by nobody: the stuck-item sweep
                # later returned those files to pending/ and re-sent the very
                # instances this batch still held - a double delivery.
                #
                # Hand the tail back to pending UNBURNED. The peer is known
                # down, not rejecting: sending anyway costs a retry per item
                # for a guaranteed failure (ten of them park the study in
                # undelivered/), and marking them delivered would lie. A
                # store-and-forward queue exists to survive exactly this state.
                logging.warning(
                    "[OUTBOX-WORKER] Server down with %d buffered item(s) - "
                    "returning them to pending and pausing",
                    len(_batch),
                )
                # `_batch` holds 5-tuples. Passing the TUPLE to `requeue` sent
                # it into `_safe_uid`, whose string methods raised
                # AttributeError for every item - the batch was then cleared and
                # the claimed files sat in in_progress/ until the 300 s reaper
                # ran, which in Storage Commitment mode can push SOPs past the
                # CommitTracker deadline and report them not committed.
                for _uid, _ds, _bp, _raw, _mod in list(_batch):
                    try:
                        outbox.requeue(_uid, "server down")
                    except Exception as e:
                        logging.error(
                            "[OUTBOX-WORKER] Could not return %s to pending: %s",
                            _uid,
                            e,
                        )
                # Reset EVERY field of the batch state, not just the list.
                # A surviving `_batch_study` made the next enqueue look like a
                # continuation of the abandoned study, so the first instance of
                # the NEXT study was appended to it (and flushed under the old
                # study's stats); a surviving `_batch_bytes` skewed the size
                # guard and the flush log by the abandoned tail's bytes.
                _batch = []
                _batch_study = None
                _batch_bytes = 0
                _batch_started_at = 0.0
            if not _was_paused:
                _was_paused = True
                logging.warning(
                    "[OUTBOX-WORKER] Server down - worker paused "
                    "(no STOW, no HTTP); will resume on recovery"
                )
            _shutdown_requested.wait(5.0)
            with _progress_lock:
                _last_progress = time.time()
            continue
        elif _was_paused:
            _was_paused = False
            logging.info("[OUTBOX-WORKER] Server up - delivery resumed")

        # 2908: 507 backpressure - pause for Retry-After seconds (clamped
        # 5..300 by retry_after_seconds, default 30). Files stay pending.
        # WARN once per paused/resumed transition.
        if _pause_until > time.time():
            if not _was_507_paused:
                _was_507_paused = True
                logging.warning(
                    "[OUTBOX-WORKER] Server 507 - paused %.0fs (Retry-After); "
                    "files stay pending",
                    _pause_until - time.time(),
                )
            outbox_pending_files.set(outbox.pending_count())
            with _progress_lock:
                _last_progress = time.time()
            _shutdown_requested.wait(5.0)
            continue
        elif _was_507_paused:
            _was_507_paused = False
            logging.warning("[OUTBOX-WORKER] 507 pause over - delivery resumed")

        # 2908: live pending-count gauge (outbox worker view).
        outbox_pending_files.set(outbox.pending_count())

        # periodic stuck-item reaper -- every 60s, reset in_progress
        # items stuck too long (crashed worker, hung HTTP) or max-retry blobs
        # still on disk so they can be retried.
        _now = time.time()
        if _now - _last_stuck_check >= STUCK_ITEM_CHECK_INTERVAL:
            _last_stuck_check = _now
            outbox.recover_stuck()

        result = _dequeue_safe()

        if result[0] is None:
            # Nothing ready now. If a study tail is buffered, wait up to
            # batch_idle_sec for a same-study item; if none arrives, flush.
            if _batch:
                _shutdown_requested.wait(timeout=batch_idle_sec)
                with _progress_lock:
                    _last_progress = time.time()
                result = _dequeue_safe()
                # The health verdict may have flipped DURING the idle wait, and
                # the check at the top of the loop cannot see it: the wait put
                # us past that check. This applies to BOTH outcomes below - a
                # dequeue that returned an SOP from another study goes on to
                # flush the buffered batch at the study boundary, which charged
                # a retry per item for a guaranteed failure the same way an idle
                # flush did. So the verdict is read once, here, before either
                # path can send a STOW.
                if health_checker is not None and not health_checker.is_healthy():
                    logging.warning(
                        "[OUTBOX-WORKER] Server went down during the idle "
                        "wait with %d buffered item(s) - returning them to "
                        "pending instead of flushing",
                        len(_batch),
                    )
                    for _uid, _ds, _bp, _raw, _mod in list(_batch):
                        try:
                            outbox.requeue(_uid, "server down")
                        except Exception as e:
                            logging.error(
                                "[OUTBOX-WORKER] Could not return %s to " "pending: %s",
                                _uid,
                                e,
                            )
                    _batch = []
                    _batch_study = None
                    _batch_bytes = 0
                    _batch_started_at = 0.0
                    # The item dequeue just claimed was taken AFTER the server
                    # went down, so it has not failed either - give it back
                    # unburned rather than carrying it into a doomed send.
                    if result[0] is not None:
                        try:
                            outbox.requeue(result[0], "server down")
                        except Exception as e:
                            logging.error(
                                "[OUTBOX-WORKER] Could not return %s to pending: %s",
                                result[0],
                                e,
                            )
                        result = (None, None, None, None)
                    outbox_pending_files.set(outbox.pending_count())
                    continue
                if result[0] is None:
                    _deliver_batch()
                    continue
            else:
                # P8 + retry: sleep until next_retry_at (bounded by 5s).
                wait = outbox.next_retry_wait_sec()
                _shutdown_requested.wait(timeout=wait)
                # P30/P1-4: watchdog. Measure the age of the PREVIOUS
                # heartbeat, then refresh it. Writing the heartbeat before
                # measuring makes dead_sec ~0 by construction and leaves the
                # branch below unreachable.
                with _progress_lock:
                    dead_sec = time.time() - _last_progress
                    _last_progress = time.time()
                if dead_sec > _OUTBOX_STALL_SEC and outbox.pending_count() > 0:
                    logging.warning(
                        "[OUTBOX-WATCHDOG] Worker stalled %.0fs with %d pending - "
                        "running recovery",
                        dead_sec,
                        outbox.pending_count(),
                    )
                    reset_p, reset_r = outbox.recover_stuck()
                    if reset_p > 0 or reset_r > 0:
                        logging.warning(
                            "[OUTBOX-WATCHDOG] Recovery done: %d stuck in_progress, "
                            "%d moved to undelivered",
                            reset_p,
                            reset_r,
                        )
                    with _progress_lock:
                        _last_progress = time.time()
                        _last_stuck_check = time.time()
                continue

        sop_uid, ds, blob_path, raw_bytes = result
        # ds is already a pydicom Dataset from dequeue() -- no dcmread needed.

        # The queue is no longer idle the moment an item is CLAIMED, not when a
        # later flush happens to observe pending work. A steady trickle of one
        # SOP per study always emptied the queue before each flush, so
        # `pending == 0` held on every drain with `_queue_was_empty` already
        # True: the summaries never ran and `_study_stats` grew by one entry per
        # study for the life of the process.
        _queue_was_empty = False

        # Study context for batching + INFO-level delivery logging.
        try:
            _study_uid = str(getattr(ds, "StudyInstanceUID", ""))
        except Exception:
            _study_uid = ""

        # Study boundary HARD: never mix studies in one batch. Switch flushes.
        if _batch and _study_uid != _batch_study:
            _deliver_batch()
            # The flush can set `_pause_until` (a 507 with Retry-After). The
            # item just dequeued belongs to the NEXT study and is not part of
            # that failed batch, but appending it here and then meeting the
            # byte limit sent another STOW immediately - straight through the
            # backoff the server just asked for. It goes back to pending
            # UNBURNED: nothing about this item failed.
            if _pause_until > time.time():
                logging.warning(
                    "[OUTBOX-WORKER] 507 pause began during the study switch - "
                    "returning %s to pending unburned",
                    sop_uid,
                )
                try:
                    outbox.requeue(sop_uid, "retry-after pause")
                except Exception as e:
                    logging.error(
                        "[OUTBOX-WORKER] Could not return %s to pending: %s",
                        sop_uid,
                        e,
                    )
                outbox_pending_files.set(outbox.pending_count())
                continue

        if _study_uid and _study_uid != _current_study:
            _current_study = _study_uid
            _log_study_start(sop_uid, ds, _study_uid)
            mods_display = (
                ", ".join(sorted(_study_stats[_study_uid].get("modalities", set())))
                or "??"
            )
            logging.info(
                "[OUTBOX] Delivering: study=%s patient=%s modality=%s - %d SOP(s) pending",
                _study_uid[:50],
                _study_stats[_study_uid]["patient"],
                mods_display,
                outbox.pending_count() + 1,
            )

        # apply deferred audit trail (off hot-path). C-STORE handler
        # generated PatientID/Name but skipped (0400,0561); now we apply
        # record_modification() from the .mods sidecar written by enqueue().
        mods_json = outbox.read_mods_sidecar(blob_path)
        dataset_modified = False
        if mods_json:
            from clean_code.validation import record_modification

            try:
                for entry in mods_json:
                    tag = tuple(entry["tag"])
                    record_modification(
                        ds,
                        tag,
                        entry["old"],
                        modifying_operator="DIMSE",
                        modifying_system=bridge_ae_title,
                    )
                dataset_modified = True
                logging.debug(
                    "[OUTBOX-WORKER] Applied %d audit trail entries for SOP %s",
                    len(mods_json),
                    sop_uid,
                )
            except Exception as e:
                logging.warning(
                    "[OUTBOX-WORKER] Failed to apply audit trail for SOP %s: %s",
                    sop_uid,
                    e,
                )
                # Continue delivery -- blob is valid even without audit trail

        # P8: raw pass-through for CAS dedup. Modified instances (raw=None)
        # are re-serialized by stow_batch_instances via dcmwrite.
        if not _batch:
            # R3: the batch's age is fixed by its FIRST item, not refreshed by
            # later ones - the stuck-item reaper counts from that instant.
            _batch_started_at = time.monotonic()
        _batch.append(
            (
                sop_uid,
                ds,
                blob_path,
                (None if dataset_modified else raw_bytes),
                dataset_modified,
            )
        )
        try:
            _batch_bytes += os.path.getsize(blob_path)  # on-disk size = payload proxy
        except OSError:
            _batch_bytes += len(raw_bytes) if raw_bytes else 0
        _batch_study = _study_uid

        # Flush when count, bytes or AGE trigger fires. The age limit is the
        # one that protects the oldest item from the stuck-item reaper: see
        # _batch_started_at for the double-delivery it prevents.
        if (
            len(_batch) >= batch_max_sop
            or _batch_bytes >= batch_max_bytes
            or time.monotonic() - _batch_started_at >= _batch_max_age_sec
        ):
            _deliver_batch()

    if _batch:
        _deliver_batch()  # shutdown: drain any remaining tail first
    _http.close()  # P30: clean up persistent HTTP client
    logging.info("[OUTBOX-WORKER] Worker stopped")


def _start_outbox_workers(
    outbox,
    clarus_url,
    http_timeout,
    sop_index,
    move_jobs,
    batch_max_sop=100,
    batch_max_bytes=96 * 1024 * 1024,
    batch_idle_sec=5.0,
    health_checker=None,
    tls=None,
    bridge_ae_title="CLBRIDGE",
):
    """Start single background outbox worker thread. KISS."""
    t = threading.Thread(
        target=_outbox_worker,
        args=(
            outbox,
            clarus_url,
            http_timeout,
            sop_index,
            move_jobs,
            batch_max_sop,
            batch_max_bytes,
            batch_idle_sec,
            health_checker,
            tls,
            bridge_ae_title,
        ),
        name="outbox-worker",
        daemon=False,
    )
    t.start()
    logging.info("[OUTBOX-WORKER] Started 1 worker")
    return [t]


def _drain_outbox(outbox):
    """Wait for outbox to empty, then close (graceful shutdown)."""
    pending = outbox.pending_count()
    if pending > 0:
        logging.info("[OUTBOX] Waiting for %d pending SOPs to be delivered...", pending)
        # Poll until empty or shutdown
        while outbox.pending_count() > 0 and not _shutdown_requested.is_set():
            _shutdown_requested.wait(timeout=0.5)
        remaining = outbox.pending_count()
        if remaining > 0:
            logging.warning(
                "[OUTBOX] %d SOPs remain undelivered - will survive restart",
                remaining,
            )
    outbox.close()
    logging.info("[OUTBOX] Closed")


# ---------------------------------------------------------------------------
# Forwarder: _forward_worker - best-effort DIMSE drain of the
# SECOND (non-authoritative) outbox into the second DIMSE server.
#
# The forward channel is fully isolated from the primary STOW drain: it holds
# its own OutboxQueue instance (clean_code/outbox.py, the same class), runs on
# its own thread, and pauses rather than burning retries when the second server
# is unreachable. Whatever happens here NEVER backpressures primary reception.
#
# Reuses the byte-level meta helpers from handlers/cmove.py (import only, no
# edits) to read each stored blob's (sop_class, transfer_syntax) without a full
# pydicom parse. The blob is sent as stored bytes (its own Transfer Syntax).
# ---------------------------------------------------------------------------

# Forward batching: up to 20 SOPs per association (a widely interoperable
# ceiling), drained over a short 0.5 s window to fill each association, then a
# 5 s pause before retrying after an association failure so a dead peer is not
# hammered.
_FORWARD_BATCH_MAX_SOP = 20
_FORWARD_BATCH_WINDOW_S = 0.5
_FORWARD_PAUSE_S = 5.0

# PS3.4 Table B.2-1: the C-STORE WARNING statuses. The set is ENUMERATED, not
# the 0xB000..0xBFFF range: the status space is not a range, and accepting
# undefined codes there reported an instance as archived on a code the standard
# does not define. 0xB000 and 0xB006 mean the instance was stored with a
# coercion or a discarded element; 0xB007 means it was NOT stored as sent, so it
# stays on the failure path.
_CSTORE_WARNING_STATUSES = frozenset({0xB000, 0xB006})


def _forward_blob_pair(raw_bytes):
    """Read (sop_class_uid, stored_ts_uid) from a stored DICOM file's meta.

    Uses the byte-level helpers from handlers/cmove.py:805-987 (import, no
    edits). Reads (0002,0002) MediaStorageSOPClassUID and (0002,0010)
    TransferSyntaxUID straight from the preamble-aware meta group, so a
    forward blob is identified WITHOUT a pydicom dataset parse.
    """
    sop_class = _extract_meta_ui(raw_bytes, 0x0002)
    stored_ts = _extract_meta_ui(raw_bytes, 0x0010)
    if sop_class is None:
        # Meta MS SOP class absent - fall back to dataset (0008,0016).
        sop_class = _extract_dataset_ui(raw_bytes, 0x0016, group=0x0008)
    return sop_class, stored_ts


def _forward_blob_size(blob_path):
    """Size in bytes of a forward blob, 0 when it cannot be stat'ed.

    Metrics must never break the drain, so a vanished/renamed blob degrades
    to 0 rather than raising.
    """
    try:
        return os.path.getsize(blob_path)
    except OSError:
        return 0


# True when the last `_forward_open_assoc` call reached the peer and the
# peer rejected every proposed presentation context. Reset on every call.
_LAST_OPEN_REFUSED = False


def _forward_open_assoc(
    calling_ae, dest_ae, host, port, pairs, network_timeout, dimse_timeout, acse_timeout
):
    """Open ONE association carrying one requested context per distinct
    (sop_class, stored_ts) pair of the batch. Returns the established
    association, or None on any failure.

    On None, `_LAST_OPEN_REFUSED` says whether the peer ANSWERED and rejected
    every proposed context (a capability verdict) or was never reached at all
    (a transport failure). The distinction is published here rather than in the
    return value because every caller and every test treats this function as
    "association or None", and widening that tuple would have changed a contract
    nothing else in the module needs.
    """
    ae = AE(ae_title=calling_ae)
    ae.network_timeout = network_timeout
    ae.acse_timeout = acse_timeout
    ae.dimse_timeout = dimse_timeout
    # F12 sibling: bound the raw TCP connect. A black-hole forward
    # destination otherwise parks this association on the OS SYN timeout
    # (minutes), and the forward worker is the only thing draining its queue.
    ae.connection_timeout = acse_timeout
    for sop_class, ts_uid in sorted(pairs):
        if sop_class and ts_uid:
            ae.add_requested_context(sop_class, ts_uid)
    global _LAST_OPEN_REFUSED
    _LAST_OPEN_REFUSED = False
    try:
        assoc = ae.associate(host, port, ae_title=dest_ae)
    except Exception:
        return None
    if not assoc.is_established:
        # The peer ANSWERED and refused everything it was offered: every
        # proposed presentation context was rejected, so no A-ASSOCIATE-AC was
        # sent. `is_established` is False for this AND for a silent/refused
        # peer, and an unreachable peer also reports is_aborted - so the
        # refusal evidence is taken ONLY from rejected_contexts, which is
        # populated from the A-ASSOCIATE-RJ/AC result and stays empty when no
        # response ever arrived.
        refused = False
        try:
            refused = bool(getattr(assoc, "rejected_contexts", None) or [])
        except Exception:
            refused = False
        try:
            assoc.release()
        except Exception:
            pass
        _LAST_OPEN_REFUSED = refused
        return None
    # Counted only once the association is actually established: a refused
    # association is not an association made.
    try:
        associations_total.labels(role="to", ae=ae_label(dest_ae)).inc()
    except Exception:
        pass
    return assoc


def _forward_process_batch(
    forward_outbox,
    items,
    dest_ae,
    calling_ae,
    host,
    port,
    network_timeout,
    dimse_timeout,
    acse_timeout,
    settled=None,
):
    """Deliver ONE already-claimed batch of forward items over a single
    association.

    Args:
        forward_outbox: the forward OutboxQueue.
        items: list of claimed tuples (uid, sop_class, stored_ts, blob_path),
               each ALREADY atomically claimed into forward/in_progress via
               dequeue() (so mark_delivered/mark_failed/requeue know the mover).
        dest_ae/host/port/calling_ae/timeouts: association parameters.
        settled: set the CALLER owns for THIS call. Every UID whose queue
               transition this call completed is added to it. It is passed in
               rather than published as a function attribute because an
               attribute outlives the call: a batch that raised before the
               `finally` left the previous batch's set in place, and the
               caller then skipped a UID that was due for retry. A per-call
               set also survives an exception, which is exactly when the
               caller needs it.

    Returns True if the association was usable (even if individual RSPs were
    non-zero); False if the association could NOT be established at all, in
    which case the CALLER requeues the whole batch (no retry burn) and pauses.

    Per instance it READS every C-STORE-RSP: 0x0000 -> mark_delivered;
    a non-zero RSP -> mark_failed (backoff, then undelivered at max retries);
    a lost/None RSP or an unasendable context mismatch -> requeued without a
    retry burn (association transport issue, not a per-instance failure).

    Items are sent in deterministic uid order: dequeue() claims files in
    os.listdir order, which differs across filesystems (CI failure on Linux
    ext4 vs local NTFS) - sorting here makes delivery order stable and
    reproducible everywhere, and keeps the wire test's exact-order pin valid.
    """
    items = sorted(items, key=lambda item: item[0])
    self_handled = settled if settled is not None else set()

    # Items that lost their sop_class / stored_ts cannot be proposed over any
    # negotiated context. They used to be silently dropped from `pairs` while
    # staying unsent: never delivered, never failed, so the caller requeued
    # the whole batch forever and one broken item blocked every valid one
    # behind it. Fail them HERE (before the association) and proceed with the
    # rest.
    sendable = []
    pairs = set()
    for uid, sop_class, stored_ts, blob_path in items:
        if sop_class and stored_ts:
            sendable.append((uid, sop_class, stored_ts, blob_path))
            pairs.add((sop_class, stored_ts))
        else:
            logging.warning(
                "[FORWARD] SOP %s missing sop_class/stored_ts - mark_failed",
                uid,
            )
            forward_failed_total.inc()
            # Same rule as the context-rejection path: settled only on a
            # successful transition, so a failed one is left to recovery.
            try:
                forward_outbox.mark_failed(uid, "missing sop_class/stored_ts")
            except Exception as exc:
                logging.error(
                    "[FORWARD] SOP %s: cannot record the failure (%s) - "
                    "leaving it for recovery",
                    uid,
                    exc,
                )
                continue
            self_handled.add(uid)
    if not sendable:
        # Nothing sendable remained; every item was already failed above, so
        # the batch is terminal (not retryable).
        return True
    pairs = sorted(pairs)
    assoc = _forward_open_assoc(
        calling_ae,
        dest_ae,
        host,
        port,
        pairs,
        network_timeout,
        dimse_timeout,
        acse_timeout,
    )
    if assoc is None and _LAST_OPEN_REFUSED:
        # The peer answered and rejected every context: a capability verdict.
        # Charging the batch against its retry budget is what stops an
        # incompatible SOP class from being re-proposed forever; the items
        # reach undelivered/ and the operator sees them.
        logging.warning(
            "[FORWARD] %s at %s:%s rejected every proposed context - "
            "charging the retry budget for %d item(s)",
            dest_ae,
            host,
            port,
            len(sendable),
        )
        for uid, _sop_class, _stored_ts, _blob_path in sendable:
            forward_failed_total.inc()
            # Settled only when the transition actually happened. Recording the
            # UID unconditionally let a raising `mark_failed` count as handled,
            # so the caller never requeued the item and it stayed in
            # in_progress/ with no retry and no verdict.
            try:
                forward_outbox.mark_failed(uid, "all presentation contexts rejected")
            except Exception as exc:
                logging.error(
                    "[FORWARD] SOP %s: cannot record the context rejection "
                    "(%s) - leaving it for recovery",
                    uid,
                    exc,
                )
                continue
            self_handled.add(uid)
        return True
    if assoc is None:
        logging.warning(
            "[FORWARD] Cannot associate with %s at %s:%s - batch %d requeued, "
            "pause %.0fs (no retry burn)",
            dest_ae,
            host,
            port,
            len(items),
            _FORWARD_PAUSE_S,
        )
        return False

    try:
        # accepted = {sop_class: {ts,...}} from the negotiated contexts.
        accepted = {}
        for ctx in assoc.accepted_contexts:
            ts_list = [str(t) for t in (ctx.transfer_syntax or [])]
            accepted.setdefault(str(ctx.abstract_syntax), set()).update(ts_list)

        delivered_any = False
        for uid, sop_class, stored_ts, blob_path in sendable:
            # Only send when the negotiated context actually covers this
            # sop_class and stored TS; sending stored bytes as-is over a
            # foreign/absent TS would corrupt them. A peer that cannot accept
            # this SOP class / TS is a PEER CAPABILITY RESULT, so it burns a
            # retry (mark_failed -> at max retries -> undelivered), exactly like
            # a non-zero RSP. It is NOT a transient transport condition, so it
            # must NOT requeue-no-burn (which would otherwise spin forever).
            negotiated_ts = accepted.get(sop_class, set())
            if not sop_class or stored_ts not in negotiated_ts:
                logging.warning(
                    "[FORWARD] SOP %s %s@%s context not negotiated - "
                    "mark_failed (capability verdict, retry budget applied "
                    "then undelivered)",
                    uid,
                    sop_class,
                    stored_ts,
                )
                forward_failed_total.inc()
                try:
                    forward_outbox.mark_failed(uid, "context not covered")
                except Exception as exc:
                    logging.error(
                        "[FORWARD] SOP %s: cannot record the context verdict "
                        "(%s) - leaving it for recovery",
                        uid,
                        exc,
                    )
                    continue
                self_handled.add(uid)
                continue

            # Size is read BEFORE the send: mark_delivered removes the blob,
            # so measuring afterwards always yields 0.
            _blob_size = _forward_blob_size(blob_path)
            # Ship the audit trail WITH the instance. `enqueue_from_blob`
            # copies the primary `.mods` sidecar alongside the blob, but the
            # forward channel used to send the raw file and drop the sidecar -
            # so the second archive stored an instance whose Modified
            # Attributes Sequence was missing, i.e. a different record from
            # the one this bridge keeps. When a sidecar exists the instance is
            # re-serialized with the same `record_modification` entries the
            # primary drain applies, and THAT byte stream is what goes on the
            # wire.
            _send_path = blob_path
            _mods_extra = None
            # The temp file this re-serialization creates, recorded at CREATION.
            # `_mods_extra` is only assigned after `save_as` succeeds, so a
            # `save_as` that raised part-way left a file holding patient data,
            # in the outbox directory, with nothing referencing it - neither
            # the failure branch below nor the `finally` could find it.
            _tmp_send_path = None
            try:
                _mods_json = forward_outbox.read_mods_sidecar(blob_path)
            except Exception:
                _mods_json = None
            if _mods_json:
                try:
                    from pydicom import dcmread as _fwd_dcmread

                    from clean_code.validation import record_modification

                    _fds = _fwd_dcmread(blob_path)
                    for entry in _mods_json:
                        record_modification(
                            _fds,
                            tuple(entry["tag"]),
                            entry["old"],
                            modifying_operator="DIMSE",
                            modifying_system=calling_ae,
                        )
                    import os as _os_fwd
                    import tempfile as _tf_fwd

                    _fh = _tf_fwd.NamedTemporaryFile(
                        suffix=".dcm", delete=False, dir=_os_fwd.path.dirname(blob_path)
                    )
                    _fh.close()
                    _tmp_send_path = _fh.name
                    _fds.save_as(_fh.name, enforce_file_format=True)
                    _send_path = _fh.name
                    _mods_extra = _fh.name
                    _blob_size = _forward_blob_size(_send_path)
                except Exception as mods_err:
                    logging.warning(
                        "[FORWARD] SOP %s: audit sidecar could not be applied "
                        "(%s) - sending the stored blob unchanged",
                        uid,
                        mods_err,
                    )
                    # A partial file from the failed write holds patient data.
                    if _tmp_send_path:
                        try:
                            import os as _os_fwd_part

                            _os_fwd_part.unlink(_tmp_send_path)
                        except OSError:
                            pass
                        _tmp_send_path = None
                    _send_path = blob_path
                    _mods_extra = None
                    _blob_size = _forward_blob_size(blob_path)
            try:
                _t0 = time.perf_counter()
                status = assoc.send_c_store(_send_path)
                try:
                    cstore_outbound_duration.labels(peer=ae_label(dest_ae)).observe(
                        time.perf_counter() - _t0
                    )
                except Exception:
                    pass
            except Exception as fwd_err:
                logging.warning(
                    "[FORWARD] SOP %s C-STORE raised %s - requeued (no burn)",
                    uid,
                    type(fwd_err).__name__,
                )
                if _mods_extra:
                    try:
                        import os as _os_fwd2

                        _os_fwd2.unlink(_mods_extra)
                    except OSError:
                        pass
                try:
                    forward_outbox.requeue(
                        uid, f"send exception: {type(fwd_err).__name__}"
                    )
                except Exception:
                    pass
                # The association is the batch's transport. Once it is gone,
                # every remaining send raises the same way: the loop used to
                # requeue each item in turn and then return True, so the worker
                # treated the batch as settled and retried WITHOUT the
                # association-failure pause - hammering a peer that had already
                # closed on us. Returning False hands the whole unsettled batch
                # back for requeue-and-pause, while the items already settled
                # above stay settled because they are in `self_handled`.
                try:
                    still_up = bool(assoc.is_established)
                except Exception:
                    still_up = False
                if not still_up:
                    logging.warning(
                        "[FORWARD] association closed during the batch - "
                        "abandoning the rest for a paused retry"
                    )
                    return False
                self_handled.add(uid)
                continue
            finally:
                if _mods_extra:
                    try:
                        import os as _os_fwd3

                        _os_fwd3.unlink(_mods_extra)
                    except OSError:
                        pass

            # READ every C-STORE-RSP. `send_c_store` also RETURNS an EMPTY
            # Dataset when the peer times out, aborts or sends an invalid
            # response, so `status is not None` is not "a status arrived":
            # reading `Status` off that empty set used to raise AttributeError,
            # which escaped this function and killed the batch with no cost
            # recorded for the instance that caused it.
            try:
                rsp_status = getattr(status, "Status", None)
            except Exception as stat_err:
                # A malformed Status element (wrong VR, unexpected type) is a
                # per-instance verdict, not a batch-level crash: cost it like a
                # rejection and keep draining the rest of the batch.
                forward_failed_total.inc()
                logging.warning(
                    "[FORWARD] SOP %s: malformed C-STORE-RSP Status (%s) - "
                    "counted as rejected",
                    uid,
                    stat_err,
                )
                try:
                    forward_outbox.mark_failed(uid, f"malformed RSP: {stat_err}")
                except Exception:
                    pass
                continue
            # PS3.7 Annex C: a WARNING is a SUCCESS class status - the instance
            # WAS stored. Treating 0xB000/0xB006/0xB007 as a failure marked a
            # delivered instance failed, retried it, and eventually parked it in
            # undelivered/ while the destination held it all along.
            #
            # The set is ENUMERATED, not the whole 0xB000..0xBFFF range: PS3.4
            # Table B.2-1 defines exactly 0xB000 (coercion), 0xB006 (element
            # discarded) and 0xB007 (data set does not match SOP class) as
            # C-STORE warnings - and 0xB007 in particular means the instance was
            # NOT stored as sent. Treating an undefined status in that range as
            # delivered told the modality (and the forward channel) that an
            # instance was archived on the strength of a code the standard does
            # not define, so anything unrecognised stays on the failure path.
            if rsp_status == 0x0000 or rsp_status in _CSTORE_WARNING_STATUSES:
                # Settled only when the transition actually happened: recording
                # the UID unconditionally let a raising mark_delivered count as
                # handled, so the caller never requeued the item and it stayed
                # in in_progress/ with no retry and no verdict.
                try:
                    forward_outbox.mark_delivered(uid)
                except Exception as exc:
                    logging.error(
                        "[FORWARD] SOP %s: cannot record the delivery (%s) - "
                        "leaving it for recovery",
                        uid,
                        exc,
                    )
                    continue
                self_handled.add(uid)
                forward_delivered_total.inc()
                try:
                    bytes_total.labels(direction="tx", peer=ae_label(dest_ae)).inc(
                        _blob_size
                    )
                except Exception:
                    pass
                delivered_any = True
                logging.debug("[FORWARD] SOP %s delivered (0x%04X)", uid, rsp_status)
            elif rsp_status is None:
                # No C-STORE-RSP at all: the peer dropped the association, or
                # returned an EMPTY Dataset. When the association is GONE the
                # remaining items in this batch were never attempted on the
                # wire at all - charging each of them a retry burned the whole
                # batch's budget (20 items x MAX_RETRIES) on one transport
                # failure and parked a healthy queue in undelivered/. Hand the
                # rest back unclaimed and let the caller pause and retry the
                # batch on a fresh association.
                if not getattr(assoc, "is_established", False):
                    logging.warning(
                        "[FORWARD] association lost before SOP %s - handing "
                        "back the rest of the batch uncharged, %s included",
                        uid,
                        uid,
                    )
                    # This SOP's C-STORE-RSP never arrived and its claim is
                    # still open: it must go back to pending/ with the unsent
                    # items, NOT be reported as settled. Settling it left the
                    # claimed blob in in_progress/ for the 300 s reaper, so a
                    # SOP that only needed a re-send waited out the stuck
                    # sweep - and if the destination was reachable again by
                    # then, the reaper's requeue was the only thing that saved
                    # it. Earlier UIDs are legitimately settled and stay so.
                    return False
                # Association still up: this one instance produced no answer.
                # Requeueing it for free let a single instance that always
                # loses its response hot-loop the channel forever: every drain
                # picked it first again. It costs a retry exactly like a
                # rejection, so at MAX_RETRIES the item leaves the channel and
                # the rest of the queue drains.
                forward_failed_total.inc()
                logging.warning(
                    "[FORWARD] SOP %s: no C-STORE-RSP read - requeued with "
                    "a retry burn",
                    uid,
                )
                try:
                    forward_outbox.mark_failed(uid, "no RSP")
                except Exception:
                    pass
                self_handled.add(uid)
            else:
                # A real FAILURE RSP (0xA7xx/0xC000/0x0122...). mark_failed
                # bumps the retry counter and, at MAX_RETRIES, calls
                # move_to_undelivered internally (outbox.py semantics).
                msg = str(rsp_status)
                forward_failed_total.inc()
                # Same rule as every other transition in this loop: a failed
                # mark_failed is left for recovery rather than counted as
                # settled.
                try:
                    forward_outbox.mark_failed(uid, f"C-STORE {msg}")
                except Exception as exc:
                    logging.error(
                        "[FORWARD] SOP %s: cannot record the rejection (%s) - "
                        "leaving it for recovery",
                        uid,
                        exc,
                    )
                    continue
                self_handled.add(uid)
                logging.warning("[FORWARD] SOP %s rejected: %s", uid, msg)
        if delivered_any:
            try:
                forward_last_success_timestamp.set(time.time())
            except Exception:
                pass
        return True
    finally:
        # `settled` is the caller's set (see the docstring): whether this call
        # returns True, gives up on a lost association or raises, the UIDs it
        # already transitioned are visible to the recovery path.
        try:
            assoc.release()
        except Exception:
            pass


def _forward_worker(
    forward_outbox,
    dest_ae,
    calling_ae,
    host,
    port,
    network_timeout=30,
    dimse_timeout=30,
    acse_timeout=15,
):
    """Background thread loop: drain forward/pending into the second DIMSE
    server. Runs independently of _outbox_worker; the two queues/threads are
    isolated, so a slow/dead second server CANNOT stall the primary drain."""
    _last_stuck = 0.0
    while not _shutdown_requested.is_set():
        # Periodic stuck recovery (restart replay / crash recovery) - same
        # recover_stuck semantics as the primary outbox (outbox.py).
        now = time.time()
        if now - _last_stuck >= 60.0:
            _last_stuck = now
            try:
                forward_outbox.recover_stuck()
            except Exception:
                pass
        try:
            forward_pending_files.set(forward_outbox.pending_count())
        except Exception:
            pass

        # Drain one batch (up to _FORWARD_BATCH_MAX_SOP within a small window).
        items = []
        window_end = time.time() + _FORWARD_BATCH_WINDOW_S
        while not _shutdown_requested.is_set() and len(items) < _FORWARD_BATCH_MAX_SOP:
            try:
                res = forward_outbox.dequeue()
            except Exception:
                res = (None, None, None, None)
            uid, _ds, blob_path, raw_bytes = res
            if uid is None:
                break
            sop_class, stored_ts = _forward_blob_pair(raw_bytes)
            items.append((uid, sop_class, stored_ts, blob_path))
            if time.time() >= window_end:
                break

        if not items:
            # Empty / nothing ready - sleep until the next retry is due.
            try:
                wait = forward_outbox.next_retry_wait_sec()
            except Exception:
                wait = 1.0
            _shutdown_requested.wait(timeout=max(0.1, wait))
            continue

        # A batch that raises must not kill this loop: the thread is the only
        # thing draining the forward queue, so losing it leaves claimed items
        # in forward/in_progress and forwarding silently stops until restart.
        # Treat an escape as an association-level failure (requeue, no burn).
        #
        # The settlement set is created HERE, per batch, and handed in: it must
        # describe this call only. Reading it off the function (`handled`) meant
        # an exception before the `finally` re-published it left the PREVIOUS
        # batch's UIDs in place, and recovery then skipped a SOP that was due
        # for retry.
        handled = set()
        try:
            assoc_ok = _forward_process_batch(
                forward_outbox,
                items,
                dest_ae,
                calling_ae,
                host,
                port,
                network_timeout,
                dimse_timeout,
                acse_timeout,
                settled=handled,
            )
        except Exception as e:
            logging.error(
                "[FORWARD] batch processing raised %s: %s - requeueing %d item(s)",
                type(e).__name__,
                e,
                len(items),
            )
            assoc_ok = False
        if not assoc_ok:
            # Association-level failure: requeue the items that were never
            # settled, without burning retries, then pause (destination probe).
            # Items already delivered or failed are skipped - requeueing them
            # moved a DELIVERED blob back into pending/.
            for uid, _sop, _ts, _bp in items:
                if uid in handled:
                    continue
                try:
                    forward_outbox.requeue(uid, "association failed")
                except Exception:
                    pass
            _shutdown_requested.wait(timeout=_FORWARD_PAUSE_S)
        try:
            forward_pending_files.set(forward_outbox.pending_count())
        except Exception:
            pass


# ---------------------------------------------------------------------------
# _register_handlers - DIMSE event handler registration
# ---------------------------------------------------------------------------
def _register_handlers(
    args,
    sop_index,
    move_jobs,
    sop_registry,
    outbox,
    health_checker,
    commit_tracker=None,
    forward_outbox=None,
    expose_rejected=False,
    allowlist_titles=(),
):
    """Register DIMSE event handlers. Returns list of (event, handler) tuples.

    `expose_rejected` is bound to the AE this set is registered on: the Expose
    Rejected Instances AE builds its own set with the flag on, every other AE
    uses the default. It only affects the QIDO/WADO query the C-FIND and
    C-MOVE handlers issue - the DIMSE behaviour is identical.

    `allowlist_titles` is the calling-AE allowlist the owning AE was armed
    with (empty when the filter is off); it only feeds the warning handler,
    because the refusal itself happens in the AE's negotiation.
    """
    # Bridge: verbose HTTP logging when DEBUG level is active
    verbose = args.log_level == "DEBUG"

    # Storage Commitment presence, read here rather than threaded in as a
    # parameter: it is consumed by on_n_action below, and the same one-line
    # formula already appears in _start_background_services (which selects the
    # readiness-gate mode). A parameter would add an argument for a single
    # read of a single config flag.
    stc_presence = bool(getattr(args, "storage_commitment_presence", False))

    # P1-3: C-STORE, C-FIND, C-MOVE share the httpx.Client for connection reuse.
    # C-MOVE uses HTTP WADO-RS via httpx.Client for instance retrieval.

    # C-STORE wrapper with pynetdicom error isolation.
    # 0xC001 (CannotUnderstand) is generated by pynetdicom BEFORE our handler
    # when it fails to decode the dataset or negotiate the presentation context.
    # This wrapper catches any Exception that manages to reach our handler,
    # logging the Transfer Syntax and SOP Class UID for root cause analysis.
    def on_c_store(event):
        try:
            return handle_c_store(
                event,
                args.clarus_url,
                verbose,
                sop_index,
                max_store_bytes=(
                    args.max_store_mb * 1024 * 1024 if args.max_store_mb > 0 else 0
                ),
                http_timeout=args.http_timeout,
                sop_registry=sop_registry,
                outbox=outbox,
                health_checker=health_checker,
                store_forward=args.outbox_store_forward,
                fix_empty_patient_id=args.fix_empty_patient_id,
                fix_empty_patient_name=args.fix_empty_patient_name,
                bridge_id_prefix=args.bridge_id_prefix,
                bridge_name_prefix=args.bridge_name_prefix,
                tls=args.tls_pair,
                forward_outbox=forward_outbox,
                bridge_ae_title=args.ae_title,
            )
        except Exception:
            # Catch ALL exceptions to prevent pynetdicom association abort.
            # Log enough context to identify root cause (Transfer Syntax, SOP Class,
            # presentation context) without relying on event.dataset (may be None).
            ctx_uid = "?"
            ts_uid = "?"
            sop_uid = "?"
            try:
                ctx_uid = str(event.context.abstract_syntax) if event.context else "?"
            except Exception:
                pass
            try:
                ts_uid = str(event.context.transfer_syntax) if event.context else "?"
            except Exception:
                pass
            try:
                sop_uid = str(getattr(event.dataset, "SOPInstanceUID", "?"))
            except Exception:
                pass
            logging.error(
                "[BUG-005] C-STORE handler crashed - "
                "AbstractSyntax=%s TransferSyntax=%s SOP=%s",
                ctx_uid,
                ts_uid,
                sop_uid,
            )
            logging.debug(
                "[BUG-005] Full traceback follows:",
                exc_info=True,
            )
            return 0xC000  # Processing Failure - association survives

    def on_c_echo(event):
        return handle_c_echo(event)

    def on_c_find(event):
        yield from handle_c_find(
            event,
            args.clarus_url,
            verbose,
            args.c_find_max_responses,
            http_timeout=args.http_timeout,
            tls=args.tls_pair,
            expose_rejected=expose_rejected,
            qa_url=args.qa_url,
        )

    def on_c_move(event):
        yield from handle_c_move(
            event,
            move_jobs,
            args.peers_file,
            args.clarus_url,
            bridge_ae_title=args.ae_title,
            http_timeout=args.http_timeout,
            sop_registry=sop_registry,
            storage_commit_after_move=not args.no_storage_commit,
            sop_index=sop_index,
            outbound_network_timeout=args.outbound_network_timeout,
            outbound_dimse_timeout=args.outbound_dimse_timeout,
            outbound_acse_timeout=args.outbound_acse_timeout,
            bridge_dimse_host=args.bridge_host,
            bridge_dimse_port=args.bridge_port,
            move_poll_timeout=args.move_poll_timeout,
            tls=args.tls_pair,
            expose_rejected=expose_rejected,
            qa_url=args.qa_url,
        )

    def on_n_action(event):
        # pynetdicom 3.0.4 unpacks the EVT_N_ACTION handler's return value as a
        # `(status, dataset)` pair:
        #     usr_status, ds = cast(UserReturnType, user_response)
        # (service_class.py, _n_action_scp). `handle_n_action` is a plain
        # function that RETURNS that pair, so `yield from` here turned this
        # adapter into a GENERATOR and handed pynetdicom a generator object to
        # unpack - a Storage Commitment request could never complete. The
        # contract is a pair, so the adapter returns a pair.
        return handle_n_action(
            event,
            args.clarus_url,
            verbose,
            sop_index,
            http_timeout=args.http_timeout,
            commit_tracker=commit_tracker,
            resolve_scp=lambda ae_title, client_ip: move_jobs.lookup_scp(
                ae_title, client_ip=client_ip
            ),
            tls=args.tls_pair,
            stc_presence=stc_presence,
        )

    # MPPS (PS3.18 section 15): the two DIMSE operations that write a performed
    # procedure step are translated into the two DICOMweb transactions. Nothing
    # is answered from local state - the origin server owns the record - so the
    # handlers only need the DICOMweb base URL, the timeout and the mTLS pair.
    def on_n_create(event):
        return handle_n_create(
            event,
            args.clarus_url,
            http_timeout=args.http_timeout,
            tls=args.tls_pair,
        )

    def on_n_set(event):
        return handle_n_set(
            event,
            args.clarus_url,
            http_timeout=args.http_timeout,
            tls=args.tls_pair,
        )

    # DIMSE association lifecycle handlers.
    # Log association open/close at INFO - admin sees who connected and what they sent.
    def on_assoc_accepted(event):
        # Use id(event.assoc) as unique key - same as C-STORE handler.
        # Python object ID is unique per DICOM connection, available before negotiation.
        ae_title = "?"
        address = "?"
        assoc_id = 0
        try:
            assoc = event.assoc
            assoc_id = id(assoc)
            req = getattr(assoc, "requestor", None)
            if req is not None:
                ae = getattr(req, "ae_title", None)
                if ae and str(ae).strip():
                    ae_title = str(ae).strip()
                addr = getattr(req, "address", None)
                if addr and str(addr).strip():
                    address = str(addr).strip()
        except Exception as e:
            logging.debug("[DIMSE] Failed to extract AE/address: %s", e)
        register_assoc_accepted(assoc_id, ae_title, address)
        return 0x0000  # Always accept

    def on_assoc_released(event):
        assoc_id = 0
        try:
            assoc_id = id(event.assoc)
        except Exception:
            pass
        register_assoc_released(assoc_id)

    # T1 (21.11): PS3.8 9.3.2.2 negotiated maximum PDU length.
    #
    # The REAL bound is `GuardedDUL` (inbound_guard.py), installed at
    # EVT_CONN_OPEN: it reads the six-byte header and refuses before reading
    # the body, so an oversized P-DATA-TF never enters memory and never
    # reaches DIMSE. The EVT_PDU_RECV handler is the dispatch-level backstop
    # for a PDU that arrives by a path where no guarded provider was
    # installed.
    #
    # T3 (21.11): the calling-AE allowlist is decided in ONE place
    # (`make_calling_ae_guard`) and BOTH the warning and the A-ASSOCIATE-RJ
    # come from it. pynetdicom's own require_calling_aet is deliberately not
    # used: it compares case-sensitively, so it would refuse a peer the
    # warning reports as known.
    #
    # All three handlers come from clean_code.inbound_guard so the wire tests
    # drive the same code the bridge runs.
    handlers = [
        (evt.EVT_CONN_OPEN, install_guarded_dul),
        (
            evt.EVT_REQUESTED,
            make_calling_ae_guard(allowlist_titles),
        ),
        (evt.EVT_PDU_RECV, make_pdu_ceiling_handler()),
        (evt.EVT_C_STORE, on_c_store),
        (evt.EVT_C_ECHO, on_c_echo),
        (evt.EVT_C_FIND, on_c_find),
        (evt.EVT_C_MOVE, on_c_move),
        (evt.EVT_N_ACTION, on_n_action),
        (evt.EVT_N_CREATE, on_n_create),
        (evt.EVT_N_SET, on_n_set),
        (evt.EVT_ACCEPTED, on_assoc_accepted),
        (evt.EVT_RELEASED, on_assoc_released),
        (evt.EVT_ABORTED, on_assoc_released),  # Same cleanup as release
    ]

    return handlers


# ---------------------------------------------------------------------------
# T3: inbound calling-AE allowlist from peers.conf
# ---------------------------------------------------------------------------
def _load_calling_ae_allowlist(peers_file, enabled):
    """Distinct AE titles named in peers.conf, or [] when the knob is off.

    Read at START-UP only, and read through the same parser the C-MOVE
    destination uses (`parse_peers_conf`), so a peer is written once and both
    directions agree on what an entry means. A CIDR row names the same AE as an
    exact row, so the titles are de-duplicated.

    Start-up is deliberate: the guard is consulted while the A-ASSOCIATE-RQ is
    being negotiated, when the peer is not yet allowed to do anything, and it
    reads from a plain tuple bound into the handler. Teaching the lazyloaded
    peer table to feed it would mean mutating that tuple from the reload
    thread mid-negotiation. A peer added to peers.conf therefore takes effect
    on restart, which is the same contract the C-MOVE destination list already
    has for a NEW peer.

    No file, or a file that names nobody, yields [] - "no filter". The ARMED
    case is handled by the caller, which refuses to start: `require_known_peers`
    with an empty allowlist is a configuration hole, and pynetdicom only
    restricts Calling AE Titles when the list is non-empty, so leaving the knob
    on would read as "filtered" while nothing was filtered.
    """
    if not enabled or not peers_file:
        return []
    from clean_code.config import parse_peers_conf

    titles = []
    seen = set()
    for ae_title, _host, _port in parse_peers_conf(peers_file):
        key = normalise_ae_title(ae_title)
        if key and key not in seen:
            seen.add(key)
            titles.append(key)
    return titles


def _apply_calling_ae_allowlist(target_ae, args):
    """Bind the inbound calling-AE allowlist onto `target_ae`.

    Extracted from `_init_dimse_ae` so the fail-closed rule is reachable from a
    test without building a whole SCP AE.

    An armed filter (`require_known_peers=true`) with an empty allowlist is a
    startup error, not a warning: pynetdicom only restricts Calling AE Titles
    when the list is non-empty, so starting would produce an OPEN listener
    while the config and the log both read as "filtered". The explicit opt-out
    is `require_known_peers=false`.

    Returns the titles bound onto `target_ae` (empty when no filter is armed), so
    the caller can reuse them for the QA AE and the handler wiring.
    """
    _peers_file = getattr(args, "peers_file", None)
    _required = bool(getattr(args, "require_known_peers", False))
    _allowed_calling_aets = _load_calling_ae_allowlist(_peers_file, _required)
    if _allowed_calling_aets:
        target_ae.require_calling_aet = list(_allowed_calling_aets)
        logging.info(
            "[PEER] Inbound calling-AE allowlist active: %d title(s) from %s",
            len(_allowed_calling_aets),
            _peers_file,
        )
    elif _required:
        raise RuntimeError(
            f"require_known_peers is on but {_peers_file or '(no peers_file)'} "
            "lists no AE titles - refuse to start an unfiltered listener"
        )
    return _allowed_calling_aets


# ---------------------------------------------------------------------------
# SCP AE construction: contexts + handlers + shutdown monitor
# ---------------------------------------------------------------------------
def _is_addr_in_use(exc):
    """True when `exc` is a bind conflict rather than a generic start failure.

    A port already held is an OPERATOR problem (another instance, a stray
    listener) and deserves its own message; anything else is a bridge fault.
    """
    import errno

    if isinstance(exc, OSError) and getattr(exc, "errno", None) in (
        errno.EADDRINUSE,
        10048,  # WSAEADDRINUSE on Windows
    ):
        return True
    return "address already in use" in str(exc).lower()


def _register_contexts(target_ae, accepted_uids, sop_registry):
    """Add every SOP class and query/retrieve context to `target_ae`.

    Shared by the ordinary AE and the Expose Rejected Instances AE: the
    second AE exposes the SAME objects with a different QIDO view, so a
    differing context set would make it answer a strictly narrower set
    of requests for no reason.
    """
    # EVRLE is proposed FIRST for image SOP classes (see the module-level
    # IMAGE_TS constant in clean_code.protocol): a native-only viewer
    # accepts the (DX, 4.70) fallback association only with EVRLE first.
    # Negotiation is acceptor-driven, so a 4.80-capable viewer still
    # negotiates 4.80 and a stored 4.80 instance sends as-is. JPEG
    # Lossless 4.57 and Baseline 4.50 are dropped from the proposal -
    # never stored, never produced, and no viewer ever selected them.
    # Non-image SOPs (SR, PR, RTSTRUCT) get uncompressed-only lists.
    _NON_IMAGE_PFX = (
        "1.2.840.10008.5.1.4.1.1.88.",
        "1.2.840.10008.5.1.4.1.1.11.",
        "1.2.840.10008.5.1.4.1.1.104.",
        "1.2.840.10008.5.1.4.1.1.66.",
    )
    _NON_IMAGE_EXACT = {
        "1.2.840.10008.5.1.4.1.1.481.3",
        "1.2.840.10008.5.1.4.1.1.481.4",
        "1.2.840.10008.5.1.4.1.1.481.5",
        "1.2.840.10008.5.1.4.1.1.481.6",
        "1.2.840.10008.5.1.4.1.1.481.7",
        "1.2.840.10008.5.1.4.1.1.481.8",
        "1.2.840.10008.5.1.4.1.1.481.9",
    }
    # PS3.8 7.1.1.13: presentation context IDs are the odd bytes 1..255,
    # so one A-ASSOCIATE carries at most 128 contexts. Every storage class
    # adds one SUPPORTED context plus the 7 fixed query/retrieve/MWL/MPPS/
    # Storage Commitment supported contexts below; the REQUESTED set fills
    # the rest of the budget. A registry large enough to overflow must not
    # blow up AE construction (pynetdicom raises once 128 requested contexts
    # are registered) or drop incoming C-STORE support: the REQUESTED set is
    # capped - image classes first - and the supported registration is left
    # untouched (an incoming C-STORE must never be refused because the
    # outbound store_assoc proposal was trimmed).
    _fixed_contexts = 7
    _requested_budget = 128 - _fixed_contexts - len(accepted_uids)
    _over_budget = _requested_budget < len(accepted_uids)
    if _over_budget:
        logging.warning(
            "[DIMSE] Registry of %d storage classes exceeds the 128-context "
            "budget with SCU requested contexts; proposing requested "
            "contexts for image classes only, capped at %d",
            len(accepted_uids),
            max(0, _requested_budget),
        )
    for sop_uid in accepted_uids:
        entry = sop_registry.get(sop_uid, {}) if isinstance(sop_registry, dict) else {}
        non_image = bool(entry.get("non_image")) if isinstance(entry, dict) else False
        if (
            non_image
            or sop_uid in _NON_IMAGE_EXACT
            or sop_uid.startswith(_NON_IMAGE_PFX)
        ):
            ts_list = NON_IMAGE_TS
        else:
            ts_list = IMAGE_TS
        # The SCP side (incoming C-STORE from viewers and modalities)
        # accepts the broad IMAGE_TS_INCOMING set - local files arrive in
        # their original TS, and a sender whose context is rejected
        # reports a failed export. The SCU proposal keeps IMAGE_TS.
        target_ae.add_supported_context(
            sop_uid, IMAGE_TS_INCOMING if ts_list is IMAGE_TS else NON_IMAGE_TS
        )
        # The SCU side proposes the SAME class with IMAGE_TS (image) or
        # NON_IMAGE_TS (non-image). The C-MOVE reactor opens a store_assoc
        # to the Move Destination on an honest failure, and that outgoing
        # association is built from this AE's requested_contexts: without
        # one the proposal is empty and a strict receiver rejects the
        # association (0xC515) instead of answering the honest
        # 0xB000/0xC000 + (0008,0058).
        if _requested_budget > 0 and (not _over_budget or ts_list is IMAGE_TS):
            target_ae.add_requested_context(sop_uid, ts_list)
            _requested_budget -= 1
    target_ae.add_supported_context(
        PatientRootQueryRetrieveInformationModelFind, ImplicitVRLittleEndian
    )
    target_ae.add_supported_context(
        StudyRootQueryRetrieveInformationModelFind, ImplicitVRLittleEndian
    )
    target_ae.add_supported_context(
        ModalityWorklistInformationFind, ImplicitVRLittleEndian
    )
    target_ae.add_supported_context(StorageCommitmentPushModel, ImplicitVRLittleEndian)
    # PS3.4 F.7: the MPPS SOP Class is proposed with Implicit VR Little
    # Endian, the transfer syntax its data set is defined over. Without a
    # supported context an A-ASSOCIATE requesting MPPS alone is rejected
    # outright, so a modality cannot open its association at all.
    target_ae.add_supported_context(
        ModalityPerformedProcedureStep, ImplicitVRLittleEndian
    )
    target_ae.add_supported_context(
        StudyRootQueryRetrieveInformationModelMove, ImplicitVRLittleEndian
    )
    target_ae.add_supported_context(
        PatientRootQueryRetrieveInformationModelMove, ImplicitVRLittleEndian
    )


def _init_dimse_ae(
    args,
    sop_index,
    move_jobs,
    sop_registry,
    outbox,
    health_checker,
    commit_tracker,
    forward_outbox,
):
    """Build the SCP AE(s), register contexts and handlers, start the
    shutdown monitor and the (optional) QA AE listener.

    Returns (ae, expose_ae, handlers). Kept out of main() so the caller can
    wrap it in a shutdown guard: an exception here must not leave the already
    started background threads holding the interpreter.
    """
    ae = AE(ae_title=args.ae_title)
    # P1 (2608): answer associations ONLY for our own AE title. pynetdicom
    # default is False - any Called AE Title would be accepted, which let a
    # misconfigured peers.conf loop C-MOVE back into the bridge's own SCP.
    ae.require_called_aet = True
    # T3 (21.11): calling-AE allowlist.
    #
    # The REFUSAL is pynetdicom's (`ae.require_calling_aet`): it answers with a
    # real A-ASSOCIATE-RJ through its own state machine, which is the one path
    # that actually puts the PDU on the wire.
    #
    # The COMPARISON is ours: pynetdicom compares case-sensitively
    # (acse.py:330-334), so a peer announcing `ct_room` against `CT_ROOM`
    # would be refused while a case-insensitive warning called it known.
    # `make_calling_ae_guard` folds the received title in place on
    # EVT_REQUESTED, before negotiation compares it, so one rule decides both
    # the warning and the rejection. Titles here are already folded by
    # `_load_calling_ae_allowlist`.
    #
    # The list comes from peers.conf, the SAME file the C-MOVE destination and
    # the N-EVENT requestor already resolve through, so a peer is configured in
    # one place. An armed knob with no titles is a startup error - see
    # `_apply_calling_ae_allowlist`.
    #
    # Both values are read defensively: _init_dimse_ae is also called with a
    # hand-built args object, where a missing knob must mean "no filter"
    # rather than an AttributeError that leaves the bridge unable to build its
    # AE at all.
    _allowed_calling_aets = _apply_calling_ae_allowlist(ae, args)
    # DIMSE timeouts - from config [dimse] (inbound - outbound).
    # Inbound: bridge as SCP - C-STORE from modality, C-FIND from viewer.
    # inbound_network_timeout: 0 = disabled (SCP should wait for client, ).
    # None tells pynetdicom "never kill idle associations" - viewers hold
    # associations open during C-MOVE (PS3.4 C.4.2.2), sometimes for minutes.
    ae.network_timeout = (
        args.inbound_network_timeout if args.inbound_network_timeout > 0 else None
    )
    ae.acse_timeout = args.inbound_acse_timeout
    ae.dimse_timeout = args.inbound_dimse_timeout
    # [dimse] max_associations: explicit inbound association cap.
    ae.maximum_associations = args.max_associations
    nw = ae.network_timeout
    logging.debug(
        "[DIMSE] Inbound: network=%s acse=%ds dimse=%ds",
        nw if nw is not None else "off",
        ae.acse_timeout,
        ae.dimse_timeout,
    )
    # Bridge: register supported SOP classes from YAML registry
    accepted_uids = _get_sop_registry_uids(sop_registry)

    _register_contexts(ae, accepted_uids, sop_registry)
    logging.info(
        "Registered %d SOP classes for C-STORE (from registry)", len(accepted_uids)
    )

    # register handlers
    handlers = _register_handlers(
        args,
        sop_index,
        move_jobs,
        sop_registry,
        outbox,
        health_checker,
        commit_tracker=commit_tracker,
        forward_outbox=forward_outbox,
        allowlist_titles=_allowed_calling_aets,
    )

    # QA AE (AIRA 57.2.1 Expose Rejected Instances). A DIMSE association has
    # no per-query "show rejected" flag, so a designated AE Title is the
    # standard mechanism, and its queries go to a separately configured QA
    # webservice endpoint. It runs on its OWN port with its OWN handler set:
    # the endpoint choice is a property of the AE that accepted the
    # association, so the ordinary AE cannot inherit it.
    #
    # BOTH keys are required. A port without a URL would accept associations
    # and then query the ordinary endpoint, silently returning the hidden
    # view to a QA user; a URL without a port is dead config. Either half
    # alone is a configuration mistake, so it is reported and the second AE
    # is not started.
    expose_ae = None
    expose_handlers = None
    if args.expose_port and args.qa_url:
        expose_ae = AE(ae_title=args.expose_ae_title)
        expose_ae.require_called_aet = True
        expose_ae.network_timeout = ae.network_timeout
        expose_ae.acse_timeout = ae.acse_timeout
        expose_ae.dimse_timeout = ae.dimse_timeout
        expose_ae.maximum_associations = args.max_associations
        # The QA AE is a second inbound listener: it owes the same PDU ceiling
        # and the same calling-AE allowlist as the ordinary one, for the same
        # reasons and against the same peers.conf. Both come from the shared
        # handler list below; the allowlist titles are canonical, so the
        # EVT_REQUESTED folding applies here unchanged.
        expose_ae.require_calling_aet = list(_allowed_calling_aets)
        _register_contexts(expose_ae, accepted_uids, sop_registry)
        expose_handlers = _register_handlers(
            args,
            sop_index,
            move_jobs,
            sop_registry,
            outbox,
            health_checker,
            commit_tracker=commit_tracker,
            forward_outbox=forward_outbox,
            expose_rejected=True,
            allowlist_titles=_allowed_calling_aets,
        )
    elif args.expose_port:
        logging.warning(
            "[DIMSE] [server] expose_port is set but [dicomweb] qa_url is "
            "empty - the QA AE is NOT started; the bridge stays single-AE. "
            "Set qa_url to the backend QA webservice endpoint."
        )
    elif args.qa_url:
        logging.warning(
            "[DIMSE] [dicomweb] qa_url is set but [server] expose_port is "
            "empty - the QA AE is NOT started; the bridge stays single-AE. "
            "Set expose_port to the port the QA workstation will connect to."
        )

    # - Shutdown Monitor Thread -
    # Bridges the async-signal-safe shutdown flag to pynetdicom's event loop.
    # On Windows, select() does NOT wake up on signals (no EINTR).
    # The monitor waits for _shutdown_requested in a regular thread and calls
    # ae.shutdown() - which closes the listening socket - select() wakes up
    # - start_server() returns - main thread proceeds with graceful shutdown.
    shutdown_monitor = threading.Thread(
        target=lambda: (_shutdown_requested.wait(), ae.shutdown()),
        name="shutdown-monitor",
        daemon=True,
    )
    shutdown_monitor.start()

    if expose_ae is not None:
        # Both AEs answer from their own listener thread. The expose server is
        # non-blocking so the main thread can keep serving the ordinary AE;
        # the shutdown monitor above still governs the process.
        logging.info(
            "[DIMSE] Expose Rejected Instances AE '%s' on %s:%d",
            args.expose_ae_title,
            args.bridge_host,
            args.expose_port,
        )

        # BIND the QA listener HERE, synchronously, and report the result.
        #
        # A thread that binds on its own schedule can lose the port after the
        # preflight probe and set the shutdown flag while the ordinary AE has
        # no server yet: the monitor then calls `ae.shutdown()` against an
        # empty server list, and the normal listener starts afterwards - after
        # its workers have already begun to exit. Binding in the caller makes
        # the outcome part of the return value instead of a race.
        try:
            expose_server = expose_ae.start_server(
                (args.bridge_host, args.expose_port),
                block=False,
                evt_handlers=expose_handlers,
            )
        except Exception as exc:
            # A QA listener that cannot bind is a startup failure for THAT AE.
            # It must not be silently degraded: the QA workstation would
            # connect to nothing, and the operator would read a single log line.
            if _is_addr_in_use(exc):
                logging.error(
                    "[FATAL] Expose AE cannot bind %s:%d: %s",
                    args.bridge_host,
                    args.expose_port,
                    exc,
                )
                raise RuntimeError(
                    f"Expose AE cannot bind {args.bridge_host}:{args.expose_port}"
                ) from exc
            logging.error("[DIMSE] Expose AE stopped: %s", exc)
            _shutdown_requested.set()
            raise RuntimeError("Expose AE failed to start") from exc
        if expose_server is None:
            logging.error(
                "[FATAL] Expose AE did not start on %s:%d",
                args.bridge_host,
                args.expose_port,
            )
            raise RuntimeError("Expose AE failed to start")
        logging.info("[DIMSE] Expose AE listening (bound synchronously)")

    # Bridge: register signal handlers for graceful shutdown
    signal.signal(signal.SIGTERM, _signal_handler)
    signal.signal(signal.SIGINT, _signal_handler)
    # Windows: Ctrl+Break - graceful shutdown (SIGBREAK)
    if hasattr(signal, "SIGBREAK"):
        signal.signal(signal.SIGBREAK, _signal_handler)

    return ae, expose_ae, handlers


def _start_main_listener(ae, host, port, handlers):
    """Start the blocking DIMSE listener unless shutdown has already begun.

    Returns True when the listener was started, False when it was skipped.

    A signal that arrives after handler registration but before this point has
    already fired the shutdown monitor: it called `ae.shutdown()` while no
    server was registered, so it shut down nothing and the monitor thread is
    gone. pynetdicom 3.0.4 only stops servers that exist when `shutdown()` runs
    (ae.py), so starting a blocking listener now would serve connections with
    every worker already exiting and nothing left to stop it.
    """
    if _shutdown_requested.is_set():
        logging.warning(
            "[DIMSE] Shutdown requested before the listener started - not "
            "starting the blocking server"
        )
        return False
    ae.start_server((host, port), block=True, evt_handlers=handlers)
    return True


# ---------------------------------------------------------------------------
# Main entry point
# ---------------------------------------------------------------------------
def main():
    # - Windows: disable Quick Edit mode (console Mark mode) -
    # On Windows, clicking in a console window pauses ALL output
    # (ENABLE_QUICK_EDIT_MODE). PyInstaller .exe has no Properties dialog
    # to disable it manually, so we do it programmatically at startup.
    # Without this, a single accidental click freezes the bridge.
    if sys.platform == "win32" and sys.stdout is not None:
        try:
            kernel32 = ctypes.windll.kernel32
            ENABLE_QUICK_EDIT_MODE = 0x0040
            ENABLE_EXTENDED_FLAGS = 0x0080
            STD_INPUT_HANDLE = -10
            handle = kernel32.GetStdHandle(STD_INPUT_HANDLE)
            mode = ctypes.c_uint32()
            if kernel32.GetConsoleMode(handle, ctypes.byref(mode)):
                new_mode = (
                    mode.value & ~ENABLE_QUICK_EDIT_MODE
                ) | ENABLE_EXTENDED_FLAGS
                kernel32.SetConsoleMode(handle, new_mode)
        except Exception:
            pass  # Not a console (redirected output, no-pty, etc.)

    cli = _parse_args()

    # CONFIG-DISCIPLINE: config file is the sole source of settings.
    if not os.path.exists(cli.config):
        logging.basicConfig(level=logging.INFO)
        logging.error("Config file not found: %s", cli.config)
        sys.exit(1)

    cfg = ConfParser(cli.config)

    # Validate before populating - fail fast on bad config.
    try:
        _validate_config(cfg)
    except ValueError as e:
        logging.basicConfig(level=logging.INFO)
        logging.error("%s", e)
        logging.debug("Config validation traceback:", exc_info=True)
        sys.exit(1)

    args = _populate_args(cfg)

    # - Resolve relative paths against config file directory -
    # Same as nginx: all relative paths in config are relative to the
    # config file, NOT the CWD. Makes the entire folder portable.
    _config_dir = os.path.dirname(os.path.abspath(cli.config))
    # peers_file and printers_yaml are read by the C-MOVE peer lookup and the
    # print registry; resolved from the CWD they point nowhere under a service
    # manager, and both lookups then silently return nothing.
    _path_keys = [
        "log_file",
        "sop_registry",
        "sop_index_dir",
        "outbox_dir",
        "peers_file",
        "printers_yaml",
    ]
    for key in _path_keys:
        val = getattr(args, key, None)
        if val and not os.path.isabs(val):
            setattr(args, key, os.path.join(_config_dir, val))

    # The patient-id masking key lives beside the outbox: the same directory
    # the data it labels is written to, so moving the outbox moves the
    # correlation with it. Set before the first log line that masks an id.
    set_mask_key_dir(os.path.join(args.outbox_dir, "forward"))

    # Bridge: initialize logging before any output
    _setup_logging(args.log_level, args.log_file)

    # Startup WARN: if worst-case association retry time (attempts x
    # outbound_acse_timeout) reaches into the C-MOVE poll budget, the reactor
    # could hit 0xB000 before a job finishes its association attempts. The
    # standard (PS3.8 9.1.4 Note 2) gives no retry-count guidance, so surface
    # the risk at config load - not at 0xB000 time.
    _retry_total = args.outbound_assoc_attempts * args.outbound_acse_timeout
    if args.move_poll_timeout and _retry_total >= args.move_poll_timeout:
        logging.warning(
            "[CONFIG-WARN] dimse.outbound_assoc_attempts=%d x "
            "outbound_acse_timeout=%d = %ds reaches into "
            "move_poll_timeout=%ds - a wedged target could exhaust the "
            "C-MOVE poll budget across association retries (0xB000 before "
            "delivery). Tune the attempts/timeouts down if this bites.",
            args.outbound_assoc_attempts,
            args.outbound_acse_timeout,
            _retry_total,
            args.move_poll_timeout,
        )

    # Bridge: load SOP class registry. A registry file that exists but yields
    # no usable entry is a configuration error, not a reason to fall back to
    # the built-ins (which would re-enable a class the file disables), so it
    # stops startup - with the operator-facing reason, not a traceback.
    try:
        sop_registry = _load_sop_registry(args.sop_registry)
    except RegistryConfigError as exc:
        logging.error("[STARTUP] %s", exc)
        sys.exit(1)

    # - Duplicate-instance and port checks BEFORE any component starts -
    # `_init_components` calls `move_jobs.recover_in_progress_jobs()`, which
    # resets every in-progress C-MOVE job in the shared database back to
    # pending. A second instance would therefore steal the live first
    # instance's running jobs and only afterwards discover that the ports are
    # taken - the first instance's workers then re-claim the same jobs and
    # both C-STORE them. Refusing before that write is what keeps the guard
    # free of side effects.
    _check_port_available(args.http_port, args.http_print_bind, "metrics HTTP")
    _check_port_available(args.bridge_port, args.bridge_host, "DIMSE")
    # The QA (expose) listener is a third bind of the same shape. Without this
    # a second instance sharing expose_port passed every pre-check, reset the
    # live instance's in-progress C-MOVE jobs in _init_components, and only
    # then lost its QA-AE thread - the same ordering hazard the two checks
    # above exist to prevent.
    #
    # The probe mirrors the START condition: with `qa_url` empty the QA AE is
    # never constructed and never binds the port, so a port held by an
    # unrelated process must not abort startup for a listener that is not
    # going to exist.
    if _qa_port_will_bind(args):
        _check_port_available(args.expose_port, args.bridge_host, "DIMSE QA")
    _check_dimse_unique(args.bridge_host, args.bridge_port, args.ae_title)

    # PID file: `/var/run/clbridge-{port}.pid` on Linux, next to the script
    # elsewhere, falling back to the script directory when the system
    # location is not writable. Never fatal on a write error - see
    # `_acquire_pid_file`. Named by DIMSE port so multiple bridge instances
    # on the same machine don't clash.
    _pid_path = _acquire_pid_file(args.bridge_port)
    if _pid_path:
        set_pid_path(_pid_path)

    # Exclusive STARTUP ownership, taken before any component touches the
    # database and held for the life of the process. The PID file above only
    # records; this is what makes two concurrent starts impossible.
    if not _acquire_startup_lock(args.bridge_port):
        sys.exit(1)

    # Ownership of the STATE DIRECTORY, which is a different question from
    # ownership of the DIMSE port: two instances may take different ports and
    # still share `sop_index_dir`, and `_init_components` below resets
    # in-progress C-MOVE jobs in the shared database. Taken before that call,
    # for the same reason the port lock is.
    if not _acquire_state_lock(os.path.dirname(args.sop_index_dir) or "."):
        sys.exit(1)

    # initialize components
    sop_index, move_jobs, printer_registry, driver_registry = _init_components(args)

    # - Startup summary (INFO: key params; DEBUG: tuning) -
    logging.info("clbridge v%s", VERSION)
    logging.info("[CONFIG] file: %s", cli.config)
    logging.info(
        "[DIMSE] %s:%d AE=%s", args.bridge_host, args.bridge_port, args.ae_title
    )
    logging.info("[DICOMWEB] %s", args.clarus_url)
    logging.info("[OUTBOX] dir=%s cleanup=%s", args.outbox_dir, args.outbox_cleanup)
    # The patient-id masking key is a SECRET that lives on this host's file
    # system: an operator who does not know it exists cannot back it up, and
    # restoring an outbox without it silently breaks the correlation between
    # old and new log tokens. Named here, at startup, next to the directory
    # it sits in.
    logging.info(
        "[MASK] patient-id key: %s",
        os.path.join(args.outbox_dir, "forward", ".patient_id_mask.key"),
    )
    logging.info("[SOP-INDEX] dir=%s", args.sop_index_dir)
    logging.info("[METRICS] %s:%d", args.http_print_bind, args.http_port)
    logging.info(
        "[COERCION] fix_patient_id=%s fix_patient_name=%s id_prefix=%s",
        args.fix_empty_patient_id,
        args.fix_empty_patient_name,
        args.bridge_id_prefix,
    )
    # - Tuning params (DEBUG only) -
    logging.debug(
        "[TUNING] c_find_max=%d c_move_workers=%d http_timeout=%ds "
        "stow_queue_size=%d max_assoc=%d",
        args.c_find_max_responses,
        args.c_move_workers,
        args.http_timeout,
        args.stow_queue_size,
        args.max_associations,
    )
    mx_cstore = getattr(args, "max_concurrent_cstore", None)
    logging.debug(
        "[TUNING] max_concurrent_cstore=%s",
        str(mx_cstore) if mx_cstore else "unlimited",
    )
    # - SOP registry info (DEBUG) -
    logging.debug("SOP registry: %s (%d classes)", args.sop_registry, len(sop_registry))
    mx_store = f"{args.max_store_mb} MB" if args.max_store_mb > 0 else "unlimited"
    logging.debug("C-STORE size limit: %s", mx_store)

    # start background services (HTTP server, workers, cleanup)
    #
    # This call starts NON-daemon threads - the HTTP server, the health
    # checker, the outbox and C-MOVE workers - and later steps can still raise
    # (opening commit_jobs.db, creating the forward queue). If one does, main()
    # exits with the exception while those threads keep the interpreter alive:
    # DIMSE never listens but /health keeps answering OK, so a liveness probe
    # never restarts the process. A failure here therefore exits HARD.
    try:
        (
            http_server,
            http_thread,
            cmove_thread,
            cleanup_thread,
            sop_cleanup_thread,
            outbox,
            outbox_workers,
            health_checker,
            commit_tracker,
            commit_thread,
            forward_outbox,
            forward_worker_thread,
        ) = _start_background_services(
            args,
            driver_registry,
            printer_registry,
            move_jobs,
            sop_index,
            sop_registry,
        )
    except Exception as e:
        logging.error("[FATAL] background services failed to start: %s", e)
        _shutdown_requested.set()
        os._exit(1)

    try:
        ae, expose_ae, handlers = _init_dimse_ae(
            args,
            sop_index,
            move_jobs,
            sop_registry,
            outbox,
            health_checker,
            commit_tracker,
            forward_outbox,
        )
    except BaseException:
        # A failure constructing the SCP AE / registering its handlers would
        # otherwise leave the already-started non-daemon background threads
        # (outbox / forward / commit workers) holding the interpreter: the
        # process hangs "alive but dead". Set the shutdown flag so the workers
        # drain and the HTTP server closes, then re-raise.
        _shutdown_requested.set()
        http_server.shutdown()
        raise

    logging.info("Waiting for DICOM connections...")

    try:
        # Bridge: start_server blocks, but signal handlers will trigger shutdown
        _start_main_listener(ae, args.bridge_host, args.bridge_port, handlers)
    except KeyboardInterrupt:
        # Bridge: Ctrl+C in terminal
        logging.info("KeyboardInterrupt received")
        _shutdown_requested.set()
    finally:
        # Bridge: graceful shutdown sequence
        logging.info("Shutting down DICOM server...")
        if not _shutdown_requested.is_set():
            _shutdown_requested.set()

        # Bridge: allow in-flight operations to complete (30s grace period)
        logging.info("Waiting up to 30s for in-flight operations to complete...")
        ae.shutdown()  # Idempotent - monitor may have already called it
        if expose_ae is not None:
            # The QA listener was bound synchronously in `_init_dimse_ae`; a
            # non-blocking server is closed through its own shutdown.
            try:
                expose_ae.shutdown()
            except Exception:
                pass
        logging.info("DICOM server stopped")

        # Bridge: stop HTTP server - before joining threads
        http_server.shutdown()
        logging.info("[HTTP] Bridge server stopped")

        # - stop the producers before draining their queues -
        # The outbox workers exit on `_shutdown_requested`, so joining them
        # FIRST lets each one push its tail batch. Draining and then closing
        # the queue while a worker was still alive made `mark_delivered` /
        # `mark_failed` run against a closed queue, which turned a delivered
        # instance into a logged error.
        _fwd = [forward_worker_thread] if forward_worker_thread is not None else []
        for t in list(outbox_workers) + _fwd:
            if t.is_alive():
                logging.info("[SHUTDOWN] Waiting for thread %s (up to 30s)...", t.name)
                t.join(timeout=30.0)
                if t.is_alive():
                    logging.warning("[SHUTDOWN] Thread %s did not stop in time", t.name)

        # Bridge: drain outbox (graceful shutdown), then close the queues.
        # The forward queue exists only with `[forward] enabled=true`; the
        # default leaves it None and an unguarded close aborts the whole
        # shutdown sequence on the way out.
        _drain_outbox(outbox)
        if forward_outbox is not None:
            forward_outbox.close()

        # Stop the async Storage Commitment resolver.
        commit_tracker.close()

        # - join the remaining background threads -
        # Join C-MOVE workers FIRST - they use move_jobs DB which must stay open.
        _all_threads = [
            cmove_thread,
            cleanup_thread,
            sop_cleanup_thread,
            http_thread,
            commit_thread,
        ]
        for t in _all_threads:
            if t.is_alive():
                logging.info("[SHUTDOWN] Waiting for thread %s (up to 30s)...", t.name)
                t.join(timeout=30.0)
                if t.is_alive():
                    logging.warning("[SHUTDOWN] Thread %s did not stop in time", t.name)

        # Bridge: cleanup resources AFTER threads are done
        sop_index.close()
        move_jobs.close()

        # clean up PID file in normal shutdown sequence
        # (NOT in signal handler - unsafe on Windows)
        if _pid_path and os.path.exists(_pid_path):
            try:
                os.unlink(_pid_path)
                logging.info("Removed PID file %s", _pid_path)
            except OSError:
                pass

        logging.info("Bridge shutdown complete")


if __name__ == "__main__":
    main()
