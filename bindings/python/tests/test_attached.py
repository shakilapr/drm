"""Attached shared-memory endpoints via the Python facade (Phase 2).

REQ: REQ-CORE-107, REQ-CORE-103, REQ-CORE-040.
"""

from __future__ import annotations

import os
import tempfile

import pytest

from drm import AttachedConfig, AttachedConsumer, AttachedPublisher, DrmError


def _config(handle: int, lock_dir: str) -> AttachedConfig:
    return AttachedConfig(
        segment_name=f"/drm.py.attached.{os.getpid()}.{handle}",
        topic_name="drm/attached/py",
        lock_dir=lock_dir,
        schema_hash=b"\x03" * 16,
        layout_hash=b"\x05" * 16,
        topic_handle=handle,
        sample_max=16,
        depth=3,
        pool=5,
        overflow_policy=1,
        timeout_ms=1000,
        slot_align=8,
        consumer_count=1,
        required_count=1,
        diagnostic_count=0,
    )


def test_attached_publish_read_and_reject_gate() -> None:
    try:
        lock_dir = tempfile.mkdtemp(prefix="drm-py-attached-")
        cfg = _config(71, lock_dir)
        with AttachedPublisher(cfg) as pub, AttachedConsumer(cfg) as con:
            for n in range(3):
                payload = n.to_bytes(8, "little") + bytes(8)
                assert pub.publish(payload) == n
            # Fourth publish would retire seq 0; required consumer has not acked.
            with pytest.raises(DrmError):
                pub.publish((3).to_bytes(8, "little") + bytes(8))
            # Sequential read copies and acks seq 0, unblocking the publisher.
            nxt = con.next()
            assert nxt is not None
            assert bytes(nxt) == (0).to_bytes(8, "little") + bytes(8)
            assert pub.publish((3).to_bytes(8, "little") + bytes(8)) == 3
            latest = con.latest()
            assert latest is not None
            assert bytes(latest) == (3).to_bytes(8, "little") + bytes(8)
    except DrmError as exc:
        if "shared library not found" in str(exc):
            pytest.skip(str(exc))
        raise
