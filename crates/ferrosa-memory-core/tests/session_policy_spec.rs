//! The one place a session decision is made, exercised as a specification.
//!
//! These are the cases decision D-14 names: identity, session, capability verb,
//! ownership, lease epoch and runtime, decided by rules rather than by an `if`
//! in whichever path happened to ask. Every refusal is asserted as carefully as
//! every grant, because a refusal that cannot be told from a failure is the bug
//! this seam exists to not have.

use ferrosa_memory_core::session_policy::{
    Refusal, Request, Runtime, Seat, Verb, Verdict, decide, ownership_reportable,
};
use uuid::Uuid;

const CURRENT_EPOCH: u64 = 7;

fn held(verbs: &[Verb]) -> std::collections::BTreeSet<Verb> {
    verbs.iter().copied().collect()
}

/// A device holding the seat at the epoch it names.
fn owner_request(verb: Verb) -> Request {
    let device = Uuid::now_v7();
    Request {
        device,
        session: Uuid::now_v7(),
        runtime: Runtime::Fmux,
        verb,
        held: held(&[Verb::Read, Verb::Write, Verb::Stop]),
        seat: Seat::Held(device),
        session_epoch: CURRENT_EPOCH,
        claimed_epoch: Some(CURRENT_EPOCH),
        acquires_seat: false,
    }
}

#[test]
fn reading_needs_the_capability_and_not_the_seat() {
    let mut request = owner_request(Verb::Read);
    request.seat = Seat::Held(Uuid::now_v7());
    request.claimed_epoch = None;
    match decide(&request) {
        Verdict::Granted(grant) => assert_eq!(grant.verb, Verb::Read),
        Verdict::Refused(refusal) => panic!("observing is not typing: {refusal}"),
    }
}

#[test]
fn a_device_without_the_verb_is_refused_by_capability_before_the_seat() {
    let mut request = owner_request(Verb::Write);
    request.held = held(&[Verb::Read]);
    match decide(&request) {
        Verdict::Refused(Refusal::NoCapability { verb }) => assert_eq!(verb, Verb::Write),
        other => panic!("a device that may never type is told so, not queued: {other:?}"),
    }
}

#[test]
fn a_non_owner_is_refused_by_name_and_told_who_is_driving() {
    let mut request = owner_request(Verb::Write);
    let driver = Uuid::now_v7();
    request.seat = Seat::Held(driver);
    match decide(&request) {
        Verdict::Refused(refusal @ Refusal::NotOwner { owner }) => {
            assert_eq!(owner, Some(driver));
            let sentence = refusal.to_string();
            assert!(
                sentence.contains(&driver.to_string()),
                "a refusal a person reads must name the device driving: {sentence}"
            );
        }
        other => panic!("a non-owner must not be able to reflow another device: {other:?}"),
    }
}

#[test]
fn the_owner_at_the_current_epoch_may_write() {
    match decide(&owner_request(Verb::Write)) {
        Verdict::Granted(grant) => assert_eq!(grant.epoch, CURRENT_EPOCH),
        Verdict::Refused(refusal) => panic!("the seat holder types: {refusal}"),
    }
}

/// The gap t_292f4499 names: the peer path never checked the lease at all.
///
/// A device whose grant predates a transfer still looks like the owner to
/// anything comparing identities alone. The epoch is what makes a revoked turn
/// stop working, so it is a primitive of the decision and not a detail fmux
/// checks afterwards.
#[test]
fn an_owner_naming_a_stale_epoch_is_refused_rather_than_admitted() {
    let mut request = owner_request(Verb::Write);
    request.claimed_epoch = Some(CURRENT_EPOCH - 1);
    match decide(&request) {
        Verdict::Refused(Refusal::StaleEpoch { claimed, current }) => {
            assert_eq!(claimed, Some(CURRENT_EPOCH - 1));
            assert_eq!(current, CURRENT_EPOCH);
        }
        other => panic!("an epoch from before a transfer must not still type: {other:?}"),
    }
}

/// A client that names no epoch is a client from before there were epochs.
#[test]
fn an_owner_naming_no_epoch_at_all_is_refused_on_an_fmux_session() {
    let mut request = owner_request(Verb::Write);
    request.claimed_epoch = None;
    assert!(matches!(
        decide(&request),
        Verdict::Refused(Refusal::StaleEpoch { claimed: None, .. })
    ));
}

/// Compatibility, decided by the rules rather than by a branch around them.
///
/// tmux has no seat and no epoch, so a shipped client that speaks neither keeps
/// working on a tmux session. The same client on an fmux session is refused by
/// name, which is what tells it to upgrade.
#[test]
fn a_tmux_session_has_no_seat_so_a_shipped_client_still_types() {
    let mut request = owner_request(Verb::Write);
    request.runtime = Runtime::Tmux;
    request.seat = Seat::Vacant;
    request.claimed_epoch = None;
    assert!(matches!(decide(&request), Verdict::Granted(_)));
}

#[test]
fn a_vacant_fmux_seat_is_refused_until_somebody_takes_it() {
    let mut request = owner_request(Verb::Write);
    request.seat = Seat::Vacant;
    match decide(&request) {
        Verdict::Refused(refusal @ Refusal::NotOwner { owner: None }) => {
            let sentence = refusal.to_string();
            assert!(
                sentence.contains("nobody"),
                "a vacant seat and an occupied one are different things to say: {sentence}"
            );
        }
        other => panic!("a vacant seat is taken explicitly, never drifted into: {other:?}"),
    }
}

#[test]
fn stopping_needs_the_seat_exactly_as_typing_does() {
    let mut request = owner_request(Verb::Stop);
    request.seat = Seat::Held(Uuid::now_v7());
    assert!(matches!(
        decide(&request),
        Verdict::Refused(Refusal::NotOwner { .. })
    ));
}

/// D-06: a tmux session provably never receives an ownership report.
#[test]
fn only_an_fmux_session_has_ownership_to_report() {
    assert!(ownership_reportable(Runtime::Fmux));
    assert!(!ownership_reportable(Runtime::Tmux));
    assert!(!ownership_reportable(Runtime::Bash));
}

/// The codes are what a client branches on, so they are pinned here rather
/// than left to whatever the enum happens to be called.
#[test]
fn every_refusal_has_its_own_stable_code() {
    let codes = [
        Refusal::NoCapability { verb: Verb::Write }.code(),
        Refusal::NotOwner { owner: None }.code(),
        Refusal::StaleEpoch {
            claimed: None,
            current: 0,
        }
        .code(),
        Refusal::Unsettled.code(),
        Refusal::NoVerdict.code(),
    ];
    let distinct: std::collections::BTreeSet<&str> = codes.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        codes.len(),
        "two refusals sharing a code are one refusal as far as a client can tell"
    );
    assert_eq!(codes[0], "no_capability");
    assert_eq!(codes[1], "not_owner");
    assert_eq!(codes[2], "stale_epoch");
}

#[test]
fn the_verb_vocabulary_round_trips_the_way_the_grant_spells_it() {
    for verb in [Verb::Read, Verb::Write, Verb::Stop] {
        assert_eq!(Verb::from_wire(verb.as_wire()), Some(verb));
    }
    assert_eq!(Verb::from_wire("configure"), None);
}

#[test]
fn the_runtime_vocabulary_round_trips() {
    for runtime in [Runtime::Fmux, Runtime::Tmux, Runtime::Bash] {
        assert_eq!(Runtime::from_wire(runtime.as_wire()), Some(runtime));
    }
    assert_eq!(Runtime::from_wire("screen"), None);
}

/// Taking the seat is the operation that ACQUIRES it, so it cannot be required
/// to already hold it. What it does need is the capability: a device that may
/// never type must not be able to take the session away from somebody who is.
#[test]
fn taking_the_seat_needs_the_capability_and_not_the_seat() {
    let mut request = owner_request(Verb::Write);
    request.seat = Seat::Held(Uuid::now_v7());
    request.claimed_epoch = None;
    request.acquires_seat = true;
    assert!(matches!(decide(&request), Verdict::Granted(_)));

    request.held = held(&[Verb::Read]);
    match decide(&request) {
        Verdict::Refused(Refusal::NoCapability { verb }) => assert_eq!(verb, Verb::Write),
        other => panic!("an observer must not be able to seize the seat: {other:?}"),
    }
}
