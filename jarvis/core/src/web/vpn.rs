use super::{App, bad, ok};
use crate::{settings::Settings, vpn::Route};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const PROBE_TIMEOUT: Duration = Duration::from_secs(12);

struct Probe {
    id: &'static str,
    route_svc: &'static str,
    url: String,
    header: Option<(&'static str, String)>,
}

pub async fn put(State(app): State<App>, Json(input): Json<Value>) -> Response {
    let Some(link) = input.get("link").and_then(Value::as_str) else {
        return bad("Нужен параметр link");
    };
    match app.proxy.set_link(&app.plugins, link).await {
        Ok(()) => ok(),
        Err(e) => bad(e),
    }
}

fn select_probes(s: &Settings, youtube_available: bool) -> Vec<Probe> {
    let mut probes = Vec::new();
    if crate::chatgpt::signed_in(&s.chatgpt) {
        probes.push(Probe {
            id: "chatgpt",
            route_svc: "chatgpt",
            url: "https://auth.openai.com/.well-known/openid-configuration".into(),
            header: None,
        });
    }
    if !s.openai_key.is_empty() {
        probes.push(Probe {
            id: "openai",
            route_svc: "openai",
            url: "https://api.openai.com/v1/models".into(),
            header: Some(("Authorization", format!("Bearer {}", s.openai_key))),
        });
    }
    if !s.gemini_key.is_empty() {
        probes.push(Probe {
            id: "gemini",
            route_svc: "gemini",
            url: "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1".into(),
            header: Some(("x-goog-api-key", s.gemini_key.clone())),
        });
    }
    if !s.grok_key.is_empty() {
        probes.push(Probe {
            id: "grok",
            route_svc: "grok",
            url: "https://api.x.ai/v1/models".into(),
            header: Some(("Authorization", format!("Bearer {}", s.grok_key))),
        });
    }
    if !s.elevenlabs_key.is_empty() {
        probes.push(Probe {
            id: "elevenlabs",
            route_svc: "elevenlabs",
            url: "https://api.elevenlabs.io/v2/voices?page_size=1".into(),
            header: Some(("xi-api-key", s.elevenlabs_key.clone())),
        });
    }
    if youtube_available {
        probes.push(Probe {
            id: "youtube",
            route_svc: "youtube",
            url: "https://www.youtube.com/generate_204".into(),
            header: None,
        });
    }
    if probes.is_empty() && !s.vless.trim().is_empty() {
        probes.push(Probe {
            id: "vpn",
            route_svc: "",
            url: "https://www.gstatic.com/generate_204".into(),
            header: None,
        });
    }
    probes
}

pub(super) fn route_client(route: &Route, timeout: Duration) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(crate::net::user_agent())
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout);
    match route {
        Route::Direct => {}
        Route::Tunnel(t) => {
            let proxy = reqwest::Proxy::all(format!("socks5h://{}", t.socks))
                .map_err(|e| e.to_string())?
                .basic_auth(&t.user, &t.pass);
            builder = builder.proxy(proxy);
        }
        Route::Blocked(reason) => return Err(reason.clone()),
    }
    builder.build().map_err(|e| e.to_string())
}

fn gemini_key_invalid(body: &[u8]) -> bool {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        let details_invalid = value["error"]["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(|detail| detail["reason"] == "API_KEY_INVALID"));
        let message_invalid = value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.to_ascii_lowercase().contains("api key not valid"));
        return details_invalid || message_invalid;
    }
    let text = String::from_utf8_lossy(body);
    text.contains("API_KEY_INVALID") || text.to_ascii_lowercase().contains("api key not valid")
}

async fn run_probe(route: Route, probe: Probe) -> (&'static str, Value) {
    let client = match route_client(&route, PROBE_TIMEOUT) {
        Ok(client) => client,
        Err(error) => return (probe.id, json!({"ok": false, "error": error})),
    };
    let started = Instant::now();
    let mut request = client.get(&probe.url);
    if let Some((name, value)) = probe.header {
        request = request.header(name, value);
    }
    let mut resp = match request.send().await {
        Ok(resp) => resp,
        Err(e) => return (probe.id, json!({"ok": false, "error": crate::net::short(&e)})),
    };
    let code = resp.status().as_u16();
    let ms = started.elapsed().as_millis() as u64;
    let ok = (200..300).contains(&code);
    let key_invalid = if probe.id == "gemini" && code == 400 {
        let mut body = Vec::new();
        while body.len() < 16 * 1024 {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let remaining = (16 * 1024) - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                Ok(None) | Err(_) => break,
            }
        }
        gemini_key_invalid(&body)
    } else {
        false
    };
    let mut res = json!({"ok": ok, "code": code, "ms": ms});
    if code == 401 || (probe.id == "gemini" && code == 400 && key_invalid) {
        res["error"] = json!("ключ не подошёл");
    } else if code == 403 {
        res["error"] = json!("доступ запрещён — похоже, сервис видит российский/белорусский адрес, нужен VLESS");
    } else if !ok {
        res["error"] = json!(format!("ответ {code}"));
    }
    (probe.id, res)
}

/// Проверить доступность настроенных сервисов (и VPN при отсутствии сервисов) через текущие маршруты.
pub async fn test_net(State(app): State<App>) -> Response {
    let s = app.store.get();
    let youtube = app.plugins.provider("youtube").is_ok();
    let probes = select_probes(&s, youtube);
    let order: Vec<&'static str> = probes.iter().map(|p| p.id).collect();
    let mut set = tokio::task::JoinSet::new();
    for probe in probes {
        let route = app.proxy.route(probe.route_svc);
        set.spawn(run_probe(route, probe));
    }
    let mut results = HashMap::with_capacity(order.len());
    while let Some(joined) = set.join_next().await {
        if let Ok((id, value)) = joined {
            results.insert(id, value);
        }
    }
    let mut out = Map::with_capacity(order.len());
    for id in order {
        if let Some(value) = results.remove(id) {
            out.insert(id.to_string(), value);
        }
    }
    super::reply(StatusCode::OK, Value::Object(out))
}

fn sanitize_sub_error(err: String, url: &str) -> String {
    if url.len() >= 6 && err.contains(url) {
        err.replace(url, "[REDACTED]")
    } else {
        err
    }
}

pub async fn add_subscription(State(app): State<App>, Json(input): Json<Value>) -> Response {
    let url = input
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let custom_name = input
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(80)
        .collect::<String>();
    let send_hwid = input.get("send_hwid").and_then(Value::as_bool).unwrap_or(false);

    if let Err(e) = crate::vpn_sub::validate_sub_url(url) {
        return bad(e);
    }

    let existing = app.store.with(|s| {
        (
            s.vpn_subscriptions.len(),
            s.vpn_subscriptions.iter().any(|sub| sub.url == url),
        )
    });
    if existing.1 {
        return bad("Эта подписка уже добавлена");
    }
    if existing.0 >= crate::vpn_sub::MAX_SUBSCRIPTIONS {
        return bad(format!(
            "Можно сохранить не больше {} подписок",
            crate::vpn_sub::MAX_SUBSCRIPTIONS
        ));
    }

    let headers = send_hwid.then(|| app.store.with(|s| crate::vpn_sub::device_headers(&s.session_key)));
    let (default_name, header_title, parsed) =
        match crate::vpn_sub::fetch_subscription(url, &app.proxy, headers.as_ref()).await {
            Ok(res) => res,
            Err(e) => return bad(sanitize_sub_error(e, url)),
        };
    let nodes = crate::vpn_sub::validate_nodes(&app.plugins, parsed.links, Default::default()).await;
    let name = if !custom_name.is_empty() {
        custom_name
    } else if let Some(t) = header_title {
        t
    } else {
        default_name
    };
    let sub = crate::settings::VpnSubscription {
        id: crate::vpn_sub::new_sub_id(),
        name,
        url: url.to_string(),
        updated_at: jiff::Timestamp::now().as_second(),
        error: String::new(),
        send_hwid,
        fingerprint: Default::default(),
        nodes,
    };
    let view = app.store.with(|s| crate::vpn_sub::subscription_view(&sub, s.vless.trim()));
    if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
        if s.vpn_subscriptions.iter().any(|x| x.url == sub.url) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Эта подписка уже добавлена",
            ));
        }
        if s.vpn_subscriptions.len() >= crate::vpn_sub::MAX_SUBSCRIPTIONS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Можно сохранить не больше {} подписок",
                    crate::vpn_sub::MAX_SUBSCRIPTIONS
                ),
            ));
        }
        s.vpn_subscriptions.push(sub.clone());
        Ok(())
    }) {
        return bad(e.to_string());
    }
    super::reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "subscription": view,
            "skipped_other": parsed.skipped_other,
        }),
    )
}

pub async fn refresh_subscription(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let opt_json = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<Value>(&body).ok()
    };
    let Some(sub) = app
        .store
        .with(|s| s.vpn_subscriptions.iter().find(|x| x.id == id).cloned())
    else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    };

    let req_send_hwid = opt_json
        .as_ref()
        .and_then(|v| v.get("send_hwid"))
        .and_then(Value::as_bool);
    let send_hwid = req_send_hwid.unwrap_or(sub.send_hwid);
    let headers = send_hwid.then(|| app.store.with(|s| crate::vpn_sub::device_headers(&s.session_key)));
    let (default_name, header_title, parsed) =
        match crate::vpn_sub::fetch_subscription(&sub.url, &app.proxy, headers.as_ref()).await {
            Ok(res) => res,
            Err(e) => {
                let safe_err = sanitize_sub_error(e, &sub.url);
                let _ = app.store.update(|s| -> Result<(), std::io::Error> {
                    if let Some(entry) = s.vpn_subscriptions.iter_mut().find(|x| x.id == id) {
                        entry.error = safe_err.clone();
                        if let Some(flag) = req_send_hwid {
                            entry.send_hwid = flag;
                        }
                    }
                    Ok(())
                });
                return bad(safe_err);
            }
        };
    let nodes = crate::vpn_sub::validate_nodes(&app.plugins, parsed.links, sub.fingerprint).await;
    let now = jiff::Timestamp::now().as_second();
    let mut updated_view = Value::Null;
    if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
        let active_link = s.vless.trim().to_string();
        if let Some(entry) = s.vpn_subscriptions.iter_mut().find(|x| x.id == id) {
            if entry.fingerprint != sub.fingerprint {
                return Err(std::io::Error::other("Профиль TLS изменился; обновите подписку снова"));
            }
            entry.nodes = nodes.clone();
            entry.updated_at = now;
            entry.error.clear();
            entry.send_hwid = send_hwid;
            if (entry.name.is_empty() || entry.name == default_name)
                && let Some(t) = &header_title
            {
                entry.name = t.clone();
            }
            updated_view = crate::vpn_sub::subscription_view(entry, &active_link);
        }
        Ok(())
    }) {
        return bad(e.to_string());
    }
    super::reply(
        StatusCode::OK,
        json!({
            "ok": true,
            "subscription": updated_view,
            "skipped_other": parsed.skipped_other,
        }),
    )
}

pub async fn delete_subscription(State(app): State<App>, Path(id): Path<String>) -> Response {
    let mut removed = false;
    if let Err(e) = app.store.update(|s| -> Result<(), std::io::Error> {
        let before = s.vpn_subscriptions.len();
        s.vpn_subscriptions.retain(|x| x.id != id);
        removed = s.vpn_subscriptions.len() < before;
        Ok(())
    }) {
        return bad(e.to_string());
    }
    if !removed {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    }
    ok()
}

pub async fn subscription_fingerprint(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Value>,
) -> Response {
    let Ok(fingerprint) = serde_json::from_value::<crate::settings::SubscriptionFingerprint>(
        input["fingerprint"].clone(),
    ) else {
        return bad("Укажите профиль TLS");
    };
    let (sub, active) = app.store.with(|s| {
        (s.vpn_subscriptions.iter().find(|sub| sub.id == id).cloned(), s.vless.clone())
    });
    let Some(sub) = sub else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    };
    if fingerprint == sub.fingerprint {
        return ok();
    }
    let next = sub.nodes.iter()
        .find(|node| crate::vpn_sub::effective_link(&node.link, sub.fingerprint) == active.trim())
        .map(|node| crate::vpn_sub::effective_link(&node.link, fingerprint))
        .filter(|link| link != active.trim());
    if let Some(link) = &next {
        let provider = match crate::vpn::vpn_provider(&app.plugins) {
            Ok(provider) => provider,
            Err(error) => return bad(error),
        };
        if let Err(error) = provider.request("vpn.validate", json!({"link": link}), Duration::from_secs(5)).await {
            return bad(sanitize_sub_error(error, link));
        }
    }
    let links: Vec<_> = sub.nodes.iter().map(|node| node.link.clone()).collect();
    let nodes = crate::vpn_sub::validate_nodes(&app.plugins, links, fingerprint).await;
    if let Err(error) = app.store.update(|s| -> Result<(), std::io::Error> {
        let entry = s.vpn_subscriptions.iter_mut().find(|sub| sub.id == id)
            .ok_or_else(|| std::io::Error::other("Подписка не найдена"))?;
        if entry.fingerprint != sub.fingerprint || entry.updated_at != sub.updated_at
            || !entry.nodes.iter().map(|n| &n.link).eq(sub.nodes.iter().map(|n| &n.link))
            || s.vless != active
        {
            return Err(std::io::Error::other("Настройки изменились; повтори"));
        }
        entry.fingerprint = fingerprint;
        entry.nodes = nodes;
        if let Some(link) = &next {
            s.vless = link.to_string();
        }
        Ok(())
    }) {
        return bad(error.to_string());
    }
    if next.is_some() {
        app.proxy.refresh(&app.plugins).await;
    }
    ok()
}

pub async fn select_subscription_node(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Value>,
) -> Response {
    let node_id = input
        .get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if node_id.is_empty() {
        return bad("Нужен параметр node_id");
    }
    let found = app.store.with(|s| {
        s.vpn_subscriptions
            .iter()
            .find(|sub| sub.id == id)
            .and_then(|sub| sub.nodes.iter().find(|n| n.id == node_id).map(|node| {
                (node.clone(), crate::vpn_sub::effective_link(&node.link, sub.fingerprint).into_owned())
            }))
    });
    let Some((node, link)) = found else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Узел не найден"}));
    };
    if !node.supported {
        let reason = if node.error.is_empty() {
            "Этот узел не поддерживается плагином VPN".to_string()
        } else {
            node.error.clone()
        };
        return bad(reason);
    }
    match app.proxy.set_link(&app.plugins, &link).await {
        Ok(()) => ok(),
        Err(e) => bad(sanitize_sub_error(e, &link)),
    }
}

async fn tcp_latency(host: &str, port: u16, timeout: Duration) -> Value {
    if host.trim().is_empty() || port == 0 {
        return json!({"ok": false, "mode":"tcp", "error": "неверный адрес узла"});
    }
    let started = Instant::now();
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await {
        Ok(Ok(_)) => json!({"ok": true, "ms": started.elapsed().as_millis() as u64, "mode": "tcp"}),
        Ok(Err(_)) => json!({"ok": false, "mode":"tcp", "error": "TCP: нет связи"}),
        Err(_) => json!({"ok": false, "mode":"tcp", "error": "таймаут"}),
    }
}

// Fast TCP reachability only: no TLS/VLESS handshake, VPN lease or AI request.
async fn ping_sub_node(node: crate::settings::VpnSubNode) -> (String, Value) {
    let res = tcp_latency(&node.host, node.port, Duration::from_secs(3)).await;
    (node.id, res)
}

// Isolated node route only. Keep credentials inside the core, sending them
// exclusively over verified HTTPS to the existing service endpoints.
#[derive(Clone)]
struct AiProbeAuth {
    gemini: Option<String>,
    chatgpt: Option<(String, String)>,
}
impl AiProbeAuth {
    fn from_settings(s: &Settings) -> Self {
        let gemini = s.gemini_keys.iter().find(|k| !k.trim().is_empty())
            .or_else(|| (!s.gemini_key.trim().is_empty()).then_some(&s.gemini_key)).cloned();
        let chatgpt = (|| {
            if s.chatgpt["expires"].as_i64()? <= crate::chatgpt_accounts::now() { return None; }
            let access = s.chatgpt["access"].as_str()?.to_owned();
            let account = s.chatgpt["account"].as_str()?.to_owned();
            if access.is_empty() || account.is_empty() { return None; }
            if s.chatgpt_accounts.iter().any(|a| a.id == s.chatgpt_active && a.status == "auth") {
                return None;
            }
            Some((access, account))
        })();
        Self { gemini, chatgpt }
    }
    fn configured(&self) -> Vec<&'static str> {
        super::vpn_cache::SERVICES.into_iter().filter(|name| match *name {
            "gemini" => self.gemini.is_some(), "chatgpt" => self.chatgpt.is_some(), _ => false,
        }).collect()
    }
}

// Only in-memory digests and deadlines: no credentials or account IDs in logs/cache.
#[derive(Default)]
pub(super) struct AuthPause(Mutex<HashMap<String, ([u8;32], Instant)>>);
impl AuthPause {
    fn blocked(&self, name: &str, digest: [u8;32]) -> bool {
        self.0.lock().unwrap().get(name).is_some_and(|(key, until)| *key == digest && *until > Instant::now())
    }
    fn observe(&self, name: &str, digest: [u8;32], status: &str) {
        let seconds = match status { "auth_error" => 86400, "rate_limited" => 3600, _ => return };
        self.0.lock().unwrap().insert(name.to_string(), (digest, Instant::now()+Duration::from_secs(seconds)));
    }
}
impl AiProbeAuth {
    fn digest(&self, name: &str) -> Option<[u8;32]> {
        use sha2::{Digest, Sha256};
        let mut h=Sha256::new();
        match name {
            "gemini" => h.update(self.gemini.as_ref()?.as_bytes()),
            "chatgpt" => {
                let (token,account)=self.chatgpt.as_ref()?;
                h.update(token.as_bytes());
                h.update([0]);
                h.update(account.as_bytes());
            }
            _ => return None,
        }
        Some(h.finalize().into())
    }
}
fn probe_auth(app: &App, s: &Settings) -> AiProbeAuth {
    let mut auth=AiProbeAuth::from_settings(s);
    auth.gemini=app.engine.gemini_pool.probe_key(&s.gemini_keys,&s.gemini_key,crate::chatgpt_accounts::now());
    if auth.digest("gemini").is_some_and(|d| app.vpn_ai_auth_pause.blocked("gemini",d)) { auth.gemini=None; }
    if auth.digest("chatgpt").is_some_and(|d| app.vpn_ai_auth_pause.blocked("chatgpt",d)) { auth.chatgpt=None; }
    auth
}

// Cancellation remains scoped to the requesting scan, including when a cancel
// arrives before its first HTTP request. Background cancellation is independent.
enum AiCancel {
    Manual { id: String, rx: tokio::sync::watch::Receiver<VecDeque<String>> },
    Background(tokio::sync::watch::Receiver<u64>),
}
impl AiCancel {
    fn cancelled(&self) -> bool {
        match self {
            Self::Manual{id,rx} => rx.borrow().contains(id),
            Self::Background(rx) => rx.has_changed().unwrap_or(true),
        }
    }
    async fn wait(&mut self) {
        match self {
            Self::Manual{id,rx} => {
                loop {
                    if rx.borrow().contains(id) { return; }
                    if rx.changed().await.is_err() { return; }
                }
            }
            Self::Background(rx) => { let _=rx.changed().await; }
        }
    }
}
fn scan_id(v: &Value) -> Option<&str> {
    v["scan_id"].as_str().filter(|s| !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

fn service_result(status: &str, code: Option<u16>, ms: u64) -> Value {
    json!({"status":status,"code":code,"ms":ms,"checked_at":crate::chatgpt_accounts::now()})
}

fn ai_verdict(service: &str, code: u16, body: &[u8], authenticated: bool) -> &'static str {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let error = &v["error"];
    let reason = error["code"].as_str().or_else(|| v["detail"]["code"].as_str()).unwrap_or("");
    let message = error["message"].as_str().or_else(|| v["detail"]["message"].as_str())
        .unwrap_or("").to_ascii_lowercase();
    let google_location = message.contains("user location is not supported")
        || message.contains("location is not supported for the api use");
    let google_reason = error["details"].as_array().is_some_and(|ds| ds.iter().any(|d|
        matches!(d["reason"].as_str(), Some("LOCATION_NOT_SUPPORTED" | "REGION_NOT_SUPPORTED"))));
    if matches!(code, 400 | 403 | 451) && (
        (service == "gemini" && (google_location || google_reason))
        || (service == "chatgpt" && (reason == "unsupported_country_region_territory"
            || message.contains("country, region, or territory not supported")
            || message.contains("unsupported country, region, or territory")))) {
        return "region_blocked";
    }
    if code == 429 { return "rate_limited"; }
    if code == 401 || (service == "gemini" && gemini_key_invalid(body)) {
        return "auth_error";
    }
    if service == "gemini" && code == 403 && error["status"] == "PERMISSION_DENIED" {
        return "auth_error";
    }
    if code == 200 && authenticated {
        let valid = if service == "gemini" {
            v["models"].as_array().is_some_and(|m| !m.is_empty())
        } else {
            v["rate_limit"].is_object() || v["rate_limits"].is_object()
        };
        if valid { return "available"; }
    }
    "unknown"
}

async fn check_ai(client: &reqwest::Client, service: &str, auth: &AiProbeAuth) -> Value {
    let started = Instant::now();
    let (request, authenticated) = match service {
        "gemini" => {
            let Some(key) = &auth.gemini else { return service_result("auth_required",None,0); };
            (client.get("https://generativelanguage.googleapis.com/v1beta/models?pageSize=1")
                .header("x-goog-api-key",key), true)
        }
        "chatgpt" => {
            let request = client.get("https://chatgpt.com/backend-api/wham/usage")
                .header("Accept","application/json").header("User-Agent","codex-cli");
            match &auth.chatgpt {
                Some((token, account)) => (request.bearer_auth(token).header("ChatGPT-Account-Id",account), true),
                None => return service_result("auth_required",None,0),
            }
        }
        _ => return service_result("unknown",None,0),
    };
    let elapsed = || started.elapsed().as_millis() as u64;
    let Ok(mut response) = request.send().await else {
        return service_result("network_error",None,elapsed());
    };
    let code = response.status().as_u16();
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= 32768 => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Ok(Some(_)) => return service_result("unknown",Some(code),elapsed()),
            Err(_) => return service_result("network_error",Some(code),elapsed()),
        }
    }
    let status = ai_verdict(service,code,&body,authenticated);
    service_result(if !authenticated && status == "auth_error" {"auth_required"} else {status},Some(code),elapsed())
}

// Classify a fixed set of errors, not raw RPC text (which might contain a link).
fn probe_error_status(error: &str) -> &'static str {
    let e = error.to_lowercase();
    if e.contains("остановлен") || e.contains("stopped") { "plugin_stopped" }
    else if e.contains("проверка узлов уже выполняется") { "probe_busy" }
    else if e.contains("таймаут") || e.contains("timeout") || e.contains("timed out") { "probe_timeout" }
    else if e.contains("неверн") || e.contains("некоррект") || e.contains("ссылка") || e.contains("invalid") || e.contains("unsupported") { "invalid_config" }
    else { "probe_unavailable" }
}
fn unavailable_ai(services: &[&str], status: &str) -> Map<String, Value> {
    services.iter().map(|name| (name.to_string(), service_result(status,None,0))).collect()
}
async fn probe_node_ai(app: &App, node: &crate::settings::VpnSubNode, requested: &[&str],
    cancel: &mut AiCancel) -> Map<String, Value> {
    let auth = app.store.with(|s| probe_auth(app,s));
    let configured = auth.configured();
    let services: Vec<_> = requested.iter().copied().filter(|s| configured.contains(s)).collect();
    if services.is_empty() || cancel.cancelled() { return Map::new(); }
    if !node.supported { return unavailable_ai(&services,"unsupported"); }
    let provider = match crate::vpn::vpn_provider(&app.plugins) {
        Ok(provider) => provider, Err(_) => return unavailable_ai(&services,"plugin_stopped"),
    };
    // Finish the bounded open RPC even after cancellation, so any returned lease is closed.
    let lease = match provider.request("vpn.probe_open",json!({"link":node.link}),Duration::from_secs(5)).await {
        Ok(lease) => lease, Err(error) => return unavailable_ai(&services,probe_error_status(&error)),
    };
    let Some(id) = lease["id"].as_str() else { return unavailable_ai(&services,"probe_unavailable"); };
    let mut result = Map::new();
    if let Some(client) = serde_json::from_value::<crate::vpn::Tunnel>(lease["route"].clone())
        .ok().filter(|t|t.valid()).and_then(|t|route_client(&Route::Tunnel(t),PROBE_TIMEOUT).ok()) {
        for name in services {
            if cancel.cancelled() { break; }
            // Re-read auth before each request; expired/removed/rejected credentials are never sent.
            let auth = app.store.with(|s| probe_auth(app,s));
            let Some(digest)=auth.digest(name) else { continue };
            let value = tokio::select! {
                biased;
                _ = cancel.wait() => break,
                value = check_ai(&client,name,&auth) => value,
            };
            app.vpn_ai_auth_pause.observe(name,digest,value["status"].as_str().unwrap_or(""));
            result.insert(name.to_string(),value);
        }
    } else {
        result = unavailable_ai(&services,"probe_unavailable");
    }
    // Normal completion and cancellation share the awaited close path.
    // The plugin TTL is the bounded fallback for an interrupted RPC/client disconnect.
    let _ = provider.request("vpn.probe_close",json!({"id":id}),Duration::from_secs(3)).await;
    result
}

pub async fn cached_ai_checks(State(app): State<App>) -> Response {
    let results = app.store.with(|s| app.vpn_ai_cache.view(s));
    let (configured,ready)=app.store.with(|s| {
        let mut configured=Vec::new();
        if !crate::gemini_pool::effective_keys(&s.gemini_keys,&s.gemini_key).is_empty() { configured.push("gemini"); }
        if s.chatgpt["account"].as_str().is_some_and(|x| !x.is_empty())
            && ["refresh","access"].iter().any(|k| s.chatgpt[*k].as_str().is_some_and(|x|!x.is_empty())) { configured.push("chatgpt"); }
        (configured,probe_auth(&app,s).configured())
    });
    super::reply(StatusCode::OK, json!({"results":results,"configured":configured,"ready":ready}))
}

pub async fn cancel_ai_checks(State(app): State<App>, Json(input): Json<Value>) -> Response {
    let Some(id)=scan_id(&input) else { return bad("Нужен ID проверки") };
    app.vpn_ai_cancel.send_modify(|ids| {
        if !ids.iter().any(|x| x == id) { ids.push_back(id.to_string()); }
        while ids.len()>32 { ids.pop_front(); }
    });
    ok()
}

fn save_ai_results(app: &App, sub_id: &str, results: &Map<String,Value>, fingerprint: crate::settings::SubscriptionFingerprint) {
    let now = crate::chatgpt_accounts::now();
    if now < 1_577_836_800 { return; } // Do not persist results before clock sync.
    app.store.with(|s| app.vpn_ai_cache.record(s,sub_id,results,now as u64,fingerprint));
}

async fn ping_batch(targets: Vec<crate::settings::VpnSubNode>, provider: Option<crate::plugins::Runtime>, tcp_only: bool) -> Map<String,Value> {
    let sem = Arc::new(Semaphore::new(if tcp_only {8} else {4}));
    let mut set = tokio::task::JoinSet::new();
    for node in targets {
        let permit = sem.clone();
        let provider = provider.clone();
        set.spawn(async move {
            let _guard = permit.acquire_owned().await.ok();
            if tcp_only { return ping_sub_node(node).await; }
            if !node.supported { return (node.id,json!({"ok":false,"error":"не поддерживается","mode":"vpn"})); }
            let Some(provider) = provider else { return (node.id,json!({"ok":false,"error":"плагин VPN недоступен","mode":"vpn"})); };
            let res = match provider.request("vpn.probe",json!({"link":node.link,"timeout_ms":5000}),Duration::from_secs(6)).await {
                Ok(val) => {
                    let mode = match val["mode"].as_str() { Some("vless"|"socks5"|"http"|"https") => val["mode"].as_str().unwrap(), _ => "vpn" };
                    let mut out = json!({"ok":val["ok"].as_bool().unwrap_or(false),"mode":mode});
                    if let Some(ms)=val["ms"].as_u64() { out["ms"]=json!(ms); }
                    if out["ok"] != true { out["error"]=json!("VPN-туннель не отвечает"); }
                    out
                }
                Err(error) => json!({"ok":false,"mode":"vpn","error":probe_error_status(&error)}),
            };
            (node.id,res)
        });
    }
    let mut results = Map::new();
    while let Some(joined) = set.join_next().await {
        if let Ok((id,res)) = joined { results.insert(id,res); }
    }
    results
}

// The scheduler sleeps between single node/service attempts: <= 10 starts/hour.
// Background uses one lease. Manual requests have a separate lane and cancel
// the background request, rather than waiting on its network I/O.
pub fn automatic_ai_checks(app: App) -> tokio::task::JoinHandle<()> {
    let cache_app = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let now=crate::chatgpt_accounts::now();
            if now >= 1_577_836_800 {
                let a=cache_app.clone();
                if !matches!(tokio::task::spawn_blocking(move || a.vpn_ai_cache.flush(now as u64)).await, Ok(Ok(_))) {
                    log::warn!("VPN AI: не удалось сохранить компактный кеш проверок");
                }
            }
        }
    });
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            let now = crate::chatgpt_accounts::now();
            if now >= 1_577_836_800 && !app.engine.actively_talking()
                && crate::vpn::vpn_provider(&app.plugins).is_ok() && app.vpn_ai_scan.try_lock().is_ok() {
                let mut cancel=AiCancel::Background(app.vpn_ai_background_cancel.subscribe());
                let due = app.store.with(|s| {
                    let auth=probe_auth(&app,s);
                    app.vpn_ai_cache.due(s,now as u64,&auth.configured())
                });
                if let Some((id,node,fingerprint,service))=due {
                    if app.vpn_ai_scan.try_lock().is_ok() && app.store.with(|s| s.vpn_ai_auto) {
                        let services=probe_node_ai(&app,&node,&[service],&mut cancel).await;
                        let results=Map::from_iter([(node.id,json!({"services":services}))]);
                        save_ai_results(&app,&id,&results,fingerprint);
                        tokio::time::sleep(Duration::from_secs(360)).await;
                        continue;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    })
}

pub async fn ping_subscription(State(app): State<App>, Path(id): Path<String>, body: Bytes) -> Response {
    let input = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    let check_services = input["check_services"].as_bool().unwrap_or(false);
    let filter: Option<HashSet<String>> = input.get("node_ids").and_then(Value::as_array).cloned()
        .map(|arr| {
            arr.into_iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        });
    let Some(sub) = app
        .store
        .with(|s| s.vpn_subscriptions.iter().find(|x| x.id == id).cloned())
    else {
        return super::reply(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Подписка не найдена"}));
    };

    let fingerprint = sub.fingerprint;
    let targets: Vec<_> = sub
        .nodes
        .into_iter()
        .filter(|n| filter.as_ref().is_none_or(|f| f.contains(&n.id)))
        .map(|mut n| {
            n.link = crate::vpn_sub::effective_link(&n.link, fingerprint).into_owned();
            n
        })
        .collect();
    if check_services && targets.len() > 1 {
        return bad("Проверяйте AI-сервисы на одном узле за запрос");
    }
    let results = if check_services {
        let Ok(_guard) = app.vpn_ai_scan.try_lock() else {
            return super::reply(StatusCode::CONFLICT,json!({"error":"Ручная проверка уже выполняется"}));
        };
        let Some(id_scan)=scan_id(&input) else { return bad("Нужен ID проверки") };
        let mut cancel=AiCancel::Manual{id:id_scan.to_string(),rx:app.vpn_ai_cancel.subscribe()};
        if cancel.cancelled() { return super::reply(StatusCode::OK,json!({"ok":true,"results":{}})); }
        app.vpn_ai_background_cancel.send_modify(|n| *n = n.wrapping_add(1));
        let configured=app.store.with(|s| probe_auth(&app,s).configured());
        let mut results=Map::new();
        for node in targets {
            let services=probe_node_ai(&app,&node,&configured,&mut cancel).await;
            if !services.is_empty() { results.insert(node.id,json!({"services":services})); }
        }
        save_ai_results(&app,&id,&results,fingerprint);
        let cached = app.store.with(|s| app.vpn_ai_cache.view(s));
        for (node_id,result) in results.iter_mut() {
            if let Some(entry) = cached[&id].get(node_id) { *result = entry.clone(); }
        }
        results
    } else {
        let _guard = app.vpn_ping_scan.lock().await;
        let tcp_only = input["tcp_only"].as_bool().unwrap_or(false);
        ping_batch(targets,crate::vpn::vpn_provider(&app.plugins).ok(),tcp_only).await
    };
    super::reply(StatusCode::OK, json!({"ok": true, "results": Value::Object(results)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn select_probes_covers_configured_services_and_vpn_fallback() {
        let mut s = Settings::default();
        assert!(select_probes(&s, false).is_empty());

        s.vless = "vless://00112233-4455-6677-8899-aabbccddeeff@example.com:443".into();
        let vpn_only = select_probes(&s, false);
        assert_eq!(vpn_only.len(), 1);
        assert_eq!(vpn_only[0].id, "vpn");
        assert_eq!(vpn_only[0].route_svc, "");

        s.chatgpt = json!({"refresh": "rt", "account": "acc"});
        s.gemini_key = "gem-key".into();
        let partial = select_probes(&s, true);
        let partial_ids: Vec<_> = partial.iter().map(|p| p.id).collect();
        assert_eq!(partial_ids, vec!["chatgpt", "gemini", "youtube"]);
        assert!(!partial_ids.contains(&"openai"));

        s.openai_key = "oa-key".into();
        s.grok_key = "grok-key".into();
        s.elevenlabs_key = "el-key".into();
        let all = select_probes(&s, true);
        let all_ids: Vec<_> = all.iter().map(|p| p.id).collect();
        assert_eq!(
            all_ids,
            vec!["chatgpt", "openai", "gemini", "grok", "elevenlabs", "youtube"]
        );
    }

    #[tokio::test]
    async fn run_probe_reports_blocked_route_without_network() {
        let probe = Probe {
            id: "openai",
            route_svc: "openai",
            url: "http://127.0.0.1:1/unreachable".into(),
            header: None,
        };
        let (id, res) = run_probe(Route::Blocked("плагин VPN запускается".into()), probe).await;
        assert_eq!(id, "openai");
        assert_eq!(res["ok"], false);
        assert_eq!(res["error"], "плагин VPN запускается");
    }

    #[tokio::test]
    async fn run_probe_maps_http_statuses_and_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let responses = [
                ("HTTP/1.1 200 OK", "{}"),
                ("HTTP/1.1 204 No Content", ""),
                ("HTTP/1.1 401 Unauthorized", "{}"),
                ("HTTP/1.1 403 Forbidden", "{}"),
                (
                    "HTTP/1.1 400 Bad Request",
                    r#"{"error":{"details":[{"reason":"API_KEY_INVALID"}]}}"#,
                ),
                ("HTTP/1.1 500 Internal Server Error", "err"),
            ];
            for (idx, (status_line, body)) in responses.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                while !raw.ends_with(b"\r\n\r\n") {
                    raw.push(socket.read_u8().await.unwrap());
                    assert!(raw.len() < 8192);
                }
                if idx == 0 {
                    let headers = String::from_utf8(raw).unwrap().to_ascii_lowercase();
                    assert!(headers.contains("authorization: bearer test-token\r\n"));
                }
                let payload = format!(
                    "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(payload.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });

        let base = format!("http://{addr}");

        let (id, ok_res) = run_probe(
            Route::Direct,
            Probe {
                id: "openai",
                route_svc: "openai",
                url: format!("{base}/ok"),
                header: Some(("Authorization", "Bearer test-token".into())),
            },
        )
        .await;
        assert_eq!(id, "openai");
        assert_eq!(ok_res["ok"], true);
        assert_eq!(ok_res["code"], 200);
        assert!(ok_res["ms"].is_u64());
        assert!(ok_res.get("error").is_none());

        let (id, no_content) = run_probe(
            Route::Direct,
            Probe {
                id: "youtube",
                route_svc: "youtube",
                url: format!("{base}/204"),
                header: None,
            },
        )
        .await;
        assert_eq!(id, "youtube");
        assert_eq!(no_content["ok"], true);
        assert_eq!(no_content["code"], 204);
        assert!(no_content.get("error").is_none());

        let (_, unauth) = run_probe(
            Route::Direct,
            Probe {
                id: "openai",
                route_svc: "openai",
                url: format!("{base}/401"),
                header: None,
            },
        )
        .await;
        assert_eq!(unauth["ok"], false);
        assert_eq!(unauth["code"], 401);
        assert_eq!(unauth["error"], "ключ не подошёл");

        let (_, forbidden) = run_probe(
            Route::Direct,
            Probe {
                id: "grok",
                route_svc: "grok",
                url: format!("{base}/403"),
                header: None,
            },
        )
        .await;
        assert_eq!(forbidden["ok"], false);
        assert_eq!(forbidden["code"], 403);
        assert!(forbidden["error"].as_str().unwrap().contains("VLESS"));

        let (_, gem_invalid) = run_probe(
            Route::Direct,
            Probe {
                id: "gemini",
                route_svc: "gemini",
                url: format!("{base}/400"),
                header: Some(("x-goog-api-key", "bad".into())),
            },
        )
        .await;
        assert_eq!(gem_invalid["ok"], false);
        assert_eq!(gem_invalid["code"], 400);
        assert_eq!(gem_invalid["error"], "ключ не подошёл");

        let (_, server_err) = run_probe(
            Route::Direct,
            Probe {
                id: "elevenlabs",
                route_svc: "elevenlabs",
                url: format!("{base}/500"),
                header: None,
            },
        )
        .await;
        assert_eq!(server_err["ok"], false);
        assert_eq!(server_err["code"], 500);
        assert_eq!(server_err["error"], "ответ 500");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn ai_probe_uses_remote_dns_and_fails_closed_when_proxy_refuses() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let route = Route::Tunnel(crate::vpn::Tunnel {
            socks: address.to_string(), user:"test-user".into(), pass:"test-password".into(),
            ..Default::default()
        });
        let client = route_client(&route, Duration::from_secs(3)).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut hello = [0;2];
            stream.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello[0],5);
            let mut methods = vec![0; hello[1] as usize];
            stream.read_exact(&mut methods).await.unwrap();
            assert!(methods.contains(&2));
            stream.write_all(&[5,2]).await.unwrap();
            let mut auth = [0;2]; stream.read_exact(&mut auth).await.unwrap();
            assert_eq!(auth[0],1);
            let mut user = vec![0;auth[1] as usize]; stream.read_exact(&mut user).await.unwrap();
            let len = stream.read_u8().await.unwrap();
            let mut pass = vec![0;len as usize]; stream.read_exact(&mut pass).await.unwrap();
            assert_eq!(user,b"test-user"); assert_eq!(pass,b"test-password");
            stream.write_all(&[1,0]).await.unwrap();
            let mut header = [0;4]; stream.read_exact(&mut header).await.unwrap();
            assert_eq!(header,[5,1,0,3]);
            let len = stream.read_u8().await.unwrap();
            let mut host = vec![0;len as usize]; stream.read_exact(&mut host).await.unwrap();
            assert_eq!(host,b"generativelanguage.googleapis.com");
            assert_eq!(stream.read_u16().await.unwrap(),443);
            stream.write_all(&[5,5,0,1,0,0,0,0,0,0]).await.unwrap();
        });
        let auth = AiProbeAuth{gemini:Some("synthetic-key".into()),chatgpt:None};
        let result = check_ai(&client,"gemini",&auth).await;
        assert_eq!(result["status"],"network_error");
        assert!(!result.to_string().contains("synthetic-key"));
        tokio::time::timeout(Duration::from_secs(3),server).await.unwrap().unwrap();
        let missing = AiProbeAuth{gemini:None,chatgpt:None};
        assert_eq!(check_ai(&client,"gemini",&missing).await["status"],"auth_required");
        assert_eq!(check_ai(&client,"chatgpt",&missing).await["status"],"auth_required");
    }

    #[test]
    fn probe_auth_skips_missing_and_expired_credentials() {
        let mut s=Settings::default();
        assert!(AiProbeAuth::from_settings(&s).configured().is_empty());
        s.chatgpt=json!({"access":"test-access","account":"test-account","expires":0});
        s.gemini_key="test-key".into();
        assert_eq!(AiProbeAuth::from_settings(&s).configured(),vec!["gemini"]);
        s.chatgpt["expires"]=(crate::chatgpt_accounts::now()+3600).into();
        assert_eq!(AiProbeAuth::from_settings(&s).configured(),vec!["gemini","chatgpt"]);
        s.chatgpt["account"]=json!("");
        assert_eq!(AiProbeAuth::from_settings(&s).configured(),vec!["gemini"]);
    }

    #[tokio::test]
    async fn cancellation_is_scoped_and_can_precede_request() {
        let (tx,rx)=tokio::sync::watch::channel(VecDeque::from(["old".to_string()]));
        let mut old=AiCancel::Manual{id:"old".into(),rx:rx.clone()};
        assert!(old.cancelled());
        old.wait().await;
        let mut active=AiCancel::Manual{id:"active".into(),rx};
        assert!(!active.cancelled());
        tx.send_modify(|ids| ids.push_back("other".into()));
        assert!(tokio::time::timeout(Duration::from_millis(10),active.wait()).await.is_err());
        tx.send_modify(|ids| ids.push_back("active".into()));
        tokio::time::timeout(Duration::from_secs(1),active.wait()).await.unwrap();
        assert!(active.cancelled());
        let (tx,rx)=tokio::sync::watch::channel(0u64);
        let mut bg=AiCancel::Background(rx);
        tx.send_modify(|n|*n+=1);
        assert!(bg.cancelled());
        bg.wait().await;
    }

    #[test]
    fn credential_pause_is_scoped_to_the_credential_and_service() {
        let pause=AuthPause::default();
        let a=[1;32]; let b=[2;32];
        pause.observe("gemini",a,"region_blocked");
        assert!(!pause.blocked("gemini",a));
        pause.observe("gemini",a,"auth_error");
        assert!(pause.blocked("gemini",a));
        assert!(!pause.blocked("gemini",b));
        assert!(!pause.blocked("chatgpt",a));
    }

    #[test]
    fn probe_rpc_errors_are_distinguished_without_returning_secrets() {
        assert_eq!(probe_error_status("модуль VPN остановлен"),"plugin_stopped");
        assert_eq!(probe_error_status("проверка узлов уже выполняется"),"probe_busy");
        assert_eq!(probe_error_status("invalid secret link"),"invalid_config");
        assert_eq!(probe_error_status("timeout"),"probe_timeout");
        assert_eq!(probe_error_status("internal secret"),"probe_unavailable");
    }

    #[test]
    fn ai_region_verdict_requires_explicit_evidence() {
        let g = |code,body: &str| ai_verdict("gemini",code,body.as_bytes(),true);
        let c = |code,body: &str| ai_verdict("chatgpt",code,body.as_bytes(),true);
        assert_eq!(g(400,r#"{"error":{"status":"FAILED_PRECONDITION","message":"User location is not supported for the API use"}}"#),"region_blocked");
        assert_eq!(g(400,r#"{"error":{"message":"API key not valid"}}"#),"auth_error");
        assert_eq!(g(403,r#"{"error":{"status":"PERMISSION_DENIED"}}"#),"auth_error");
        assert_eq!(g(200,r#"{"models":[{"name":"test"}]}"#),"available");
        assert_eq!(g(200,r#"{"models":[]}"#),"unknown");
        assert_eq!(c(403,r#"{"error":{"code":"unsupported_country_region_territory"}}"#),"region_blocked");
        assert_eq!(c(403,r#"{"detail":{"code":"unsupported_country_region_territory"}}"#),"region_blocked");
        assert_eq!(c(403,"<html>Cloudflare challenge</html>"),"unknown");
        assert_eq!(c(401,"{}"),"auth_error");
        assert_eq!(c(429,"{}"),"rate_limited");
        assert_eq!(c(200,r#"{"rate_limit":{}}"#),"available");
        assert_eq!(ai_verdict("chatgpt",200,br#"{"rate_limit":{}}"#,false),"unknown");
        assert_eq!(c(503,"{}"),"unknown");
        assert!(!service_result("unknown",Some(403),123).to_string().contains("token"));
    }

    #[tokio::test]
    async fn tcp_ping_only_and_never_exposes_links() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut byte = [0;1];
            // A ping closes immediately without sending TLS, VLESS or HTTP bytes.
            assert_eq!(stream.read(&mut byte).await.unwrap(),0);
        });

        let secret_link = format!(
            "vless://secret-uuid-999@127.0.0.1:{}?type=tcp&security=none#MyNode",
            addr.port()
        );
        let node = crate::settings::VpnSubNode {
            id: "node1".into(),
            link: secret_link.clone(),
            name: "MyNode".into(),
            host: "127.0.0.1".into(),
            port: addr.port(),
            network: "tcp".into(),
            security: "none".into(),
            sni: String::new(),
            supported: true,
            error: String::new(),
        };
        let (nid, res) = ping_sub_node(node).await;
        assert!(res.get("services").is_none());
        assert_eq!(nid, "node1");
        assert_eq!(res["ok"], true);
        assert!(res["ms"].is_u64());
        assert_eq!(res["mode"], "tcp");
        assert!(!res.to_string().contains("secret-uuid-999"));
        assert!(!res.to_string().contains("vless://"));
        tokio::time::timeout(Duration::from_secs(2),accept).await.unwrap().unwrap();
    }
}
