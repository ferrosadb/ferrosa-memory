//! Every request fmem makes names itself in `User-Agent`.
//!
//! What this pins: a request with no `User-Agent` is refused by common web
//! application firewalls (AWS WAF's managed rule `NoUserAgent_HEADER` answers it
//! with an HTML 403), so fmem sends `fmem/<version>` on every request.
//!
//! Correctness: Correct when every request the memory server stub sees carries
//! `fmem/<crate version>`.

mod support;

use support::{fmem, ok, rpc_result, stub_requests};
use tempfile::TempDir;

#[test]
fn a_memory_call_sends_an_fmem_user_agent() {
    let home = TempDir::new().expect("home");
    let (origin, seen) =
        stub_requests(|r| (200, rpc_result(&r.body, serde_json::json!({"tools": []}))));

    ok(&fmem(
        &home,
        &["tools", "--endpoint", &format!("{origin}/mcp")],
    ));

    let expected = format!("fmem/{}", env!("CARGO_PKG_VERSION"));
    let agents = seen.user_agents();
    assert!(!agents.is_empty(), "no request reached the stub");
    assert!(
        agents.iter().all(|agent| agent == &expected),
        "every request must carry {expected}; saw {agents:?} for {:?}",
        seen.all()
    );
}
