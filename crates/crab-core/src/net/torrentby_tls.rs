// SPDX-License-Identifier: AGPL-3.0-or-later

//! torrent.by serves its leaf certificate alone. Supply the active Let's Encrypt
//! ECDSA issuers as untrusted intermediates when the ordinary chain is incomplete.
//! Sources: https://letsencrypt.org/certificates/ (YE1, YE2 and Root YE signed by X2).

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
};
use std::sync::Arc;

pub(super) const HOST: &str = "torrent.by";

#[derive(Debug)]
struct TorrentByVerifier {
    standard: Arc<WebPkiServerVerifier>,
    issuers: Vec<CertificateDer<'static>>,
}

impl TorrentByVerifier {
    fn new(provider: Arc<CryptoProvider>) -> anyhow::Result<Self> {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let standard =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build()?;
        let issuers = CertificateDer::pem_slice_iter(include_bytes!("torrentby-issuers.pem"))
            .collect::<Result<_, _>>()?;
        Ok(Self { standard, issuers })
    }
}

impl ServerCertVerifier for TorrentByVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let result = self
            .standard
            .verify_server_cert(leaf, intermediates, name, ocsp, now);
        if matches!(
            result,
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
        ) && matches!(name, ServerName::DnsName(dns) if dns.as_ref().eq_ignore_ascii_case(HOST))
        {
            let mut chain = intermediates.to_vec();
            chain.extend(self.issuers.iter().cloned());
            return self
                .standard
                .verify_server_cert(leaf, &chain, name, ocsp, now);
        }
        result
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.standard
            .verify_tls12_signature(message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.standard
            .verify_tls13_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.standard.supported_verify_schemes()
    }
}

pub(super) fn client_config(http2: bool) -> anyhow::Result<ClientConfig> {
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let verifier = TorrentByVerifier::new(provider.clone())?;
    let mut tls = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    if http2 {
        tls.alpn_protocols.push(b"h2".to_vec());
    }
    tls.alpn_protocols.push(b"http/1.1".to_vec());
    Ok(tls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn verifies_the_incomplete_chain_only_for_its_hostname_and_validity_period() {
        let verifier =
            TorrentByVerifier::new(Arc::new(rustls::crypto::ring::default_provider())).unwrap();
        let leaf = CertificateDer::from_pem_slice(include_bytes!(
            "../../tests/fixtures/torrentby-2026.pem"
        ))
        .unwrap();
        let name = ServerName::try_from(HOST).unwrap();
        // 1 December 2026, while the captured public certificate was valid.
        let now = UnixTime::since_unix_epoch(Duration::from_secs(1_796_126_400));
        assert!(matches!(
            verifier
                .standard
                .verify_server_cert(&leaf, &[], &name, &[], now),
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
        ));
        assert!(verifier
            .verify_server_cert(&leaf, &[], &name, &[], now)
            .is_ok());
        let other = ServerName::try_from("another.example").unwrap();
        assert!(verifier
            .verify_server_cert(&leaf, &[], &other, &[], now)
            .is_err());
        assert!(verifier
            .verify_server_cert(&leaf, &verifier.issuers, &other, &[], now)
            .is_err());
        let expired = UnixTime::since_unix_epoch(Duration::from_secs(1_797_000_000));
        assert!(verifier
            .verify_server_cert(&leaf, &[], &name, &[], expired)
            .is_err());
    }
}
