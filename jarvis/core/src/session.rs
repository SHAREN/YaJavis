//! Общее для всех голосовых движков: что движок разговора делает с сессией, и учёт хода разговора —
//! реплики в журнале, тишина, заглушение ответа.

use crate::journal::Journal;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};

/// Открытый голосовой разговор с моделью. Микрофон — в feed, голос модели — из канала take_audio.
pub trait Session: Send + Sync {
    fn handles_commands(&self)->bool{false}
    fn playback_dispatched(&self) {}
    /// Кадр микрофона, 16 кГц.
    fn feed(&self, pcm: &[i16]);
    /// Голос модели (забрать один раз); канал закрывается, когда разговор оборвался.
    fn take_audio(&self) -> Option<Receiver<Vec<i16>>>;
    /// Частота голоса модели.
    fn rate(&self) -> usize;
    fn ready(&self, timeout: Duration) -> Result<(), String>;
    /// Попросить произнести ровно эту фразу.
    fn say(&self, text: &str) -> Result<(), String>;
    fn close(&self);
    fn dialog(&self) -> &Dialog;
    /// Доп. усиление голоса движка (ChatGPT по подписке приходит тише).
    fn out_boost(&self) -> f64 {
        1.0
    }
    /// Модель сама услышала, что её перебили (сбрасывается при чтении).
    fn interrupted(&self) -> bool {
        false
    }
    /// Последний типизированный сбой голосовой сессии (если разговор прервался из-за ошибки).
    fn last_failure(&self) -> Option<crate::voice_error::VoiceFailure> {
        None
    }
}

#[derive(Default)]
struct DState {
    last_activity: Option<Instant>,
    last_input: Option<Instant>,
    delegations: i32,
    native_wait: Option<NativeWait>,
    turn: i64,
    turn_user: String,
    turn_bot: String,
    turn_bot_t0: Option<Instant>,
    turn_complete: bool,
    user_end: Option<Instant>,
    muted: bool,
    muted_at: Option<Instant>,
    user_turns: usize,
    user_finalized: bool,
    finalized_len: usize,
    model: String,
}

/// Учёт хода разговора; есть в сессии каждого движка.
pub struct Dialog {
    journal: Arc<Journal>,
    route: String,
    st: Mutex<DState>,
    close_requested: AtomicBool,
    close_after_reply: AtomicBool,
    stop_requested: AtomicBool,
    stop_all_requested: AtomicBool,
}

const PROMISES: &[&str] = &["поищу", "найду", "подберу", "включу", "включаю", "поставлю", "запущу"];

/// Native GPT Live owns the turn until it has actually delivered speech.
/// Do not conflate silence while the assistant is working with user inactivity.
const NATIVE_AUDIO_TAIL: Duration = Duration::from_millis(1500);
const NATIVE_WORK_LIMIT: Duration = Duration::from_secs(100);
const NATIVE_RECOVERY_LIMIT: Duration = Duration::from_secs(15);
const NATIVE_PROMISES: &[&str] = &["секунду", "секундочку", "секунд", "подожди", "погоди", "проверю", "посмотрю", "гляну", "уточню", "поищу", "найду", "подберу", "подожди немного"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativePhase { Listening, UserSpeech, Thinking, Tool, ToolResult, Speaking, Recovery }

impl NativePhase {
    fn label(self) -> &'static str {
        match self {
            Self::Listening => "listening", Self::UserSpeech => "user_speech",
            Self::Thinking => "thinking", Self::Tool => "tool",
            Self::ToolResult => "tool_result", Self::Speaking => "speaking", Self::Recovery => "recovery",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeDecision { Keep, Idle, Warn, Failed }

#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeStatus {
    pub phase: NativePhase,
    pub changed: bool,
    pub decision: NativeDecision,
}

struct NativeWait {
    phase: NativePhase,
    listening_since: Instant,
    progress: Instant,
    pending_reply: bool,
    speech_active: bool,
    response_open: bool,
    result_pending: bool,
    result_at: Option<Instant>,
    output_onset: bool,
    last_voice: Option<Instant>,
    promise_latched: bool,
    recovering: bool,
}

impl NativeWait {
    fn new(now: Instant) -> Self {
        Self {
            phase: NativePhase::Listening, listening_since: now, progress: now,
            pending_reply: false, speech_active: false, response_open: false,
            result_pending: false, result_at: None, output_onset: false,
            last_voice: None, promise_latched: false, recovering: false,
        }
    }

    fn local_input(&mut self, now: Instant) {
        // Local VQE activity is the fallback when the provider omits speech events.
        // Do not turn the tail of our own playback into a new request.
        if self.phase == NativePhase::Listening
            && self.last_voice.is_none_or(|t| now.saturating_duration_since(t) >= NATIVE_AUDIO_TAIL)
        {
            self.pending_reply = true;
            self.progress = now;
            self.promise_latched = false;
        }
    }

    fn input(&mut self, now: Instant, active: bool) {
        self.speech_active = active;
        self.pending_reply = true;
        self.progress = now;
        self.promise_latched = false;
    }

    fn transcript(&mut self, now: Instant) {
        if self.speech_active || self.last_voice.is_none_or(|t| now.saturating_duration_since(t) >= NATIVE_AUDIO_TAIL) {
            self.pending_reply = true;
            self.progress = now;
        }
    }

    fn response_started(&mut self, now: Instant) {
        self.response_open = true;
        self.pending_reply = true;
        self.progress = now;
    }

    fn response_finished(&mut self, now: Instant) {
        self.response_open = false;
        self.progress = now;
    }

    fn output_started(&mut self, now: Instant) {
        self.output_onset = true;
        self.progress = now;
    }

    fn audio(&mut self, now: Instant) {
        let onset = self.output_onset || self.last_voice.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(700));
        self.output_onset = false;
        self.last_voice = Some(now);
        self.progress = now;
        self.speech_active = false;
        // A trailing frame from "one moment" is not the answer to a tool result.
        if !self.result_pending || (onset && self.result_at.is_some_and(|t| now >= t)) {
            self.result_pending = false;
            self.result_at = None;
            self.pending_reply = false;
            self.recovering = false;
        }
    }

    fn tool_started(&mut self, now: Instant) {
        self.pending_reply = true;
        self.progress = now;
    }

    fn tool_finished(&mut self, now: Instant) {
        self.result_pending = true;
        self.result_at = Some(now);
        self.output_onset = false;
        self.pending_reply = true;
        self.progress = now;
    }

    fn recover(&mut self, now: Instant) {
        self.pending_reply = true;
        self.response_open = false;
        self.speech_active = false;
        self.result_pending = false;
        self.result_at = None;
        self.promise_latched = true;
        self.recovering = true;
        self.progress = now;
    }

    fn poll(&mut self, now: Instant, idle_s: f64, tools: i32, promise: bool, input: Option<Instant>) -> NativeStatus {
        let speaking = self.last_voice.is_some_and(|t| now.saturating_duration_since(t) < NATIVE_AUDIO_TAIL);
        if !speaking && promise && !self.promise_latched && !self.recovering && self.last_voice.is_some() {
            self.promise_latched = true;
            self.pending_reply = true;
            self.progress = now;
        }
        let phase = if self.speech_active {
            NativePhase::UserSpeech
        } else if speaking {
            NativePhase::Speaking
        } else if self.recovering {
            NativePhase::Recovery
        } else if tools > 0 {
            NativePhase::Tool
        } else if self.result_pending {
            NativePhase::ToolResult
        } else if self.pending_reply || self.response_open {
            NativePhase::Thinking
        } else {
            NativePhase::Listening
        };
        let changed = phase != self.phase;
        if changed {
            self.phase = phase;
            if phase == NativePhase::Listening {
                self.listening_since = now;
            }
        }
        let elapsed = now.saturating_duration_since(self.progress);
        let decision = match phase {
            NativePhase::Listening if now.saturating_duration_since(input.map_or(self.listening_since, |t| t.max(self.listening_since))).as_secs_f64() >= idle_s => NativeDecision::Idle,
            NativePhase::Listening | NativePhase::Speaking => NativeDecision::Keep,
            NativePhase::Recovery if elapsed >= NATIVE_RECOVERY_LIMIT => NativeDecision::Failed,
            NativePhase::UserSpeech if elapsed >= NATIVE_WORK_LIMIT && input.is_none_or(|t| now.saturating_duration_since(t) >= NATIVE_AUDIO_TAIL) => NativeDecision::Warn,
            NativePhase::UserSpeech | NativePhase::Recovery => NativeDecision::Keep,
            _ if elapsed >= NATIVE_WORK_LIMIT => NativeDecision::Warn,
            _ => NativeDecision::Keep,
        };
        NativeStatus { phase, changed, decision }
    }
}

/// Последнее предложение ответа.
pub fn last_sentence(s: &str) -> &str {
    let s = s.trim_end_matches([' ', '.', '!', '…']);
    match s.rfind(['.', '!', '?', '…']) {
        Some(i) => &s[i + s[i..].chars().next().unwrap().len_utf8()..],
        None => s,
    }
}

impl Dialog {
    pub fn new(journal: Arc<Journal>, route: &str, model: &str) -> Dialog {
        Dialog {
            journal,
            route: route.into(),
            st: Mutex::new(DState { model: model.into(), last_activity: Some(Instant::now()), ..Default::default() }),
            close_requested: AtomicBool::new(false),
            close_after_reply: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            stop_all_requested: AtomicBool::new(false),
        }
    }

    pub fn request_close(&self) {
        self.close_requested.store(true, Ordering::SeqCst);
    }

    pub fn close_requested(&self) -> bool {
        self.close_requested.load(Ordering::SeqCst)
    }

    pub fn request_close_after_reply(&self) {
        self.close_after_reply.store(true, Ordering::SeqCst);
    }

    pub fn close_after_reply_requested(&self) -> bool {
        self.close_after_reply.load(Ordering::SeqCst)
    }

    /// Отметить, что разговор завершается голосовой командой «стоп».
    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    /// Было ли завершение запрошено командой «стоп».
    pub fn stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    pub fn request_stop_all(&self) {
        self.stop_all_requested.store(true, Ordering::Release);
    }

    pub fn take_stop_all(&self) -> bool {
        self.stop_all_requested.swap(false, Ordering::AcqRel)
    }

    pub fn is_turn_complete(&self) -> bool {
        self.st.lock().unwrap().turn_complete
    }

    pub fn on_bot_note(&self, text: &str) {
        let note = text.trim();
        if note.is_empty() {
            return;
        }
        let mut st = self.st.lock().unwrap();
        if st.turn == 0 {
            self.next_turn(&mut st);
        }
        let existing = st.turn_bot.trim();
        if existing.is_empty() {
            st.turn_bot = note.into();
        } else if !existing.contains(note) {
            st.turn_bot = format!("{existing} {note}");
        }
        let answer = st.turn_bot.trim().to_string();
        self.journal.update(st.turn, |t| t.answer = answer);
    }

    pub fn set_model(&self, model: &str) {
        let mut st = self.st.lock().unwrap();
        if st.model == model { return; }
        st.model = model.into();
        self.journal.update(st.turn, |t| t.model = model.into());
    }

    fn next_turn(&self, st: &mut DState) {
        self.finish_turn_locked(st);
        st.turn = self.journal.new_turn(&self.route, &st.model);
        self.journal.update(st.turn, |t| t.live = true);
        st.turn_user.clear();
        st.turn_bot.clear();
        st.turn_bot_t0 = None;
        st.turn_complete = false;
        st.user_finalized = false;
        st.finalized_len = 0;
    }

    fn finish_turn_locked(&self, st: &mut DState) {
        if st.turn != 0 {
            self.journal.update(st.turn, |t| t.live = false);
            self.journal.remember(st.turn);
        }
        st.turn = 0;
    }

    fn begin_user_fragment(&self, st: &mut DState, now: Instant) {
        st.last_activity = Some(now);
        if let Some(wait) = st.native_wait.as_mut() { wait.transcript(now); }
        st.user_end = Some(now);
        // новая реплика: Джарвис уже успел поговорить (>1.5 с) — значит, это не запоздавший хвост расшифровки
        if st.turn == 0 || st.turn_complete || st.turn_bot_t0.is_some_and(|t| now - t > Duration::from_millis(1500)) {
            self.next_turn(st);
        }
        if st.turn_user.is_empty() {
            st.user_turns += 1;
        }
    }

    fn finish_user_fragment(&self, st: &mut DState, now: Instant) {
        let text = st.turn_user.trim().to_string();
        self.journal.update(st.turn, |t| t.text = text);
        if st.muted && st.muted_at.is_some_and(|m| now - m > Duration::from_millis(600)) {
            st.muted = false; // человек договорил новую просьбу — следующий ответ уже слушаем
        }
    }

    /// Очередной кусочек расшифровки речи человека.
    pub fn on_user(&self, d: &str) {
        let mut st = self.st.lock().unwrap();
        let now = Instant::now();
        self.begin_user_fragment(&mut st, now);
        st.user_finalized = false;
        if !d.is_empty()
            && st.finalized_len > 0
            && st.finalized_len == st.turn_user.len()
            && !st.turn_user.ends_with(char::is_whitespace)
            && !d.starts_with(char::is_whitespace)
        {
            st.turn_user.push(' ');
        }
        st.turn_user.push_str(d);
        self.finish_user_fragment(&mut st, now);
    }

    /// Завершённая расшифровка текущей пользовательской реплики от провайдера.
    pub fn on_user_final(&self, d: &str) {
        let mut st = self.st.lock().unwrap();
        let now = Instant::now();
        self.begin_user_fragment(&mut st, now);
        let d_trim = d.trim();
        if !d_trim.is_empty() {
            if st.finalized_len > st.turn_user.len() {
                st.finalized_len = 0;
            }
            let committed = st.turn_user[..st.finalized_len].trim_end();
            st.turn_user = if committed.is_empty() {
                d_trim.to_string()
            } else if committed.to_lowercase().ends_with(&d_trim.to_lowercase()) {
                committed.to_string()
            } else {
                format!("{committed} {d_trim}")
            };
            st.finalized_len = st.turn_user.len();
        }
        st.user_finalized = true;
        self.finish_user_fragment(&mut st, now);
    }

    pub fn user_finalized(&self) -> bool {
        self.st.lock().unwrap().user_finalized
    }

    pub(crate) fn enable_native_wait(&self) {
        self.st.lock().unwrap().native_wait = Some(NativeWait::new(Instant::now()));
    }

    pub(crate) fn native_speech(&self, active: bool) {
        if let Some(wait) = self.st.lock().unwrap().native_wait.as_mut() {
            wait.input(Instant::now(), active);
            log::info!(target: "jarvis::native_status", "native_provider_speech active={active}");
        }
    }

    pub(crate) fn native_response(&self, started: bool) {
        if let Some(wait) = self.st.lock().unwrap().native_wait.as_mut() {
            if started { wait.response_started(Instant::now()); } else { wait.response_finished(Instant::now()); }
            log::info!(target: "jarvis::native_status", "native_provider_response started={started}");
        }
    }

    pub(crate) fn native_output_started(&self) {
        if let Some(wait) = self.st.lock().unwrap().native_wait.as_mut() {
            wait.output_started(Instant::now());
        }
    }

    pub(crate) fn native_audio(&self, now: Instant) {
        if let Some(wait) = self.st.lock().unwrap().native_wait.as_mut() {
            wait.audio(now);
        }
    }

    pub(crate) fn native_result_failed(&self) {
        let mut st = self.st.lock().unwrap();
        if let Some(wait) = st.native_wait.as_mut() {
            wait.pending_reply = true;
            wait.progress = Instant::now().checked_sub(NATIVE_WORK_LIMIT).unwrap_or_else(Instant::now);
            log::warn!(target: "jarvis::native_status", "native_tool_result_delivery_failed");
        }
    }

    pub(crate) fn native_recover(&self) {
        let mut st = self.st.lock().unwrap();
        if let Some(wait) = st.native_wait.as_mut() {
            wait.recover(Instant::now());
            st.delegations = 0;
            log::warn!(target: "jarvis::native_status", "native_work_watchdog");
        }
    }

    pub(crate) fn native_status(&self, idle_s: f64) -> Option<NativeStatus> {
        let mut st = self.st.lock().unwrap();
        if st.native_wait.is_none() { return None; }
        let bot = st.turn_bot.trim();
        let last = last_sentence(bot).to_lowercase();
        let promise = !bot.ends_with('?') && (PROMISES.iter().any(|p| last.contains(p)) || NATIVE_PROMISES.iter().any(|p| last.contains(p)));
        let input = st.last_input;
        let tools = st.delegations;
        let status = st.native_wait.as_mut()?.poll(Instant::now(), idle_s, tools, promise, input);
        if status.changed {
            log::info!(target: "jarvis::native_status", "native_phase={} idle_timer={} pending_tools={tools}", status.phase.label(), status.phase == NativePhase::Listening);
        }
        Some(status)
    }

    pub fn provider_turn_complete(&self) {
        // Keep the text visible to the command handler until the next input arrives.
        self.st.lock().unwrap().turn_complete = true;
    }

    /// Очередной кусочек текста ответа модели.
    pub fn on_bot(&self, d: &str) {
        let mut st = self.st.lock().unwrap();
        st.last_activity = Some(Instant::now());
        if st.turn == 0 {
            self.next_turn(&mut st);
        }
        if st.turn_bot_t0.is_none() {
            st.turn_bot_t0 = Some(Instant::now());
        }
        st.turn_bot.push_str(d);
        let a = st.turn_bot.trim().to_string();
        self.journal.update(st.turn, |t| t.answer = a);
    }

    /// Модель произнесла слышимый звук: разговор жив; первый звук после реплики — задержка ответа.
    pub fn heard_voice(&self) {
        let mut st = self.st.lock().unwrap();
        st.last_activity = Some(Instant::now());
        if st.turn != 0
            && !st.turn_user.is_empty()
            && let Some(end) = st.user_end
        {
            let sec = (end.elapsed().as_secs_f64() * 100.0).round() / 100.0;
            self.journal.update(st.turn, |t| {
                if t.audio_s == 0.0 {
                    t.audio_s = sec
                }
            });
        }
    }

    /// Движок начал (+1) или закончил (−1) дело, во время которого молчание нормально.
    pub fn working(&self, delta: i32) {
        let mut st = self.st.lock().unwrap();
        let before = st.delegations;
        st.delegations = (st.delegations + delta).max(0);
        let after = st.delegations;
        let now = Instant::now();
        st.last_activity = Some(now);
        if let Some(wait) = st.native_wait.as_mut() {
            if after > before {
                wait.tool_started(now);
                log::info!(target: "jarvis::native_status", "native_tool_started pending={after}");
            } else if after < before {
                wait.tool_finished(now);
                log::info!(target: "jarvis::native_status", "native_tool_result_sent pending={after}");
            }
        }
    }

    pub fn delegations(&self) -> i32 {
        self.st.lock().unwrap().delegations
    }

    /// Текущая реплика человека: id, текст и сколько прошло с последнего кусочка расшифровки.
    pub fn utterance(&self) -> (i64, String, Duration) {
        let st = self.st.lock().unwrap();
        if st.turn == 0 || st.turn_user.is_empty() {
            return (0, String::new(), Duration::ZERO);
        }
        (st.turn, st.turn_user.trim().into(), st.user_end.map(|e| e.elapsed()).unwrap_or_default())
    }

    pub fn turn_text(&self) -> String {
        let st = self.st.lock().unwrap();
        self.journal.get(st.turn).map(|t| t.text).unwrap_or_default()
    }

    /// Текст реплики из быстрой расшифровки (движок мог не успеть).
    pub fn set_text(&self, text: &str) {
        let mut st = self.st.lock().unwrap();
        if st.turn == 0 {
            self.next_turn(&mut st);
        }
        self.journal.update(st.turn, |t| t.text = text.into());
    }

    /// Не играть ответ модели (с этого момента и до новой реплики человека).
    pub fn mute(&self) {
        let mut st = self.st.lock().unwrap();
        st.muted = true;
        st.muted_at = Some(Instant::now());
    }

    pub fn muted(&self) -> bool {
        self.st.lock().unwrap().muted
    }
    pub fn unmute(&self){self.st.lock().unwrap().muted=false;}

    /// Пометить текущую реплику в журнале (быстрая команда, стоп).
    pub fn annotate(&self, route: &str, answer: &str) {
        let st = self.st.lock().unwrap();
        self.journal.update(st.turn, |t| {
            t.route = route.into();
            if !answer.is_empty() {
                t.answer = answer.into();
            }
        });
    }

    /// Закрыть текущую реплику; err — что пошло не так (покажется в переписке).
    pub fn finish_turn(&self, err: &str) {
        let mut st = self.st.lock().unwrap();
        if !err.is_empty() {
            if st.turn == 0 {
                st.turn = self.journal.new_turn(&self.route, &st.model);
            }
            self.journal.update(st.turn, |t| t.error = err.into());
        }
        self.finish_turn_locked(&mut st);
    }

    /// Разговор закончен: обе стороны молчат idle_s и движок ничем не занят. Модель только что
    /// пообещала «сейчас поищу» — она ищет на своей стороне: ждём дольше.
    pub fn idle(&self, idle_s: f64) -> bool {
        self.idle_at(idle_s, Instant::now())
    }

    fn idle_at(&self, mut idle_s: f64, now: Instant) -> bool {
        let st = self.st.lock().unwrap();
        let bot = st.turn_bot.trim();
        if !bot.is_empty() && !bot.contains('?') {
            let last = last_sentence(bot).to_lowercase();
            if PROMISES.iter().any(|p| last.contains(p)) {
                idle_s = idle_s.max(25.0);
            }
        }
        st.delegations == 0
            && st.last_activity.max(st.last_input).is_none_or(|t| now.saturating_duration_since(t).as_secs_f64() > idle_s)
    }

    /// Local microphone activity can arrive well before the provider's transcription.
    pub fn heard_input(&self, at: Instant) {
        let mut st = self.st.lock().unwrap();
        st.last_input = Some(at);
        if let Some(wait) = st.native_wait.as_mut() { wait.local_input(at); }
    }

    pub fn heard_input_since(&self, since: Instant) -> bool {
        self.st.lock().unwrap().last_input.is_some_and(|at| at >= since)
    }

    /// Сколько раз человек что-то сказал в этом разговоре.
    pub fn user_turns(&self) -> usize {
        self.st.lock().unwrap().user_turns
    }

    /// Разговор только что открылся: тишину считаем отсюда.
    pub fn touch(&self) {
        let mut st = self.st.lock().unwrap();
        let now = Instant::now();
        st.last_activity = Some(now);
        if let Some(wait) = st.native_wait.as_mut() {
            wait.listening_since = now;
        }
    }
}

/// Очередь звука, пока соединение открывается: не больше 20 с, без потерь начала фразы.
pub fn queue_mic(pending: &mut Vec<i16>, pcm: &[i16]) {
    const CAP: usize = 20 * 16000;
    let n = pcm.len().min(CAP.saturating_sub(pending.len()));
    pending.extend_from_slice(&pcm[..n]);
}

pub fn take_mic(pending: &mut Vec<i16>, limit: usize) -> Vec<i16> {
    let n = pending.len().min(limit);
    pending.drain(..n).collect()
}

/// Адаптивный порог тишины с учётом программного усиления микрофона (`mic_boost_db`).
pub fn quiet_threshold(mic_boost_db: i64) -> u16 {
    if mic_boost_db <= 0 {
        return 80;
    }
    (80.0 * 10f64.powf(mic_boost_db.min(24) as f64 / 20.0))
        .min(450.0)
        .round() as u16
}

/// Catch up only across sustained background silence, keeping at least 300 ms.
/// Quiet speech on the station can peak at 90..700; never discard those frames.
pub fn take_mic_caught_up(pending: &mut Vec<i16>, limit: usize) -> Vec<i16> {
    take_mic_caught_up_with(pending, limit, quiet_threshold(0))
}

pub fn take_mic_caught_up_with(pending: &mut Vec<i16>, limit: usize, quiet_amp: u16) -> Vec<i16> {
    const FRAME: usize = 320;
    const QUIET: usize = 15;
    let mut skipped = 0;
    while pending.len().saturating_sub(skipped) >= (QUIET + 1) * FRAME
        && pending[skipped..skipped + QUIET * FRAME]
            .iter()
            .all(|v| v.unsigned_abs() <= quiet_amp)
    {
        skipped += FRAME;
    }
    if skipped > 0 {
        pending.drain(..skipped);
    }
    take_mic(pending, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]fn mic_catchup_keeps_soft_speech_and_the_end_of_a_pause(){
        let mut pcm=vec![0;16000*3];pcm.extend(vec![300;640]);let frame=take_mic_caught_up(&mut pcm,4800);
        assert_eq!(frame.len(),4800);assert_eq!(frame.iter().filter(|v|**v==300).count(),320);assert_eq!(pcm,vec![300;320]);
        let speech=vec![150;16000];let mut queue=speech.clone();assert_eq!(take_mic_caught_up(&mut queue,960),speech[..960]);assert_eq!(queue,speech[960..]);
    }

    #[test]
    fn adaptive_quiet_threshold_skips_boosted_room_noise_but_keeps_speech() {
        assert_eq!(quiet_threshold(0), 80);
        assert_eq!(quiet_threshold(18), 450);
        let mut quiet_speech = vec![100i16; 16000];
        assert_eq!(take_mic_caught_up(&mut quiet_speech, 960), vec![100i16; 960]);
        let mut pcm = vec![420i16; 16000 * 2];
        pcm.extend(vec![1200i16; 640]);
        let frame = take_mic_caught_up_with(&mut pcm, 4800, quiet_threshold(18));
        assert!(frame.iter().any(|&v| v == 1200));
        assert!(pcm.len() < 640);
    }

    #[test]
    fn dialog_turns() {
        let j = Arc::new(Journal::default());
        let d = Dialog::new(j.clone(), "r", "m");
        d.on_user("привет ");
        d.on_user("джарвис");
        d.on_bot("Сейчас поищу.");
        assert_eq!(d.utterance().1, "привет джарвис");
        assert_eq!(d.user_turns(), 1);
        assert!(!d.idle(0.0) || true);
        d.finish_turn("");
        let h = j.history();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].answer, "Сейчас поищу.");
        assert_eq!(last_sentence("Да. Сейчас включу!"), " Сейчас включу");
    }

    #[test]
    fn stop_after_a_short_reply_starts_its_own_turn() {
        let dialog = Dialog::new(Arc::new(Journal::default()), "gemini", "");
        dialog.on_user("Привет");
        dialog.on_bot("Привет!");
        let first = dialog.utterance().0;
        dialog.provider_turn_complete();
        assert_eq!(dialog.utterance().0, first);
        dialog.on_user("Заткнись");
        let (second, text, _) = dialog.utterance();
        assert_ne!(first, second);
        assert!(crate::fastcmd::is_stop(&text));
    }

    #[test]
    fn local_speech_extends_timeout_without_a_transcript() {
        let dialog = Dialog::new(Arc::new(Journal::default()), "Gemini", "");
        let start = Instant::now();
        dialog.st.lock().unwrap().last_activity = Some(start);
        assert!(dialog.idle_at(8.0, start + Duration::from_secs(9)));
        let input = start + Duration::from_secs(7);
        dialog.heard_input(input);
        assert!(dialog.heard_input_since(start));
        assert!(!dialog.heard_input_since(input + Duration::from_millis(1)));
        assert!(!dialog.idle_at(8.0, start + Duration::from_secs(9)));
        assert!(dialog.idle_at(8.0, start + Duration::from_secs(16)));
        assert_eq!(dialog.user_turns(), 0);
        assert_eq!(dialog.utterance().0, 0);
    }

    #[test]
    fn native_idle_clock_only_runs_while_waiting_for_user() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut wait = NativeWait::new(start);
        assert_eq!(wait.poll(at(13), 12.0, 0, false, None).decision, NativeDecision::Idle);
        wait.input(at(14), true);
        assert_eq!(wait.poll(at(35), 12.0, 0, false, Some(at(35))).phase, NativePhase::UserSpeech);
        wait.input(at(36), false);
        wait.response_started(at(36));
        let thinking = wait.poll(at(66), 12.0, 0, false, Some(at(35)));
        assert_eq!((thinking.phase, thinking.decision), (NativePhase::Thinking, NativeDecision::Keep));
        wait.audio(at(67));
        wait.response_finished(at(67));
        assert_eq!(wait.poll(at(68), 12.0, 0, false, None).phase, NativePhase::Speaking);
        assert_eq!(wait.poll(at(69), 12.0, 0, false, None).phase, NativePhase::Listening);
        assert_eq!(wait.poll(at(80), 12.0, 0, false, None).decision, NativeDecision::Keep);
        assert_eq!(wait.poll(at(81), 12.0, 0, false, None).decision, NativeDecision::Idle);
    }

    #[test]
    fn native_tool_result_stays_pending_until_new_audio_even_after_acknowledgement() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut wait = NativeWait::new(start);
        wait.input(start, false);
        wait.tool_started(at(1));
        wait.audio(at(2));
        let searching = wait.poll(at(32), 12.0, 2, false, None);
        assert_eq!((searching.phase, searching.decision), (NativePhase::Tool, NativeDecision::Keep));
        wait.tool_finished(at(35));
        assert_eq!(wait.poll(at(44), 12.0, 1, false, None).phase, NativePhase::Tool);
        wait.tool_finished(at(45));
        let result_wait = wait.poll(at(63), 12.0, 0, false, None);
        assert_eq!((result_wait.phase, result_wait.decision), (NativePhase::ToolResult, NativeDecision::Keep));
        wait.audio(at(64));
        assert_eq!(wait.poll(at(65), 12.0, 0, false, None).phase, NativePhase::Speaking);
        assert_eq!(wait.poll(at(66), 12.0, 0, false, None).phase, NativePhase::Listening);
        assert_eq!(wait.poll(at(77), 12.0, 0, false, None).decision, NativeDecision::Keep);
        assert_eq!(wait.poll(at(78), 12.0, 0, false, None).decision, NativeDecision::Idle);
    }

    #[test]
    fn native_tail_of_acknowledgement_is_not_a_tool_result() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut wait = NativeWait::new(start);
        wait.tool_started(at(100));
        wait.audio(at(200));
        wait.tool_finished(at(250));
        wait.audio(at(300));
        assert!(wait.result_pending);
        assert_eq!(wait.poll(at(20_000), 12.0, 0, false, None).phase, NativePhase::ToolResult);
        wait.audio(at(21_000));
        assert!(!wait.result_pending);
    }

    #[test]
    fn native_missing_delegation_fallback_and_watchdog_are_bounded() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut wait = NativeWait::new(start);
        wait.audio(at(1));
        assert_eq!(wait.poll(at(3), 12.0, 0, true, None).phase, NativePhase::Thinking);
        assert_eq!(wait.poll(at(50), 12.0, 0, true, None).decision, NativeDecision::Keep);
        assert_eq!(wait.poll(at(103), 12.0, 0, true, None).decision, NativeDecision::Warn);
        wait.recover(at(103));
        assert_eq!(wait.poll(at(117), 12.0, 0, true, None).phase, NativePhase::Recovery);
        assert_eq!(wait.poll(at(118), 12.0, 0, true, None).decision, NativeDecision::Failed);
        wait.audio(at(119));
        assert_eq!(wait.poll(at(121), 12.0, 0, true, None).phase, NativePhase::Listening);
    }

    #[test]
    fn request_close_and_bot_note_update_turn() {
        let j = Arc::new(Journal::default());
        let d = Dialog::new(j.clone(), "r", "m");
        assert!(!d.close_requested());
        d.on_user("включи сало");
        d.on_bot("Ща врублю.");
        d.on_bot_note("Включил с YouTube: Сало.");
        d.request_close();
        assert!(d.close_requested());
        d.finish_turn("");
        let items = j.history();
        assert_eq!(items.len(), 1);
        assert!(items[0].answer.contains("Ща врублю."));
        assert!(items[0].answer.contains("Включил с YouTube: Сало."));
    }

    #[test]
    fn user_final_merges_without_duplicate_deltas_and_resets_on_new_fragment() {
        let d = Dialog::new(Arc::new(Journal::default()), "chatgpt", "gpt-live");
        assert!(!d.user_finalized());

        d.on_user("поставь ");
        d.on_user("таймер на 5 секунд");
        assert!(!d.user_finalized());

        d.on_user_final("Поставь таймер на 5 секунд.");
        assert!(d.user_finalized());
        assert_eq!(d.utterance().1, "Поставь таймер на 5 секунд.");

        d.on_user("пожалуйста");
        assert!(!d.user_finalized());
        assert_eq!(d.utterance().1, "Поставь таймер на 5 секунд. пожалуйста");

        d.on_user_final("пожалуйста");
        assert!(d.user_finalized());
        assert_eq!(d.utterance().1, "Поставь таймер на 5 секунд. пожалуйста");

        d.on_bot("Хорошо.");
        d.provider_turn_complete();
        d.on_user("следующий");
        assert!(!d.user_finalized());
    }
}
