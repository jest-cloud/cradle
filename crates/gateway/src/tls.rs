//! Ephemeral test authority. The signing key is created in memory, never
//! exported to files or macOS. The only names eligible are built-in routes.
use crate::supervisor::HOSTS;
use anyhow::Result;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose as Usage,
};
use std::sync::Arc;
use time::{Duration, OffsetDateTime};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        ClientConfig, RootCertStore, ServerConfig, crypto::CryptoProvider,
        pki_types::PrivatePkcs8KeyDer, server::ResolvesServerCertUsingSni, sign::CertifiedKey,
    },
};

pub struct Authority {
    signer: Issuer<'static, KeyPair>,
    pub trusted: TlsConnector,
}
pub fn connector(roots: RootCertStore) -> TlsConnector {
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Force a fresh verification even on the connection immediately after rotation.
    config.resumption = tokio_rustls::rustls::client::Resumption::disabled();
    Arc::new(config).into()
}

impl Authority {
    pub fn new() -> Result<Self> {
        let mut params = CertificateParams::new(Vec::new())?;
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![Usage::KeyCertSign, Usage::CrlSign];
        params
            .distinguished_name
            .push(DnType::CommonName, "Cradle temporary lab");
        let now = OffsetDateTime::now_utc();
        params.not_before = now - Duration::minutes(10);
        params.not_after = now + Duration::days(60);
        let key = KeyPair::generate()?;
        let mut store = RootCertStore::empty();
        store.add(params.self_signed(&key)?.der().clone())?;
        Ok(Self {
            signer: Issuer::new(params, key),
            trusted: connector(store),
        })
    }
    pub fn issue(&self, now: OffsetDateTime) -> Result<TlsAcceptor> {
        let mut resolver = ResolvesServerCertUsingSni::new();
        for host in HOSTS {
            let mut params = CertificateParams::new(vec![host.to_string()])?;
            params.distinguished_name.push(DnType::CommonName, host);
            params.not_before = now - Duration::minutes(5);
            params.not_after = now + Duration::days(30);
            params.key_usages = vec![Usage::DigitalSignature];
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let key = KeyPair::generate()?;
            let leaf = params.signed_by(&key, &self.signer)?;
            let identity = CertifiedKey::from_der(
                vec![leaf.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
                CryptoProvider::get_default().expect("TLS provider selected by client builder"),
            )?;
            resolver.add(host, identity)?;
        }
        Ok(Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(resolver)),
        )
        .into())
    }
}
