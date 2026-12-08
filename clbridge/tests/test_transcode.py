# Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.
# pyright: reportAttributeAccessIssue=false, reportCallIssue=false

"""Unit tests for _pick_refetch_ts - the EVRLE-only refetch target (0712).

The refetch target is the standard Default (D) transfer syntax Explicit VR
Little Endian (PS3.18 8.7.3.1 Table 8.7.3-2), requested only when the viewer
accepted EVRLE for the class. IVRLE and EVRBE are banned over Web Services
(PS3.18 8.7.3), so they are never requested. The invented JSON-CAPS source
of candidate syntaxes is gone: the bridge never reads GET /dicomweb for
transfer-syntax capabilities, so EVRLE is the only candidate.

This file replaces the former caps-intersection tests (the helper picked the
refetch target against a server caps list, which no longer exists).
"""

from clean_code.handlers.cmove import _pick_refetch_ts
from pydicom.uid import (
    ExplicitVRLittleEndian,
    ImplicitVRLittleEndian,
    JPEG2000Lossless,
    JPEGLSLossless,
)

EVRLE = ExplicitVRLittleEndian
IVRLE = ImplicitVRLittleEndian


class TestPickRefetchTs:

    def test_evrle_chosen_without_caps(self):
        """EVRLE is the sole candidate: accepted EVRLE -> EVRLE, regardless of
        any (now removed) server caps list."""
        assert _pick_refetch_ts({EVRLE}) == EVRLE

    def test_ivrle_never_requested(self):
        """IVRLE is banned over Web Services (PS3.18 8.7.3): even when the
        viewer accepted only IVRLE there is no deliverable form."""
        assert _pick_refetch_ts({IVRLE}) == ""

    def test_compressed_only_never_requested(self):
        """A compressed-only accepted set has no uncompressed deliverable form
        (the bridge never refetches to a compressed transfer syntax)."""
        assert _pick_refetch_ts({JPEG2000Lossless}) == ""

    def test_empty_accepted_returns_empty(self):
        """No accepted TS for the class -> ''."""
        assert _pick_refetch_ts(set()) == ""

    def test_accepts_single_string_form(self):
        """The accepted set may arrive as a string."""
        assert _pick_refetch_ts(EVRLE) == EVRLE

    def test_accepts_list_form(self):
        """The accepted set may arrive as a list."""
        assert _pick_refetch_ts([EVRLE, JPEGLSLossless]) == EVRLE

    def test_accepts_none(self):
        """None (no accepted map entry) -> ''."""
        assert _pick_refetch_ts(None) == ""
