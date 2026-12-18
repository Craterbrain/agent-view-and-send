//! Per-terminal password channel through a TLS-terminating relay.
//!
//! The paired PC signs both ephemeral P-256 keys and the terminal ID. HKDF-SHA256 derives separate AES-GCM keys for
//! prompts and answers. New keys on every attach.
use aws_lc_rs::{aead, agreement, hkdf, rand, signature};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

/// DER prefix of a P-256 SubjectPublicKeyInfo with an uncompressed point (id-ecPublicKey, prime256v1, BIT STRING).
const SPKI_P256: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03,
    0x01, 0x07, 0x03, 0x42, 0x00,
];

fn spki(point: &[u8]) -> String {
    let mut der = SPKI_P256.to_vec();
    der.extend_from_slice(point);
    STANDARD.encode(der)
}

struct Len(usize);
impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

pub struct Channel {
    pub welcome: Value,
    outgoing: aead::LessSafeKey,
    incoming: aead::LessSafeKey,
}

impl Channel {
    pub fn new(sid: &str, phone: &Value) -> Result<Channel, String> {
        let phone = phone.as_str().filter(|p| p.len() <= 256).ok_or("Invalid phone key")?;
        let der = STANDARD.decode(phone).map_err(|_| "Invalid phone key")?;
        // only a P-256 key in its uncompressed form
        let point = der.strip_prefix(&SPKI_P256[..]).filter(|p| p.len() == 65 && p[0] == 4).ok_or("Invalid phone curve")?;
        let rng = rand::SystemRandom::new();
        let key = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).map_err(|_| "No key")?;
        let ours = spki(key.compute_public_key().map_err(|_| "No key")?.as_ref());
        let transcript = format!("AVS sudo v1\n{sid}\n{phone}\n{ours}");
        let (_, key_pem) = avs_chat::store::tls_files().map_err(|e| e.to_string())?;
        let pkcs8 = rustls_pemfile::private_key(&mut std::io::BufReader::new(std::fs::File::open(key_pem).map_err(|e| e.to_string())?))
            .map_err(|e| e.to_string())?
            .ok_or("No TLS key")?;
        let signer = signature::EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.secret_der())
            .or_else(|_| signature::EcdsaKeyPair::from_private_key_der(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.secret_der()))
            .map_err(|_| "Unreadable TLS key")?;
        let sig = signer.sign(&rng, transcript.as_bytes()).map_err(|_| "Could not sign")?;
        let identity = spki(signature::KeyPair::public_key(&signer).as_ref());
        let welcome = json!({"identity": identity, "key": ours, "signature": STANDARD.encode(sig.as_ref())});
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, point.to_vec());
        let material = agreement::agree_ephemeral(key, &peer, "Invalid phone key", |secret| {
            let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(secret);
            let info = [transcript.as_bytes()];
            let okm = prk.expand(&info, Len(64)).map_err(|_| "Invalid phone key")?;
            let mut out = [0u8; 64];
            okm.fill(&mut out).map_err(|_| "Invalid phone key")?;
            Ok(out)
        })?;
        let aes = |k: &[u8]| aead::UnboundKey::new(&aead::AES_256_GCM, k).map(aead::LessSafeKey::new).map_err(|_| "Invalid key".to_string());
        Ok(Channel { welcome, outgoing: aes(&material[..32])?, incoming: aes(&material[32..])? })
    }

    /// A sudo request, sealed for the phone.
    pub fn prompt(&self, message: &Value) -> Value {
        let nonce: [u8; 12] = avs_chat::store::random_bytes();
        let mut data = serde_json::to_vec(message).unwrap_or_default();
        if self.outgoing.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::empty(), &mut data).is_err() {
            return json!({"t": "error", "error": "Could not seal the sudo request."});
        }
        let mut packet = nonce.to_vec();
        packet.extend_from_slice(&data);
        json!({"t": "sudo-sealed", "sealed": STANDARD.encode(packet)})
    }

    /// The phone's sealed reply to request `rid` (its id is the associated data).
    pub fn password(&self, rid: &str, sealed: &Value) -> Result<String, String> {
        let sealed = sealed.as_str().filter(|s| s.len() <= 6000).ok_or("Invalid reply")?;
        let mut packet = STANDARD.decode(sealed).map_err(|_| "Invalid reply")?;
        if packet.len() < 12 + 16 {
            return Err("Invalid reply".into());
        }
        let mut body = packet.split_off(12);
        let nonce: [u8; 12] = packet.try_into().map_err(|_| "Invalid reply")?;
        let plain = self
            .incoming
            .open_in_place(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(rid.as_bytes()), &mut body)
            .map_err(|_| "Invalid reply")?;
        String::from_utf8(plain.to_vec()).map_err(|_| "Invalid reply".into())
    }
}
