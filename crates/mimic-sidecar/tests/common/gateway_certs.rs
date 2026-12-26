//! Certificates of a test CA for the `HTTPS` listeners of a gateway, in the layout of the kubelet,
//! and the TLS client that trusts them.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore, SupportedProtocolVersion};

/// A leaf certificate (ECDSA P-256) and the new CA that signed it.
pub struct Bundle {
    pub ca_der: CertificateDer<'static>,
    pub leaf_pem: String,
    pub priv_pem: String,
    pub leaf_der: CertificateDer<'static>,
}

pub fn bundle(ca_cn: &str, sans: &[&str]) -> Bundle {
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(DnType::CommonName, ca_cn);
    let ca_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_cert = ca_params.self_signed(&ca_kp).unwrap();
    let issuer = Issuer::from_params(&ca_params, &ca_kp);

    let names: Vec<String> = sans.iter().map(|s| (*s).to_string()).collect();
    let leaf_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf_cert = CertificateParams::new(names)
        .unwrap()
        .signed_by(&leaf_kp, &issuer)
        .unwrap();
    Bundle {
        ca_der: ca_cert.der().clone(),
        leaf_pem: leaf_cert.pem(),
        priv_pem: leaf_kp.serialize_pem(),
        leaf_der: leaf_cert.der().clone(),
    }
}

/// Writes `<cert_root>/<dir_name>` with the atomic `..data` symlink of the kubelet.
pub fn write_kubelet_cert(cert_root: &Path, dir_name: &str, bundle: &Bundle) {
    let slot_dir = cert_root.join(dir_name);
    let ver_dir = slot_dir.join("..v1");
    fs::create_dir_all(&ver_dir).unwrap();
    fs::write(ver_dir.join("tls.crt"), &bundle.leaf_pem).unwrap();
    fs::write(ver_dir.join("tls.key"), &bundle.priv_pem).unwrap();
    symlink("..v1", slot_dir.join("..data")).unwrap();
    symlink("..data/tls.crt", slot_dir.join("tls.crt")).unwrap();
    symlink("..data/tls.key", slot_dir.join("tls.key")).unwrap();
}

/// A client that trusts `ca_der` only.
pub fn client_config(
    ca_der: CertificateDer<'static>,
    versions: &[&'static SupportedProtocolVersion],
    alpn: Vec<Vec<u8>>,
) -> ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.add(ca_der).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn;
    config
}
