//! Small, bounded cache of AI route checks. No VPN links, credentials, or response bodies.
use crate::settings::{Settings, SubscriptionFingerprint, VpnSubNode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::{Path, PathBuf}, sync::Mutex};

pub const PERIOD: u64 = 4 * 3600;
const MAX_BYTES: usize = 2 * 1024 * 1024;
type Entries = BTreeMap<String, BTreeMap<String, Entry>>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status { Available, RegionBlocked, AuthRequired, AuthError, RateLimited, NetworkError, Unsupported, ProbeUnavailable, Unknown }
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
    gemini: Service,
    chatgpt: Service,
}
impl Entry {
    fn merge(previous: Option<&Self>, v: &Value, now: u64, fingerprint: SubscriptionFingerprint) -> Self {
        Self { checked_at: now, fingerprint,
            gemini: Service::merge(previous.map(|p| &p.gemini), &v["services"]["gemini"], now),
            chatgpt: Service::merge(previous.map(|p| &p.chatgpt), &v["services"]["chatgpt"], now),
        }
    }
    fn view(&self) -> Value {
        json!({"checked_at":self.checked_at,
            "services":{"gemini":self.gemini.view(),"chatgpt":self.chatgpt.view()}})
    }
}
pub struct Cache { path: PathBuf, data: Mutex<Entries> }

impl Cache {
    pub fn new(dir: &Path) -> Self {
        let path = dir.join("vpn-ai-checks.json");
        let data = fs::metadata(&path).ok().filter(|m| m.len() <= MAX_BYTES as u64)
            .and_then(|_| fs::read(&path).ok())
            .and_then(|b| serde_json::from_slice::<Entries>(&b).ok()).unwrap_or_default();
        Self { path, data: Mutex::new(data) }
    }
    fn prune(data: &mut Entries, s: &Settings) {
        data.retain(|id, entries| {
            let Some(sub) = s.vpn_subscriptions.iter().find(|sub| &sub.id == id) else { return false; };
            entries.retain(|id, entry| entry.fingerprint == sub.fingerprint && sub.nodes.iter().any(|n| &n.id == id && n.supported));
            !entries.is_empty()
        });
    }
    pub fn view(&self, s: &Settings) -> Value {
        let mut d = self.data.lock().unwrap();
        Self::prune(&mut d,s);
        let mut result = serde_json::Map::new();
        for (sub, nodes) in d.iter() {
            result.insert(sub.clone(), Value::Object(nodes.iter().map(|(id,e)| (id.clone(),e.view())).collect()));
        }
        Value::Object(result)
    }
    pub fn record(&self, s: &Settings, sub_id: &str, results: &serde_json::Map<String,Value>, now: u64, fingerprint: SubscriptionFingerprint) -> std::io::Result<()> {
        let mut data = self.data.lock().unwrap();
        Self::prune(&mut data,s);
        if let Some(sub) = s.vpn_subscriptions.iter().find(|x| x.id == sub_id && x.fingerprint == fingerprint) {
            for (id,v) in results {
                if !v["services"].is_object() || !sub.nodes.iter().any(|n| n.id == *id && n.supported) { continue; }
                let entries = data.entry(sub_id.into()).or_default();
                let next = Entry::merge(entries.get(id),v,now,fingerprint);
                entries.insert(id.clone(),next);
            }
        }
        let bytes = serde_json::to_vec(&*data).map_err(std::io::Error::other)?;
        if bytes.len() > MAX_BYTES { return Err(std::io::Error::other("AI cache size limit")); }
        // Keep the owner's 25 MiB flash reserve even while the atomic sibling
        // is being written. Memory still retains the fresh status if disk is low.
        #[cfg(target_os = "linux")]
        {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};
            let dir = self.path.parent().unwrap_or(Path::new("."));
            let c = CString::new(dir.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let free = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            if free < 25 * 1024 * 1024 + bytes.len() as u64 {
                return Err(std::io::Error::other("AI cache flash reserve"));
            }
        }
        let result = jarvis_station::atomic(&self.path,&bytes);
        if result.is_err() { let _ = fs::remove_file(self.path.with_extension("write")); }
        result
    }
    pub fn due(&self, s: &Settings, now: u64) -> Option<(String, Vec<VpnSubNode>, SubscriptionFingerprint)> {
        let d = self.data.lock().unwrap();
        let mut due = Vec::new();
        for sub in &s.vpn_subscriptions {
            for node in sub.nodes.iter().filter(|n| n.supported) {
                let at = d.get(&sub.id).and_then(|e| e.get(&node.id)).filter(|e| e.fingerprint == sub.fingerprint).map(|e| e.checked_at).unwrap_or(0);
                if at == 0 || at > now || now.saturating_sub(at) >= PERIOD {
                    due.push((at,sub,node));
                }
            }
        }
        due.sort_by_key(|(at,_,_)| if *at > now {0} else {*at});
        let (_, sub, _) = due.first()?;
        let id = sub.id.clone();
        let fingerprint = sub.fingerprint;
        let nodes = due.into_iter().filter(|(_,s,_)| s.id == id).take(2).map(|(_,_,n)| {
            let mut n = n.clone();
            n.link = crate::vpn_sub::effective_link(&n.link, fingerprint).into_owned();
            n
        }).collect();
        Some((id,nodes,fingerprint))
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
    #[test]
    fn cache_survives_reload_and_preserves_confirmed_result_on_timeout() {
        let dir = std::env::temp_dir().join(format!("jarvis-ai-cache-{}",crate::settings::rand_hex(8)));
        fs::create_dir_all(&dir).unwrap();
        let mut s = settings();
        let cache = Cache::new(&dir);
        assert_eq!(cache.due(&s,10000).unwrap().1.len(),2);
        let r = json!({"n1":{"ok":true,"ms":50,"mode":"vless","services":{"gemini":{"status":"region_blocked","code":400},"chatgpt":{"status":"available","code":200}},"error":"SECRET"}});
        cache.record(&s,"s1",r.as_object().unwrap(),10000,SubscriptionFingerprint::Original).unwrap();
        let cache = Cache::new(&dir);
        let v = cache.view(&s);
        assert_eq!(v["s1"]["n1"]["services"]["gemini"]["status"],"region_blocked");
        assert!(!fs::read_to_string(&cache.path).unwrap().contains("SECRET"));
        assert_eq!(cache.due(&s,24399).unwrap().1[0].id,"n2");
        assert_eq!(cache.due(&s,24400).unwrap().1.len(),2);
        // A restart / backwards clock must not permanently suppress updates.
        assert_eq!(cache.due(&s,9999).unwrap().1.len(),2);
        let all = json!({"n2":{"ok":true,"services":{"gemini":{"status":"available"},"chatgpt":{"status":"region_blocked"}}}});
        cache.record(&s,"s1",all.as_object().unwrap(),10001,SubscriptionFingerprint::Original).unwrap();
        assert!(cache.due(&s,24399).is_none());
        assert_eq!(cache.due(&s,24400).unwrap().1[0].id,"n1");
        // Fast ping has no service fields and cannot invalidate or refresh region history.
        let ping = json!({"n1":{"ok":false,"mode":"tcp","ms":3000}});
        cache.record(&s,"s1",ping.as_object().unwrap(),20000,SubscriptionFingerprint::Original).unwrap();
        assert_eq!(cache.view(&s)["s1"]["n1"]["checked_at"],10000);
        assert_eq!(cache.view(&s)["s1"]["n1"]["services"]["gemini"]["status"],"region_blocked");
        let r = json!({"n1":{"ok":false,"services":{"gemini":{"status":"network_error"},"chatgpt":{"status":"auth_error"}}}});
        cache.record(&s,"s1",r.as_object().unwrap(),24400,SubscriptionFingerprint::Original).unwrap();
        let v = Cache::new(&dir).view(&s);
        assert_eq!(v["s1"]["n1"]["services"]["gemini"]["status"],"network_error");
        assert_eq!(v["s1"]["n1"]["services"]["gemini"]["confirmed"]["checked_at"],10000);
        assert_eq!(v["s1"]["n1"]["services"]["gemini"]["confirmed"]["status"],"region_blocked");
        s.vpn_subscriptions[0].fingerprint = SubscriptionFingerprint::Chrome;
        assert_eq!(cache.due(&s,24401).unwrap().1.len(),2);
        assert!(cache.view(&s)["s1"]["n1"].is_null());
        // A late response from the previous TLS profile cannot populate the new cache.
        cache.record(&s,"s1",r.as_object().unwrap(),24401,SubscriptionFingerprint::Original).unwrap();
        assert!(cache.view(&s)["s1"]["n1"].is_null());
        cache.record(&s,"s1",r.as_object().unwrap(),24402,SubscriptionFingerprint::Chrome).unwrap();
        assert_eq!(cache.view(&s)["s1"]["n1"]["checked_at"],24402);
        s.vpn_subscriptions[0].nodes.remove(0);
        assert!(cache.view(&s)["s1"]["n1"].is_null());
        fs::remove_dir_all(dir).unwrap();
    }
}
