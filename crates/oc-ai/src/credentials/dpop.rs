//! DPoP (RFC 9449) proofs for OAuth token endpoints that bind refresh tokens to a device key (`OauthDPoP`,
//! `packages/core/src/oauth/dpop.ts`). Proofs are ES256 JWTs signed in the raw `R || S` form JOSE requires.

use ring::rand::SystemRandom;
use ring::signature::{self, EcdsaKeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::pkce::{base64url, base64url_decode};

/// A private P-256 device key as a JWK (`OauthDPoP.Key`), stored with the credential it signs for. The members are in
/// the order the schema decodes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub y: String,
    pub d: String,
}

impl Key {
    /// `Schema.decodeUnknownOption(Key)`: `kty` must be `EC`, `crv` `P-256`, the coordinates and `d` strings.
    pub fn decode(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let text = |name: &str| object.get(name).and_then(Value::as_str).map(str::to_string);
        let key = Key { kty: text("kty")?, crv: text("crv")?, x: text("x")?, y: text("y")?, d: text("d")? };
        (key.kty == "EC" && key.crv == "P-256").then_some(key)
    }

    pub fn to_json(&self) -> Value {
        json!({ "kty": self.kty, "crv": self.crv, "x": self.x, "y": self.y, "d": self.d })
    }

    /// The public members, the only ones a proof's header carries (servers reject `d`).
    pub fn public(&self) -> Value {
        json!({ "kty": self.kty, "crv": self.crv, "x": self.x, "y": self.y })
    }

    fn pair(&self) -> Result<EcdsaKeyPair, String> {
        let invalid = || "Invalid DPoP key".to_string();
        let d = base64url_decode(&self.d).ok_or_else(invalid)?;
        let x = base64url_decode(&self.x).ok_or_else(invalid)?;
        let y = base64url_decode(&self.y).ok_or_else(invalid)?;
        let mut point = Vec::with_capacity(1 + x.len() + y.len());
        point.push(4);
        point.extend_from_slice(&x);
        point.extend_from_slice(&y);
        EcdsaKeyPair::from_private_key_and_public_key(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &d,
            &point,
            &SystemRandom::new(),
        )
        .map_err(|_| invalid())
    }
}

/// `OauthDPoP.key()`: a new device key.
pub fn key() -> Key {
    let random = SystemRandom::new();
    let document = EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &random)
        .expect("P-256 key generation");
    let pair = EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, document.as_ref(), &random)
        .expect("generated P-256 key");
    let point = pair.public_key().as_ref();
    Key {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: base64url(&point[1..33]),
        y: base64url(&point[33..65]),
        d: base64url(private_scalar(document.as_ref())),
    }
}

/// The 32-byte private scalar of ring's PKCS#8 P-256 document: the `ECPrivateKey`'s `privateKey` OCTET STRING, after
/// its `version` INTEGER 1.
fn private_scalar(document: &[u8]) -> &[u8] {
    const MARKER: [u8; 5] = [0x02, 0x01, 0x01, 0x04, 0x20];
    let start = document.windows(MARKER.len()).position(|w| w == MARKER).expect("ECPrivateKey in PKCS#8") + MARKER.len();
    &document[start..start + 32]
}

/// What a proof signs for.
#[derive(Debug, Clone)]
pub struct Proof<'a> {
    pub key: &'a Key,
    /// The request's target; the query and fragment are dropped (RFC 9449 `htu`).
    pub url: &'a str,
    /// Unique per request (some servers derive it from the authorization code).
    pub jti: &'a str,
    /// Unix seconds.
    pub iat: i64,
    /// The server's latest `DPoP-Nonce`.
    pub nonce: Option<&'a str>,
}

/// `OauthDPoP.proof(...)`: a signed proof for a POST to `url`.
pub fn proof(input: &Proof<'_>) -> Result<String, String> {
    let url = url::Url::parse(input.url).map_err(|e| e.to_string())?;
    let htu = format!("{}{}", url.origin().ascii_serialization(), url.path());
    let mut claims = Map::new();
    claims.insert("jti".into(), json!(input.jti));
    claims.insert("htm".into(), json!("POST"));
    claims.insert("htu".into(), json!(htu));
    claims.insert("iat".into(), json!(input.iat));
    if let Some(nonce) = input.nonce.filter(|n| !n.is_empty()) {
        claims.insert("nonce".into(), json!(nonce));
    }
    let header = json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": input.key.public() });
    let signing = format!("{}.{}", encode(&header), encode(&Value::Object(claims)));
    let pair = input.key.pair()?;
    let signature = pair.sign(&SystemRandom::new(), signing.as_bytes()).map_err(|_| "DPoP signing failed".to_string())?;
    Ok(format!("{signing}.{}", base64url(signature.as_ref())))
}

fn encode(value: &Value) -> String {
    base64url(value.to_string().as_bytes())
}

/// Checks a proof's signature against the public key in its own header; returns the header's `jwk` and the claims.
pub fn verify(proof: &str) -> Result<(Value, Value), String> {
    let mut parts = proof.split('.');
    let (Some(header), Some(payload), Some(signature), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("not a JWT".into());
    };
    let decode = |part: &str| -> Result<Value, String> {
        let bytes = base64url_decode(part).ok_or("bad base64url")?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    };
    let head = decode(header)?;
    if head.get("typ") != Some(&json!("dpop+jwt")) || head.get("alg") != Some(&json!("ES256")) {
        return Err(format!("unexpected header {head}"));
    }
    let jwk = head.get("jwk").cloned().ok_or("no jwk")?;
    let coordinate = |name: &str| jwk.get(name).and_then(Value::as_str).and_then(base64url_decode).ok_or(format!("no {name}"));
    let mut point = vec![4];
    point.extend(coordinate("x")?);
    point.extend(coordinate("y")?);
    let signature = base64url_decode(signature).ok_or("bad signature")?;
    signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, &point)
        .verify(format!("{header}.{payload}").as_bytes(), &signature)
        .map_err(|_| "invalid signature".to_string())?;
    Ok((jwk, decode(payload)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_verifies_with_the_public_key_in_its_header() {
        let key = key();
        assert_eq!(key.kty, "EC");
        assert_eq!(base64url_decode(&key.d).unwrap().len(), 32);
        let signed = proof(&Proof {
            key: &key,
            url: "https://oauth.example/token?x=1#y",
            jti: "j1",
            iat: 1_700_000_000,
            nonce: Some("n1"),
        })
        .unwrap();
        let (jwk, claims) = verify(&signed).unwrap();
        assert_eq!(jwk, key.public());
        assert_eq!(
            claims,
            json!({"jti": "j1", "htm": "POST", "htu": "https://oauth.example/token", "iat": 1_700_000_000, "nonce": "n1"})
        );
        assert_eq!(Key::decode(&key.to_json()), Some(key.clone()));
        // A stored key signs again after a round trip.
        let again = proof(&Proof { key: &key, url: "https://oauth.example/token", jti: "j2", iat: 1, nonce: None }).unwrap();
        let (_, claims) = verify(&again).unwrap();
        assert!(claims.get("nonce").is_none());
        let header: Value = serde_json::from_slice(&base64url_decode(again.split('.').next().unwrap()).unwrap()).unwrap();
        let mut members: Vec<&String> = header["jwk"].as_object().unwrap().keys().collect();
        members.sort();
        assert_eq!(members, ["crv", "kty", "x", "y"]);
    }

    #[test]
    fn decodes_only_p256_keys() {
        assert!(Key::decode(&json!({"kty": "EC", "crv": "P-384", "x": "a", "y": "b", "d": "c"})).is_none());
        assert!(Key::decode(&json!({"kty": "EC", "crv": "P-256", "x": "a", "y": "b"})).is_none());
    }
}
