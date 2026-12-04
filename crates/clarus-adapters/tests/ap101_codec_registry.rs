// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! ap101 gate: the WADO frame-dispatch registry lookup for the three JPEG XL
//! transfer syntaxes is zero-allocation.
//!
//! `wado_pure::transcode_frame_to_evrle` calls `CodecRegistry::get` for the
//! stored syntax before any decode work, so the lookup runs on the hot
//! `/frames/{n}` path. A `&str` key hashes and compares without allocating,
//! and the JXL UIDs hit the exact-match arm (the `supported_source_ts` scan is
//! never reached), so a successful dispatch must cost nothing. The decoder's
//! own heap work sits inside the already-bounded `TranscodePool` permit and is
//! exempt from this gate by design.

#![cfg(feature = "transcode")]

use clarus_adapters::codec::{CodecRegistry, ts_uid};
use ferrite_testkit::heap::TestAllocator;

#[global_allocator]
static ALLOC: TestAllocator = TestAllocator::new();

/// Run `f` in a measured window; returns (zero-alloc?, result).
fn zero_env<F, R>(f: F) -> (bool, R)
where
    F: FnOnce() -> R,
{
    ALLOC.set_enabled(false);
    ALLOC.reset();
    ALLOC.set_enabled(true);
    let before = ALLOC.snapshot();
    let result = f();
    let after = ALLOC.snapshot();
    ALLOC.set_enabled(false);
    (before == after, result)
}

#[test]
fn jxl_dispatch_lookup_allocates_zero_bytes() {
    // Registry construction is OUTSIDE the window: it registers every codec
    // and is not part of the per-frame dispatch being measured.
    let registry = CodecRegistry::default();
    let (zero, hit) = zero_env(|| {
        (
            registry.get(ts_uid::JXL_LOSSLESS),
            registry.get(ts_uid::JXL_JPEG_RECOMPRESSION),
            registry.get(ts_uid::JXL),
        )
    });
    assert!(zero, "the JXL dispatch lookup must be zero-allocation");
    let (a, b, c) = hit;
    assert!(
        a.is_some() && b.is_some() && c.is_some(),
        "all three JXL wrappers must be registered in the transcode build"
    );
}
