//! Every request fmem makes names itself in `User-Agent`.
//!
//! What this pins: a request with no `User-Agent` is refused by common edge
//! rules before it reaches the console (AWS WAF's managed rule
//! `NoUserAgent_HEADER` answered `fmem login` on console.ent.ferrosa.ai with an
//! HTML 403 on 2026-10-15), so fmem sends `fmem/<version>` on every request.
//!
//! Correctness: Correct when every request the console and gateway stubs see
//! carries `fmem/<crate version>`.
//! Last revised: 2026-10-15
//! Last changed: Created.

mod support;

use support::{configure_system, fake_console, fmem, make_key, ok, stub};
use tempfile::TempDir;

const PORT: u16 = 43971;

#[test]
fn login_and_list_send_an_fmem_user_agent() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (gateway, gateway_seen) = stub(|_, _| (200, "[]".to_string()));
    let (console, console_seen) = fake_console(&fingerprint, Some(&gateway));

    ok(&fmem(
        &home,
        &["--console", &console, "login", "--controller-events"],
    ));
    ok(&fmem(&home, &["list"]));

    let expected = format!("fmem/{}", env!("CARGO_PKG_VERSION"));
    let agents: Vec<String> = console_seen
        .user_agents()
        .into_iter()
        .chain(gateway_seen.user_agents())
        .collect();
    assert!(!agents.is_empty(), "no request reached the stubs");
    assert!(
        agents.iter().all(|agent| agent == &expected),
        "every request must carry {expected}; saw {agents:?} for {:?} and {:?}",
        console_seen.all(),
        gateway_seen.all()
    );
}
