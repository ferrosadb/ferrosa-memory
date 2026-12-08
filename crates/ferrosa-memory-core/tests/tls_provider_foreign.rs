//! A different provider already installed is a named error, not ignored.
//!
//! Its own test binary: the foreign install below is process-wide.

use ferrosa_memory_core::tls::{TlsProviderError, install_crypto_provider};
use rustls::NamedGroup;

#[test]
fn a_classical_provider_installed_first_is_refused_by_name() {
    let mut classical = rustls::crypto::aws_lc_rs::default_provider();
    classical.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
    classical
        .install_default()
        .expect("nothing else installed in this process");

    let error = install_crypto_provider().expect_err("a foreign provider must be refused");
    let TlsProviderError::ForeignProvider {
        installed,
        expected,
    } = &error;
    assert_eq!(installed, &vec![NamedGroup::X25519]);
    assert_eq!(expected.first(), Some(&NamedGroup::X25519MLKEM768));
    assert!(
        error
            .to_string()
            .contains("a different rustls crypto provider is already installed"),
        "{error}"
    );
}
