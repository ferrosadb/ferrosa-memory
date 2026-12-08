//! Installing the process's provider: idempotent, and post-quantum first.
//!
//! Its own test binary, so the process-wide default starts empty.

use ferrosa_memory_core::tls::install_crypto_provider;
use rustls::NamedGroup;
use rustls::crypto::CryptoProvider;

#[test]
fn installing_twice_leaves_one_post_quantum_provider() {
    assert!(
        CryptoProvider::get_default().is_none(),
        "nothing installed yet"
    );

    install_crypto_provider().expect("first install");
    install_crypto_provider().expect("a second install finds its own provider");

    let installed = CryptoProvider::get_default().expect("installed");
    assert_eq!(
        installed.kx_groups.first().map(|group| group.name()),
        Some(NamedGroup::X25519MLKEM768)
    );
}
