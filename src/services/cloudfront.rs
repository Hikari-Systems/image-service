use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use chrono::Utc;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::SignatureEncoding;
use rsa::signature::Signer;
use rsa::PrivateKey;
use sha1::Sha1;
use std::fs;
use tracing::debug;

use crate::config::CloudfrontConfig;

/// A pre-configured CloudFront URL signer. If no key is configured,
/// URLs are returned unsigned (useful for local/dev).
pub struct CloudfrontService {
    cf_url: String,
    expiry_seconds: i64,
    /// Pre-loaded private key, or None if signing is disabled.
    signing_key: Option<(String, PrivateKey)>,
}

impl CloudfrontService {
    pub fn new(cfg: &CloudfrontConfig) -> Result<Self> {
        let signing_key = if cfg.keypair_id.is_empty() {
            None
        } else {
            let key_text = cfg.private_key.trim().to_string();
            let pem = if !key_text.is_empty() {
                debug!("CloudFront: loading private key from config text");
                rebuild_pem(&key_text)
            } else if !cfg.private_key_file.is_empty() {
                debug!(
                    "CloudFront: loading private key from file {}",
                    cfg.private_key_file
                );
                fs::read_to_string(&cfg.private_key_file).with_context(|| {
                    format!("Failed to read CF key file: {}", cfg.private_key_file)
                })?
            } else {
                bail!("CloudFront keypairId is set but no privateKey or privateKeyFile provided");
            };
            let private_key = PrivateKey::from_pkcs8_pem(&pem)
                .or_else(|_| {
                    // Try PKCS#1 PEM as fallback
                    use rsa::pkcs1::DecodeRsaPrivateKey;
                    PrivateKey::from_pkcs1_pem(&pem)
                })
                .context("Failed to parse CloudFront private key")?;
            Some((cfg.keypair_id.clone(), private_key))
        };

        Ok(Self {
            cf_url: cfg.url.trim_end_matches('/').to_string(),
            expiry_seconds: cfg.expiry_seconds,
            signing_key,
        })
    }

    pub fn get_signed_url(&self, s3_path: &str) -> Result<String> {
        self.signed_url_at(s3_path, Utc::now().timestamp() + self.expiry_seconds)
    }

    /// Build the (optionally signed) URL for `s3_path`, expiring at the Unix time `expires_at`.
    fn signed_url_at(&self, s3_path: &str, expires_at: i64) -> Result<String> {
        let full_url = format!("{}/{}", self.cf_url, s3_path);
        let Some((key_pair_id, private_key)) = &self.signing_key else {
            return Ok(full_url);
        };

        // Build the canned policy JSON
        let policy = format!(
            r#"{{"Statement":[{{"Resource":"{}","Condition":{{"DateLessThan":{{"AWS:EpochTime":{}}}}}}}]}}"#,
            full_url, expires_at
        );

        // Sign the policy with RSA-SHA1 (CloudFront canned-policy format).
        // PKCS1v15 is deterministic so no RNG is needed.
        let signing_key: SigningKey<Sha1> = SigningKey::new(private_key.clone());
        let signature = Signer::sign(&signing_key, policy.as_bytes());

        let encoded_sig = cf_base64(BASE64.encode(signature.to_bytes().as_ref()));

        let signed = format!(
            "{}?Expires={}&Signature={}&Key-Pair-Id={}",
            full_url, expires_at, encoded_sig, key_pair_id
        );

        // Not the URL itself: until it expires, whoever reads it can fetch the image.
        debug!("Signed CF URL for {}: expires={}", s3_path, expires_at);
        Ok(signed)
    }
}

/// Re-wrap a raw base64 private key string into a PKCS#8 PEM block.
fn rebuild_pem(raw_b64: &str) -> String {
    // Insert line breaks every 64 chars to produce valid PEM
    let wrapped: String = raw_b64
        .chars()
        .collect::<Vec<_>>()
        .chunks(64)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
        wrapped
    )
}

/// CloudFront uses a slightly different base64 alphabet:
/// replaces `+` with `-`, `/` with `~`, and `=` with `_`.
fn cf_base64(s: String) -> String {
    s.replace('+', "-").replace('/', "~").replace('=', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway 2048-bit RSA key made for this test only (it signs nothing real). It is the
    /// body of a PKCS#8 PEM, the form the `privateKey` config value takes, with no PEM armour.
    const TEST_KEY_PKCS8_B64: &str = concat!(
        "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCvU2SzxMxCeIbkupqnDmHyGJui",
        "fhDoF3NBjmL8OzJ7br/NAQ3KPb/9SK6iPq0XDtHGcA3FoitlTLaRhzUYR4VA14IttLsqJ2adEDff",
        "MWUPx7tKzg933T9AiXxxqdzZb750bh1V073i25LTPAHKiaHwJeu7OUst/DE6skzbP6u/GXF6vKKf",
        "g4SbcBYGfeH2g65wpot7ZKZ35c2BQl9WMvdneChTPIE3h/ZxySJ2oizp5T85DAoXuxTXHOLYDrrv",
        "VwebT/MxGW0GicdB95dsf2iFZ29dwxUkV/1YFL28s/LpM1L3uJ1OE6JuCKjd7MM/3XF4vdDojJ9M",
        "heJBPLIDJJhdAgMBAAECggEAJdlW8AgYIHFsjYxLPq04L89oKdgVRkVpuElIzTLqXwM1nMgRdguG",
        "muNJ7/Sf4U5tsu0VzAiKXcAF2bzalXc7KRhdHgjaLut6l4Wcyi4bpyBzKl75r+KvePs1RkRpTPd2",
        "oiPzaUfgwkyskbVunY7Aytsk3LItrKu45PcA6IQCS6qSaJN7Pis0NLnHwhZS3fdFS7DT4vf9ryOI",
        "wbmdRJ1MrpqVQ4vXu+b9u2lgA9M8ydZ2TcIkfdhoOKe977+g7aes1WBiCczmRODEO06NJ3Hjys1o",
        "Ez/D/IHI7X6WSjkdCsPaf4iuPfp+alpgp26bBT7FjvEWc7/Cn5IMHy7CZZQz8QKBgQDtXpzyMSay",
        "vT+6uByzpCn6GcdytikGVRqJbXrwTlgqq7Jxl88uTGUQ0E9QDQW8iaSfqpCLLlRE07ZbWoyrBJAa",
        "lbLbCkOt/TvCqlZLkbqxNyST/A4q/RHM+IOWmh6HbkSf6VAnqreXOJC7r3wRsFuvnJvZ7seP0ZF6",
        "VkwASNmAAwKBgQC9FieU5dBdMkGAXa+fAjCI7nbhZ7kd3yvR16mh3zROucJQfwtD3lk5HHY2okvf",
        "GC2DU0T0YYhJOgvdjn0OTTMobM1hgNHWKkEK0MITOBSihVGkb2OTcKIVLB1/RsiIJNvuRbgwCPbs",
        "y349xwadqM5/0gY4BzEmXR956uNZIZoIHwKBgGPCKqWiwIfH/3uimvVonfetU+RC6FTv+Voed9d8",
        "pZMxW6pfycPEeYkqctrKzklhc51i2qKT0vimHXKhSJMrNMDnfyaNVspNrgru+ZuC4HpQGYBUI0Qv",
        "3YZOP0dQ+FmknxSxwm0ZU1UrgbBPXQ42FyJj6CAcOSSZR9GpaQGJnFcvAoGAFwDr/dRbngrwJxK+",
        "u+SDTRVdxxxcTAMLjLLlAzlpXq6AslRSZYZWanlI9GqYOmLxnolx2R1IfEggi2q7UhMYRzG9ZsBK",
        "RvjLAurUwYvQDtmTTiLzBUvtnA/K4uIUoWOCkiFPQCDHEZXMHO3qoyGXRbuiYAyX8SfhHW7zC7Pn",
        "zlcCgYEAs1Z1qWWWI4f9+0V67BqHncrs1JjyiMyPfQ45RqaKkauugvCXrz4PdcxWBXYfBP3ICiZk",
        "DDSLQ4JTriASIsZus+C/EPeLSIzJxNcyeQJqKYUMke0i8rxArrNhIG6sYQKQbL3wJJjcV82KUaQh",
        "+IIU56zK3wGNChXFFhPrXj8b+OQ=",
    );

    const URL: &str = "https://cdn.example.com/images/abc/thumb.jpg";
    const EXPIRES_AT: i64 = 1_767_225_600;

    /// `openssl dgst -sha1 -sign key.pem policy.json | base64 -w0 | tr '+/=' '-~_'`, where
    /// policy.json is the canned policy for URL and EXPIRES_AT. PKCS#1 v1.5 is deterministic,
    /// so any correct RSA-SHA1 signer must produce exactly these bytes.
    const EXPECTED_SIGNATURE: &str = "HaKOJ1XMpzQxRpJChkYS9da3eCubMZf4k1ECifdAhT0I077aAT04dCtwAuM2J0nxNqpOXjyyH9S37YJO5MCQSEoktQOX9Ty4T~07jwpzHdulv6lRh1L02aW~-V2o3cB91JNc-dJg-R64acbOYATK~ZCYdW~8kdib4akQJXDjbcynI0E-MHBScULpGt-ylLgUIwm8qV2RTRCySSAbvPUWxB8nlCKVffviZgPknYiIdZzeRwOEn3P6-7z10~-l8sH7UuNrcLZ9tsaNbtIbU5Fqtw9Oh-FT~vYDq77gNfaL9dgY2xFy0gsGa~2RiInt0ofHfe-pXKoyFGihAoorYFhXNA__";

    fn service() -> CloudfrontService {
        CloudfrontService::new(&CloudfrontConfig {
            url: "https://cdn.example.com/".to_string(),
            expiry_seconds: 10100,
            keypair_id: "K2TESTKEYPAIR".to_string(),
            private_key: TEST_KEY_PKCS8_B64.to_string(),
            private_key_file: String::new(),
        })
        .expect("test key parses")
    }

    #[test]
    fn signs_canned_policy_byte_identically() {
        let signed = service()
            .signed_url_at("images/abc/thumb.jpg", EXPIRES_AT)
            .unwrap();
        assert_eq!(
            signed,
            format!(
                "{URL}?Expires={EXPIRES_AT}&Signature={EXPECTED_SIGNATURE}&Key-Pair-Id=K2TESTKEYPAIR"
            )
        );
    }

    #[test]
    fn unsigned_when_no_keypair_configured() {
        let svc = CloudfrontService::new(&CloudfrontConfig {
            url: "https://cdn.example.com".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            svc.signed_url_at("images/abc/thumb.jpg", EXPIRES_AT)
                .unwrap(),
            URL
        );
    }
}
