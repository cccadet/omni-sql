//! Signing in to Google's APIs (BigQuery, Firestore): a service account key,
//! gcloud's own sign-in, or an access token.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::http::transport_error;
use crate::jwt::RsaKey;

const GOOGLE_TOKENS: &str = "https://oauth2.googleapis.com/token";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

pub enum Auth {
    None,
    Token(String),
    /// A service account: a signed claim is exchanged for a token.
    Account { email: String, key: Box<RsaKey>, key_id: Option<String>, tokens: Url },
    /// A person's sign-in kept by gcloud.
    Person { client_id: String, client_secret: String, refresh_token: String, tokens: Url },
}

impl Auth {
    /// Reads a service account key or gcloud's credentials file. Also returns
    /// the project a person's requests count against.
    pub fn from_file(path: &Path) -> Result<(Self, Option<String>)> {
        let content = std::fs::read_to_string(path).with_context(|| format!("cannot read the credentials file {}", path.display()))?;
        // Without the parser's message, which may quote the file.
        let file: Value = serde_json::from_str(&content).map_err(|_| anyhow!("{} is not a JSON credentials file", path.display()))?;
        let field = |key: &str| match text(&file, key) {
            "" => Err(anyhow!("the credentials file {} has no {key}", path.display())),
            value => Ok(value.to_string()),
        };
        match text(&file, "type") {
            "service_account" => {
                let tokens = Url::parse(file["token_uri"].as_str().unwrap_or(GOOGLE_TOKENS)).ok();
                let safe = |u: &Url| u.scheme() == "https" || u.host_str() == Some("127.0.0.1");
                let auth = Auth::Account {
                    email: field("client_email")?,
                    key: Box::new(RsaKey::from_pem(&field("private_key")?, None)?),
                    key_id: field("private_key_id").ok(),
                    tokens: tokens.filter(safe).context("the credentials file has an invalid token_uri")?,
                };
                Ok((auth, None))
            }
            "authorized_user" => {
                let auth = Auth::Person {
                    client_id: field("client_id")?,
                    client_secret: field("client_secret")?,
                    refresh_token: field("refresh_token")?,
                    tokens: Url::parse(GOOGLE_TOKENS)?,
                };
                Ok((auth, field("quota_project_id").ok()))
            }
            other => bail!("credentials of type \"{other}\" are not supported: use a service account key or gcloud auth application-default login"),
        }
    }
}

/// Where Google's own tools look for the sign-in of this computer.
fn default_credentials() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(file) = set("GOOGLE_APPLICATION_CREDENTIALS") {
        return Some(file);
    }
    let folder = set("CLOUDSDK_CONFIG").or_else(|| if cfg!(windows) { Some(set("APPDATA")?.join("gcloud")) } else { Some(set("HOME")?.join(".config/gcloud")) })?;
    Some(folder.join("application_default_credentials.json")).filter(|f| f.is_file())
}

/// The sign-in of one connection, with the token in use.
pub struct SignIn {
    auth: Auth,
    /// The project a person's requests count against.
    pub quota_project: Option<String>,
    scope: &'static str,
    token: Mutex<Option<(String, Instant)>>,
}

impl SignIn {
    pub fn new(auth: Auth, quota_project: Option<String>, scope: &'static str) -> Self {
        Self { auth, quota_project, scope, token: Mutex::default() }
    }

    /// For emulators: no credentials are sent.
    pub fn none() -> Self {
        Self::new(Auth::None, None, "")
    }

    /// The key file, else the token given as the password, else the sign-in
    /// Google's own tools keep on this computer.
    pub fn choose(key_file: Option<&str>, password: Option<&str>, scope: &'static str) -> Result<Self> {
        let (auth, quota_project) = if let Some(path) = key_file {
            Auth::from_file(Path::new(path))?
        } else if let Some(token) = password.map(str::trim).filter(|p| !p.is_empty()) {
            (Auth::Token(token.to_string()), None)
        } else {
            let file = default_credentials().context(
                "authentication failed: no credentials found. Choose a service account key file, or run: gcloud auth application-default login",
            )?;
            Auth::from_file(&file)?
        };
        Ok(Self::new(auth, quota_project, scope))
    }

    /// Whether a refused token can be replaced by a new one.
    pub fn renews(&self) -> bool {
        matches!(self.auth, Auth::Account { .. } | Auth::Person { .. })
    }

    /// Forgets the token, so the next request asks for another.
    pub async fn expire(&self) {
        *self.token.lock().await = None;
    }

    pub async fn bearer(&self, http: &Client) -> Result<Option<String>> {
        let (url, form) = match &self.auth {
            Auth::None => return Ok(None),
            Auth::Token(token) => return Ok(Some(token.clone())),
            Auth::Account { tokens, .. } | Auth::Person { tokens, .. } => (tokens, &self.auth),
        };
        let mut token = self.token.lock().await;
        if let Some((token, until)) = &*token
            && Instant::now() < *until
        {
            return Ok(Some(token.clone()));
        }
        let form: Vec<(&str, String)> = match form {
            Auth::Account { email, key, key_id, tokens } => {
                let now = chrono::Utc::now().timestamp();
                let claims = json!({ "iss": email, "scope": self.scope, "aud": tokens.as_str(), "iat": now, "exp": now + 3600 });
                vec![("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer".into()), ("assertion", key.sign(&claims, key_id.as_deref())?)]
            }
            Auth::Person { client_id, client_secret, refresh_token, .. } => vec![
                ("grant_type", "refresh_token".into()),
                ("client_id", client_id.clone()),
                ("client_secret", client_secret.clone()),
                ("refresh_token", refresh_token.clone()),
            ],
            _ => return Ok(None),
        };
        let response = http.post(url.clone()).form(&form).timeout(CONNECT_TIMEOUT).send().await.map_err(transport_error).context("cannot sign in to Google")?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or_default();
        let Some(new) = body["access_token"].as_str().filter(|t| status.is_success() && !t.is_empty()) else {
            let parts: Vec<&str> = [text(&body, "error"), text(&body, "error_description")].into_iter().filter(|p| !p.is_empty()).collect();
            bail!("authentication failed: {}", if parts.is_empty() { format!("the sign-in server answered {status}") } else { parts.join(": ") });
        };
        let seconds = body["expires_in"].as_u64().unwrap_or(3600);
        // Renewed five minutes early.
        let usable = if seconds > 600 { seconds - 300 } else { seconds / 2 };
        *token = Some((new.to_string(), Instant::now() + Duration::from_secs(usable)));
        Ok(Some(new.to_string()))
    }
}
