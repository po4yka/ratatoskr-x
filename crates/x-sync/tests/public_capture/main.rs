//! The public capture worker: resolve, retry, publish the owner-scoped source, report once
//! (XR-021 CONTRACTS.md S10 CD2, CD5, CD6).

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

mod limits;
mod outcomes;
mod removal;
mod retry;
mod support;

/// The explicit lane must never read a table that another tenant's sync writes.
#[test]
fn the_explicit_lane_never_reads_account_keyed_tables() {
    for source in [
        include_str!("../../src/public_capture.rs"),
        include_str!("../../src/explicit_intake.rs"),
        include_str!("../../src/explicit_sources.rs"),
    ] {
        for table in ["posts", "users", "accounts", "bookmarks", "social_sources"] {
            assert!(
                !source.contains(&format!("x_archive.{table}")),
                "the explicit lane must not read x_archive.{table}"
            );
        }
    }
}
