//! MTL-02 to MTL-04 (body of the request): only the key of the spec passes.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::pkcs8::EncodePublicKey;
use serde_json::json;

use super::certificate::{MAX_REQUEST, requested_key};

fn key() -> p256::PublicKey {
    p256::SecretKey::from_slice(&[7; 32]).unwrap().public_key()
}

fn der() -> Vec<u8> {
    key().to_public_key_der().unwrap().into_vec()
}

fn with(der: &[u8]) -> Result<Vec<u8>, &'static str> {
    let body = json!({"public_key": STANDARD.encode(der)});
    requested_key(body.to_string().as_bytes())
}

#[test]
fn mtl_02_the_key_of_a_request_has_its_bytes() {
    assert_eq!(with(&der()), Ok(der()));
    let spaced = format!(" \n{{ \"public_key\" : \"{}\" }} ", STANDARD.encode(der()));
    assert_eq!(requested_key(spaced.as_bytes()), Ok(der()));
    assert!(spaced.len() < MAX_REQUEST);
}

#[test]
fn mtl_03_a_body_with_anything_else_is_malformed() {
    let key = STANDARD.encode(der());
    for body in [
        String::new(),
        "null".to_string(),
        "{}".to_string(),
        key.clone(),
        json!(key).to_string(),
        json!([key]).to_string(),
        json!({"public_key": [key]}).to_string(),
        json!({"public_key": null}).to_string(),
        json!({"public_key": key, "namespace": "risk"}).to_string(),
        json!({"public_key": key, "application": "pay"}).to_string(),
        json!({"public_key": key, "identity": "spiffe://a/ns/b/app/c"}).to_string(),
        json!({"csr": key}).to_string(),
        json!({"publicKey": key}).to_string(),
        format!(r#"{{"public_key":"{key}","public_key":"{key}"}}"#),
        format!(r#"{{"public_key":"{key}"}}{{}}"#),
        format!(r#"{{"public_key":"{key}"}}"#) + "\0",
    ] {
        assert_eq!(
            requested_key(body.as_bytes()),
            Err("malformed"),
            "{} bytes",
            body.len()
        );
    }
    assert_eq!(requested_key(&[0xff, 0x00]), Err("malformed"));
}

#[test]
fn mtl_04_only_the_der_of_a_p256_key_is_a_key() {
    let good = der();
    let compressed = {
        // The algorithm of the good key, with the short form of the point.
        let point = key().to_sec1_point(true);
        let mut der = vec![0x30, 0x39];
        der.extend_from_slice(&good[2..23]);
        der.extend_from_slice(&[0x03, 0x22, 0x00]);
        der.extend_from_slice(point.as_bytes());
        der
    };
    let mut longer = good.clone();
    longer.push(0);
    let mut other_curve = good.clone();
    other_curve[22] ^= 1;
    for der in [
        &[][..],
        &good[..90],
        &longer,
        &compressed,
        &other_curve,
        &good[26..],
    ] {
        assert_eq!(with(der), Err("public_key"), "{der:02x?}");
    }
    let text = STANDARD.encode(&good);
    for text in [
        text.trim_end_matches('=').to_string(),
        format!("{text}\n"),
        text.replace('=', "*"),
        text.replacen('M', "-", 1),
    ] {
        let body = json!({"public_key": text}).to_string();
        assert_eq!(requested_key(body.as_bytes()), Err("public_key"));
    }
}
