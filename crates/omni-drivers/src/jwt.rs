//! What signing in to BigQuery and Snowflake with an RSA key takes: reading
//! the key's PEM file (also one protected by a passphrase) and signing RS256
//! tokens.
//!
//! `ring` signs but does not open protected keys; `pkcs8` does, also those
//! with the 3DES of Snowflake's own instructions.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
use ring::signature::RSA_PKCS1_SHA256;
use pkcs8::EncryptedPrivateKeyInfoRef;
use ring::{digest, rand, rsa};
use serde_json::{Value, json};

pub struct RsaKey(rsa::KeyPair);

impl RsaKey {
    /// Reads a PKCS#8 or PKCS#1 PEM. The passphrase is only used, and only
    /// required, by a protected key.
    pub fn from_pem(pem: &str, passphrase: Option<&str>) -> Result<Self> {
        let (label, body) = pem_block(pem).context("the private key file is not a PEM key")?;
        if body.contains(':') {
            bail!("this format of protected private key is not supported: convert it with openssl pkcs8 -topk8 -v2 aes-256-cbc");
        }
        let body: String = body.split_whitespace().collect();
        let der = BASE64_STANDARD.decode(body).map_err(|_| anyhow!("the private key file is damaged"))?;
        let key = match label {
            "PRIVATE KEY" => rsa::KeyPair::from_pkcs8(&der),
            "RSA PRIVATE KEY" => rsa::KeyPair::from_der(&der),
            "ENCRYPTED PRIVATE KEY" => {
                let passphrase = passphrase.filter(|p| !p.is_empty()).context("the private key is protected: enter its passphrase as the password")?;
                // Garbage that passes for padding is still a wrong passphrase.
                return rsa::KeyPair::from_pkcs8(decrypt(&der, passphrase)?.as_bytes()).map(Self).map_err(|_| wrong_passphrase());
            }
            other => bail!("the file holds a {other}, not an RSA private key"),
        };
        key.map(Self).map_err(|e| anyhow!("the private key was not accepted ({e}): it must be RSA, of 2048 to 4096 bits"))
    }

    /// A signed token with these claims.
    pub fn sign(&self, claims: &Value, key_id: Option<&str>) -> Result<String> {
        let mut header = json!({ "alg": "RS256", "typ": "JWT" });
        if let Some(id) = key_id {
            header["kid"] = id.into();
        }
        let part = |v: &Value| BASE64_URL_SAFE_NO_PAD.encode(v.to_string());
        let mut token = format!("{}.{}", part(&header), part(claims));
        let mut signature = vec![0; self.0.public().modulus_len()];
        self.0
            .sign(&RSA_PKCS1_SHA256, &rand::SystemRandom::new(), token.as_bytes(), &mut signature)
            .map_err(|_| anyhow!("signing with the private key failed"))?;
        token.push('.');
        token.push_str(&BASE64_URL_SAFE_NO_PAD.encode(signature));
        Ok(token)
    }

    /// `SHA256:` and the digest of the public key's SubjectPublicKeyInfo:
    /// what Snowflake shows as RSA_PUBLIC_KEY_FP.
    pub fn fingerprint(&self) -> String {
        // rsaEncryption, NULL
        const ALGORITHM: [u8; 15] = [0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00];
        let bits = [&[0], self.0.public().as_ref()].concat();
        let info = der_value(0x30, &[&ALGORITHM[..], &der_value(0x03, &bits)].concat());
        format!("SHA256:{}", BASE64_STANDARD.encode(digest::digest(&digest::SHA256, &info)))
    }
}

/// The first key of a PEM text: its label and what is between the marks.
fn pem_block(pem: &str) -> Option<(&str, &str)> {
    let mut rest = pem;
    loop {
        let (label, body) = rest.split_once("-----BEGIN ")?.1.split_once("-----")?;
        let (body, after) = body.split_once("-----END ")?;
        if label.ends_with("PRIVATE KEY") {
            return Some((label, body));
        }
        rest = after;
    }
}

fn wrong_passphrase() -> anyhow::Error {
    anyhow!("authentication failed: wrong passphrase for the private key")
}

fn der_value(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let used = &bytes[bytes.iter().position(|b| *b != 0).unwrap_or(0)..];
        out.push(0x80 | used.len() as u8);
        out.extend(used);
    }
    out.extend(content);
    out
}

/// The PKCS#8 key inside a protected one.
fn decrypt(der: &[u8], passphrase: &str) -> Result<pkcs8::SecretDocument> {
    let key = EncryptedPrivateKeyInfoRef::try_from(der).map_err(|_| anyhow!("the private key file is damaged"))?;
    // Decryption fails for a wrong passphrase and for a protection it lacks.
    key.decrypt(passphrase).map_err(|e| match e {
        pkcs8::Error::EncryptedPrivateKey(pkcs8::pkcs5::Error::DecryptFailed) => wrong_passphrase(),
        e => anyhow!("the private key's protection is not supported ({e}): rewrite it with openssl pkcs8 -topk8 -v2 aes-256-cbc"),
    })
}

/// A throwaway key for the tests, and a small HTTP server that answers them.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use base64::Engine as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// `openssl pkcs8 -topk8 -v2 des3` and `-v2 aes-256-cbc -iter 5000` of one
    /// key made for these tests, with the passphrase `frase`.
    pub const DES3: &str = "\
        MIIFJDBWBgkqhkiG9w0BBQ0wSTAxBgkqhkiG9w0BBQwwJAQQKDEqXJp6MWsXxW9EK9yi3wICCAAwDAYIKoZIhvcNAgkFADAUBggqhkiG9w0DBwQIFM2x+QUEdl0EggTIN046n9RKUXiX\
        MZqSGihbtxIizZLTorWbpTeGBzAzjyt/51uoRFgFPWEq2Dyqmf40fVRNELpHp1xoaoEJhfDBJaNgTtV6+zjmnZ53tOx0ml29w0UpJtp+0ubSGDn8unkCW/8vA1+4bYf0YRQMDv5rk5nN\
        ygijcEMxco5BfJIsbtGZPCHfmcwBdI4kjRFqlHc9SIoHsF6Shi3CD2s48T3/+gaoPj5ZmdxQb+qhR9+IuYoXJSLQJdsI1rJpmOCRWOEy40EA9nJ8+S7+OC8G66sYyxtqnbmyI+IF+o4I\
        dH7oFjdHhjZFbb9U7Qvko7lTKO1vYkZHlrsmsNYF6zeDaIwHWecHBc0aeTqeO9hXpUrlqFM1gE0qPR5HLQ7RDAStcW5P8M3ngUbTMHOKNRnDXg3qfhV5P/PBYyV2qetUYEppumUEo7Xo\
        EA/n2LVr6xp6XQO+m2375qDRI1sL6n43fgicTR4KuC2netNgVx9da9mDhSMzkjbXJUcM9ZSoLl4SiIsJM5F94IPMpQBsy/uNmaBTL0IOGLRI+35PXJNKdgQSU/zp/RlC3YGkCF/ZeXTt\
        Bw0g/Gpn23vzx77JaHIXgWXmX6EDP6tks3b7MLVrK+pUeiy3YEPPC8Ff9HXEIbXljPlyjFmlRIFtSYRWjZokOkk7EDoWnLM8GqYREZ/hfauIvbl0iQxsB6KYBpmSqbjiMSdP/01ZhB70\
        zAH1ToTVAAC0+QyIW4Dba/rmJ7w8BODh/w8oPrmuU/rsFj8SdYAjdKtWa72MTbbyzKzaVtOPucK8UON2ZlREZSYf3hkqCDiycNlwK7d4LepFwWVijpK/q+Z2h9K9TZCQHhqrRvj86eJ1\
        XVCIwG6VJ7HZH4X1uCayL+zIt+io4yrFtStQ0Ai+JUVv3ugUDCu/icMAmqo6BcnyJVx6haN2qDIJWH603S+fg3v/Pufdb1jFllPjnB8vD2e6X/VvVAZeewD9s7vOLp8jvNFyICx2dWVW\
        93K/PE/yqAMSgx/Q3PzfsRtRBKEPGvw7T4qSjs8qhYl7xsfK67lGQK/OcamCKYMzKrzKlxxlkgiR6Nquc7lAoOyGiqj567X1pW0PsHxIPu2lEU6+TXjqCY+ETxvV2mQK4ZQDDXefLg2r\
        m8KCiVG5oarzCiFwOa09HX4eDhs3fTbqdmmbQb+F5KH/C9tJDN61YXcaEBJ9+55UIDIpojCBnJLm/Ukj0He164echqpYw11gosKb3V2ZdPw08TglKwqhMtneFHho407kul5xnWDxL4d2\
        Zwi1ZB3p4MnNDIGrPCyw7QMHn09Cl6CmzgJ1cS9D+y86xjrESalzsPYfJlIfh3Wi8LNMxiExm7i01AvDaFZOvJHdqXzoLV6mqHvF3wt0qB5lpksOjHqvRlzSy2bvWkxQunTiCz0Fk56H\
        NVLCVYRAcqsYGK0bfYyTxUYtd1WqnIHjDSMCxEgDp//1eK+AXaH3pu60syytIWKh6Q4Bzwd6gjQJLpFN7WL+UGkrxmdS6Nsb3uUFlHM7i5G7SDUPFoFSpZvydRy++ycioCfXYvCq8Cx2\
        vwzpvBqsvcdbT7ucsP+HhRxu4oEYUg9dBajifBCoUCmhgpJr2J0EPuFzkepoaM+7sd7oOXQk2E42mT2c";    pub const AES: &str = "\
        MIIFNTBfBgkqhkiG9w0BBQ0wUjAxBgkqhkiG9w0BBQwwJAQQmTxC/P1LRX/iuZVZbk4MUAICE4gwDAYIKoZIhvcNAgkFADAdBglghkgBZQMEASoEEJryqInN2FpbC61SzRRBH8IEggTQ\
        zTh7oaUm39ktNkmnHt+bSylqv0Ddg8qrUqh0NB/yLJ4ui996WEnenleZnF2nzTTFAWOymRHC5zbvAdH8+aq5YChY9ldeqFrek8u3bGBCJLjSqEjI5+y39pPdu5l4n2tzJjW83Ha8A5cw\
        rR8wbo7OW3GRK1tEUAkUlkK51NODeSKRcqCYcINIw0Dhg19Du+rTZCoh57aJDFsMFJ5xog+/QGUK5T9Le+lOtahfXG8IOcor2s5IJfw2A/wjipGDK2dI/Nef1sozDTC3fmBSDKc7ZJQe\
        Cx7y2RVEMz0QbX+mDAMzWSzEr3cCP8wxEwjMQY0lIZ1/8YgH7lyjOX4Rkw1HeN3V47gJyomZvpGb3YgPMevy9QIE5NRVCULI0+0jyljo4lK9BC5zZp73fVAvzcpiCmXpEx3nkEkqNZE6\
        3UhH9EsM07kk8EL0OCLFax7Zluh+XkpDlsFFlwkmjNmxNZtXL/ZAApfrCE/v1GhVLASvhpggtQNd42AwpyewViYcKxJd0c4CKGNIn3rYP3ZhLJBbtnMlqW0u0l7CGTosa1BI9aFBDOO1\
        7z1odoRCo7JCAZ649NVXV9b4gE0VPM6M+fPp5RQrPR7QYKjGIICSkrDKQrfTeSY+ryxWmD4IliCzBc6ZgpSdCqEEdpHxgGzWsARXfPw0C8UhyxQe8woSn7NIpGlp9NGEgoznAXWp/gLu\
        PNKZhD4AyJIvo3BiDm75BAkxdVwJMkNd2dUV8fcy9M1X7fuEslENQtn9vTRSEty6+lDkHbiwVUBbiN2t9UTx5BrW3jLr6URueHE0qfUutdF9Rjnl4o+3fzHZgpvNcv45FGL2COnLfa6K\
        tdG4y2AkuLUH5rJNOFkewdeR45Ss224o/IHi/OZfZmooeG/Hb2RLLbFrjAyTAYAS+a1e8gOf+/oGv+nPAFRXwPXX59U4SKLanj9cIO8gInG2g2ndBENsffNlZjloCh8th+WnonwGQRe9\
        rCstEJ0w+b/qN41eo6ue/nNEnFppnOhODRu3Dg5HxzaesuzM18zjQYLhhv44spSoeOKnkoJsgHITftgaJor/o8JSRnq+BaZSg1Bpaye8H5WmyNeKUb7uuwiF+VboXrG0wriYzfnqKLml\
        E5KROGR/xGRV74MUuE92tPdOJuV2XhueP3hdoo3M43FxRjx/e2REyABYDysV9K3lUGfN4TbJPoOB/i/HsDE0JVao4J56iO2PJsCQ/xO7NeCO5xA91tczqh8QsAto2Z8uwoxNnmWsMstq\
        gZR++CduwgLJTes4m2mQtM4ciJ7wbOtn+C8O5F40bLoYXIAF0cJaIlwk2dsWKyDA3LmDQl8I2rBm1roM1eb/3PARVbkdgYGVakwyN472H4jaCEOWvppne3gaiuf/wr+LKOeBAtA7LINj\
        py3Woz/8UXmGskojPrxp+M1b1RNB8NHfjD9cCJrRX4XnUvgBB4kyCjef5Gg/qYcZgbG0A2AnE+/WfXOyRMi8a/9cN00XY28cD/PygFAKisNyfagMzPiZOaDFBIg7nDXfWPUSxQH1cASh\
        Th1EDw3rmfsAdDXt4os1y5e2Evpt0D2cDrBSBYhSEQKxa+9mY4CpC6aXH6V90/l/ib4hAhUre/MPI/0G8Vs257YCpj1lcO6CvLcFGVk=";    /// openssl rsa -pubout -outform DER | openssl dgst -sha256 -binary | base64
    pub const FINGERPRINT: &str = "SHA256:6EuTruMeVjKHTKFdiWb9xyGVU0y2+FuAcKmvgZ1G7Ps=";

    pub fn pem(label: &str, body: &str) -> String {
        format!("-----BEGIN {label}-----\r\n{body}\r\n-----END {label}-----\r\n")
    }

    /// The same key without protection.
    pub fn plain_pem() -> String {
        let der = super::decrypt(&super::BASE64_STANDARD.decode(AES).unwrap(), "frase").unwrap();
        pem("PRIVATE KEY", &super::BASE64_STANDARD.encode(der.as_bytes()))
    }

    #[derive(Debug, Clone)]
    pub struct Request {
        /// Method, path and query: `GET /a?b=c`.
        pub line: String,
        /// Lower-case names.
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Request {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        }

        pub fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).unwrap_or_default()
        }
    }

    pub struct Reply {
        pub status: u16,
        pub gzip: bool,
        pub body: Vec<u8>,
        pub after: Duration,
    }

    pub fn reply(status: u16, body: serde_json::Value) -> Reply {
        Reply { status, gzip: false, body: body.to_string().into_bytes(), after: Duration::ZERO }
    }

    /// Serves `answer` on a free port: its address and the requests so far.
    pub async fn serve(answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<Request>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let (log, answer) = (seen.clone(), Arc::new(answer));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (log, answer) = (log.clone(), answer.clone());
                tokio::spawn(async move {
                    let mut data = vec![];
                    let head = loop {
                        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end;
                        }
                        if stream.read_buf(&mut data).await.unwrap_or(0) == 0 {
                            return;
                        }
                    };
                    let text = String::from_utf8(data[..head].to_vec()).unwrap();
                    let mut lines = text.split("\r\n");
                    let line = lines.next().unwrap().trim_end_matches(" HTTP/1.1").to_string();
                    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(": ")).map(|(n, v)| (n.to_lowercase(), v.to_string())).collect();
                    let length: usize = headers.iter().find(|(n, _)| n == "content-length").map_or(0, |(_, v)| v.parse().unwrap());
                    while data.len() < head + 4 + length {
                        if stream.read_buf(&mut data).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let request = Request { line, headers, body: String::from_utf8(data[head + 4..].to_vec()).unwrap() };
                    log.lock().unwrap().push(request.clone());
                    let r = answer(&request);
                    tokio::time::sleep(r.after).await;
                    let encoding = if r.gzip { "Content-Encoding: gzip\r\n" } else { "" };
                    let head = format!("HTTP/1.1 {} X\r\nContent-Type: application/json\r\n{encoding}Content-Length: {}\r\nConnection: close\r\n\r\n", r.status, r.body.len());
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&r.body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (address, seen)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{AES as AES_KEY, DES3, FINGERPRINT, pem, plain_pem};
    use super::*;

    #[test]
    fn opens_keys_as_openssl_writes_them() {
        for protected in [DES3, AES_KEY] {
            let key = RsaKey::from_pem(&pem("ENCRYPTED PRIVATE KEY", protected), Some("frase")).unwrap();
            assert_eq!(key.fingerprint(), FINGERPRINT);
        }
        assert_eq!(RsaKey::from_pem(&plain_pem(), None).unwrap().fingerprint(), FINGERPRINT);
    }

    #[test]
    fn a_key_that_does_not_open_says_why() {
        let error = |pem: &str, passphrase| format!("{:#}", RsaKey::from_pem(pem, passphrase).err().unwrap());
        let protected = pem("ENCRYPTED PRIVATE KEY", AES_KEY);
        let wrong = error(&protected, Some("outra-senha"));
        assert!(wrong.contains("authentication failed") && !wrong.contains("outra-senha"), "{wrong}");
        assert!(error(&protected, None).contains("passphrase"));
        assert!(error(&pem("ENCRYPTED PRIVATE KEY", &AES_KEY[..400]), Some("frase")).contains("damaged"));
        assert!(error("not a key", None).contains("PEM"));
        assert!(error(&pem("EC PRIVATE KEY", "AAAA"), None).contains("EC PRIVATE KEY"));
    }

    #[test]
    fn tokens_verify_with_the_public_key() {
        let key = RsaKey::from_pem(&plain_pem(), None).unwrap();
        let token = key.sign(&json!({ "iss": "ana" }), Some("k1")).unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        let decode = |p: &str| serde_json::from_slice::<Value>(&BASE64_URL_SAFE_NO_PAD.decode(p).unwrap()).unwrap();
        assert_eq!(decode(parts[0]), json!({ "alg": "RS256", "typ": "JWT", "kid": "k1" }));
        assert_eq!(decode(parts[1]), json!({ "iss": "ana" }));
        ring::signature::UnparsedPublicKey::new(&ring::signature::RSA_PKCS1_2048_8192_SHA256, key.0.public().as_ref())
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &BASE64_URL_SAFE_NO_PAD.decode(parts[2]).unwrap())
            .unwrap();
    }
}
