//! The one TLS crypto provider every process and every HTTP client uses.
//!
//! aws-lc-rs, with the post-quantum hybrid X25519MLKEM768 offered first.
//! rustls 0.23.48 deprecated its ring provider because ring has no
//! post-quantum key exchange; a session recorded today under X25519 alone can
//! be decrypted by whoever breaks that curve later.
//!
//! Two entry points, because there are two ways rustls finds a provider:
//!
//! - [`install_crypto_provider`] sets the process-wide default. Every binary's
//!   `main` calls it once, first. Anything that asks rustls for the default
//!   (a `ServerConfig::builder()`, a library's own client) then gets this one.
//!   A process that already has a *different* provider installed gets
//!   [`TlsProviderError::ForeignProvider`] instead of a silently mixed process.
//! - [`http_client_builder`] gives reqwest a TLS config built on
//!   [`crypto_provider`] directly, so an HTTP client negotiates the hybrid
//!   whether or not anything was installed. reqwest is built with
//!   `rustls-tls-webpki-roots-no-provider`, so a client built any other way
//!   panics ("No provider set") instead of falling back to ring.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls::{NamedGroup, RootCertStore};

/// The provider: aws-lc-rs with its default key-exchange groups, which put
/// X25519MLKEM768 first under the `prefer-post-quantum` feature.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(provider())
}

fn provider() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// Why the process-wide provider could not be made [`crypto_provider`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TlsProviderError {
    /// Something installed a different provider before this process's entry
    /// point ran. Its key-exchange groups are listed, most preferred first.
    #[error(
        "a different rustls crypto provider is already installed (key exchange {installed:?}, \
         expected {expected:?}); install_crypto_provider must run first in main"
    )]
    ForeignProvider {
        installed: Vec<NamedGroup>,
        expected: Vec<NamedGroup>,
    },
}

/// Install [`crypto_provider`] as the process-wide rustls default.
///
/// Idempotent: a second call finds its own provider and returns `Ok`.
///
/// # Errors
///
/// [`TlsProviderError::ForeignProvider`] when a different provider is already
/// installed. That is a wiring bug (something ran before `main`'s call), not a
/// condition to work around.
pub fn install_crypto_provider() -> Result<(), TlsProviderError> {
    let ours = crypto_provider();
    if CryptoProvider::get_default().is_none() {
        // Err means another thread installed one between the check and here;
        // the comparison below decides whether that one is acceptable.
        if let Err(raced) = provider().install_default() {
            tracing::debug!(
                groups = ?kx_group_names(&raced),
                "rustls provider installed concurrently; comparing it with ours"
            );
        }
    }
    let installed = CryptoProvider::get_default()
        .expect("a rustls provider is installed: either by the call above or before it");
    if same_provider(installed, &ours) {
        Ok(())
    } else {
        Err(TlsProviderError::ForeignProvider {
            installed: kx_group_names(installed),
            expected: kx_group_names(&ours),
        })
    }
}

/// A reqwest builder whose TLS runs on [`crypto_provider`] and trusts the
/// bundled webpki roots. Use instead of `reqwest::Client::builder()`.
pub fn http_client_builder() -> reqwest::ClientBuilder {
    http_client_builder_trusting(Vec::new())
        .expect("the bundled webpki roots are valid trust anchors")
}

/// [`http_client_builder`], additionally trusting `extra_roots` (a private CA).
///
/// # Errors
///
/// [`rustls::Error`] when one of `extra_roots` is not a usable trust anchor.
pub fn http_client_builder_trusting(
    extra_roots: Vec<CertificateDer<'static>>,
) -> Result<reqwest::ClientBuilder, rustls::Error> {
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    for root in extra_roots {
        roots.add(root)?;
    }
    let config = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(reqwest::Client::builder().use_preconfigured_tls(config))
}

/// [`http_client_builder`], built. Use instead of `reqwest::Client::new()`.
///
/// Panics only where `reqwest::Client::new()` itself would: when the system
/// cannot initialise a client at all (reqwest documents the same).
pub fn http_client() -> reqwest::Client {
    http_client_builder()
        .build()
        .expect("an HTTP client with a preconfigured TLS config builds")
}

fn kx_group_names(provider: &CryptoProvider) -> Vec<NamedGroup> {
    provider
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect()
}

/// Same key exchange, in the same order, and the same cipher suites. A
/// provider has no identity of its own to compare; these are what it decides.
fn same_provider(a: &CryptoProvider, b: &CryptoProvider) -> bool {
    let suites = |p: &CryptoProvider| -> Vec<rustls::CipherSuite> {
        p.cipher_suites.iter().map(|suite| suite.suite()).collect()
    };
    kx_group_names(a) == kx_group_names(b) && suites(a) == suites(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_provider_offers_the_post_quantum_hybrid_first() {
        let groups = kx_group_names(&crypto_provider());
        assert_eq!(
            groups.first(),
            Some(&NamedGroup::X25519MLKEM768),
            "{groups:?}"
        );
    }

    #[test]
    fn a_provider_is_the_same_as_itself_and_not_as_a_classical_one() {
        let ours = crypto_provider();
        assert!(same_provider(&ours, &crypto_provider()));
        let mut classical = rustls::crypto::aws_lc_rs::default_provider();
        classical.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
        assert!(!same_provider(&ours, &classical));
    }

    #[test]
    fn a_private_ca_that_is_not_a_certificate_is_refused() {
        let refused = http_client_builder_trusting(vec![CertificateDer::from(vec![1, 2, 3])]);
        assert!(refused.is_err(), "garbage must not become a trust anchor");
    }
}
