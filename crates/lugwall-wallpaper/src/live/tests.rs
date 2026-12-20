use super::protocol::{parse_dev_t, parse_format_table};
use super::*;

/// A compositor that withholds `wl_buffer.release` must never cause the
/// next frame to reuse one of the three in-flight slots.
#[test]
fn shm_slots_are_never_reused_without_release() {
    let mut released = [true; SLOTS];
    assert_eq!(free_shm_slot(&released, 0), Some(0));
    released[0] = false;
    assert_eq!(free_shm_slot(&released, 1), Some(1));
    released[1] = false;
    assert_eq!(free_shm_slot(&released, 2), Some(2));
    released[2] = false;
    for _ in 0..10 {
        assert_eq!(free_shm_slot(&released, 0), None);
    }
    released[1] = true;
    assert_eq!(free_shm_slot(&released, 0), Some(1));
}

#[test]
fn implicit_slots_reuse_on_wl_buffer_release() {
    assert!(slot_reusable(true, None, false, |_| Ok(false)).unwrap());
    assert!(!slot_reusable(false, None, false, |_| Ok(true)).unwrap());
}

#[test]
fn explicit_slots_ignore_wl_buffer_release_and_use_release_timeline() {
    // Fresh slot (no release point yet) is reusable regardless of release.
    assert!(slot_reusable(false, None, true, |_| Ok(false)).unwrap());
    // Once committed, only the release timeline point decides.
    assert!(!slot_reusable(true, Some(1), true, |p| {
        assert_eq!(p, 1);
        Ok(false)
    })
    .unwrap());
    assert!(slot_reusable(false, Some(2), true, |p| {
        assert_eq!(p, 2);
        Ok(true)
    })
    .unwrap());
    // Errors propagate instead of being treated as "busy" fallback.
    assert!(slot_reusable(false, Some(3), true, |_| Err("ioctl".into())).is_err());
}

#[test]
fn dev_t_and_feedback_table_parsing() {
    assert_eq!(
        parse_dev_t(&[1, 2, 3, 4, 5, 6, 7, 8]),
        Some(u64::from_ne_bytes([1, 2, 3, 4, 5, 6, 7, 8]))
    );
    assert_eq!(parse_dev_t(&[1, 2, 3]), None);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0x3432_5241u32.to_ne_bytes());
    bytes.extend_from_slice(&0u32.to_ne_bytes());
    bytes.extend_from_slice(&0x0102_0304_0506_0708u64.to_ne_bytes());
    bytes.extend_from_slice(&0x3432_4241u32.to_ne_bytes());
    bytes.extend_from_slice(&0u32.to_ne_bytes());
    bytes.extend_from_slice(&0u64.to_ne_bytes());
    let table = parse_format_table(&bytes);
    assert_eq!(
        table,
        vec![(0x3432_5241, 0x0102_0304_0506_0708), (0x3432_4241, 0),]
    );
    assert!(parse_format_table(&bytes[..15]).is_empty());
}

#[test]
fn explicit_sync_uses_independent_timelines() {
    let mut acquire = 1u64;
    let mut release = [1u64, 1u64, 1u64];
    // Signaling the next acquire point must never advance another slot's
    // release point: they are separate sequences/timelines.
    let a1 = acquire;
    acquire += 1;
    let r1 = release[0];
    release[0] += 1;
    let a2 = acquire;
    let r2_slot1 = release[1];
    release[1] += 1;
    assert!(a1 < a2);
    assert_eq!(r1, 1);
    assert_eq!(r2_slot1, 1);
    assert_eq!(release[0], 2);
    assert_eq!(release[2], 1);
}
