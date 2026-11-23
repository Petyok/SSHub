//! Recovery rules (plan 2.3 A4): the derivation vector and phrase checks live in `recovery/crypto.rs`; each rule
//! test below runs the matrix rows that pin it (`vectors/authority-matrix.json`).

mod crypto;
mod use_flow;

use super::authority::matrix::run_named;

#[test]
fn recovery_phrase_never_stronger_than_stolen_device() {
    run_named("recovery_added_device_is_junior_and_a_sibling_cuts_it");
    run_named("recovery_cut_needs_the_target_head_at_last_seq");
    run_named("junior_device_cannot_cut_its_senior_sibling");
}

#[test]
fn recovery_reject_voids_cut() {
    run_named("recovery_reject_voids_the_cut_and_restores_the_voided_ops");
}

#[test]
fn recovery_reject_restores_voided_ops() {
    run_named("recovery_reject_voids_the_cut_and_restores_the_voided_ops");
    run_named("a_voided_cut_restores_what_it_voided");
}

#[test]
fn recovery_cut_needs_target_head_at_last_seq() {
    run_named("recovery_cut_needs_the_target_head_at_last_seq");
}

#[test]
fn recovery_registered_by_cut_device_dies() {
    run_named("recovery_registered_by_a_cut_device_dies_with_it");
}

#[test]
fn recovery_added_device_is_junior_and_sibling_cuts_it() {
    run_named("recovery_added_device_is_junior_and_a_sibling_cuts_it");
}

#[test]
fn admin_recovery_device_is_writer_until_k_eff() {
    run_named("admin_recovery_device_is_writer_until_k_eff");
    run_named("owner_recovery_device_is_restored_at_once_without_another_admin");
}

#[test]
fn concurrent_registrations() {
    run_named("concurrent_recovery_registrations_senior_registrar_wins");
    run_named("concurrent_recovery_registrations_of_equal_rank_are_both_void");
}

#[test]
fn use_burns_phrase() {
    run_named("use_burns_the_phrase_the_recovery_device_is_cut");
}

#[test]
fn recovery_counts_toward_caps() {
    run_named("recovery_counts_toward_the_member_device_cap");
}

#[test]
fn argon2_profile_checked_against_constant() {
    run_named("argon2_profile_other_than_the_constant_is_void");
    run_named("argon2_profile_of_the_constant_is_applied");
}
