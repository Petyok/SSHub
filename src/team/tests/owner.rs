//! Owner rules (plan 2.3 A3): each test runs the matrix rows that pin the rule, so the rule and the
//! matrix cannot drift. The rows live in `vectors/authority-matrix.json`.

use super::authority::matrix::run_named;

#[test]
fn owner_senior_device_wins() {
    run_named("senior_owner_device_cuts_the_junior_one");
    run_named("junior_owner_device_cannot_cut_the_senior_one");
}

#[test]
fn transfer_rebases_old_owner_to_admin() {
    run_named("owner_transfer_makes_the_old_owner_an_admin");
    run_named("old_owner_cannot_cut_the_new_owner_but_the_new_owner_cuts_him");
}

#[test]
fn cancel_valid_iff_seq_above_seen() {
    run_named("cancel_not_above_the_seen_seq_is_void");
    run_named("a_valid_cancel_voids_the_propose_and_its_confirm");
}

#[test]
fn thief_that_keeps_cancelling_blocks() {
    run_named("thief_that_keeps_cancelling_blocks_every_deposition");
}

#[test]
fn deposition_reverted_by_later_cancel() {
    run_named("deposition_reverted_by_later_cancel");
}

#[test]
fn majority_needs_two_other_admins() {
    run_named("majority_transfer_needs_two_other_admins");
    run_named("majority_transfer_applies_with_two_other_admins");
}

/// The deposed owner's device (now an admin) cancels with a seq above the one the proposal saw: the cancel is valid
/// and the deposition is reverted (design.md 4.3, "a deposition can be reverted by any later Cancel"). The CLI must
/// not refuse it for the signer's current role: validity is decided by `owner_seen` alone.
#[test]
fn deposed_owner_device_cancels_after_the_deposition() {
    run_named("deposition_reverted_by_later_cancel");
}
