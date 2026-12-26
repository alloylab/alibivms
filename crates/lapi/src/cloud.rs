//! Star4Live (Uniview EZCloud) account API: sign-in, the account's devices and channels, a tunnel
//! for LAPI calls, and what is needed to open a video relay to a device.
//!
//! Request shapes are in `docs/star4live-cloud.md`.

use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{Error, Result};

pub const DEFAULT_SERVER: &str = "https://global.star4live.com";
const OK: i64 = 200;

/// `md5(m + m[0..8])` with `m = md5(password)`: what the portal sends as the password. Kept
/// instead of the password itself.
pub fn password_hash(password: &str) -> String {
    let m = format!("{:x}", md5::compute(password.as_bytes()));
    format!("{:x}", md5::compute(format!("{m}{}", &m[..8]).as_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub name: String,
    pub model: String,
    pub firmware: String,
    /// 1 is an NVR.
    pub kind: i64,
    pub online: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudChannel {
    pub number: u32,
    pub name: String,
    pub online: bool,
}

#[derive(Deserialize)]
struct Envelope {
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Value,
}

struct Session {
    base: String,
    token: String,
}

/// One signed-in Star4Live account. Signs in on first use and again whenever the token is refused.
pub struct Account {
    http: reqwest::Client,
    login_name: String,
    password_hash: String,
    hard_id: String,
    session: Mutex<Option<Session>>,
}

impl Account {
    /// `password_hash` is [`password_hash`] of the password; `hard_id` is any id that stays the same
    /// for this installation.
    pub fn new(login_name: &str, password_hash: &str, hard_id: &str) -> Result<Self> {
        let http = crate::http_client(Duration::from_secs(20), Duration::from_secs(8))?;
        Ok(Self {
            http,
            login_name: login_name.to_string(),
            password_hash: password_hash.to_string(),
            hard_id: hard_id.to_string(),
            session: Mutex::new(None),
        })
    }

    pub fn login_name(&self) -> &str {
        &self.login_name
    }

    /// One POST, with the HTTP status alongside the decoded envelope. A 401/403 whose body is not
    /// an envelope is reported as one with that status as its code, so callers see the refusal.
    async fn raw(
        &self,
        base: &str,
        path: &str,
        token: Option<&str>,
        body: &Value,
    ) -> Result<(StatusCode, Envelope)> {
        let url = format!("{base}{path}");
        let mut req = self.http.post(&url).json(body);
        if let Some(t) = token {
            req = req.header(reqwest::header::AUTHORIZATION, t);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let text = crate::read_text(resp, &url).await?;
        let env = match serde_json::from_str(&text) {
            Ok(e) => e,
            Err(_) if http_refused(status) => Envelope {
                code: status.as_u16().into(),
                message: format!("HTTP {status}"),
                data: Value::Null,
            },
            Err(e) => {
                return Err(Error::Decode {
                    url,
                    detail: format!("HTTP {status}: {e}"),
                });
            }
        };
        Ok((status, env))
    }

    /// Finds the account's server and signs in, replacing any current session. The sign-in dialog
    /// uses this; everything else signs in only when there is no session (see `session`).
    pub async fn login(&self) -> Result<()> {
        let mut guard = self.session.lock().await;
        self.sign_in(&mut guard).await
    }

    /// Signs in again after `used` was refused, unless another call already did (then the
    /// current token is simply used next).
    async fn relogin(&self, used: &str) -> Result<()> {
        let mut guard = self.session.lock().await;
        if guard.as_ref().map(|s| s.token.as_str()) != Some(used) {
            return Ok(());
        }
        tracing::warn!(account = %self.login_name, "Star4Live token refused, signing in again");
        self.sign_in(&mut guard).await
    }

    /// The sign-in exchange, with the session lock already held.
    async fn sign_in(&self, guard: &mut Option<Session>) -> Result<()> {
        *guard = None;
        let (_, found) = self
            .raw(
                DEFAULT_SERVER,
                "/openapi/user/account/server/getbyloginname",
                None,
                &json!({ "loginName": self.login_name }),
            )
            .await?;
        let base = match found.data["serverAddress"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(a) => cloud_https_base(a)?,
            None if found.code == OK => DEFAULT_SERVER.to_string(),
            None => return Err(Error::Login(cloud_message(found.code, &found.message))),
        };
        let body = json!({
            "username": self.login_name,
            "password": self.password_hash,
            "clientId": "",
            "passwordVersion": 1,
            "clientName": "ucs-bs",
            "hardId": self.hard_id,
            "platform": cloud_platform(),
        });
        let (_, r) = self
            .raw(&base, "/openapi/user/account/token/get", None, &body)
            .await?;
        if r.code != OK {
            return Err(Error::Login(cloud_message(r.code, &r.message)));
        }
        let Some(token) = r.data["accessToken"].as_str().filter(|t| !t.is_empty()) else {
            // Two-step verification and captcha challenges come back without a token.
            let keys: Vec<&str> = r
                .data
                .as_object()
                .map(|o| o.keys().map(String::as_str).collect())
                .unwrap_or_default();
            return Err(Error::Login(format!(
                "Star4Live asked for an extra sign-in step this app cannot do yet ({})",
                keys.join(", ")
            )));
        };
        tracing::info!(account = %self.login_name, %base, "Star4Live sign-in ok");
        *guard = Some(Session {
            base,
            token: token.to_string(),
        });
        Ok(())
    }

    /// The current `(server, token)`, signing in first if there is no session.
    pub(crate) async fn session(&self) -> Result<(String, String)> {
        let mut guard = self.session.lock().await;
        if guard.is_none() {
            self.sign_in(&mut guard).await?;
        }
        let s = guard
            .as_ref()
            .ok_or_else(|| Error::Login("not signed in".into()))?;
        Ok((s.base.clone(), s.token.clone()))
    }

    /// One API call, returning its `data`; signs in again once if the token has lapsed.
    pub async fn call_raw(&self, path: &str, body: &Value) -> Result<Value> {
        let mut retried = false;
        loop {
            let (base, token) = self.session().await?;
            let (status, r) = self.raw(&base, path, Some(&token), body).await?;
            let refused = http_refused(status) || token_refused(r.code, &r.message);
            if r.code == OK && !refused {
                return Ok(r.data);
            }
            if refused && !retried {
                retried = true;
                tracing::debug!(account = %self.login_name, %status, code = r.code, path, "Star4Live token refused");
                self.relogin(&token).await?;
                continue;
            }
            return Err(Error::Status {
                url: path.into(),
                code: r.code,
                text: r.message,
            });
        }
    }

    async fn call_as<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        let v = self.call_raw(path, body).await?;
        serde_json::from_value(v).map_err(|e| Error::Decode {
            url: path.into(),
            detail: e.to_string(),
        })
    }

    pub async fn devices(&self) -> Result<Vec<Device>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct D {
            device_serial: String,
            #[serde(default)]
            device_name: String,
            #[serde(default)]
            device_model: String,
            #[serde(default)]
            device_version: String,
            #[serde(default)]
            device_type: i64,
            #[serde(default)]
            status: i64,
        }
        #[derive(Deserialize)]
        struct Page {
            #[serde(rename = "deviceList", default)]
            list: Vec<D>,
        }
        const PAGE: usize = 50;
        let mut out = Vec::new();
        for page in 1.. {
            let p: Page = self
                .call_as(
                    "/openapi/device/list",
                    &json!({ "pageNo": page, "pageSize": PAGE }),
                )
                .await?;
            let n = p.list.len();
            out.extend(p.list.into_iter().map(|d| Device {
                name: if d.device_name.is_empty() {
                    d.device_serial.clone()
                } else {
                    d.device_name
                },
                serial: d.device_serial,
                model: d.device_model,
                firmware: d.device_version,
                kind: d.device_type,
                online: d.status == 1,
            }));
            if n < PAGE || page >= 40 {
                break;
            }
        }
        Ok(out)
    }

    pub async fn channels(&self, serial: &str) -> Result<Vec<CloudChannel>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct C {
            channel_no: u32,
            #[serde(default)]
            channel_name: String,
            #[serde(default)]
            status: i64,
            #[serde(default)]
            channel_type: Value,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            total: usize,
            #[serde(default)]
            channel_list: Vec<C>,
        }
        const PAGE: usize = 100;
        // `queryType` 1 is what the portal's camera tree asks for, and it never sends 0, which
        // can also list channels removed from the NVR's camera list as offline channels.
        const BOUND_CHANNELS: u8 = 1;
        let mut out: Vec<CloudChannel> = Vec::new();
        let mut start = 0;
        loop {
            let body = json!({ "deviceSerial": serial, "queryType": BOUND_CHANNELS, "pageStart": start, "pageSize": PAGE });
            let p: Page = self
                .call_as("/openapi/inner/device/channel/list", &body)
                .await?;
            let n = p.channel_list.len();
            for c in &p.channel_list {
                tracing::debug!(serial, channel = c.channel_no, channel_type = %c.channel_type, "Star4Live channel");
            }
            out.extend(p.channel_list.into_iter().map(|c| CloudChannel {
                name: if c.channel_name.is_empty() {
                    format!("Channel {}", c.channel_no)
                } else {
                    c.channel_name
                },
                number: c.channel_no,
                online: c.status == 1,
            }));
            start += n;
            if n == 0 || start >= p.total {
                break;
            }
        }
        out.sort_by_key(|c| c.number);
        out.dedup_by_key(|c| c.number);
        Ok(out)
    }

    /// Sends one LAPI request to the device and returns its `Response` object.
    pub async fn lapi(
        &self,
        serial: &str,
        method: &str,
        uri: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut request = json!({ "RequestURL": uri, "Method": method });
        if let Some(b) = body {
            // Not yet verified: the portal's own calls seen so far were all GETs.
            request["Data"] = b.clone();
        }
        let body = json!({ "deviceSerial": serial, "request": request });
        // The tunnel to the device fails now and then even while Star4Live lists it online: one
        // site answered 1004001 and 1004002 to two calls and the third a moment later went
        // through. A short retry keeps one dropped call from marking the whole site offline.
        let mut attempt = 1;
        let d = loop {
            match self.invoke(serial, uri, &body).await {
                Err(Error::Status { code, .. })
                    if tunnel_failed(code) && attempt < TUNNEL_ATTEMPTS =>
                {
                    tracing::debug!(
                        serial,
                        uri,
                        code,
                        attempt,
                        "Star4Live tunnel failed, retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(750 * attempt as u64)).await;
                    attempt += 1;
                }
                r => break r?,
            }
        };
        let resp = &d["response"];
        // Some firmware returns the LAPI response as a JSON string.
        let resp = match resp {
            Value::String(s) => serde_json::from_str(s).map_err(|e| Error::Decode {
                url: uri.into(),
                detail: e.to_string(),
            })?,
            v => v.clone(),
        };
        tracing::debug!(serial, uri, response = %resp, "Star4Live LAPI response");
        Ok(match resp.get("Response").or(resp.get("response")) {
            Some(r) => r.clone(),
            None => resp,
        })
    }

    /// One `lapi/invoke`, falling back to the P2P tunnel like the portal does.
    async fn invoke(&self, serial: &str, uri: &str, body: &Value) -> Result<Value> {
        Ok(
            match self.call_raw("/openapi/device/lapi/invoke", body).await {
                Ok(d) => d,
                // The portal falls back to the P2P tunnel with the same body. Not worth it when the
                // service said the request itself is bad: the fallback would fail the same way and
                // its error would hide the real one.
                Err(first @ Error::Status { code, .. }) if p2p_fallback_worthwhile(code) => {
                    match self.call_raw("/openapi/prm/device/p2p/invoke", body).await {
                        Ok(d) => d,
                        Err(e) => {
                            tracing::debug!(serial, uri, error = %e, "Star4Live P2P fallback failed too");
                            return Err(first);
                        }
                    }
                }
                Err(e) => return Err(e),
            },
        )
    }

    /// A fresh `https://<relay>/<session>?<query>` URL for one video connection.
    pub async fn relay_url(&self, serial: &str) -> Result<String> {
        let d = self
            .call_raw(
                "/openapi/device/p2p/url/get",
                &json!({ "deviceSerial": serial, "connectionProtocol": 2 }),
            )
            .await?;
        let url = d["url"].as_str().ok_or_else(|| Error::Decode {
            url: "p2p/url/get".into(),
            detail: "no url".into(),
        })?;
        cloud_https_base(url)?;
        Ok(url.to_string())
    }

    /// The device's current one-time password for user `admin`. It rotates every few minutes.
    pub async fn dynamic_password(&self, serial: &str) -> Result<String> {
        let d = self
            .call_raw(
                "/openapi/device/network/nat/list",
                &json!({ "deviceSerialList": [serial] }),
            )
            .await?;
        d["deviceList"][0]["dynamicPasswordNew"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .ok_or_else(|| Error::Decode {
                url: "network/nat/list".into(),
                detail: "no dynamic password".into(),
            })
    }
}

/// Accepts only HTTPS URLs on Star4Live or the EZCloud relay domains the portal uses.
fn cloud_https_base(value: &str) -> Result<String> {
    let raw = if value.contains("://") {
        value.trim_end_matches('/').to_string()
    } else {
        format!("https://{}", value.trim_end_matches('/'))
    };
    let url =
        url::Url::parse(&raw).map_err(|e| Error::Login(format!("bad Star4Live address: {e}")))?;
    if url.scheme() != "https" {
        return Err(Error::Login("Star4Live address must use https".into()));
    }
    let host = url.host_str().unwrap_or_default();
    if !allowed_cloud_host(host) {
        return Err(Error::Login(format!(
            "Star4Live address {host} is not a known cloud host"
        )));
    }
    Ok(raw)
}

fn allowed_cloud_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ["star4live.com", "ezforview.com"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn cloud_platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "Macintosh",
        "windows" => "Windows",
        _ => "X11; Linux",
    };
    format!("{os} {}", std::env::consts::ARCH)
}

/// HTTP statuses that mean the access token was refused, whatever the body says.
fn http_refused(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

fn token_refused(code: i64, message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    matches!(code, 401 | 403) || m.contains("token") || m.contains("login") || m.contains("expired")
}

/// Whether a failed `lapi/invoke` is worth repeating through the P2P tunnel. Codes that fault the
/// request or the session (1003 invalid parameter, 2004 bad credentials, 401/403 refused) would
/// fail the same way there.
fn p2p_fallback_worthwhile(code: i64) -> bool {
    !matches!(code, 401 | 403 | 1003 | 2004)
}

/// Tries per LAPI call when the tunnel to the device fails.
const TUNNEL_ATTEMPTS: u32 = 3;

/// Star4Live's 1004xxx codes report the tunnel to the device, not the request: 1004001 "p2p
/// tunnel fail." and 1004002, whose message ("Low image quality.") is seen on plain LAPI GETs and
/// so says nothing about video.
fn tunnel_failed(code: i64) -> bool {
    (1_004_000..1_005_000).contains(&code)
}

fn cloud_message(code: i64, message: &str) -> String {
    match code {
        2004 => "wrong username or password".into(),
        _ if message.is_empty() => format!("Star4Live error {code}"),
        _ => format!("{message} (code {code})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_hosts_must_be_https_and_known() {
        assert!(cloud_https_base("os.star4live.com").is_ok());
        assert!(cloud_https_base("https://turn-noplugin-os.ezforview.com/session").is_ok());
        assert!(cloud_https_base("http://os.star4live.com").is_err());
        assert!(cloud_https_base("https://evil.example").is_err());
    }

    #[test]
    fn password_hash_matches_portal() {
        let m = format!("{:x}", md5::compute("secret"));
        assert_eq!(m, "5ebe2294ecd0e0f08eab7690d2a6ee69");
        assert_eq!(
            password_hash("secret"),
            format!("{:x}", md5::compute(format!("{m}5ebe2294")))
        );
    }

    #[test]
    fn refusals_and_fallbacks() {
        assert!(http_refused(StatusCode::UNAUTHORIZED));
        assert!(http_refused(StatusCode::FORBIDDEN));
        assert!(!http_refused(StatusCode::OK));
        assert!(token_refused(401, ""));
        assert!(token_refused(500, "Token expired"));
        assert!(!token_refused(1003, "invalid parameter"));
        assert!(p2p_fallback_worthwhile(500));
        assert!(!p2p_fallback_worthwhile(1003));
        assert!(!p2p_fallback_worthwhile(2004));
        assert!(!p2p_fallback_worthwhile(403));
        assert!(tunnel_failed(1_004_001));
        assert!(tunnel_failed(1_004_002));
        assert!(!tunnel_failed(1003));
        assert!(!tunnel_failed(2004));
    }
}
