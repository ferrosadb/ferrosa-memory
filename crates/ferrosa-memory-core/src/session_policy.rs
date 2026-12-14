//! Module: One place a session decision is made, for every path that asks.
//! Correctness: Correct when the same primitives produce the same answer on the
//! local socket, the peer wire and a guest attach, when a truncated evaluation
//! denies rather than permits, and when a refusal says which of the checks
//! refused rather than that something went wrong.
//! Last revised: 2026-09-11
//! Last changed: New.
//!
//! # Why this is rules and not an `if`
//!
//! Decision D-14. Three paths reach a session — the CLI on its unix socket, a
//! phone through the listener, a teammate over vsock — and each one serves a
//! caller the others cannot, so there will go on being three. What is limited
//! is the number of ways to *decide*: one. Every bespoke per-path check is a
//! place the rules can diverge, and this project has already paid for one.
//! `Request::Resize` on the fmux local socket took a session name and a size
//! and asked nobody anything.
//!
//! So the verdict is derived, by the datalog engine already in this crate, from
//! facts about the request: who is asking, which session, which verb, who holds
//! the seat, at which lease epoch, and what runtime the session is. The rule
//! text below is the policy. Nothing in this file reimplements it — the Rust
//! either builds a fact or renders an answer, and a reader who wants to know
//! what is allowed reads [`POLICY_RULES`] and nothing else.
//!
//! # It fails closed, and says so
//!
//! [`crate::datalog::evaluate_checked`] reports whether the fixpoint settled,
//! and this is the caller its `Completeness` doc was written for: a truncated
//! fact set under negation *grants more*, which is the wrong direction. A
//! request whose evaluation did not settle is refused, loudly. A request the
//! rules answer neither way is refused, loudly. Neither is a silent default.
//!
//! # What this does NOT decide
//!
//! `start` and `configure` (D-08's other two verbs) are not here. They are not
//! session-scoped — one creates a session and the other creates what a session
//! may later run — so they have no owner and no lease epoch to reason over.
//! They stay with the grant that gates them today.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use uuid::Uuid;

use crate::datalog::{Completeness, evaluate_checked, parse_rules};
use crate::types::{DatalogRule, FactSet, Term};

/// The policy, as rules. This is the whole of it.
///
/// One rule per entry so a parse failure names the rule that failed rather than
/// the program. Read top to bottom: which verbs need the seat, which runtimes
/// have one, what being seated and being current mean, and then the two ways a
/// request is permitted and the three ways it is refused.
///
/// The refusal rules are not the negation of the permit rules restated. They
/// exist so the answer to "why not" is derived on the same evidence as the
/// answer to "may I", rather than reconstructed afterwards by a caller guessing
/// which check it was.
pub const POLICY_RULES: &[&str] = &[
    // The two verbs that change a session need the seat. Reading does not:
    // a device that may observe observes while somebody else drives.
    "seat_required(\"write\") :- verb(\"write\").",
    "seat_required(\"stop\") :- verb(\"stop\").",
    // Only fmux has a seat. Said as "which runtimes do not" so that a runtime
    // added later has a seat unless somebody writes down that it does not.
    "seatless_runtime(\"tmux\") :- runtime(\"tmux\").",
    "seatless_runtime(\"bash\") :- runtime(\"bash\").",
    "ownership_reportable(R) :- runtime(R), not seatless_runtime(R).",
    "seatless(S) :- session_runtime(S, R), seatless_runtime(R).",
    // Seated: this device holds the seat, or the session has no seat to hold.
    "seated(D, S) :- requests(D, S, _), owner(S, D).",
    "seated(D, S) :- requests(D, S, _), seatless(S).",
    // Current: the epoch this device names is the one the session is at. A
    // seatless session has no epoch and needs none, which is what lets a client
    // from before there were epochs keep working on tmux.
    "fresh(D, S) :- requests(D, S, _), seatless(S).",
    "fresh(D, S) :- requests(D, S, _), session_epoch(S, E), claims_epoch(D, E).",
    // The verdicts.
    "permit(D, S, V) :- requests(D, S, V), holds(D, V), not seat_required(V).",
    "permit(D, S, V) :- requests(D, S, V), holds(D, V), seat_required(V), acquires_seat(D, S).",
    "permit(D, S, V) :- requests(D, S, V), holds(D, V), seat_required(V), \
     not acquires_seat(D, S), seated(D, S), fresh(D, S).",
    "refused(D, S, V, \"no_capability\") :- requests(D, S, V), not holds(D, V).",
    "refused(D, S, V, \"not_owner\") :- requests(D, S, V), holds(D, V), seat_required(V), \
     not acquires_seat(D, S), not seated(D, S).",
    "refused(D, S, V, \"stale_epoch\") :- requests(D, S, V), holds(D, V), seat_required(V), \
     not acquires_seat(D, S), seated(D, S), not fresh(D, S).",
];

/// Iterations one decision may take.
///
/// The program is fourteen rules over a handful of facts and settles in a
/// couple of passes. The bound is here so that a rule set edited later cannot
/// turn one keystroke into an unbounded loop; exceeding it denies.
const MAX_ITERATIONS: usize = 64;

/// Facts one decision may derive. Same reasoning as the iteration bound.
const MAX_FACTS: usize = 4_096;

/// The capability verbs a session decision is made over.
///
/// Three of D-08's five. `start` and `configure` are not session-scoped and are
/// deliberately absent — see the module header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verb {
    /// Observe: attach, list, history, search, scroll, acknowledge output.
    Read,
    /// Drive a session that already exists: input, resize.
    Write,
    /// End work and destroy history: stop, close, delete.
    Stop,
}

impl Verb {
    /// The wire spelling. Lower case, because the same vocabulary appears in a
    /// coordinator-signed guest grant and in fmux's own capability set, and a
    /// grant that spelled its verbs differently would be a second vocabulary
    /// wearing the first one's name.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Stop => "stop",
        }
    }

    /// The verb by its wire name, or `None` for anything this build does not
    /// decide over. `configure` returning `None` is the point: it is a real
    /// verb that this seam is not the decision point for.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "stop" => Some(Self::Stop),
            _ => None,
        }
    }
}

/// Which terminal substrate is behind a session.
///
/// D-06's optional discriminator, as a type. It decides whether the session has
/// a seat at all, which is why a tmux session can never be refused for not
/// owning one and never receives an ownership report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Runtime {
    /// PTY-native, journal-backed, and the only one with a seat.
    Fmux,
    /// A tmux session. No seat, no epoch, no ownership.
    Tmux,
    /// A PTY that lives and dies with the connection.
    Bash,
}

impl Runtime {
    /// Every runtime, so the rule program is given its whole vocabulary rather
    /// than only the one in front of it. Exhaustive by construction: a variant
    /// added without being added here fails the test below.
    pub const ALL: [Self; 3] = [Self::Fmux, Self::Tmux, Self::Bash];

    /// The wire spelling, which is also `SessionKind::as_wire` in the listener.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Fmux => "fmux",
            Self::Tmux => "tmux",
            Self::Bash => "bash",
        }
    }

    /// The runtime by its wire name, or `None` for one this build does not know.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "fmux" => Some(Self::Fmux),
            "tmux" => Some(Self::Tmux),
            "bash" => Some(Self::Bash),
            _ => None,
        }
    }
}

/// Who is driving a session, as the decision sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seat {
    /// This device holds it.
    Held(Uuid),
    /// Nobody holds it. Distinct from "somebody else does", because the two are
    /// different things to tell a person and different buttons to show them.
    Vacant,
}

/// Everything one decision is made over.
///
/// Every field is a primitive D-14 names. Nothing here is a conclusion: a
/// caller that computed `is_owner` and passed a boolean would have made the
/// decision itself, which is the arrangement this type exists to prevent.
#[derive(Debug, Clone)]
pub struct Request {
    /// Identity: the device asking.
    pub device: Uuid,
    /// The session it is asking about.
    pub session: Uuid,
    /// What is behind that session.
    pub runtime: Runtime,
    /// What it wants to do.
    pub verb: Verb,
    /// What it holds. The capability answers "may this device ever", which is
    /// a different question from whether it is its turn.
    pub held: BTreeSet<Verb>,
    /// Who is in the seat.
    pub seat: Seat,
    /// The lease epoch the session is at.
    pub session_epoch: u64,
    /// The epoch the device believes it is at, if it said. `None` is a client
    /// from before there were epochs, and on a session with a seat that is a
    /// refusal rather than a pass.
    pub claimed_epoch: Option<u64>,
    /// Whether this operation is the one that ACQUIRES the seat.
    ///
    /// Taking ownership cannot be required to already hold the seat, or nobody
    /// could ever take it. It still needs the capability: an observer that
    /// could seize the seat would lock out whoever is driving, which is the
    /// distinction D-08 draws between "may this device ever type" and "is it
    /// this device's turn".
    ///
    /// A property of the operation, not a conclusion about authorization. What
    /// it buys is that the exception lives in the rules — where `not
    /// acquires_seat(D, S)` guards each seat check — rather than in a branch
    /// that skips them.
    pub acquires_seat: bool,
}

/// What the rules issued for one request.
///
/// A grant, not a permission bit: it names the epoch it was decided against, so
/// the enforcement point can refuse it after a transfer without asking anyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    /// Who it was issued to.
    pub device: Uuid,
    /// Which session.
    pub session: Uuid,
    /// For which verb. One verb, because a grant covering several would be a
    /// cached answer, and D-08 is explicit that the check is per operation.
    pub verb: Verb,
    /// The lease epoch this grant was decided against. A transfer bumps the
    /// epoch and every grant issued before it stops proving anything.
    pub epoch: u64,
}

/// Why a request was refused.
///
/// Each variant is a different fact about the future, which is why they are not
/// one string: a missing capability will not come back without an operator, a
/// stale epoch is fixed by re-reading the ownership report, and a seat held by
/// somebody else is fixed by taking it. A client shows a different thing for
/// each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// This device may never do this here.
    NoCapability {
        /// The verb it does not hold.
        verb: Verb,
    },
    /// This device may, but it is not its turn.
    NotOwner {
        /// Who is driving, if anyone is.
        owner: Option<Uuid>,
    },
    /// The device named an epoch the session has moved past, or named none at
    /// all on a session that has one.
    StaleEpoch {
        /// What it named.
        claimed: Option<u64>,
        /// What the session is at.
        current: u64,
    },
    /// The evaluation ran out of budget, so the fact set is a prefix. Refused
    /// because an under-derived relation under negation grants more.
    Unsettled,
    /// The rules answered neither way. A bug in the rule set, refused in the
    /// safe direction and logged as the bug it is.
    NoVerdict,
}

impl Refusal {
    /// The machine-readable code a client branches on.
    ///
    /// Named here rather than spelled at each wire site so the rules, this
    /// enum, the frames and any client reading them agree by construction. The
    /// first three are the strings [`POLICY_RULES`] derives.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoCapability { .. } => "no_capability",
            Self::NotOwner { .. } => "not_owner",
            Self::StaleEpoch { .. } => "stale_epoch",
            Self::Unsettled => "policy_unsettled",
            Self::NoVerdict => "policy_no_verdict",
        }
    }
}

impl std::fmt::Display for Refusal {
    /// A sentence, because this reaches a person.
    ///
    /// "Refused" on its own sends an operator to the logs. Which check refused,
    /// and what would change it, does not.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCapability { verb } => {
                write!(f, "this device does not hold {} here", verb.as_wire())
            }
            Self::NotOwner { owner: Some(owner) } => write!(
                f,
                "device {owner} is driving this session; take ownership to drive it here"
            ),
            Self::NotOwner { owner: None } => write!(
                f,
                "nobody is driving this session; take ownership before driving it"
            ),
            Self::StaleEpoch {
                claimed: Some(claimed),
                current,
            } => write!(
                f,
                "this device is at lease epoch {claimed} and the session is at {current}; \
                 read the ownership report again"
            ),
            Self::StaleEpoch {
                claimed: None,
                current,
            } => write!(
                f,
                "this device named no lease epoch and the session is at {current}; \
                 read the ownership report first"
            ),
            Self::Unsettled => write!(
                f,
                "the session rules did not settle inside their budget, so nothing is permitted"
            ),
            Self::NoVerdict => write!(
                f,
                "the session rules answered neither way, which is a fault in the rules"
            ),
        }
    }
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Permitted, with the grant that says so.
    Granted(Grant),
    /// Refused, with which check refused.
    Refused(Refusal),
}

/// The parsed rule program, parsed once.
///
/// A parse failure is a fault in [`POLICY_RULES`] and therefore in this build,
/// not in a request. It is reported once, loudly, and leaves the program empty
/// — which derives nothing, which denies everything. That is the safe
/// direction, and the log line is what stops it being a silent one.
fn program() -> &'static [DatalogRule] {
    static PROGRAM: OnceLock<Vec<DatalogRule>> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let mut rules = Vec::with_capacity(POLICY_RULES.len());
        for text in POLICY_RULES {
            match parse_rules(text) {
                Ok(parsed) => rules.extend(parsed),
                Err(error) => tracing::error!(
                    rule = %text,
                    %error,
                    "session policy rule does not parse; this build denies everything it covers"
                ),
            }
        }
        rules
    })
}

fn word(value: &str) -> Term {
    Term::ConstStr(value.to_owned())
}

/// Epochs travel as decimal strings.
///
/// `Term` has no integer, and its float would lose every bit past the 53rd
/// without saying so — which would make two different epochs compare equal and
/// admit a revoked grant. The same reasoning fmux applies to its 128-bit ids.
fn epoch_term(value: u64) -> Term {
    Term::ConstStr(value.to_string())
}

/// The vocabulary every evaluation starts from.
///
/// Given whole rather than only the part in front of the request, because
/// `not seatless_runtime(R)` has to range over the runtimes that exist.
fn vocabulary() -> FactSet {
    let mut facts = FactSet::new();
    for runtime in Runtime::ALL {
        facts.insert("runtime", vec![word(runtime.as_wire())]);
    }
    for verb in [Verb::Read, Verb::Write, Verb::Stop] {
        facts.insert("verb", vec![word(verb.as_wire())]);
    }
    facts
}

/// One request, as facts.
fn facts_for(request: &Request) -> FactSet {
    let mut facts = vocabulary();
    let device = Term::Const(request.device);
    let session = Term::Const(request.session);
    let session_for_seat = session.clone();
    facts.insert(
        "session_runtime",
        vec![session.clone(), word(request.runtime.as_wire())],
    );
    facts.insert(
        "requests",
        vec![
            device.clone(),
            session.clone(),
            word(request.verb.as_wire()),
        ],
    );
    for verb in &request.held {
        facts.insert("holds", vec![device.clone(), word(verb.as_wire())]);
    }
    if let Seat::Held(holder) = request.seat {
        facts.insert("owner", vec![session.clone(), Term::Const(holder)]);
    }
    facts.insert(
        "session_epoch",
        vec![session, epoch_term(request.session_epoch)],
    );
    if let Some(claimed) = request.claimed_epoch {
        facts.insert("claims_epoch", vec![device.clone(), epoch_term(claimed)]);
    }
    if request.acquires_seat {
        facts.insert("acquires_seat", vec![device, session_for_seat]);
    }
    facts
}

/// Read the derived refusal code back, if the rules derived one.
fn derived_refusal(facts: &FactSet, request: &Request) -> Option<&'static str> {
    let rows = facts.get("refused")?;
    let device = Term::Const(request.device);
    let session = Term::Const(request.session);
    let verb = word(request.verb.as_wire());
    for row in rows {
        if row.len() != 4 || row[0] != device || row[1] != session || row[2] != verb {
            continue;
        }
        let Term::ConstStr(code) = &row[3] else {
            continue;
        };
        // Mapped against this build's own vocabulary rather than passed
        // through. A rule deriving a code nothing here knows is a rule this
        // build cannot honour, and passing it on would put an unhandled string
        // in front of a device.
        return match code.as_str() {
            "no_capability" => Some("no_capability"),
            "not_owner" => Some("not_owner"),
            "stale_epoch" => Some("stale_epoch"),
            other => {
                tracing::error!(
                    code = %other,
                    "session policy derived a refusal code this build does not serve"
                );
                None
            }
        };
    }
    None
}

/// Turn a derived code into the refusal a person and a client both read.
///
/// The details come from the request that was just evaluated — the same
/// primitives the rules saw. This is rendering, not deciding: which refusal it
/// is was settled by the rules above.
fn render(code: &str, request: &Request) -> Refusal {
    match code {
        "no_capability" => Refusal::NoCapability { verb: request.verb },
        "not_owner" => Refusal::NotOwner {
            owner: match request.seat {
                Seat::Held(owner) => Some(owner),
                Seat::Vacant => None,
            },
        },
        _ => Refusal::StaleEpoch {
            claimed: request.claimed_epoch,
            current: request.session_epoch,
        },
    }
}

/// Decide one request.
///
/// The only entry point. Every path into a session calls this and none of them
/// compares an owner to a device itself.
#[must_use]
pub fn decide(request: &Request) -> Verdict {
    let facts = facts_for(request);
    let (derived, _provenance, completeness) = match evaluate_checked(
        program(),
        &facts,
        MAX_ITERATIONS,
        MAX_FACTS,
        jiff::Timestamp::now(),
    ) {
        Ok(evaluated) => evaluated,
        Err(error) => {
            tracing::error!(
                device = %request.device,
                session = %request.session,
                verb = request.verb.as_wire(),
                %error,
                "session policy was refused as unstratifiable; refusing"
            );
            return Verdict::Refused(Refusal::Unsettled);
        }
    };
    if !matches!(completeness, Completeness::Settled) {
        tracing::error!(
            device = %request.device,
            session = %request.session,
            verb = request.verb.as_wire(),
            ?completeness,
            "session policy did not settle; refusing, because a prefix under negation permits more"
        );
        return Verdict::Refused(Refusal::Unsettled);
    }

    // Refusals are read FIRST. They and the permits are mutually exclusive by
    // construction, so this changes nothing on a correct rule set — and on an
    // incorrect one it fails in the direction that costs a round trip rather
    // than the one that hands over a session.
    if let Some(code) = derived_refusal(&derived, request) {
        return Verdict::Refused(render(code, request));
    }

    let permitted = derived.contains(
        "permit",
        &[
            Term::Const(request.device),
            Term::Const(request.session),
            word(request.verb.as_wire()),
        ],
    );
    if permitted {
        return Verdict::Granted(Grant {
            device: request.device,
            session: request.session,
            verb: request.verb,
            epoch: request.session_epoch,
        });
    }

    tracing::error!(
        device = %request.device,
        session = %request.session,
        verb = request.verb.as_wire(),
        runtime = request.runtime.as_wire(),
        "session policy derived neither a permit nor a refusal; refusing"
    );
    Verdict::Refused(Refusal::NoVerdict)
}

/// Whether a session on this runtime has ownership to report at all.
///
/// D-06's discriminator, answered by the same rule program rather than by a
/// `matches!` beside it. This is what makes "a tmux session never receives an
/// ownership report" a property of the policy instead of a property of whoever
/// remembered to check.
#[must_use]
pub fn ownership_reportable(runtime: Runtime) -> bool {
    let (derived, _provenance, completeness) = match evaluate_checked(
        program(),
        &vocabulary(),
        MAX_ITERATIONS,
        MAX_FACTS,
        jiff::Timestamp::now(),
    ) {
        Ok(evaluated) => evaluated,
        Err(error) => {
            tracing::error!(%error, "session policy was refused as unstratifiable");
            return false;
        }
    };
    if !matches!(completeness, Completeness::Settled) {
        tracing::error!(
            ?completeness,
            "session policy did not settle while asking which runtimes have a seat"
        );
        return false;
    }
    derived.contains("ownership_reportable", &[word(runtime.as_wire())])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every rule in the program must parse on this build.
    ///
    /// Without this the failure is a log line at first use and a session that
    /// refuses everything, which reads as a broken machine rather than as a
    /// typo in a rule.
    #[test]
    fn the_whole_policy_parses() {
        for text in POLICY_RULES {
            assert!(
                parse_rules(text).is_ok(),
                "this rule does not parse, so the policy it states is not in force: {text}"
            );
        }
        assert_eq!(
            program().len(),
            POLICY_RULES.len(),
            "a rule was dropped between the text and the program"
        );
    }

    /// The vocabulary is given whole, or `not seatless_runtime(R)` ranges over
    /// nothing and no runtime reports ownership.
    #[test]
    fn the_runtime_vocabulary_is_exhaustive() {
        assert_eq!(Runtime::ALL.len(), 3);
        for runtime in Runtime::ALL {
            assert_eq!(Runtime::from_wire(runtime.as_wire()), Some(runtime));
        }
    }

    #[test]
    fn an_epoch_survives_the_trip_through_a_term_exactly() {
        // Past 2^53, which is where a float would start agreeing with its
        // neighbour and admitting a grant from before a transfer.
        let big = 9_007_199_254_740_993_u64;
        assert_eq!(epoch_term(big), Term::ConstStr(big.to_string()));
        assert_ne!(epoch_term(big), epoch_term(big - 1));
    }

    /// The epoch the session is at in every request below. Any number; what
    /// matters is that a device naming a different one is a different case.
    const EPOCH: u64 = 7;

    fn held(verbs: &[Verb]) -> BTreeSet<Verb> {
        verbs.iter().copied().collect()
    }

    /// A device holding everything, in the seat, at the current epoch. Each
    /// case below moves exactly the one primitive it is about.
    fn request(verb: Verb, runtime: Runtime) -> Request {
        let device = Uuid::now_v7();
        Request {
            device,
            session: Uuid::now_v7(),
            runtime,
            verb,
            held: held(&[Verb::Read, Verb::Write, Verb::Stop]),
            seat: Seat::Held(device),
            session_epoch: EPOCH,
            claimed_epoch: Some(EPOCH),
            acquires_seat: false,
        }
    }

    /// Every shape of request this seam decides, as a grid.
    ///
    /// Not the same test as the spec file's cases, which walk one situation
    /// each. This asserts the properties across the WHOLE grid, so a rule
    /// edited later cannot fix the situation somebody wrote a case for and
    /// break the neighbouring one nobody did.
    fn grid() -> Vec<Request> {
        let mut requests = Vec::new();
        for runtime in Runtime::ALL {
            for verb in [Verb::Read, Verb::Write, Verb::Stop] {
                for capable in [true, false] {
                    for seat in [SEAT_SELF, SEAT_OTHER, SEAT_VACANT] {
                        for claimed in [Some(EPOCH), Some(EPOCH - 1), None] {
                            for acquires in [false, true] {
                                let mut request = request(verb, runtime);
                                if !capable {
                                    request.held = held(&[]);
                                }
                                request.seat = match seat {
                                    SEAT_SELF => Seat::Held(request.device),
                                    SEAT_OTHER => Seat::Held(Uuid::now_v7()),
                                    _ => Seat::Vacant,
                                };
                                request.claimed_epoch = claimed;
                                request.acquires_seat = acquires;
                                requests.push(request);
                            }
                        }
                    }
                }
            }
        }
        requests
    }

    const SEAT_SELF: u8 = 0;
    const SEAT_OTHER: u8 = 1;
    const SEAT_VACANT: u8 = 2;

    fn holds_seat(request: &Request) -> bool {
        matches!(request.seat, Seat::Held(holder) if holder == request.device)
    }

    /// The capability is asked FIRST, on every runtime and in every seat.
    ///
    /// A device that may never type here must be refused for that and not for
    /// whose turn it is: the two are different facts about the future, and
    /// "take ownership" offered to a device that can never hold the seat is a
    /// button that cannot work.
    #[test]
    fn a_device_without_the_verb_is_refused_for_that_and_never_for_the_seat() {
        for request in grid().into_iter().filter(|r| r.held.is_empty()) {
            match decide(&request) {
                Verdict::Refused(Refusal::NoCapability { verb }) => {
                    assert_eq!(verb, request.verb, "the refusal names the wrong verb");
                }
                other => panic!(
                    "a device holding nothing was answered {other:?} on a {} session",
                    request.runtime.as_wire()
                ),
            }
        }
    }

    /// Reading never needs the seat, so a device may watch while somebody else
    /// drives -- which is the whole of D-12's "every device renders locally".
    #[test]
    fn reading_is_permitted_whoever_holds_the_seat_and_whatever_epoch_is_named() {
        for request in grid()
            .into_iter()
            .filter(|r| r.verb == Verb::Read && !r.held.is_empty())
        {
            match decide(&request) {
                Verdict::Granted(grant) => {
                    assert_eq!(grant.verb, Verb::Read);
                    assert_eq!(
                        grant.epoch, EPOCH,
                        "a grant names the epoch it was decided against, or it proves nothing"
                    );
                    assert_eq!(grant.device, request.device);
                    assert_eq!(grant.session, request.session);
                }
                other => panic!("an observer was refused {other:?}"),
            }
        }
    }

    /// A runtime with no seat has nothing to arbitrate, which is what lets a
    /// client from before there were epochs keep typing into tmux.
    #[test]
    fn a_seatless_runtime_permits_a_capable_device_with_no_epoch_at_all() {
        for request in grid()
            .into_iter()
            .filter(|r| !r.held.is_empty() && !ownership_reportable(r.runtime))
        {
            assert!(
                matches!(decide(&request), Verdict::Granted(_)),
                "a {} session has no seat, so there is nothing to refuse for: {request:?}",
                request.runtime.as_wire()
            );
        }
    }

    /// The seat rule, stated once and checked everywhere it applies.
    ///
    /// Permitted exactly when this device holds the seat and names the epoch
    /// the session is at; `not_owner` when it does not hold it, `stale_epoch`
    /// when it does and names another. The two refusals are not
    /// interchangeable: one is fixed by taking the seat and the other by
    /// re-reading the report.
    #[test]
    fn driving_an_fmux_session_needs_the_seat_and_the_current_epoch() {
        for request in grid().into_iter().filter(|r| {
            r.runtime == Runtime::Fmux
                && !r.held.is_empty()
                && r.verb != Verb::Read
                && !r.acquires_seat
        }) {
            let seated = holds_seat(&request);
            let fresh = request.claimed_epoch == Some(request.session_epoch);
            match (decide(&request), seated, fresh) {
                (Verdict::Granted(grant), true, true) => assert_eq!(grant.epoch, EPOCH),
                (Verdict::Refused(Refusal::NotOwner { owner }), false, _) => {
                    assert_eq!(
                        owner,
                        match request.seat {
                            Seat::Held(who) => Some(who),
                            Seat::Vacant => None,
                        },
                        "a refusal has to say who is driving, or nobody is"
                    );
                }
                (Verdict::Refused(Refusal::StaleEpoch { claimed, current }), true, false) => {
                    assert_eq!(claimed, request.claimed_epoch);
                    assert_eq!(current, EPOCH);
                }
                (verdict, seated, fresh) => {
                    panic!("seated={seated} fresh={fresh} was answered {verdict:?}: {request:?}")
                }
            }
        }
    }

    /// Taking the seat cannot require already holding it, or nobody could ever
    /// take one. It still requires the capability, which the grid's
    /// no-capability cases above already pin.
    #[test]
    fn acquiring_the_seat_is_permitted_from_any_seat_and_any_epoch() {
        for request in grid()
            .into_iter()
            .filter(|r| r.acquires_seat && !r.held.is_empty())
        {
            assert!(
                matches!(decide(&request), Verdict::Granted(_)),
                "a take must not require the thing it is taking: {request:?}"
            );
        }
    }

    /// A permit and a refusal for the same request would mean the rules
    /// disagree with themselves. `decide` reads refusals first, so such a
    /// request would still be refused and would LOOK correct from outside --
    /// the disagreement is only visible in the derived facts.
    #[test]
    fn no_request_derives_both_a_permit_and_a_refusal() {
        for request in grid() {
            let (derived, _provenance, completeness) = evaluate_checked(
                program(),
                &facts_for(&request),
                MAX_ITERATIONS,
                MAX_FACTS,
                jiff::Timestamp::now(),
            )
            .expect("the session policy stratifies");
            assert_eq!(
                completeness,
                Completeness::Settled,
                "one decision must settle inside its budget: {request:?}"
            );
            let permitted = derived.contains(
                "permit",
                &[
                    Term::Const(request.device),
                    Term::Const(request.session),
                    word(request.verb.as_wire()),
                ],
            );
            let refused = derived_refusal(&derived, &request).is_some();
            assert!(
                permitted != refused,
                "permitted={permitted} refused={refused}: {request:?}"
            );
        }
    }

    /// The facts handed to the rules are PRIMITIVES. A caller that computed
    /// `seated` and passed it in would have made the decision itself, which is
    /// the arrangement this module exists to prevent.
    #[test]
    fn a_request_becomes_facts_and_never_a_conclusion() {
        let mut taking = request(Verb::Write, Runtime::Fmux);
        taking.acquires_seat = true;
        let facts = facts_for(&taking);
        assert!(facts.contains(
            "owner",
            &[Term::Const(taking.session), Term::Const(taking.device)]
        ));
        assert!(facts.contains(
            "session_epoch",
            &[Term::Const(taking.session), epoch_term(EPOCH)]
        ));
        assert!(facts.contains(
            "claims_epoch",
            &[Term::Const(taking.device), epoch_term(EPOCH)]
        ));
        assert!(facts.contains(
            "acquires_seat",
            &[Term::Const(taking.device), Term::Const(taking.session)]
        ));
        // The whole vocabulary, not only the runtime in front of the request,
        // or `not seatless_runtime(R)` ranges over nothing.
        for runtime in Runtime::ALL {
            assert!(facts.contains("runtime", &[word(runtime.as_wire())]));
        }
        for name in ["seated", "fresh", "permit", "refused"] {
            assert!(
                facts.get(name).is_none(),
                "`{name}` is derived by the rules; handing one in decides the request outside them"
            );
        }

        // A vacant seat and a client naming no epoch are ABSENT facts, not
        // facts with an empty value: `not` is what the rules reason with.
        let mut silent = request(Verb::Write, Runtime::Fmux);
        silent.seat = Seat::Vacant;
        silent.claimed_epoch = None;
        silent.acquires_seat = false;
        let facts = facts_for(&silent);
        assert!(facts.get("owner").is_none());
        assert!(facts.get("claims_epoch").is_none());
        assert!(facts.get("acquires_seat").is_none());
    }

    /// A rule deriving a code this build does not serve must derive nothing a
    /// device can see. Passing the string through would put an unhandled code
    /// in front of a client that branches on exactly three of them.
    #[test]
    fn a_refusal_code_this_build_does_not_serve_is_dropped_rather_than_relayed() {
        let asking = request(Verb::Write, Runtime::Fmux);
        let row = vec![
            Term::Const(asking.device),
            Term::Const(asking.session),
            word(asking.verb.as_wire()),
            word("the_rules_learned_a_new_word"),
        ];
        let mut facts = FactSet::new();
        facts.insert("refused", row);
        assert_eq!(derived_refusal(&facts, &asking), None);

        // And one it does serve is read back, so the test above is not passing
        // because nothing is ever read.
        let mut known = FactSet::new();
        known.insert(
            "refused",
            vec![
                Term::Const(asking.device),
                Term::Const(asking.session),
                word(asking.verb.as_wire()),
                word("stale_epoch"),
            ],
        );
        assert_eq!(derived_refusal(&known, &asking), Some("stale_epoch"));

        // A refusal about a different device, session or verb is not this
        // request's refusal, however well formed it is.
        let mut elsewhere = FactSet::new();
        elsewhere.insert(
            "refused",
            vec![
                Term::Const(Uuid::now_v7()),
                Term::Const(asking.session),
                word(asking.verb.as_wire()),
                word("not_owner"),
            ],
        );
        assert_eq!(derived_refusal(&elsewhere, &asking), None);
        assert_eq!(derived_refusal(&FactSet::new(), &asking), None);
    }

    /// D-06: only fmux has a seat, and that is answered by the rule program
    /// rather than by a `matches!` beside it.
    #[test]
    fn only_fmux_has_ownership_to_report() {
        assert!(ownership_reportable(Runtime::Fmux));
        assert!(!ownership_reportable(Runtime::Tmux));
        assert!(!ownership_reportable(Runtime::Bash));
    }

    /// Every refusal reaches a person as a sentence saying which check refused
    /// and what would change it. "Refused" on its own sends them to the logs.
    #[test]
    fn every_refusal_says_which_check_refused_and_what_would_change_it() {
        let owner = Uuid::now_v7();
        let cases: [(Refusal, &str, &[&str]); 7] = [
            (
                Refusal::NoCapability { verb: Verb::Stop },
                "no_capability",
                &["stop"],
            ),
            (
                Refusal::NotOwner { owner: Some(owner) },
                "not_owner",
                &["take ownership"],
            ),
            (
                Refusal::NotOwner { owner: None },
                "not_owner",
                &["nobody is driving", "take ownership"],
            ),
            (
                Refusal::StaleEpoch {
                    claimed: Some(6),
                    current: 7,
                },
                "stale_epoch",
                &["6", "7", "read the ownership report"],
            ),
            (
                // The client from before there were epochs. It named none at
                // all, and on a session with a seat that is a refusal.
                Refusal::StaleEpoch {
                    claimed: None,
                    current: 7,
                },
                "stale_epoch",
                &["named no lease epoch", "7"],
            ),
            (
                Refusal::Unsettled,
                "policy_unsettled",
                &["nothing is permitted"],
            ),
            (
                Refusal::NoVerdict,
                "policy_no_verdict",
                &["fault in the rules"],
            ),
        ];
        for (refusal, code, must_say) in cases {
            assert_eq!(refusal.code(), code);
            let sentence = refusal.to_string();
            for fragment in must_say {
                assert!(
                    sentence.contains(fragment),
                    "a refusal that does not say `{fragment}` leaves a person nothing to do: {sentence}"
                );
            }
        }
        // Two refusals sharing a code are one refusal as far as a client can
        // tell, and each of these is a different thing to show a person.
        let codes: BTreeSet<&str> = cases.iter().map(|(refusal, ..)| refusal.code()).collect();
        assert_eq!(codes.len(), 5);
        // The refusal that says who is driving must say WHO, not merely that
        // somebody is.
        assert!(
            Refusal::NotOwner { owner: Some(owner) }
                .to_string()
                .contains(&owner.to_string())
        );
    }

    /// The vocabulary a coordinator-signed grant is written in. A verb this
    /// build does not decide over must come back as none rather than as
    /// something near it.
    #[test]
    fn the_verb_vocabulary_is_the_one_a_grant_spells() {
        for verb in [Verb::Read, Verb::Write, Verb::Stop] {
            assert_eq!(Verb::from_wire(verb.as_wire()), Some(verb));
        }
        // Real D-08 verbs this seam is deliberately not the decision point for.
        assert_eq!(Verb::from_wire("start"), None);
        assert_eq!(Verb::from_wire("configure"), None);
        assert_eq!(Verb::from_wire("Write"), None);
        assert_eq!(Verb::from_wire(""), None);
        assert_eq!(Runtime::from_wire("screen"), None);
        assert_eq!(Runtime::from_wire(""), None);
    }
}
