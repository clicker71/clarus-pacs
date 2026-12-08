# Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

"""0712 Stage 3: drain handoff - bounded in-memory dequeue fast-path.

The outbox writes each blob durably to disk and then hands the serialized
bytes to a bounded cache (sop_uid -> (ds, bytes)). dequeue() pops the cache
and returns those bytes without re-reading + re-parsing the blob. These tests
prove the fast-path is byte-identical to the disk blob, falls back to disk on
a miss, stays bounded, and never outlives the item.
"""

import builtins

import pytest
from clean_code.outbox import OutboxQueue
from pydicom import Dataset
from pydicom.dataset import FileMetaDataset
from pydicom.uid import ImplicitVRLittleEndian


@pytest.fixture
def outbox(tmp_path):
    """A fresh OutboxQueue rooted in a per-test temp directory."""
    oq = OutboxQueue(outbox_dir=str(tmp_path))
    yield oq
    oq.close()


def _make_dataset(sop_uid):
    """A minimal dataset with valid file_meta so dcmwrite accepts it."""
    ds = Dataset()
    ds.SOPInstanceUID = sop_uid
    ds.PatientName = "Test^Patient"
    ds.StudyInstanceUID = "1.2.840.10008.5.1.4.1.1.2." + sop_uid[-3:]
    ds.SeriesInstanceUID = "1.2.840.10008.5.1.4.1.1.3." + sop_uid[-3:]
    ds.file_meta = FileMetaDataset()
    ds.file_meta.MediaStorageSOPClassUID = "1.2.840.10008.5.1.4.1.1.7"
    ds.file_meta.MediaStorageSOPInstanceUID = sop_uid
    ds.file_meta.TransferSyntaxUID = ImplicitVRLittleEndian
    return ds


def _blob_path(oq, sop_uid):
    """The on-disk blob path for an enqueued (pending) SOP."""
    return oq._dcm_path(oq._pending, sop_uid)


class TestDrainHandoff:
    """The dequeue fast-path is an optimization, never a correctness path."""

    def test_enqueue_dequeue_returns_cached_bytes_without_disk_read(
        self, outbox, monkeypatch
    ):
        """dequeue returns the exact bytes enqueue serialized, parsing the
        header from those bytes WITHOUT re-opening the blob on disk - the
        cache fast-path skips only the disk read, not the header parse."""
        uid = "1.2.840.10008.5.1.4.1.1.2.999"
        ds = _make_dataset(uid)
        assert outbox.enqueue(ds) is True

        # The disk blob is the durability source of truth: read it now, before
        # the read path is disabled, as the expected value.
        expected = open(_blob_path(outbox, uid), "rb").read()

        # The fast-path must not re-open the blob on disk; it parses the
        # header from the cached bytes (dcmread over an io.BytesIO), so only
        # the file-open path is disabled here.
        real_open = builtins.open

        def _patched_open(file, *args, **kwargs):
            if isinstance(file, str) and file.endswith(".dcm"):
                raise AssertionError("dequeue must not re-open the blob on disk")
            return real_open(file, *args, **kwargs)

        monkeypatch.setattr("builtins.open", _patched_open)

        sop_uid, ds_out, _blob, raw_bytes = outbox.dequeue()
        assert sop_uid == uid
        assert ds_out is not None
        assert str(ds_out.SOPInstanceUID) == uid, "header parse must yield the UID"
        assert raw_bytes == expected, "cached bytes must equal the durable blob"

    def test_miss_falls_back_to_disk(self, outbox, tmp_path):
        """A fresh queue over the same dir has an empty cache -> disk path."""
        uid = "1.2.840.10008.5.1.4.1.1.2.998"
        ds = _make_dataset(uid)
        assert outbox.enqueue(ds) is True
        expected = open(_blob_path(outbox, uid), "rb").read()

        # New process view: same directory, empty cache (restart path).
        fresh = OutboxQueue(outbox_dir=str(tmp_path))
        try:
            sop_uid, ds_out, _blob, raw_bytes = fresh.dequeue()
            assert sop_uid == uid
            assert raw_bytes == expected, "disk fallback must yield the same bytes"
        finally:
            fresh.close()

    def test_cache_bound_evicts_oldest(self, outbox, monkeypatch):
        """Overflow evicts the oldest entry, so memory stays capped."""
        from clean_code import outbox as outbox_mod

        monkeypatch.setattr(outbox_mod, "_DRAIN_CACHE_CAP", 3)
        for i in range(4):
            outbox._cache_put("uid-%d" % i, b"x")

        assert len(outbox._drain_cache) == 3
        assert "uid-0" not in outbox._drain_cache  # oldest evicted
        assert "uid-1" in outbox._drain_cache
        assert "uid-3" in outbox._drain_cache

    def test_cache_byte_cap_evicts_oldest(self, outbox, monkeypatch):
        """The byte ceiling evicts the oldest entry until the total fits."""
        from clean_code import outbox as outbox_mod

        # Slots are not the limiter here; the byte cap is.
        monkeypatch.setattr(outbox_mod, "_DRAIN_CACHE_CAP", 1000)
        monkeypatch.setattr(outbox_mod, "_DRAIN_CACHE_BYTES", 10)

        outbox._cache_put("uid-0", b"0123456789")  # 10 bytes -> exactly at cap
        assert "uid-0" in outbox._drain_cache
        outbox._cache_put("uid-1", b"abcdefghij")  # 10 bytes -> 20 > 10
        assert "uid-0" not in outbox._drain_cache, "oldest must be evicted"
        assert "uid-1" in outbox._drain_cache
        assert outbox._drain_cache_bytes == 10

    def test_deliver_and_fail_pop_cache(self, outbox):
        """A delivered or failed SOP no longer sits in the cache."""
        uid1 = "1.2.840.10008.5.1.4.1.1.2.997"
        assert outbox.enqueue(_make_dataset(uid1)) is True
        assert uid1 in outbox._drain_cache
        outbox.mark_delivered(uid1)
        assert uid1 not in outbox._drain_cache

        uid2 = "1.2.840.10008.5.1.4.1.1.2.996"
        assert outbox.enqueue(_make_dataset(uid2)) is True
        assert uid2 in outbox._drain_cache
        outbox.mark_failed(uid2, "test failure")
        assert uid2 not in outbox._drain_cache
