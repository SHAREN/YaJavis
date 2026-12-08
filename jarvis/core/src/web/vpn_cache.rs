//! Durable, bounded regional verdicts. No VPN links, credentials or response bodies.
use crate::settings::{Settings, SubscriptionFingerprint, VpnSubNode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::{Path, PathBuf}, sync::Mutex, time::UNIX_EPOCH};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const SAVE_PERIOD: u64 = 3600;
type Entries = BTreeMap<String, BTreeMap<String, Entry>>;
pub const SERVICES: [&str; 2] = ["gemini", "chatgpt"];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status { Available, RegionBlocked, AuthRequired, AuthError, RateLimited, NetworkError, Unsupported, ProbeUnavailable, InvalidConfig, ProbeBusy, PluginStopped, ProbeTimeout, Unknown }
impl Status {
    fn decisive(self) -> bool { matches!(self, Self::Available | Self::RegionBlocked) }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResultAt { status: Status, code: Option<u16>, ms: u64, checked_at: u64 }
impl ResultAt {
    fn from_value(v: &Value, now: u64) -> Self {
        Self {
            status: serde_json::from_value(v["status"].clone()).unwrap_or(Status::Unknown),
            code: v["code"].as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| (100..=599).contains(n)),
            ms: v["ms"].as_u64().unwrap_or(0).min(60_000),
            checked_at: now,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Service { latest: ResultAt, confirmed: Option<ResultAt> }
impl Service {
    fn merge(previous: Option<&Self>, v: &Value, now: u64) -> Self {
        let latest = ResultAt::from_value(v, now);
        let confirmed = if latest.status.decisive() { Some(latest.clone()) }
            else { previous.and_then(|p| p.confirmed.clone()) };
        Self { latest, confirmed }
    }
    fn view(&self) -> Value {
        let mut v = serde_json::to_value(&self.latest).unwrap_or(Value::Null);
        v["confirmed"] = serde_json::to_value(&self.confirmed).unwrap_or(Value::Null);
        v
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    #[serde(default)]
    fingerprint: SubscriptionFingerprint,
    checked_at: u64,
    #[serde(default)]
    gemini: Option<Service>,
    #[serde(default)]
    chatgpt: Option<Service>,
}
impl Entry {
    fn service(&self, name: &str) -> Option<&Service> {
        match name { "gemini" => self.gemini.as_ref(), "chatgpt" => self.chatgpt.as_ref(), _ => None }
    }
    fn view(&self) -> Value {
        let services: serde_json::Map<String, Value> = SERVICES.iter().filter_map(|&name| {
            self.service(name).map(|service| (name.to_owned(), service.view()))
        }).collect();
        json!({"checked_at": self.checked_at, "services": services})
    }
}
struct State {
    data: Entries,
    dirty: bool,
    last_save: Option<u64>,
}
pub struct Cache { path: PathBuf, state: Mutex<State> }

impl Cache {
    pub fn new(dir: &Path) -> Self {
        let path = dir.join("vpn-ai-checks.json");
        let meta = fs::metadata(&path).ok().filter(|m| m.len() <= MAX_BYTES as u64);
        let data = meta.as_ref().and_then(|_| fs::read(&path).ok())
            .and_then(|b| serde_json::from_slice::<Entries>(&b).ok()).unwrap_or_default();
        let last_save = meta.and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs());
        Self { path, state: Mutex::new(State { data, dirty: false, last_save }) }
    }
    fn prune(state: &mut State, s: &Settings) {
        let before: usize = state.data.values().map(|m| m.len()).sum();
        state.data.retain(|id, entries| {
            let Some(sub) = s.vpn_subscriptions.iter().find(|sub| &sub.id == id) else { return false; };
            entries.retain(|id, entry| entry.fingerprint == sub.fingerprint && sub.nodes.iter().any(|n| &n.id == id && n.supported));
            !entries.is_empty()
        });
        let after: usize = state.data.values().map(|m| m.len()).sum();
        state.dirty |= before != after;
    }
    pub fn view(&self, s: &Settings) -> Value {
        let mut state = self.state.lock().unwrap();
        Self::prune(&mut state,s);
        Value::Object(state.data.iter().map(|(sub,nodes)| {
            (sub.clone(),Value::Object(nodes.iter().map(|(id,e)| (id.clone(),e.view())).collect()))
        }).collect())
    }
    /// Memory updates are immediate. A single shared flush budget covers manual and automatic scans.
    pub fn record(&self, s: &Settings, sub_id: &str, results: &serde_json::Map<String,Value>, now: u64, fingerprint: SubscriptionFingerprint) {
        let mut state = self.state.lock().unwrap();
        Self::prune(&mut state,s);
        let Some(sub) = s.vpn_subscriptions.iter().find(|x| x.id == sub_id && x.fingerprint == fingerprint) else { return };
        for (id,v) in results {
            if !sub.nodes.iter().any(|n| n.id == *id && n.supported) { continue; }
            for name in SERVICES {
                let value = &v["services"][name];
                if !value.is_object() { continue; }
                let entry = state.data.entry(sub_id.into()).or_default().entry(id.clone()).or_insert_with(|| Entry {
                    fingerprint, checked_at: now, gemini: None, chatgpt: None,
                });
                let slot = if name == "gemini" { &mut entry.gemini } else { &mut entry.chatgpt };
                if slot.as_ref().is_some_and(|p| p.latest.checked_at > now) { continue; }
                *slot = Some(Service::merge(slot.as_ref(), value, now));
                entry.checked_at = entry.checked_at.max(now);
                state.dirty = true;
            }
        }
    }
    /// At most one successful atomic write per hour, including after process restart.
    /// On disk failure, keep dirty results and retry on the next timed flush, not every node.
    pub fn flush(&self, now: u64) -> std::io::Result<bool> {
        let mut state = self.state.lock().unwrap();
        if !state.dirty { return Ok(false); }
        if state.last_save.is_some_and(|at| now >= at && now - at < SAVE_PERIOD) { return Ok(false); }
        let bytes = serde_json::to_vec(&state.data).map_err(std::io::Error::other)?;
        if bytes.len() > MAX_BYTES { return Err(std::io::Error::other("AI cache size limit")); }
        #[cfg(target_os = "linux")]
        {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};
            let dir = self.path.parent().unwrap_or(Path::new("."));
            let c = CString::new(dir.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 { return Err(std::io::Error::last_os_error()); }
            let free = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            if free < 25 * 1024 * 1024 + bytes.len() as u64 { return Err(std::io::Error::other("AI cache flash reserve")); }
        }
        jarvis_station::atomic(&self.path, &bytes)?;
        state.dirty = false;
        state.last_save = Some(now);
        Ok(true)
    }
    /// One oldest due node/service, not a simultaneous sweep across exit IPs.
    pub fn due(&self, s: &Settings, now: u64, configured: &[&str]) -> Option<(String, VpnSubNode, SubscriptionFingerprint, &'static str)> {
        if !s.vpn_ai_auto { return None; }
        let state = self.state.lock().unwrap();
        let period = s.vpn_ai_period_hours.clamp(4,168) * 3600;
        let mut oldest = None;
        for sub in &s.vpn_subscriptions {
            for node in sub.nodes.iter().filter(|n| n.supported) {
                for service in SERVICES.into_iter().filter(|name| configured.contains(name)) {
                    let at = state.data.get(&sub.id).and_then(|e| e.get(&node.id))
                        .filter(|e| e.fingerprint == sub.fingerprint).and_then(|e| e.service(service))
                        .map(|r| r.latest.checked_at).unwrap_or(0);
                    if at != 0 && at <= now && now - at < period { continue; }
                    let priority = if at > now { 0 } else { at };
                    if oldest.as_ref().is_none_or(|(best,_,_,_,_)| priority < *best) {
                        oldest = Some((priority,sub,node,sub.fingerprint,service));
                    }
                }
            }
        }
        let (_, sub, node, fingerprint, service) = oldest?;
        let mut node = node.clone();
        node.link = crate::vpn_sub::effective_link(&node.link, fingerprint).into_owned();
        Some((sub.id.clone(),node,fingerprint,service))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings() -> Settings {
        let mut s = Settings::default();
        s.vpn_subscriptions.push(crate::settings::VpnSubscription { id:"s1".into(), nodes:vec![
            VpnSubNode { id:"n1".into(), supported:true, ..Default::default() },
            VpnSubNode { id:"n2".into(), supported:true, ..Default::default() },
        ], ..Default::default() });
        s
    }
    fn record(cache: &Cache, s: &Settings, now: u64, service: &str, status: &str) {
        let r = json!({"n1":{"services":{(service):{"status":status}},"error":"SECRET"}});
        cache.record(s,"s1",r.as_object().unwrap(),now,SubscriptionFingerprint::Original);
    }
    #[test]
    fn disabled_by_default_and_due_per_service() {
        let dir = std::env::temp_dir().join(format!("jarvis-ai-cache-{}",crate::settings::rand_hex(8)));
        let mut s = settings();
        let cache = Cache::new(&dir);
        assert!(cache.due(&s,10000,&SERVICES).is_none());
        s.vpn_ai_auto = true;
        assert!(cache.due(&s,10000,&[]).is_none());
        assert_eq!(cache.due(&s,10000,&["gemini"]).unwrap().3,"gemini");
        record(&cache,&s,10000,"gemini","region_blocked");
        assert_eq!(cache.due(&s,10001,&SERVICES).unwrap().3,"chatgpt");
        assert_eq!(cache.due(&s,10001,&["gemini"]).unwrap().1.id,"n2");
        s.vpn_subscriptions[0].nodes.pop();
        assert!(cache.due(&s,96399,&["gemini"]).is_none());
        assert!(cache.due(&s,96400,&["gemini"]).is_some());
        s.vpn_ai_period_hours=4;
        assert!(cache.due(&s,24400,&["gemini"]).is_some());
    }
    #[test]
    fn cache_preserves_confirmed_on_partial_failures_and_batches_disk_writes() {
        let dir = std::env::temp_dir().join(format!("jarvis-ai-cache-{}",crate::settings::rand_hex(8)));
        fs::create_dir_all(&dir).unwrap();
        let mut s = settings();
        let cache = Cache::new(&dir);
        let now=crate::chatgpt_accounts::now() as u64;
        record(&cache,&s,now,"gemini","region_blocked");
        record(&cache,&s,now,"chatgpt","available");
        assert!(cache.flush(now).unwrap());
        let cache = Cache::new(&dir);
        record(&cache,&s,now+1,"gemini","network_error");
        assert!(!cache.flush(now+1).unwrap());
        let view=cache.view(&s);
        assert_eq!(view["s1"]["n1"]["services"]["gemini"]["confirmed"]["status"],"region_blocked");
        assert_eq!(view["s1"]["n1"]["services"]["chatgpt"]["status"],"available");
        assert!(cache.flush(now+3601).unwrap());
        assert!(!cache.flush(now+7200).unwrap());
        let cache=Cache::new(&dir);
        assert_eq!(cache.view(&s)["s1"]["n1"]["services"]["gemini"]["confirmed"]["status"],"region_blocked");
        assert!(!fs::read_to_string(&cache.path).unwrap().contains("SECRET"));
        record(&cache,&s,now+7200,"gemini","available");
        assert_eq!(cache.view(&s)["s1"]["n1"]["services"]["gemini"]["confirmed"]["status"],"available");
        s.vpn_subscriptions[0].fingerprint=SubscriptionFingerprint::Chrome;
        assert!(cache.view(&s)["s1"]["n1"].is_null());
        record(&cache,&s,now+7201,"gemini","region_blocked");
        assert!(cache.view(&s)["s1"]["n1"].is_null());
        fs::remove_dir_all(dir).unwrap();
    }
}
