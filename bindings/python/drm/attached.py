"""Attached shared-memory endpoints for the DRM Python binding.

Pure-ctypes wrapper over the `drm-ffi` cdylib's attached data path: real
shared-memory segments opened via `drm_attached_open_configured`, with typed
generated node facades calling `publish`/`latest`. Reads are owned copies
(`AttachedCopy`) so no Python-visible object references shared memory.

REQ: REQ-CORE-107, REQ-CORE-103, REQ-BIND-015.
"""

from __future__ import annotations

import ctypes
import os
import platform
from dataclasses import dataclass
from pathlib import Path

from ._native import DrmError, GapError

_REPO = Path(__file__).resolve().parents[3]
_SO_NAMES = {"Linux": "libdrm_ffi.so", "Darwin": "libdrm_ffi.dylib", "Windows": "drm_ffi.dll"}
_DRM_OK = 0
_DRM_ERR_NO_SAMPLE = -12
_DRM_ERR_GAP = -6


class _BorrowView(ctypes.Structure):
    _fields_ = [
        ("data", ctypes.c_void_p),
        ("len", ctypes.c_size_t),
        ("sequence", ctypes.c_uint64),
        ("token", ctypes.c_uint32),
    ]


@dataclass
class AttachedConfig:
    """Both sides' shared segment expectation. REQ: REQ-CORE-107."""

    segment_name: str
    topic_name: str
    lock_dir: str
    schema_hash: bytes
    layout_hash: bytes
    topic_handle: int
    sample_max: int
    depth: int
    pool: int
    overflow_policy: int = 0
    timeout_ms: int = 1000
    slot_align: int = 8
    consumer_count: int = 1
    required_count: int = 0
    diagnostic_count: int = 0


def _find_library() -> Path:
    env = os.environ.get("DRM_FFI_LIB")
    if env:
        path = Path(env)
        if not path.is_file():
            raise DrmError(f"DRM_FFI_LIB does not exist: {path}")
        return path
    name = _SO_NAMES.get(platform.system(), "libdrm_ffi.so")
    for profile in ("debug", "release"):
        path = _REPO / "target" / profile / name
        if path.is_file():
            return path
    raise DrmError("drm_ffi shared library not found (set DRM_FFI_LIB or build drm-ffi)")


_LIB: ctypes.CDLL | None = None


def _lib() -> ctypes.CDLL:
    global _LIB
    if _LIB is not None:
        return _LIB
    lib = ctypes.CDLL(str(_find_library()))
    u8p = ctypes.POINTER(ctypes.c_uint8)
    pp = ctypes.POINTER(ctypes.c_void_p)
    lib.drm_attached_open_configured.restype = ctypes.c_int32
    lib.drm_attached_open_configured.argtypes = [
        ctypes.c_char_p,
        ctypes.c_char_p,
        ctypes.c_char_p,
        u8p,
        u8p,
        ctypes.c_uint32,
        ctypes.c_uint64,
        ctypes.c_uint64,
        ctypes.c_uint64,
        ctypes.c_uint8,
        ctypes.c_uint8,
        ctypes.c_uint64,
        ctypes.c_uint64,
        ctypes.c_uint32,
        ctypes.c_uint32,
        ctypes.c_uint32,
        ctypes.c_uint32,
        pp,
    ]
    lib.drm_attached_close.restype = ctypes.c_int32
    lib.drm_attached_close.argtypes = [ctypes.c_void_p]
    lib.drm_attached_publish.restype = ctypes.c_int32
    lib.drm_attached_publish.argtypes = [
        ctypes.c_void_p,
        u8p,
        ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_uint64),
    ]
    lib.drm_attached_read_latest.restype = ctypes.c_int32
    lib.drm_attached_read_latest.argtypes = [
        ctypes.c_void_p,
        u8p,
        ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_size_t),
    ]
    lib.drm_attached_read_next.restype = ctypes.c_int32
    lib.drm_attached_read_next.argtypes = [
        ctypes.c_void_p,
        u8p,
        ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_size_t),
        ctypes.POINTER(ctypes.c_uint64),
    ]
    lib.drm_attached_borrow_latest.restype = ctypes.c_int32
    lib.drm_attached_borrow_latest.argtypes = [ctypes.c_void_p, ctypes.POINTER(_BorrowView)]
    lib.drm_attached_borrow_next.restype = ctypes.c_int32
    lib.drm_attached_borrow_next.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(_BorrowView),
        ctypes.POINTER(ctypes.c_uint64),
    ]
    lib.drm_attached_borrow_release.restype = ctypes.c_int32
    lib.drm_attached_borrow_release.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
    _LIB = lib
    return lib


def _check(code: int) -> None:
    if code == _DRM_OK:
        return
    raise DrmError(f"drm attached error {code}")


def _open(cfg: AttachedConfig, mode: int, record_index: int) -> ctypes.c_void_p:
    lib = _lib()
    schema = (ctypes.c_uint8 * 16).from_buffer_copy(bytes(cfg.schema_hash).ljust(16, b"\0")[:16])
    layout = (ctypes.c_uint8 * 16).from_buffer_copy(bytes(cfg.layout_hash).ljust(16, b"\0")[:16])
    handle = ctypes.c_void_p()
    code = lib.drm_attached_open_configured(
        cfg.segment_name.encode(),
        cfg.topic_name.encode(),
        cfg.lock_dir.encode(),
        schema,
        layout,
        cfg.topic_handle,
        cfg.sample_max,
        cfg.depth,
        cfg.pool,
        cfg.overflow_policy,
        mode,
        cfg.timeout_ms,
        cfg.slot_align,
        cfg.consumer_count,
        cfg.required_count,
        cfg.diagnostic_count,
        record_index,
        ctypes.byref(handle),
    )
    _check(code)
    return handle


class AttachedCopy:
    """Owned attached read result (application memory). REQ: REQ-BIND-015."""

    __slots__ = ("_data",)

    def __init__(self, data: bytes) -> None:
        self._data = bytes(data)

    def bytes(self) -> bytes:
        return self._data

    def __bytes__(self) -> bytes:
        return self._data

    def __len__(self) -> int:
        return len(self._data)

    def __repr__(self) -> str:
        return f"AttachedCopy(len={len(self._data)})"


class AttachedPublisher:
    """Owned attached publisher endpoint; a context manager. REQ: REQ-CORE-107."""

    def __init__(self, cfg: AttachedConfig) -> None:
        self._cfg = cfg
        self._handle: ctypes.c_void_p | None = _open(cfg, 1, 0)

    def publish(self, data: bytes) -> int:
        if self._handle is None:
            raise DrmError("attached publisher is closed")
        payload = bytes(data)
        buf = (ctypes.c_uint8 * max(1, len(payload))).from_buffer_copy(payload or b"\0")
        seq = ctypes.c_uint64()
        code = _lib().drm_attached_publish(
            self._handle, buf, len(payload), ctypes.byref(seq)
        )
        _check(code)
        return int(seq.value)

    def close(self) -> None:
        if self._handle is not None:
            _lib().drm_attached_close(self._handle)
            self._handle = None

    def __enter__(self) -> AttachedPublisher:
        return self

    def __exit__(self, *exc: object) -> bool:
        self.close()
        return False


class AttachedConsumer:
    """Owned-read attached consumer endpoint; a context manager. REQ: REQ-CORE-103."""

    def __init__(self, cfg: AttachedConfig, record_index: int = 0) -> None:
        self._cfg = cfg
        self._handle: ctypes.c_void_p | None = _open(cfg, 0, record_index)

    def _read(self, latest: bool) -> AttachedCopy | None:
        if self._handle is None:
            raise DrmError("attached consumer is closed")
        cap = max(1, int(self._cfg.sample_max))
        buf = (ctypes.c_uint8 * cap)()
        out_len = ctypes.c_size_t()
        missed = ctypes.c_uint64()
        lib = _lib()
        if latest:
            code = lib.drm_attached_read_latest(
                self._handle, buf, cap, ctypes.byref(out_len)
            )
        else:
            code = lib.drm_attached_read_next(
                self._handle, buf, cap, ctypes.byref(out_len), ctypes.byref(missed)
            )
        if code == _DRM_ERR_NO_SAMPLE:
            return None
        if code == _DRM_ERR_GAP:
            raise GapError(int(missed.value))
        _check(code)
        return AttachedCopy(bytes(buf[: int(out_len.value)]))

    def latest(self) -> AttachedCopy | None:
        return self._read(True)

    def next(self) -> AttachedCopy | None:
        return self._read(False)

    def close(self) -> None:
        if self._handle is not None:
            _lib().drm_attached_close(self._handle)
            self._handle = None

    def __enter__(self) -> AttachedConsumer:
        return self

    def __exit__(self, *exc: object) -> bool:
        self.close()
        return False
