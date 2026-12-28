//! HTTP to GitHub as an App (ADR 0054 G1): a signed request gets a token of an hour, which stays in memory. Reads are conditional
//! (ETag), and a rate limit is waited out (G11).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agents_forge::Error;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};

use crate::text::base64;

const USER_AGENT: &str = concat!("hobnix-agents/", env!("CARGO_PKG_VERSION"));
const MAX_ANSWER: u64 = 10 * 1024 * 1024;
/// Pages of 100 that one list is read for. More is an error: a cut list could hide who set a mark.
const MAX_PAGES: u32 = 20;
const MAX_CACHED: usize = 300;

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn failed(what: &str, why: impl std::fmt::Display) -> Error {
    Error(format!("{what}: {why}"))
}

/// The key as GitHub hands it out (PKCS#1) or as PKCS#8.
fn key(pem: &str) -> Result<RsaKeyPair, Error> {
    let mut der = Vec::new();
    let (mut bits, mut n) = (0u32, 0u32);
    for c in pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .flat_map(str::chars)
    {
        let value = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32 + 26,
            '0'..='9' => c as u32 - '0' as u32 + 52,
            '+' => 62,
            '/' => 63,
            _ => continue,
        };
        bits = (bits << 6) | value;
        n += 6;
        if n >= 8 {
            n -= 8;
            der.push((bits >> n & 255) as u8);
        }
    }
    let parsed = if pem.contains("BEGIN RSA PRIVATE KEY") {
        RsaKeyPair::from_der(&der)
    } else {
        RsaKeyPair::from_pkcs8(&der)
    };
    // the reason is not passed on: nothing of the key reaches a message
    parsed.map_err(|_| Error("the App key is not an RSA private key".into()))
}

fn jwt(app: u64, key: &RsaKeyPair, at: i64) -> Result<String, Error> {
    let head = base64(
        json!({"alg": "RS256", "typ": "JWT"}).to_string().as_bytes(),
        true,
    );
    // a minute back for a clock that runs ahead; GitHub allows ten minutes
    let claims = json!({"iat": at - 60, "exp": at + 540, "iss": app.to_string()});
    let signed = format!("{head}.{}", base64(claims.to_string().as_bytes(), true));
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .map_err(|_| Error("the App key could not sign".into()))?;
    Ok(format!("{signed}.{}", base64(&signature, true)))
}

struct Answer {
    status: u16,
    body: Value,
    etag: Option<String>,
}

pub(crate) struct Api {
    base: String,
    app: u64,
    installation: u64,
    key: RsaKeyPair,
    token: Option<(String, i64)>,
    agent: ureq::Agent,
    /// url -> (etag, body), kept in a file: a tick is a process of its own.
    cache: BTreeMap<String, (String, String)>,
    /// No request before this time.
    wait_until: i64,
    file: PathBuf,
}

impl Api {
    pub fn new(
        base: &str,
        app: u64,
        installation: u64,
        pem: &str,
        file: PathBuf,
    ) -> Result<Self, Error> {
        // the credential goes over HTTPS only; plain HTTP is for a test server on this machine
        if !base.starts_with("https://") && !base.starts_with("http://127.0.0.1:") {
            return Err(Error("the API address must be https".into()));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(USER_AGENT)
            .build()
            .into();
        let stored: Value = std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let cache = stored["cache"]
            .as_object()
            .map(|o| {
                o.iter()
                    .filter_map(|(url, v)| {
                        Some((url.clone(), (v[0].as_str()?.into(), v[1].as_str()?.into())))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            base: base.trim_end_matches('/').into(),
            app,
            installation,
            key: key(pem)?,
            token: None,
            agent,
            cache,
            wait_until: stored["wait_until"].as_i64().unwrap_or(0),
            file,
        })
    }

    fn save(&self) {
        let cache: serde_json::Map<String, Value> = self
            .cache
            .iter()
            .take(MAX_CACHED)
            .map(|(url, (etag, body))| (url.clone(), json!([etag, body])))
            .collect();
        // losing it costs requests, nothing else
        let _ = std::fs::write(
            &self.file,
            json!({"cache": cache, "wait_until": self.wait_until}).to_string(),
        );
    }

    fn send(
        &mut self,
        method: &str,
        path: &str,
        auth: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<Answer, Error> {
        if now() < self.wait_until {
            return Err(Error("GitHub's rate limit: waiting".into()));
        }
        let what = format!("GitHub {method} {path}");
        let mut request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("Authorization", auth);
        if let Some(etag) = etag {
            request = request.header("If-None-Match", etag);
        }
        let payload = body.map(Value::to_string).unwrap_or_default();
        let request = request.body(payload).map_err(|e| failed(&what, e))?;
        let request = self
            .agent
            .configure_request(request)
            .allow_non_standard_methods(true)
            .http_status_as_error(false)
            .build();
        let mut response = self.agent.run(request).map_err(|e| failed(&what, e))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (etag, remaining, reset, retry) = (
            header("etag"),
            header("x-ratelimit-remaining"),
            header("x-ratelimit-reset"),
            header("retry-after"),
        );
        if matches!(status, 403 | 429) && (remaining.as_deref() == Some("0") || retry.is_some()) {
            let after = retry.and_then(|s| s.parse::<i64>().ok()).map(|s| now() + s);
            let at = after
                .or_else(|| reset.and_then(|s| s.parse().ok()))
                .unwrap_or(now() + 60);
            self.wait_until = at;
            self.save();
            return Err(Error("GitHub's rate limit: waiting".into()));
        }
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER)
            .read_to_string()
            .map_err(|e| failed(&what, e))?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(Answer { status, body, etag })
    }

    /// The installation token, asked for again when it has less than five minutes left.
    pub fn token(&mut self) -> Result<String, Error> {
        if let Some((token, until)) = &self.token
            && now() < until - 300
        {
            return Ok(token.clone());
        }
        let auth = format!("Bearer {}", jwt(self.app, &self.key, now())?);
        let path = format!("/app/installations/{}/access_tokens", self.installation);
        let answer = self.send("POST", &path, &auth, None, None)?;
        let token = answer.body["token"]
            .as_str()
            .filter(|_| answer.status == 201);
        let token = token
            .ok_or_else(|| Error(format!("GitHub gave no token (status {})", answer.status)))?
            .to_string();
        self.token = Some((token.clone(), now() + 3600));
        Ok(token)
    }

    fn call(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Error> {
        let auth = format!("Bearer {}", self.token()?);
        let cached = if method == "GET" {
            self.cache.get(path).cloned()
        } else {
            None
        };
        let answer = self.send(
            method,
            path,
            &auth,
            body,
            cached.as_ref().map(|c| c.0.as_str()),
        )?;
        match (answer.status, cached) {
            (304, Some((_, text))) => {
                serde_json::from_str(&text).map_err(|e| failed("GitHub cache", e))
            }
            (200..=299, _) => {
                if method == "GET"
                    && let Some(etag) = answer.etag
                {
                    self.cache
                        .insert(path.into(), (etag, answer.body.to_string()));
                    self.save();
                }
                Ok(answer.body)
            }
            (status, _) => Err(Error(format!("GitHub {method} {path}: status {status}"))),
        }
    }

    pub fn get(&mut self, path: &str) -> Result<Value, Error> {
        self.call("GET", path, None)
    }

    pub fn post(&mut self, path: &str, body: &Value) -> Result<Value, Error> {
        self.call("POST", path, Some(body))
    }

    pub fn patch(&mut self, path: &str, body: &Value) -> Result<Value, Error> {
        self.call("PATCH", path, Some(body))
    }

    pub fn delete(&mut self, path: &str) -> Result<(), Error> {
        self.call("DELETE", path, None).map(|_| ())
    }

    pub fn graphql(&mut self, query: &str, variables: Value) -> Result<Value, Error> {
        let answer = self.post("/graphql", &json!({"query": query, "variables": variables}))?;
        if let Some(errors) = answer["errors"].as_array()
            && !errors.is_empty()
        {
            return Err(failed(
                "GitHub GraphQL",
                errors[0]["message"].as_str().unwrap_or("error"),
            ));
        }
        Ok(answer["data"].clone())
    }

    /// Every entry of a list, page by page. `field` names the list inside an object, or "" for a plain list.
    pub fn list(&mut self, path: &str, field: &str) -> Result<Vec<Value>, Error> {
        let join = if path.contains('?') { '&' } else { '?' };
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let answer = self.get(&format!("{path}{join}per_page=100&page={page}"))?;
            let entries = if field.is_empty() {
                &answer
            } else {
                &answer[field]
            };
            let entries = entries
                .as_array()
                .ok_or_else(|| failed("GitHub", format!("{path} is not a list")))?;
            all.extend(entries.iter().cloned());
            if entries.len() < 100 {
                return Ok(all);
            }
        }
        Err(failed("GitHub", format!("{path} is too long")))
    }
}
