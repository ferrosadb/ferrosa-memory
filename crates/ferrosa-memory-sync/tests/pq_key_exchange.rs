//! The gateway client's HTTPS negotiates the post-quantum hybrid key exchange.
//!
//! rustls 0.23.48 deprecated its ring provider because ring has no
//! post-quantum key exchange. A gateway connection that falls back to it
//! offers X25519, P-256 and P-384 only, so a recorded session can be decrypted
//! later by whoever breaks those curves. This pins the one property that
//! matters on the wire: the group the server selects for the listener's own
//! gateway client is X25519MLKEM768.
//!
//! The server is a plain rustls server on the aws-lc-rs provider, which offers
//! X25519MLKEM768 first. Its certificate is self-signed, so the client refuses
//! it and the request fails; the key exchange is decided before that, when the
//! server reads the ClientHello, and that is what is asserted.
//!
//! This file is its own test binary, so nothing else in the process installs a
//! provider first: the client is exercised exactly as a fresh process sees it.

use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

use ferrosa_memory_sync::signaling_client::HttpSignalingClient;
use rustls::NamedGroup;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// The handshake reaches the group decision within a few flights; a server
/// that has not chosen by then never will.
const MAX_FLIGHTS: usize = 8;

/// A PQ-capable TLS 1.3 server: aws-lc-rs, X25519MLKEM768 first.
fn pq_server_config() -> rustls::ServerConfig {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("generate a self-signed certificate");
    // Explicit, not the provider's default list: whether that list puts the
    // hybrid first depends on the rustls version and its features, and the
    // server's preference is the fixture, not the code under test.
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768,
        rustls::crypto::aws_lc_rs::kx_group::X25519,
        rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
        rustls::crypto::aws_lc_rs::kx_group::SECP384R1,
    ];
    let provider = Arc::new(provider);
    rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 is supported by aws-lc-rs")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der())),
        )
        .expect("a freshly generated certificate and key match")
}

/// Accept one connection and return the group the server selected, or `None`
/// if the handshake ended before a group was chosen.
fn observe_one_handshake(listener: &TcpListener) -> Option<NamedGroup> {
    let (mut socket, _) = listener.accept().expect("accept the client");
    let mut conn =
        rustls::ServerConnection::new(Arc::new(pq_server_config())).expect("server connection");
    for _ in 0..MAX_FLIGHTS {
        if let Some(group) = conn.negotiated_key_exchange_group() {
            return Some(group.name());
        }
        if let Err(error) = conn.complete_io(&mut socket) {
            // The client refuses the self-signed certificate after the group
            // is chosen; any earlier error leaves `negotiated` empty below.
            eprintln!("server handshake ended: {error}");
            break;
        }
    }
    conn.negotiated_key_exchange_group()
        .map(|group| group.name())
}

/// A real TCP socket on loopback, so the ClientHello is the one the
/// production client sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gateway_client_negotiates_the_post_quantum_hybrid() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let server = thread::spawn(move || observe_one_handshake(&listener));

    let client = HttpSignalingClient::new(format!("https://localhost:{port}"), "test-api-key");
    let outcome = client.whoami().await;
    assert!(
        outcome.is_err(),
        "the server's certificate is self-signed, so the request must fail verification"
    );

    let group = server.join().expect("server thread");
    assert_eq!(
        group,
        Some(NamedGroup::X25519MLKEM768),
        "the gateway client must negotiate the post-quantum hybrid"
    );
}
