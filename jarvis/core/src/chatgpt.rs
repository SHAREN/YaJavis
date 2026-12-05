//! ChatGPT по подписке: голос (GPT-Live) и «мозг» (Codex) живут в плагине chatgpt, ядро — мост:
//! звук микрофона уходит плагину (voice.feed), голос и расшифровки приходят событиями voice.event.

use crate::{
    journal::Journal,
    plugins::{BoxFut, Host, Runtime},
    session::{Dialog, Session, queue_mic},
    settings::{BACKEND_MODELS, Profile},
    tools::Tools,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const VOICES: &[&str] = &[
    "cove", "juniper", "maple", "spruce", "ember", "vale", "breeze", "arbor", "sol",
    "aube", "rivage", "bubbie", "haetsal", "hanul", "himari", "rindo", "leher", "neer",
    "miko", "sonna", "rio", "viola", "tinta",
];
const LIVE_MODEL: &str = "GPT-Live по подписке";

/// Пауза перед следующим голосовым звонком после HTTP 429.
pub static LIMITED_UNTIL: AtomicI64 = AtomicI64::new(0);
/// Сколько звука микрофона (16 кГц) уходит плагину за такт 20 мс.
const FEED_MAX: usize = 3200;
static NEXT_LATENCY_TRACE: AtomicU64 = AtomicU64::new(1);
// Diagnostic aggregates only: no PCM, transcript or upstream identifiers are retained.
#[derive(Default)]
pub(crate) struct DiagLevels {
    samples: u64,
    energy: u64,
    peak: u16,
    quiet: u64,
    above_75: u64,
    above_220: u64,
    clipped: u64,
}
impl DiagLevels {
    pub(crate) fn observe(&mut self, pcm: &[i16]) {
        self.samples += pcm.len() as u64;
        for &sample in pcm {
            let a = sample.unsigned_abs();
            self.energy += u64::from(a) * u64::from(a);
            self.peak = self.peak.max(a);
            self.quiet += u64::from(a <= 16);
            self.above_75 += u64::from(a > 75);
            self.above_220 += u64::from(a > 220);
            self.clipped += u64::from(a >= 32767);
        }
    }
    fn rms(&self) -> u64 {
        if self.samples == 0 { 0 } else { ((self.energy as f64 / self.samples as f64).sqrt()) as u64 }
    }
    pub(crate) fn report(&self, trace:u64, elapsed:u128, stage:&str) {
        log::info!(target:"jarvis::native_status", "voice_latency trace={trace} mode=native stage={stage} elapsed_ms={elapsed} samples={} rms={} peak={} quiet_samples={} above_75={} above_220={} clipped={}", self.samples,self.rms(),self.peak,self.quiet,self.above_75,self.above_220,self.clipped);
    }
}
#[derive(Default)]
struct LatencyCore {
    turn: u64,
    vad_stop: Option<Instant>,
    first_output: Option<Instant>,
    last_pcm_voice: Option<Instant>,
    last_playback_voice: Option<Instant>,
    pcm_onset: u64,
    playback_onset: u64,
    last_local_activity: Option<Instant>,
    skipped: usize,
    max_queue: usize,
    mic_levels: DiagLevels,
    sent_levels: DiagLevels,
    mic_report_at: Option<Instant>,
    out_received: u64,
    out_blocked: u64,
    out_enqueued: u64,
    out_full: u64,
    bot_fragments: u64,
    bot_chars: u64,
}


fn unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn voice_limit() -> Option<String> {
    // Eligibility and cooldown now belong to individual saved accounts.
    None
}

fn clip_error(text:&str)->String{text.chars().take(240).collect()}
async fn await_open(future:impl std::future::Future<Output=Result<Value,String>>,closed:&tokio::sync::Notify)->Result<(),String>{
    tokio::pin!(future);
    tokio::select!{
        biased;
        result=&mut future=>result.map(|_|()),
        _=closed.notified()=>tokio::time::timeout(Duration::from_millis(100),&mut future).await.unwrap_or_else(|_|Err("разговор отменён".into())).map(|_|()),
    }
}

pub fn voice(v: &str) -> Option<String> {
    let v = v.trim().to_ascii_lowercase();
    if v.is_empty() { return Some("cove".into()); }
    VOICES.contains(&v.as_str()).then_some(v)
}

pub fn new_id() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    let h = hex::encode(b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Вход в ChatGPT есть: refresh и account.
pub fn signed_in(v: &Value) -> bool {
    ["refresh", "account"].iter().all(|k| v.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
}

pub struct BrainReply {
    pub text: String,
    pub close_dialog: bool,
}

pub type Brain = Arc<dyn Fn(String) -> BoxFut<Result<BrainReply, String>> + Send + Sync>;

static SESSIONS: LazyLock<Mutex<HashMap<String, Weak<ChatGptSession>>>> = LazyLock::new(Mutex::default);

pub struct ChatGptSession {
    id: String,
    dialog: Dialog,
    journal: Arc<Journal>,
    memory: Option<Arc<crate::memory::Memory>>,
    rt: tokio::runtime::Handle,
    brain: Option<Brain>,
    pending: Mutex<Vec<i16>>,
    overflow_samples: AtomicUsize,
    out_tx: Mutex<Option<SyncSender<Vec<i16>>>>,
    out_rx: Mutex<Option<Receiver<Vec<i16>>>>,
    provider: Mutex<Option<Runtime>>,
    started: Mutex<Option<Receiver<Result<(), String>>>>,
    cancelled: AtomicBool,
    wake: tokio::sync::Notify,
    done: (Mutex<bool>, Condvar),
    created:Instant,
    first_audio:AtomicBool,
    /// Тайминги текущей реплики: конец фразы хозяина, первый текст ответа, был ли уже голос.
    turn:Mutex<TurnTiming>,
    last_input: Mutex<Option<Instant>>,
    latency_trace: u64,
    latency: Mutex<LatencyCore>,
    proxy: Option<Arc<crate::vpn::Proxy>>,
    last_failure: Mutex<Option<crate::voice_error::VoiceFailure>>,
    barge_in: Option<Mutex<NativeBargeIn>>,
    interrupted: AtomicBool,
    station_capture_owner: Option<u32>,
    native_turn: Option<Weak<crate::native_lab::Turn>>,
}

#[derive(Default)]
struct NativeBargeIn {
    last_voiced: Option<Instant>,
    hold: bool,
}

impl NativeBargeIn {
    fn speech_started(&mut self, now: Instant) -> bool {
        if self.last_voiced.take().is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(2)) {
            self.hold = true;
            true
        } else {
            false
        }
    }

    fn output(&mut self, now: Instant, voiced: bool) -> bool {
        if self.hold {
            return false;
        }
        if voiced {
            self.last_voiced = Some(now);
        }
        true
    }

    fn resume(&mut self) {
        self.hold = false;
    }
}

#[cfg(test)]
mod native_barge_in_tests {
    use super::*;

    #[test]
    fn diagnostic_levels_count_only_aggregates() {
        let mut d=DiagLevels::default();
        d.observe(&[0,-16,75,221,-32768]);
        assert_eq!((d.samples,d.peak,d.quiet,d.above_75,d.above_220,d.clipped),(5,32768,2,2,2,1));
        assert!(d.rms()>14000);
    }

    #[test]
    fn speech_during_reply_discards_stale_audio_and_resumes_on_event() {
        let now = Instant::now();
        let mut state = NativeBargeIn::default();
        assert!(!state.speech_started(now));
        assert!(state.output(now, true));
        assert!(state.speech_started(now + Duration::from_millis(250)));
        assert!(!state.output(now + Duration::from_millis(300), true));
        assert!(!state.speech_started(now + Duration::from_millis(400)));
        state.resume();
        assert!(state.output(now + Duration::from_millis(600), true));
        assert!(state.speech_started(now + Duration::from_millis(750)));
        assert!(!state.output(now + Duration::from_secs(4), true));
    }
}

pub struct Open {
    pub host: Arc<Host>,
    pub voice: String,
    pub thread: Value,
    pub instructions: String,
    pub brain: Option<Brain>,
    pub journal: Arc<Journal>,
    pub memory: Option<Arc<crate::memory::Memory>>,
    pub mic_boost_db: i64,
    pub proxy: Option<Arc<crate::vpn::Proxy>>,
    pub native_barge_in: bool,
    pub station_capture_owner: Option<u32>,
    pub(crate) native_turn: Option<Weak<crate::native_lab::Turn>>,
}

impl ChatGptSession {
    pub fn open(rt: &tokio::runtime::Handle, o: Open) -> Arc<ChatGptSession> {
        let (tx, rx) = sync_channel(400);
        let (stx, srx) = sync_channel(1);
        let s = Arc::new(ChatGptSession {
            id: new_id(),
            dialog: Dialog::new(o.journal.clone(), "GPT-Live (subscription)", LIVE_MODEL),
            journal: o.journal,
            memory: o.memory,
            rt: rt.clone(),
            brain: o.brain,
            pending: Mutex::default(),
            overflow_samples: AtomicUsize::default(),
            barge_in: o.native_barge_in.then(|| Mutex::new(NativeBargeIn::default())),
            interrupted: AtomicBool::new(false),
            station_capture_owner: o.station_capture_owner,
            native_turn: o.native_turn,
            out_tx: Mutex::new(Some(tx)),
            out_rx: Mutex::new(Some(rx)),
            provider: Mutex::default(),
            started: Mutex::new(Some(srx)),
            cancelled: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
            done: (Mutex::new(false), Condvar::new()),
            created:Instant::now(),first_audio:AtomicBool::new(false),turn:Mutex::default(),last_input:Mutex::default(),
            latency_trace: NEXT_LATENCY_TRACE.fetch_add(1, Ordering::Relaxed),
            latency: Mutex::default(),
            proxy: o.proxy,
            last_failure: Mutex::new(None),
        });
        if s.native_turn.is_some() {
            s.dialog.enable_native_wait();
        }
        let me = s.clone();
        rt.spawn(async move { me.run(o.host, o.voice, o.thread, o.instructions, stx).await });
        s
    }

    fn latency_mode(&self) -> &'static str { if self.station_capture_owner.is_some() { "native" } else { "classic" } }
    fn take_mic_timed(&self) -> Vec<i16> {
        let (before, after, pcm) = {
            let mut queue = self.pending.lock().unwrap();
            let before = queue.len();
            if self.station_capture_owner.is_some() {
                jarvis_chatgpt::compact_native_queue(&mut queue);
            }
            let pcm = crate::session::take_mic(&mut queue, FEED_MAX);
            (before, queue.len(), pcm)
        };
        let mut d = self.latency.lock().unwrap();
        d.max_queue = d.max_queue.max(before);
        d.skipped += before.saturating_sub(after + pcm.len());
        if self.station_capture_owner.is_some() {
            d.sent_levels.observe(&pcm);
        }
        pcm
    }
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    async fn run(self: Arc<Self>, host: Arc<Host>, voice: String, thread: Value, instructions: String, started: SyncSender<Result<(), String>>) {
        let n = match host.provider("chatgpt") {
            Ok(n) => n,
            Err(e) => {
                let _ = started.send(Err(e));
                return self.finish();
            }
        };
        drop(host);
        *self.provider.lock().unwrap() = Some(n.clone());
        SESSIONS.lock().unwrap().insert(self.id.clone(), Arc::downgrade(&self));
        let t0 = Instant::now();
        let open = async {
            let left = Duration::from_secs(42).saturating_sub(t0.elapsed()).max(Duration::from_secs(1));
            let response = n.request("voice.open", json!({"id": self.id, "profile": {"voice": voice, "thread": thread}, "instructions": instructions, "station_capture_owner": self.station_capture_owner, "latency_trace": self.latency_trace}), left).await?;
            if let Some(model) = response["requested_model"].as_str() {
                log::info!("ChatGPT: запрошена модель {model} (фактическую подтверждает событие сессии)");
            }
            Ok(response)
        };
        // `closed` may arrive immediately before the actual connection error.
        let res = await_open(open,&self.wake).await;
        if let Err(ref err) = res && !self.cancelled.load(Ordering::SeqCst) {
            let vpn_blocked = self.proxy.as_ref().is_some_and(|p| matches!(p.route("chatgpt"), crate::vpn::Route::Blocked(_)));
            *self.last_failure.lock().unwrap() = Some(crate::voice_error::classify(
                "chatgpt",
                crate::voice_error::Stage::Connect,
                err,
                None,
                vpn_blocked,
            ));
        }
        let ok = res.is_ok();
        let native = self.station_capture_owner.is_some();
        if ok {
            let queued_samples = {
                let pending = self.pending.lock().unwrap();
                let mut d = self.latency.lock().unwrap();
                d.max_queue = d.max_queue.max(pending.len());
                pending.len()
            };
            log::info!(target:"jarvis::native_status", "voice_latency trace={} mode={} stage=ready elapsed_ms={} core_queue_ms={}", self.latency_trace, self.latency_mode(), self.created.elapsed().as_millis(), queued_samples/16);
            log::info!(
                "ChatGPT: разговор готов за {:.2} с, в очереди микрофона {:.2} с",
                self.created.elapsed().as_secs_f64(),
                queued_samples as f64 / 16000.0
            );
            let warm = n.clone();
            tokio::spawn(async move {
                let _ = warm.request("voice.warm", Value::Null, Duration::from_secs(5)).await;
            });
        }
        let _ = started.send(res);
        if ok {
            for _ in 0..24 {
                if self.cancelled.load(Ordering::SeqCst) {
                    break;
                }
                let pcm = self.take_mic_timed();
                if pcm.is_empty() {
                    break;
                }
                let bytes: Vec<u8> = pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
                if n.notify("voice.feed", json!({"id": self.id, "pcm": B64.encode(bytes)})).await.is_err() {
                    self.cancel();
                    break;
                }
            }
        }
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while ok && !self.cancelled.load(Ordering::SeqCst) {
            tokio::select! {
                _ = self.wake.notified() => continue,
                _ = tick.tick() => {}
            }
            // До 200 мс за такт, чтобы накопленный звук быстро дошёл до плагина.
            // Темп RTP задаёт плагин; сокращение тишины выполняется только для Native.
            let pcm = self.take_mic_timed();
            if pcm.is_empty() {
                continue;
            }
            let bytes: Vec<u8> = pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
            if n.notify("voice.feed", json!({"id": self.id, "pcm": B64.encode(bytes)})).await.is_err() {
                break;
            }
        }
        { let d = self.latency.lock().unwrap();
          log::info!(target:"jarvis::native_status", "voice_latency trace={} mode={} stage=core_summary max_queue_ms={} trimmed_ms={}",self.latency_trace,self.latency_mode(),d.max_queue/16,d.skipped/16);
          if native {
              d.mic_levels.report(self.latency_trace,self.created.elapsed().as_millis(),"mic_core_level");
              d.sent_levels.report(self.latency_trace,self.created.elapsed().as_millis(),"mic_sent_level");
              log::info!(target:"jarvis::native_status","voice_latency trace={} mode=native stage=output_summary elapsed_ms={} received_samples={} blocked_samples={} enqueued_samples={} dropped_samples={} bot_fragments={} bot_chars={}",self.latency_trace,self.created.elapsed().as_millis(),d.out_received,d.out_blocked,d.out_enqueued,d.out_full,d.bot_fragments,d.bot_chars);
          } }
        self.out_tx.lock().unwrap().take(); // канал голоса закрывается — движок поймёт, что разговор оборвался
        SESSIONS.lock().unwrap().remove(&self.id);
        let _ = n.request("voice.close", json!({"id": self.id}), Duration::from_secs(1)).await;
        let dropped = self.overflow_samples.load(Ordering::Relaxed);
        if dropped > 0 { log::warn!("ChatGPT: переполнение очереди ядра, пропущено {dropped} отсчётов микрофона"); }
        self.finish();
        if ok {
            tokio::spawn(async move {
                let _ = n.request("voice.warm", Value::Null, Duration::from_secs(5)).await;
            });
        }
    }

    fn finish(&self) {
        self.out_tx.lock().unwrap().take();
        *self.done.0.lock().unwrap() = true;
        self.done.1.notify_all();
    }

    /// Разговор до этого — для задачи бэкенду (без общей памяти: последние полчаса журнала).
    fn with_history(&self, task: &str) -> String {
        if let Some(m) = self.memory.as_ref().filter(|m| m.enabled()) {
            // общий чат: весь недавний разговор, а не только последние полчаса
            let mem = m.transcript(4000);
            if mem.is_empty() {
                return task.into();
            }
            return format!(
                "Разговор до этого (для контекста; что было раньше — ищи инструментом recall_conversation):\n{mem}\n\nЗадача от голосового ассистента — выполни её с учётом разговора выше: {task}"
            );
        }
        let now = crate::journal::now_s();
        let mut lines = vec![];
        for t in self.journal.items(16).iter().rev() {
            if now - t.ts > 1800.0 {
                continue;
            }
            if !t.text.is_empty() {
                lines.push(format!("Человек: {}", t.text));
            }
            if !t.answer.is_empty() {
                lines.push(format!("Джарвис: {}", t.answer));
            }
        }
        if lines.is_empty() {
            return task.into();
        }
        let from = lines.len().saturating_sub(20);
        format!("Разговор до этого (для контекста):\n{}\n\nЗадача от голосового ассистента — выполни её с учётом разговора выше: {task}", lines[from..].join("\n"))
    }
}

impl Session for ChatGptSession {
    fn interrupted(&self) -> bool {
        self.interrupted.swap(false, Ordering::AcqRel)
    }

    fn feed(&self, pcm: &[i16]) {
        if self.station_capture_owner.is_some() {
            let mut d = self.latency.lock().unwrap();
            d.mic_levels.observe(pcm);
            let now=Instant::now();
            let at=*d.mic_report_at.get_or_insert(now);
            if now.duration_since(at)>=Duration::from_secs(1) {
                let elapsed=self.created.elapsed().as_millis();
                d.mic_levels.report(self.latency_trace,elapsed,"mic_core_level");
                d.sent_levels.report(self.latency_trace,elapsed,"mic_sent_level");
                log::info!(target:"jarvis::native_status","voice_latency trace={} mode=native stage=output_counters elapsed_ms={elapsed} received_samples={} blocked_samples={} enqueued_samples={} dropped_samples={} bot_fragments={} bot_chars={}",self.latency_trace,d.out_received,d.out_blocked,d.out_enqueued,d.out_full,d.bot_fragments,d.bot_chars);
                d.mic_levels=DiagLevels::default();
                d.sent_levels=DiagLevels::default();
                d.mic_report_at=Some(now);
            }
        }
        if pcm.chunks(320).any(|frame| frame.iter().filter(|v| v.unsigned_abs() > 220).count() >= 24) {
            let now=Instant::now();
            self.latency.lock().unwrap().last_local_activity=Some(now);
            if !self.first_audio.load(Ordering::Relaxed) { *self.last_input.lock().unwrap()=Some(now); }
        }
        let mut pending = self.pending.lock().unwrap();
        let previous = pending.len();
        queue_mic(&mut pending, pcm);
        let dropped = pcm.len() - (pending.len() - previous);
        if dropped > 0 { self.overflow_samples.fetch_add(dropped, Ordering::Relaxed); }
    }
    fn playback_dispatched(&self) {
        let mut d=self.latency.lock().unwrap();
        let now=Instant::now();
        let onset=d.last_playback_voice.is_none_or(|t|now.saturating_duration_since(t)>=Duration::from_millis(700));
        d.last_playback_voice=Some(now);
        if onset {
            d.playback_onset+=1;
            log::info!(target:"jarvis::native_status", "voice_latency trace={} mode={} onset={} stage=playback_dispatch elapsed_ms={} since_vad_ms={:?} core_to_player_ms={:?}",self.latency_trace,self.latency_mode(),d.playback_onset,self.created.elapsed().as_millis(),d.vad_stop.map(|t|t.elapsed().as_millis()),d.first_output.map(|t|t.elapsed().as_millis()));
        }
    }
    fn take_audio(&self) -> Option<Receiver<Vec<i16>>> {
        self.out_rx.lock().unwrap().take()
    }
    fn rate(&self) -> usize {
        jarvis_dsp::audio::OUT_RATE
    }
    fn out_boost(&self) -> f64 {
        4.5
    }
    fn ready(&self, timeout: Duration) -> Result<(), String> {
        let Some(rx) = self.started.lock().unwrap().take() else { return Ok(()) };
        match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(_) => Err("ChatGPT timeout".into()),
        }
    }
    fn say(&self, text: &str) -> Result<(), String> {
        let n = self.provider.lock().unwrap().clone().ok_or("ChatGPT not ready")?;
        let p = json!({"id": self.id, "text": text});
        self.rt.block_on(async move { n.request("voice.say", p, Duration::from_secs(20)).await }).map(|_| ())
    }
    fn close(&self) {
        self.cancel();
        let g = self.done.0.lock().unwrap();
        let _ = self.done.1.wait_timeout_while(g, Duration::from_secs(3), |d| !*d);
    }
    fn dialog(&self) -> &Dialog {
        &self.dialog
    }
    fn last_failure(&self) -> Option<crate::voice_error::VoiceFailure> {
        self.last_failure.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct TurnTiming {
    user_at: Option<Instant>,
    bot_at: Option<Instant>,
    voice_logged: bool,
}

/// Событие голосовой сессии от плагина chatgpt.
pub fn module_voice_event(p: Value) {
    let id = p.get("id").or(p.get("ID")).and_then(Value::as_str).unwrap_or("");
    let kind = p.get("kind").or(p.get("Kind")).and_then(Value::as_str).unwrap_or("");
    let value = p.get("value").or(p.get("Value")).cloned().unwrap_or(Value::Null);
    let Some(s) = SESSIONS.lock().unwrap().get(id).and_then(Weak::upgrade) else { return };
    if s.cancelled.load(Ordering::SeqCst) || s.provider.lock().unwrap().is_none() {
        return;
    }
    let text = value.as_str().unwrap_or("");
    if s.station_capture_owner.is_some() && matches!(kind,"speech_started"|"speech_stopped"|"response_started"|"response_finished"|"output_started"|"input_transcript_complete"|"native_result_failed"|"closed") {
        log::info!(target:"jarvis::native_status","voice_latency trace={} mode=native stage=core_event elapsed_ms={} kind={kind}",s.latency_trace,s.created.elapsed().as_millis());
    }
    match kind {
        "speech_started" => {
            let now = Instant::now();
            s.dialog.heard_input(now);
            s.dialog.native_speech(true);
            if let Some(turn) = s.native_turn.as_ref().and_then(Weak::upgrade) {
                turn.listening();
            }
            if s.barge_in.as_ref().is_some_and(|state| state.lock().unwrap().speech_started(now)) {
                log::info!(target:"jarvis::native_status","voice_latency trace={} mode=native stage=barge_hold elapsed_ms={} reason=provider_speech_started",s.latency_trace,s.created.elapsed().as_millis());
                s.interrupted.store(true, Ordering::Release);
            }
        }
        "user" if p.get("final").or(p.get("Final")).and_then(Value::as_bool) == Some(true) => {
            *s.turn.lock().unwrap() = TurnTiming { user_at: Some(Instant::now()), ..Default::default() };
            s.dialog.on_user_final(text)
        }
        "speech_stopped" => {
            { let mut d=s.latency.lock().unwrap();
              d.turn+=1; d.vad_stop=Some(Instant::now());
              log::info!(target:"jarvis::native_status", "voice_latency trace={} mode={} turn={} stage=vad_stop elapsed_ms={} local_activity_age_ms={:?} core_trimmed_ms={} core_max_queue_ms={}",s.latency_trace,s.latency_mode(),d.turn,s.created.elapsed().as_millis(),d.last_local_activity.map(|t|t.elapsed().as_millis()),d.skipped/16,d.max_queue/16); }
            s.dialog.native_speech(false);
            if let Some(turn) = s.native_turn.as_ref().and_then(Weak::upgrade) {
                turn.thinking();
            }
        }
        "native_mic_uplink" => {
            if let Some(turn) = s.native_turn.as_ref().and_then(Weak::upgrade)
                && let (Some(packets), Some(samples), Some(padding)) =
                    (value[0].as_u64(), value[1].as_u64(), value[2].as_u64())
            {
                turn.microphone(packets, samples, padding);
            }
        }
        "response_started" => s.dialog.native_response(true),
        "response_finished" => s.dialog.native_response(false),
        "native_result_failed" => s.dialog.native_result_failed(),
        "output_started" => {
            s.dialog.native_output_started();
            if let Some(state) = &s.barge_in {
                let mut state=state.lock().unwrap();
                if state.hold { log::info!(target:"jarvis::native_status","voice_latency trace={} mode=native stage=barge_resume elapsed_ms={} reason=provider_output_started",s.latency_trace,s.created.elapsed().as_millis()); }
                state.resume();
            }
        }
        "input_transcript_complete" => {
            let d=s.latency.lock().unwrap();
            log::info!(target:"jarvis::native_status", "voice_latency trace={} mode={} stage=input_transcript elapsed_ms={} local_activity_age_ms={:?} core_trimmed_ms={} core_max_queue_ms={}",s.latency_trace,s.latency_mode(),s.created.elapsed().as_millis(),d.last_local_activity.map(|t|t.elapsed().as_millis()),d.skipped/16,d.max_queue/16);
        }
        "user" => s.dialog.on_user(text),
        "bot" => {
            if s.station_capture_owner.is_some() { let mut d=s.latency.lock().unwrap(); d.bot_fragments+=1; d.bot_chars+=text.chars().count() as u64; }
            {
                let mut turn = s.turn.lock().unwrap();
                if turn.bot_at.is_none() && !turn.voice_logged && !text.trim().is_empty() {
                    turn.bot_at = Some(Instant::now());
                }
            }
            s.dialog.on_bot(text)
        }
        "heard" => {
            {
                // Текст ответа и голос идут разными путями (канал событий и RTP): меряем, насколько
                // голос отстаёт от текста, чтобы отличать медленный сервер от задержки на колонке.
                let mut turn = s.turn.lock().unwrap();
                if !turn.voice_logged && (turn.user_at.is_some() || turn.bot_at.is_some()) {
                    turn.voice_logged = true;
                    let now = Instant::now();
                    let secs = |t: Option<Instant>| t.map_or("—".to_string(), |t| format!("{:.2} с", now.duration_since(t).as_secs_f64()));
                    log::info!(
                        "ChatGPT: реплика — голос через {} после расшифровки хозяина, через {} после первого текста ответа",
                        secs(turn.user_at),
                        secs(turn.bot_at)
                    );
                }
            }
            s.dialog.heard_voice();
            if !s.first_audio.swap(true,Ordering::Relaxed) {
                log::info!("ChatGPT: первый голос через {:.2} с от открытия сессии",s.created.elapsed().as_secs_f64());
                if let Some(input) = *s.last_input.lock().unwrap() {
                    log::info!("ChatGPT: от последнего речевого кадра до первого голоса {:.2} с",input.elapsed().as_secs_f64());
                }
            }
        },
        "model" => {
            s.dialog.set_model(text);
            log::info!("ChatGPT: сервер сообщил модель {}", clip_error(text));
        },
        "working" => s.dialog.working(value.as_i64().unwrap_or(0) as i32),
        "limit" => {
            let secs = value.as_i64().unwrap_or(60).clamp(1, 86400);
            LIMITED_UNTIL.store(unix() + secs, Ordering::Relaxed);
            let msg = format!("ChatGPT ограничил голосовые звонки аккаунта (429). Повторите через {} мин.", (secs + 59) / 60);
            *s.last_failure.lock().unwrap() = Some(crate::voice_error::classify(
                "chatgpt",
                crate::voice_error::Stage::Stream,
                &msg,
                None,
                false,
            ));
        }
        "error" => {
            log::info!("ChatGPT: ошибка сессии: {}", clip_error(text));
            let vpn_blocked = s.proxy.as_ref().is_some_and(|p| matches!(p.route("chatgpt"), crate::vpn::Route::Blocked(_)));
            *s.last_failure.lock().unwrap() = Some(crate::voice_error::classify(
                "chatgpt",
                crate::voice_error::Stage::Stream,
                text,
                None,
                vpn_blocked,
            ));
            s.dialog.finish_turn(text);
        },
        "closed" => s.cancel(),
        "audio" => {
            let Ok(data) = B64.decode(text) else { return };
            if data.len() % 2 != 0 {
                return;
            }
            let pcm: Vec<i16> = data.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
            let voiced=crate::engine::loud(&pcm);
            let blocked=s.barge_in.as_ref().is_some_and(|state| !state.lock().unwrap().output(Instant::now(), voiced));
            if s.station_capture_owner.is_some() {
                let mut d=s.latency.lock().unwrap();
                d.out_received+=pcm.len() as u64;
                if blocked { d.out_blocked+=pcm.len() as u64; }

            }
            if blocked { return; }
            if let Some(tx) = s.out_tx.lock().unwrap().as_ref() {
                let mut d=s.latency.lock().unwrap();
                let samples=pcm.len() as u64;
                let sent=tx.try_send(pcm).is_ok();
                if s.station_capture_owner.is_some() {
                    if sent { d.out_enqueued+=samples; } else { d.out_full+=samples; }
                }
                if sent && voiced {
                    let now=Instant::now();
                    let onset=d.last_pcm_voice.is_none_or(|t|now.saturating_duration_since(t)>=Duration::from_millis(700));
                    d.last_pcm_voice=Some(now);
                    if onset {
                        d.pcm_onset+=1; d.first_output=Some(now);
                        log::info!(target:"jarvis::native_status", "voice_latency trace={} mode={} onset={} stage=core_pcm elapsed_ms={} since_vad_ms={:?}",s.latency_trace,s.latency_mode(),d.pcm_onset,s.created.elapsed().as_millis(),d.vad_stop.map(|t|t.elapsed().as_millis()));
                    }
                }
            }
        }
        _ => {}
    }
}

/// Плагин chatgpt просит бэкенд выполнить задачу голосовой модели (voice.brain).
pub async fn brain_request(params: Value) -> Result<Value, String> {
    let id = params.get("id").or(params.get("ID")).and_then(Value::as_str).unwrap_or("");
    let task = params.get("task").or(params.get("Task")).and_then(Value::as_str).unwrap_or("");
    let s = SESSIONS.lock().unwrap().get(id).and_then(Weak::upgrade).ok_or("session closed")?;
    let brain = s.brain.clone().ok_or("brain unavailable")?;
    let raw_task = task.to_string();
    let user_text = s.dialog.utterance().1;
    let full_task = s.with_history(task);
    let session = s.clone();
    drop(s);
    let t0 = Instant::now();
    if session.native_turn.is_some() {
        log::info!(target: "jarvis::native_status", "native_brain_started");
    }
    let limit = if session.native_turn.is_some() { 75 } else { 45 };
    let r = match tokio::time::timeout(Duration::from_secs(limit), brain(full_task)).await {
        Ok(Ok(reply)) => {
            if reply.close_dialog
                && !crate::music::wants_keep_talking(&user_text)
                && !crate::music::wants_keep_talking(&raw_task)
            {
                session.dialog.on_bot_note(&reply.text);
                session.dialog.mute();
                session.dialog.request_close();
            }
            Ok(Value::String(reply.text))
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("бэкенд не ответил за {limit} с")),
    };
    if session.native_turn.is_some() {
        log::info!(target: "jarvis::native_status", "native_brain_finished ok={} elapsed_ms={}", r.is_ok(), t0.elapsed().as_millis());
    }
    match &r {
        Ok(_) => log::info!("бэкенд ответил за {:.2} с", t0.elapsed().as_secs_f64()),
        Err(e) => log::info!("бэкенд: {e} ({:.2} с)", t0.elapsed().as_secs_f64()),
    }
    r
}

/// Прогреть сетевое соединение без звонка и без передачи звука.
pub async fn warm_loop(host: Arc<Host>, store: crate::settings::Store) {
    tokio::time::sleep(Duration::from_secs(5)).await; // плагины ещё запускаются
    loop {
        if !store.is_night()
            && store.with(|s| s.voice_mode != crate::voice_mode::VoiceMode::AliceOnly
                && s.active_profile_ref().is_some_and(|p| p.engine == "chatgpt") && signed_in(&s.chatgpt))
            && let Ok(n) = host.provider("chatgpt")
        {
            let _ = n.request("voice.warm", Value::Null, Duration::from_secs(5)).await;
        }
        tokio::time::sleep(Duration::from_secs(25)).await;
    }
}

/// Уровни рассуждения, которые принимает модель (Sol 6.1 и Astra не знают "none").
pub fn effort(model: &str, effort: &str) -> String {
    let e = effort.trim().to_lowercase();
    let allowed: &[&str] = match model.trim().to_lowercase().as_str() {
        "gpt-6.2-sol" | "gpt-6.2-astra" => &["low", "medium", "high", "xhigh", "max"],
        "gpt-6.1-sol" | "gpt-6-astra" => &["low", "medium", "high"],
        _ => &["none", "low", "medium", "high"],
    };
    if allowed.contains(&e.as_str()) { e } else { "low".into() }
}

/// Текстовый запрос к модели подписки через плагин (Codex) с инструментами колонки.
/// defs — инструменты (список готовит вызывающий: заодно с контекстом, параллельно).
pub async fn ask_codex(host: &Host, auth: Value, p: &Profile, instructions: &str, text: &str, tools: Option<&Tools>, defs: Vec<Value>) -> Result<String, String> {
    ask_codex_with_history(host, auth, p, instructions, &[], text, tools, defs).await
}

pub async fn ask_codex_with_history(host: &Host, auth: Value, p: &Profile, instructions: &str, history: &[crate::llm::Turn], text: &str, tools: Option<&Tools>, defs: Vec<Value>) -> Result<String, String> {
    ask_codex_with_history_detail(host, auth, p, instructions, history, text, tools, defs)
        .await
        .map(|reply| reply.text)
}

pub async fn ask_codex_with_history_detail(host: &Host, auth: Value, p: &Profile, instructions: &str, history: &[crate::llm::Turn], text: &str, tools: Option<&Tools>, mut defs: Vec<Value>) -> Result<BrainReply, String> {
    let model = if p.effective_llm_model().is_empty() { BACKEND_MODELS[0].to_string() } else { p.effective_llm_model().to_string() };
    let effort = effort(&model, &p.effort);
    if p.web_search {
        defs.push(json!({"type": "web_search"}));
    }
    let mut input: Vec<Value> = history.iter().map(|turn| {
        let part_type = if turn.role == "assistant" { "output_text" } else { "input_text" };
        json!({"type": "message", "role": turn.role, "content": [{"type": part_type, "text": turn.content}]})
    }).collect();
    input.push(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}));
    let session = new_id();
    let mut music_turn = crate::music::MusicTurnTracker::default();
    for _ in 0..5 {
        let n = host.provider("chatgpt")?;
        let body = json!({"model": model, "instructions": instructions, "input": input, "tools": defs, "tool_choice": "auto",
            "parallel_tool_calls": false, "reasoning": {"effort": effort}, "store": false, "stream": true, "include": []});
        let r = n.request("codex.request", json!({"auth": auth, "session": session, "body": body}), Duration::from_secs(60)).await?;
        let answer = r.get("answer").or(r.get("Answer")).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let calls = r.get("calls").or(r.get("Calls")).and_then(Value::as_array).cloned().unwrap_or_default();
        if calls.is_empty() {
            if answer.is_empty() {
                return Err("модель ничего не ответила".into());
            }
            let close_dialog = music_turn.should_close(&answer);
            return Ok(BrainReply { text: answer, close_dialog });
        }
        let Some(tools) = tools else { return Err("модель попросила инструмент, которого нет".into()) };
        if calls.len()>32{return Err("Слишком много вызовов инструментов".into());}
        let full_output=r["output"].as_array();
        if let Some(output)=full_output{
            if output.iter().any(|item| item["type"] == "web_search_call") {
                music_turn.note_other();
            }
            input.extend(output.clone());
        }
        for c in calls {
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            if !defs.iter().any(|d|d["name"]==name){return Err("Модель вызвала необъявленный инструмент".into());}
            let args = c.get("arguments").and_then(Value::as_str).unwrap_or("");
            let limit = if name == "play_music" { 35 } else { 15 };
            let result = match tokio::time::timeout(Duration::from_secs(limit), tools.call(name, args)).await {
                Ok(result) => result,
                Err(_) => {
                    if name == "play_music" {
                        tools.cancel_loading_music().await;
                    }
                    format!("Не успел: инструмент не ответил за {limit} с.")
                }
            };
            music_turn.observe_tool(name, args, &result);
            log::info!("подписка: {name}({args}) → {result}");
            if full_output.is_none(){input.push(json!({"type": "function_call", "name": c["name"], "arguments": c["arguments"], "call_id": c["call_id"]}));}
            input.push(json!({"type": "function_call_output", "call_id": c["call_id"], "output": result}));
        }
    }
    Err("модель не закончила за 5 шагов".into())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn provider_close_does_not_mask_connection_failure(){
        let closed=tokio::sync::Notify::new();
        let request=async{closed.notify_one();tokio::time::sleep(std::time::Duration::from_millis(5)).await;Err("ChatGPT HTTP 403".to_string())};
        assert_eq!(super::await_open(request,&closed).await.unwrap_err(),"ChatGPT HTTP 403");
        let cancelled=tokio::sync::Notify::new();cancelled.notify_one();
        assert!(super::await_open(std::future::pending(),&cancelled).await.unwrap_err().contains("отменён"));
    }
    #[test]
    fn efforts_and_ids() {
        assert_eq!(super::effort("gpt-6.1-sol", "none"), "low");
        assert_eq!(super::effort("gpt-6-luna", " High "), "high");
        let id = super::new_id();
        assert_eq!(id.len(), 36);
        assert_eq!(super::voice("Ember").as_deref(), Some("ember"));
        assert_eq!(super::voice(" AUBE ").as_deref(), Some("aube"));
        assert_eq!(super::voice("").as_deref(), Some("cove"));
        assert_eq!(super::voice("porto"), None);
        assert_eq!(super::voice("selva"), None);
    }

    #[test]
    fn subscription_voice_catalog_matches_validation() {
        let catalog: serde_json::Value = serde_json::from_str(include_str!("catalog.json")).unwrap();
        let groups = catalog["chatgpt_voice_groups"].as_array().unwrap();
        assert_eq!(groups.iter().map(|group| group["voices"].as_array().unwrap().len()).collect::<Vec<_>>(), [9, 14]);
        let choices: Vec<_> = groups.iter().flat_map(|group| group["voices"].as_array().unwrap())
            .map(|voice| voice["ID"].as_str().unwrap()).collect();
        assert_eq!(choices, super::VOICES);
    }

    #[test]
    fn pre_connect_queue_preserves_quiet_input() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let sess = rt.block_on(async {
            let dir = std::env::temp_dir().join(format!("jarvis-cgpt-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let host = super::Host::new(dir.clone(), crate::plugins::Hooks::default());
            let s = super::ChatGptSession::open(
                &tokio::runtime::Handle::current(),
                super::Open {
                    host,
                    voice: "cove".into(),
                    thread: serde_json::Value::Null,
                    instructions: String::new(),
                    brain: None,
                    journal: std::sync::Arc::new(super::Journal::default()),
                    memory: None,
                    mic_boost_db: 0,
                    proxy: None,
                    native_barge_in: false,
                    station_capture_owner: None,
                    native_turn: None,
                },
            );
            super::Session::feed(&*s, &vec![50i16; 16_000]);
            assert_eq!(s.pending.lock().unwrap().len(), 16_000);
            s.dialog.heard_input(std::time::Instant::now());
            super::Session::feed(&*s, &vec![2_000i16; 8_000]);
            assert_eq!(s.pending.lock().unwrap().len(), 16_000 + 8_000);
            super::Session::close(&*s);
            let _ = std::fs::remove_dir_all(dir);
        });
        let _ = sess;

    }
}
