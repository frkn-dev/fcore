//! `GET /v1/emergency_link` — mint an emergency `frkn://e/<blob>` link.
//!
//! When the declared api mirrors stop answering for a user (zone blocked,
//! TSPU), the only way to move the app to a live host without a release is a
//! link that carries the new `base_url` and the subscription to import through
//! it. The link is sealed with the LINK PUBLIC key; the app ships the matching
//! private key and decodes it offline (format is documented in
//! `dopamine/frkn-docs/emergency-link.md`).
//!
//! One link is minted per subscription (`subscription_id` is required): the app
//! stores the host under that subscription (`Conf/emergencyEndpoints[<uuid>]`).
//!
//! Query: `subscription_id=<uuid>[&base_url=https://host/][&days=30]`
//!   * `base_url` — the new api base; only `https://`. Default: the api's own
//!     `api_url`/`base_url` from the config.
//!   * `days` — lifetime in days, `0` = no expiry (default 30).

use base64::Engine;
use openssl::pkey::{PKey, Public};
use openssl::rsa::Padding;
use openssl::symm::{Cipher, Crypter, Mode};
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

/// Format version byte the app knows (`kFormatVersion` in emergencyLink.cpp).
const FORMAT_VERSION: u8 = 1;
/// RSA-2048 wrapped AES key length.
const WRAPPED_KEY_LEN: usize = 256;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Debug, Deserialize)]
pub struct EmergencyLinkQuery {
    pub subscription_id: Uuid,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
}

fn reply(status: u16, message: &str, payload: serde_json::Value) -> Box<dyn warp::Reply> {
    let body = serde_json::json!({
        "status": status,
        "message": message,
        "response": payload,
    });
    let code = warp::http::StatusCode::from_u16(status).unwrap_or(warp::http::StatusCode::OK);
    Box::new(warp::reply::with_status(warp::reply::json(&body), code))
}

/// `https://` and a trailing slash — the app rejects anything else.
pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with("https://") || trimmed.len() <= "https://".len() {
        return Err("base_url must be an https:// host".to_string());
    }
    if trimmed.contains(char::is_whitespace) {
        return Err("base_url contains whitespace".to_string());
    }
    let mut url = trimmed.to_string();
    if !url.ends_with('/') {
        url.push('/');
    }
    Ok(url)
}

/// Seal one link: `0x01 || RSA-PKCS1(aes_key) || nonce(12) || AES-256-GCM(payload) || tag(16)`,
/// base64url without padding after the `frkn://e/` prefix.
pub fn mint_link(
    public_key: &PKey<Public>,
    url: &str,
    subscription_id: &str,
    days: i64,
    epoch: i64,
) -> Result<String, String> {
    let url = normalize_base_url(url)?;
    let exp = if days > 0 { epoch + days * 86400 } else { 0 };
    let payload = serde_json::json!({
        "v": FORMAT_VERSION,
        "u": url,
        "id": subscription_id,
        "epoch": epoch,
        "exp": exp,
    });
    let plain = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;

    let mut key = [0u8; 32];
    openssl::rand::rand_bytes(&mut key).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; NONCE_LEN];
    openssl::rand::rand_bytes(&mut nonce).map_err(|e| e.to_string())?;

    // AES-256-GCM: ciphertext followed by the 16-byte tag, the layout the app
    // splits at `len - 16`.
    let mut crypter = Crypter::new(Cipher::aes_256_gcm(), Mode::Encrypt, &key, Some(&nonce))
        .map_err(|e| e.to_string())?;
    crypter.pad(false);
    let mut sealed = vec![0u8; plain.len() + 16];
    let mut written = crypter
        .update(&plain, &mut sealed)
        .map_err(|e| e.to_string())?;
    written += crypter
        .finalize(&mut sealed[written..])
        .map_err(|e| e.to_string())?;
    sealed.truncate(written);
    let mut tag = [0u8; TAG_LEN];
    crypter.get_tag(&mut tag).map_err(|e| e.to_string())?;
    sealed.extend_from_slice(&tag);

    let rsa = public_key.rsa().map_err(|e| e.to_string())?;
    if rsa.size() as usize != WRAPPED_KEY_LEN {
        return Err(format!(
            "link key must be RSA-2048, got {} bits",
            rsa.size() * 8
        ));
    }
    let mut wrapped = vec![0u8; WRAPPED_KEY_LEN];
    let n = rsa
        .public_encrypt(&key, &mut wrapped, Padding::PKCS1)
        .map_err(|e| e.to_string())?;
    wrapped.truncate(n);

    let mut blob = Vec::with_capacity(1 + WRAPPED_KEY_LEN + NONCE_LEN + sealed.len());
    blob.push(FORMAT_VERSION);
    blob.extend_from_slice(&wrapped);
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&sealed);

    let mut link = String::from("frkn://e/");
    link.push_str(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&blob));
    Ok(link)
}

pub fn get_emergency_link_handler(
    query: EmergencyLinkQuery,
    key: Option<Arc<PKey<Public>>>,
    default_base_url: String,
) -> Box<dyn warp::Reply> {
    let Some(key) = key else {
        return reply(
            503,
            "emergency link key is not configured",
            serde_json::Value::Null,
        );
    };
    let base = query
        .base_url
        .clone()
        .filter(|b| !b.trim().is_empty())
        .unwrap_or(default_base_url);
    let base = match normalize_base_url(&base) {
        Ok(url) => url,
        Err(err) => return reply(400, &err, serde_json::Value::Null),
    };
    let days = query.days.unwrap_or(30);
    if !(0..=3650).contains(&days) {
        return reply(
            400,
            "days must be between 0 and 3650",
            serde_json::Value::Null,
        );
    }
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let sub = query.subscription_id.to_string();
    match mint_link(&key, &base, &sub, days, epoch) {
        Ok(link) => reply(
            200,
            "ok",
            serde_json::json!({
                "link": link,
                "url": base,
                "subscription_id": sub,
                "epoch": epoch,
                "expires_at": if days > 0 { epoch + days * 86400 } else { 0 },
            }),
        ),
        Err(err) => reply(500, &err, serde_json::Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::pkey::Private;
    use openssl::rsa::Rsa;

    fn decode(public: &PKey<Private>, link: &str) -> serde_json::Value {
        let b64 = link.strip_prefix("frkn://e/").expect("prefix");
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64)
            .expect("base64url");
        assert_eq!(raw[0], FORMAT_VERSION);
        let wrapped = &raw[1..1 + WRAPPED_KEY_LEN];
        let nonce = &raw[1 + WRAPPED_KEY_LEN..1 + WRAPPED_KEY_LEN + NONCE_LEN];
        let sealed = &raw[1 + WRAPPED_KEY_LEN + NONCE_LEN..];
        assert!(sealed.len() > TAG_LEN);
        let (ct, tag) = sealed.split_at(sealed.len() - TAG_LEN);

        let rsa = public.rsa().unwrap();
        let mut key = vec![0u8; WRAPPED_KEY_LEN];
        let n = rsa
            .private_decrypt(wrapped, &mut key, Padding::PKCS1)
            .unwrap();
        key.truncate(n);
        assert_eq!(key.len(), 32);

        let mut crypter =
            Crypter::new(Cipher::aes_256_gcm(), Mode::Decrypt, &key, Some(nonce)).unwrap();
        crypter.pad(false);
        let mut plain = vec![0u8; ct.len() + 16];
        let mut written = crypter.update(ct, &mut plain).unwrap();
        crypter.set_tag(tag).unwrap();
        written += crypter.finalize(&mut plain[written..]).unwrap();
        plain.truncate(written);
        serde_json::from_slice(&plain).unwrap()
    }

    #[test]
    fn minted_link_roundtrips_the_payload() {
        let rsa = Rsa::generate(2048).unwrap();
        let private = PKey::from_rsa(rsa).unwrap();
        let public = PKey::public_key_from_pem(&private.public_key_to_pem().unwrap()).unwrap();

        let link = mint_link(
            &public,
            "https://api.frkn2.org",
            "9c10b6ef-6df7-44f9-b68f-ba5800b0a3a0",
            30,
            1_700_000_000,
        )
        .unwrap();
        assert!(link.starts_with("frkn://e/"));

        let payload = decode(&private, &link);
        assert_eq!(payload["v"], 1);
        assert_eq!(payload["u"], "https://api.frkn2.org/");
        assert_eq!(payload["id"], "9c10b6ef-6df7-44f9-b68f-ba5800b0a3a0");
        assert_eq!(payload["epoch"], 1_700_000_000);
        assert_eq!(payload["exp"], 1_700_000_000 + 30 * 86400);
    }

    #[test]
    fn days_zero_means_no_expiry_and_a_flipped_byte_breaks_the_tag() {
        let rsa = Rsa::generate(2048).unwrap();
        let private = PKey::from_rsa(rsa).unwrap();
        let public = PKey::public_key_from_pem(&private.public_key_to_pem().unwrap()).unwrap();
        let link = mint_link(&public, "https://api.frkn.app/", "id", 0, 42).unwrap();
        let payload = decode(&private, &link);
        assert_eq!(payload["exp"], 0);

        // A flipped base64 char in the tail must fail GCM authentication.
        let mut bad = link.clone().into_bytes();
        let last = bad.len() - 2;
        bad[last] = if bad[last] == b'A' { b'B' } else { b'A' };
        let bad = String::from_utf8(bad).unwrap();
        let b64 = bad.strip_prefix("frkn://e/").unwrap();
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64)
            .unwrap();
        let nonce = &raw[1 + WRAPPED_KEY_LEN..1 + WRAPPED_KEY_LEN + NONCE_LEN];
        let sealed = &raw[1 + WRAPPED_KEY_LEN + NONCE_LEN..];
        let (ct, tag) = sealed.split_at(sealed.len() - TAG_LEN);
        let wrapped = &raw[1..1 + WRAPPED_KEY_LEN];
        let mut key = vec![0u8; WRAPPED_KEY_LEN];
        let n = private
            .rsa()
            .unwrap()
            .private_decrypt(wrapped, &mut key, Padding::PKCS1)
            .unwrap();
        key.truncate(n);
        let mut crypter =
            Crypter::new(Cipher::aes_256_gcm(), Mode::Decrypt, &key, Some(nonce)).unwrap();
        crypter.pad(false);
        let mut plain = vec![0u8; ct.len() + 16];
        let len = crypter.update(ct, &mut plain).unwrap();
        crypter.set_tag(tag).unwrap();
        assert!(
            crypter.finalize(&mut plain[len..]).is_err(),
            "tampered tag must fail"
        );
    }

    /// Cross-check against the key the bot/cabinet get from `env/dev/keys`:
    /// the link is minted with the live public half and printed so the app's
    /// decoder test can open it with `client/link_private.pem`. Skipped when
    /// the env repo is not next to this checkout.
    #[test]
    fn link_with_the_live_public_key_is_printed_for_the_app_decoder() {
        let path = std::path::Path::new("../env/dev/keys/frkn-link-public.pem");
        let Ok(pem) = std::fs::read(path) else {
            return;
        };
        let public = PKey::public_key_from_pem(&pem).unwrap();
        let link = mint_link(
            &public,
            "https://api.frkn2.org/",
            "11111111-2222-3333-4444-555555555555",
            30,
            7,
        )
        .unwrap();
        println!("LIVE_LINK={link}");
    }

    #[test]
    fn base_url_must_be_https() {
        assert!(normalize_base_url("http://api.frkn.app/").is_err());
        assert!(normalize_base_url("api.frkn.app").is_err());
        assert_eq!(
            normalize_base_url("https://api.frkn.app").unwrap(),
            "https://api.frkn.app/"
        );
    }
}
