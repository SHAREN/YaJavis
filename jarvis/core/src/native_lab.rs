//! Local control stream for the experimental Quasar Bridge integration.
use std::{
    sync::{Mutex, atomic::{AtomicBool, AtomicU64, Ordering}},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

pub(crate) const REQUIRES_LAB: &str =
    "Нативный режим пока доступен только на испытательном стенде с Quasar Bridge.";

#[cfg(target_os = "linux")]
pub(crate) const ROOM_DATA: &str = "/data/opt/jarvisd";

#[cfg(target_os = "linux")]
fn room_enabled(data: &std::path::Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    data == std::path::Path::new(ROOM_DATA)
        && std::fs::symlink_metadata(data.join("native-lab/enabled")).is_ok_and(|file| {
            file.is_file() && file.uid() == 0 && file.permissions().mode() & 0o077 == 0
        })
}

#[cfg(target_os = "linux")]
pub(crate) fn provision_room(action: &str) -> Result<(), String> {
    use crate::voice_mode::{VoiceMode, stock_activation_word};
    use std::{io, path::Path};
    let data = Path::new(ROOM_DATA);
    if unsafe { libc::geteuid() } != 0 || !supported_station() {
        return Err("Установка режима доступна root на проверенной прошивке Lite 1".into());
    }
    if !matches!(action, "enable" | "status" | "classic") {
        return Err("Использование: jarvisd native-room enable|status|classic".into());
    }
    let path = data.join("settings.json");
    if !std::fs::symlink_metadata(&path).is_ok_and(|file| file.is_file()) {
        return Err("Настройки YaJarvis отсутствуют".into());
    }
    if std::fs::read_to_string("/tmp/jarvisd/loop.pid").ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok())
        .is_some_and(|pid| Path::new("/proc").join(pid.to_string()).exists()) {
        return Err("Остановите службу YaJarvis перед локальным изменением режима".into());
    }
    let store = crate::settings::Store::open(path).map_err(|_| "Не удалось открыть настройки YaJarvis")?;
    if action == "enable" {
        if !room_enabled(data) || !crate::voice_mode::stock_activation_supported() || jarvis_station::lite_capture::owner().is_none() {
            return Err("Проверьте настройку стенда, штатную модель активации и микрофоны".into());
        }
        store.update(|settings| {
            let eligible = |p: &crate::settings::Profile| p.engine == "chatgpt" && !p.is_classic();
            if !crate::chatgpt::signed_in(&settings.chatgpt) {
                return Err(io::Error::other("Вход ChatGPT для голосового профиля отсутствует"));
            }
            if !settings.active_profile_ref().is_some_and(eligible) {
                return Err(io::Error::other("Активный голосовой профиль должен использовать GPT-Live по подписке"));
            }
            settings.voice_mode = VoiceMode::NativeReplacement;
            Ok(())
        }).map_err(|error: io::Error| error.to_string())?;
    } else if action == "classic" {
        store.update(|settings| {
            settings.voice_mode = VoiceMode::Classic;
            Ok::<_, io::Error>(())
        }).map_err(|error| error.to_string())?;
    }
    let result = store.with(|settings| serde_json::json!({
        "mode": settings.voice_mode,
        "chatgpt_profile": settings.active_profile_ref().is_some_and(|p| p.engine == "chatgpt" && !p.is_classic()),
        "stock_word": stock_activation_word(),
        "jarvis_wake": settings.voice_mode == VoiceMode::Classic && settings.wake_enabled,
    }));
    println!("{result}");
    Ok(())
}

const CAPTURE_INTERVAL: Duration = Duration::from_millis(20);

pub(crate) fn supported_station() -> bool {
    std::fs::read_to_string("/proc/device-tree/model")
        .is_ok_and(|model| model.trim_end_matches('\0').trim() == "Yandex Station Micro v1.2")
        && std::fs::read_to_string("/system/vendor/quasar/version_full")
            .is_ok_and(|version| version.trim() == "0.369.1.46.4778262442.20261013.297")
}

const PLAY_BEGIN: u8 = 1;
const PLAY_PACKET: u8 = 2;
const PLAY_END: u8 = 3;
const PLAY_INTERRUPT: u8 = 4;
const DIALOG_THINKING: &[u8] = &[5, 0, 0];
const DIALOG_LISTENING: &[u8] = &[6, 0, 0];
const TRACE_MIC_UPLINK: u8 = 7;
const TRACE_CAPTURE_LOST: [u8; 3] = [8, 0, 0];

pub(crate) enum Event {
    Ready,
    Done,
    Playback(u64, Vec<u8>),
    DialogState(&'static [u8]),
    Microphone([u8; 27]),
}

pub(crate) struct Turn {
    events: mpsc::Sender<Event>,
    cancelled: AtomicBool,
    local_stop: AtomicBool,
    has_audio: AtomicBool,
    capture_lost: AtomicBool,
    capture: Option<Mutex<(u32, Option<Instant>)>>,
    opus: bool,
    stock_dialog: bool,
    trace: bool,
    playback_generation: AtomicU64,
}

impl Turn {
    pub(crate) fn ready(&self) -> bool {
        self.has_audio() && self.capture_live() && self.events.try_send(Event::Ready).is_ok()
    }

    pub(crate) fn done(&self) {
        if self.events.try_send(Event::Done).is_err() {
            self.cancel();
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn request_local_stop(&self) {
        self.local_stop.store(true, Ordering::Release);
        self.cancel();
    }

    pub(crate) fn local_stop_requested(&self) -> bool {
        self.local_stop.load(Ordering::Acquire)
    }

    pub(crate) fn capture_owner(&self) -> Option<u32> {
        self.capture.as_ref().map(|capture| capture.lock().unwrap().0)
    }

    pub(crate) fn capture_live(&self) -> bool {
        if self.cancelled() {
            return false;
        }
        if let Some(capture) = &self.capture {
            let mut capture = capture.lock().unwrap();
            if self.cancelled() {
                return false;
            }
            let now = Instant::now();
            if capture.1.is_none_or(|last| now.saturating_duration_since(last) >= CAPTURE_INTERVAL) {
                if jarvis_station::lite_capture::owner() != Some(capture.0) {
                    self.capture_lost.store(true, Ordering::Release);
                    self.cancel();
                    return false;
                }
                capture.1 = Some(now);
            }
        }
        !self.cancelled()
    }

    pub(crate) fn observe_audio(&self) {
        self.has_audio.store(true, Ordering::Release);
    }

    pub(crate) fn has_audio(&self) -> bool {
        self.has_audio.load(Ordering::Acquire)
    }

    pub(crate) fn uses_opus(&self) -> bool {
        self.opus
    }

    pub(crate) fn thinking(&self) {
        self.dialog_state(DIALOG_THINKING);
    }

    pub(crate) fn listening(&self) {
        self.dialog_state(DIALOG_LISTENING);
    }

    pub(crate) fn microphone(&self, packets: u64, samples: u64, padding: u64) {
        if self.trace && self.capture_live() {
            let mut frame = [0; 27];
            frame[..3].copy_from_slice(&[TRACE_MIC_UPLINK, 0, 24]);
            for (field, value) in frame[3..].chunks_exact_mut(8).zip([packets, samples, padding]) {
                field.copy_from_slice(&value.to_be_bytes());
            }
            // Diagnostics can be dropped when audio has filled the queue.
            let _ = self.events.try_send(Event::Microphone(frame));
        }
    }

    fn dialog_state(&self, frame: &'static [u8]) {
        if self.stock_dialog && self.capture_live() {
            let _ = self.events.try_send(Event::DialogState(frame));
        }
    }

    fn playback(&self, op: u8, data: &[u8]) -> Result<(), String> {
        if self.cancelled() {
            return Err("Штатный проигрыватель отключён".into());
        }
        let generation = if op == PLAY_INTERRUPT {
            self.playback_generation.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.playback_generation.load(Ordering::Acquire)
        };
        let mut frame = Vec::with_capacity(3 + data.len());
        frame.push(op);
        frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
        frame.extend_from_slice(data);
        self.events.try_send(Event::Playback(generation, frame)).map_err(|_| {
            self.cancel();
            "Штатный проигрыватель не успевает принимать звук".into()
        })
    }
}

pub(crate) struct Playback<'a> {
    turn: &'a Turn,
    rate: usize,
    encoder: Option<jarvis_chatgpt::PlaybackEncoder>,
    pcm: Vec<i16>,
    samples: u64,
    quiet_samples: usize,
}

impl<'a> Playback<'a> {
    pub(crate) fn new(turn: &'a Turn, rate: usize) -> Self {
        Self { turn, rate, encoder: None, pcm: Vec::new(), samples: 0, quiet_samples: 0 }
    }

    pub(crate) fn write(&mut self, pcm: &[i16], voiced: bool) -> Result<bool, String> {
        if voiced {
            self.quiet_samples = 0;
        } else if self.encoder.is_some() {
            // Live transports may keep sending quiet packets after the reply.
            // Finish only the stock audio stream so firmware can listen again.
            self.quiet_samples += pcm.len();
            if self.quiet_samples >= self.rate * 6 / 5 {
                log::info!(target:"jarvis::native_status","voice_latency trace=0 mode=native stage=play_end reason=quiet_tail samples={}",self.samples);
                self.finish()?;
                return Ok(false);
            }
        }
        if self.encoder.is_none() {
            if !voiced {
                return Ok(false);
            }
            let encoder = jarvis_chatgpt::PlaybackEncoder::new(self.rate)?;
            let mut header = (self.rate as u32).to_be_bytes().to_vec();
            let pre_skip = (encoder.lookahead() * 48_000 / self.rate) as u16;
            header.extend_from_slice(&pre_skip.to_be_bytes());
            self.turn.playback(PLAY_BEGIN, &header)?;
            log::info!(target:"jarvis::native_status","voice_latency trace=0 mode=native stage=play_begin rate={}",self.rate);
            self.encoder = Some(encoder);
            self.samples = 0;
        }
        self.samples += pcm.len() as u64;
        self.pcm.extend_from_slice(pcm);
        self.flush_frames()?;
        Ok(true)
    }

    fn flush_frames(&mut self) -> Result<(), String> {
        let Some(encoder) = &mut self.encoder else { return Ok(()) };
        let frame_size = self.rate / 50;
        let mut frames = self.pcm.chunks_exact(frame_size);
        for pcm in frames.by_ref() {
            self.turn.playback(PLAY_PACKET, &encoder.encode(pcm)?)?;
        }
        let tail = frames.remainder().len();
        let used = self.pcm.len() - tail;
        self.pcm.drain(..used);
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<(), String> {
        self.quiet_samples = 0;
        let Some(encoder) = &self.encoder else { return Ok(()) };
        let frame_size = self.rate / 50;
        let granule = (self.samples + encoder.lookahead() as u64) * 48_000 / self.rate as u64;
        let padded = (self.pcm.len() + encoder.lookahead()).div_ceil(frame_size) * frame_size;
        self.pcm.resize(padded, 0);
        self.flush_frames()?;
        self.turn.playback(PLAY_END, &granule.to_be_bytes())?;
        log::info!(target:"jarvis::native_status","voice_latency trace=0 mode=native stage=play_end samples={} granule={granule}",self.samples);
        self.encoder = None;
        Ok(())
    }

    pub(crate) fn interrupt(&mut self) {
        self.quiet_samples = 0;
        if self.encoder.take().is_some() {
            self.pcm.clear();
            let _ = self.turn.playback(PLAY_INTERRUPT, &[]);
        }
    }
}

impl Drop for Playback<'_> {
    fn drop(&mut self) {
        if self.encoder.is_some() { log::info!(target:"jarvis::native_status","voice_latency trace=0 mode=native stage=play_interrupt reason=playback_drop samples={}",self.samples); }
        self.interrupt();
    }
}

#[cfg(test)]
mod playback_tests {
    use super::*;

    #[test]
    fn stock_local_stop_is_expected_and_prevents_further_capture() {
        let (events, _) = mpsc::channel(8);
        let turn = Turn {
            events, cancelled: false.into(), local_stop: false.into(), has_audio: true.into(),
            capture_lost: false.into(), capture: None, opus: true, stock_dialog: true,
            trace: false, playback_generation: AtomicU64::new(0),
        };
        assert!(turn.capture_live());
        assert!(!turn.local_stop_requested());
        turn.request_local_stop();
        assert!(turn.local_stop_requested());
        assert!(turn.cancelled());
        assert!(!turn.capture_live());
        assert!(!turn.ready());
    }

    #[test]
    fn continuous_quiet_packets_end_only_the_current_playback() {
        let (events, mut output) = mpsc::channel(160);
        let turn = Turn {
            events,
            cancelled: false.into(),
            local_stop: false.into(),
            has_audio: true.into(),
            capture_lost: false.into(),
            capture: None,
            opus: true,
            stock_dialog: true,
            trace: false,
            playback_generation: AtomicU64::new(0),
        };
        let mut player = Playback::new(&turn, 48_000);
        let silent = [0; 960];
        let voice = [1500; 960];
        assert!(player.write(&voice, true).unwrap());
        for _ in 0..30 {
            assert!(player.write(&silent, false).unwrap());
        }
        assert!(player.write(&voice, true).unwrap());
        for _ in 0..59 {
            assert!(player.write(&silent, false).unwrap());
        }
        assert!(!player.write(&silent, false).unwrap());
        assert!(!player.write(&silent, false).unwrap());
        assert!(player.write(&voice, true).unwrap());
        let (mut starts, mut ends) = (0, 0);
        while let Ok(Event::Playback(_, frame)) = output.try_recv() {
            starts += usize::from(frame[0] == PLAY_BEGIN);
            ends += usize::from(frame[0] == PLAY_END);
        }
        assert_eq!((starts, ends), (2, 1));
        assert!(!turn.cancelled());
    }
}

pub(crate) async fn bridge_backend(port: u16) -> Option<&'static str> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(300))
        .build()
        .ok()?;
    let response = client
        .get(format!("http://127.0.0.1:{port}/__yajarvis/status"))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let value = response.json::<serde_json::Value>().await.ok()?;
    if value["kind"] != "lab" {
        return None;
    }
    match (value["protocol"].as_u64(), value["backend"].as_str()) {
        (Some(1), Some("aplay")) => Some("aplay"),
        (Some(2), Some("opus")) => Some("opus"),
        (Some(3), Some("opus")) if value["hold_dialog"] == true => Some("opus"),
        (Some(4), Some("opus")) if value["hold_dialog"] == true => Some("opus"),
        _ => None,
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::engine::Engine;
    use std::{
        fs::File,
        io,
        os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
        path::Path,
        sync::Arc,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{UnixListener, UnixStream},
        time::timeout,
    };

    const HELLO: &[u8] = b"YAJARVIS/1\n";
    const OPUS_HELLO: &[u8] = b"YAJARVIS/2\n";
    const STOCK_DIALOG_HELLO: &[u8] = b"YAJARVIS/3\n";
    const TRACE_HELLO: &[u8] = b"YAJARVIS/4\n";

    pub(crate) fn prepare(data: &Path) -> io::Result<Option<(UnixListener, u16, File)>> {
        #[cfg(target_os = "linux")]
        let room = room_enabled(data);
        #[cfg(not(target_os = "linux"))]
        let room = false;
        let path = data.join("native-lab/turn.sock");
        let Some(configured_path) = std::env::var_os("JARVIS_NATIVE_LAB_SOCKET")
            .map(std::path::PathBuf::from).or_else(|| room.then(|| path.clone())) else {
            return Ok(None);
        };
        if !configured_path.is_absolute() || configured_path != path {
            return Err(io::Error::other(
                "Нативный стенд требует <data>/native-lab/turn.sock",
            ));
        }
        let dir = path.parent().expect("socket must have a parent");
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "Каталог native-lab должен быть закрытым (0700)",
            ));
        }
        let port = std::env::var("JARVIS_NATIVE_LAB_BRIDGE_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|v| *v > 0)
            .or_else(|| room.then_some(8443))
            .ok_or_else(|| io::Error::other("Нужен локальный порт лабораторного Quasar Bridge"))?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join("listener.lock"))?;
        lock.try_lock().map_err(io::Error::other)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(&path)?,
            Ok(_) => {
                return Err(io::Error::other(
                    "Путь нативного сокета занят другим файлом",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Some((UnixListener::bind(&path)?, port, lock)))
    }

    pub(crate) async fn serve(listener: UnixListener, engine: Arc<Engine>, _lock: File) {
        let permits = Arc::new(tokio::sync::Semaphore::new(4));
        while let Ok((socket, _)) = listener.accept().await {
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                continue;
            };
            let engine = engine.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let admit = engine.clone();
                let _ = connection(
                    socket,
                    jarvis_station::lite_capture::owner,
                    move |turn| admit.start_native(turn),
                    move |turn| {
                        tokio::task::spawn_blocking(move || engine.cancel_native(&turn));
                    },
                )
                .await;
            });
        }
        engine.native_lab_port.store(0, Ordering::Release);
    }

    async fn connection(
        mut socket: UnixStream,
        capture: impl FnOnce() -> Option<u32>,
        admit: impl FnOnce(Arc<Turn>) -> bool,
        on_disconnect: impl FnOnce(Arc<Turn>),
    ) -> io::Result<()> {
        let mut magic = [0; HELLO.len()];
        timeout(Duration::from_secs(1), socket.read_exact(&mut magic)).await??;
        let trace = magic == TRACE_HELLO;
        let stock_dialog = trace || magic == STOCK_DIALOG_HELLO;
        let opus = stock_dialog || magic == OPUS_HELLO;
        if !opus && magic != HELLO {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "native protocol version",
            ));
        }
        let (events, mut rx) = mpsc::channel(48);
        let turn = Arc::new(Turn {
            events,
            cancelled: false.into(),
            local_stop: false.into(),
            has_audio: false.into(),
            capture_lost: false.into(),
            capture: capture().map(|owner| Mutex::new((owner, None))),
            opus,
            stock_dialog,
            trace,
            playback_generation: AtomicU64::new(0),
        });
        if !admit(turn.clone()) {
            return Ok(());
        }
        struct Cancel<F: FnOnce(Arc<Turn>)> {
            restart_cleanup: Option<F>,
            turn: Arc<Turn>,
        }
        impl<F: FnOnce(Arc<Turn>)> Drop for Cancel<F> {
            fn drop(&mut self) {
                if let Some(cleanup) = self.restart_cleanup.take() {
                    self.turn.cancel();
                    cleanup(self.turn.clone());
                }
            }
        }
        let mut cancel = Cancel {
            restart_cleanup: Some(on_disconnect),
            turn,
        };
        let (mut input, mut output) = socket.into_split();
        let mut control = [0u8; 1];
        let mut capture_tick = tokio::time::interval(CAPTURE_INTERVAL);
        capture_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ready = false;
        loop {
            if !cancel.turn.capture_live() {
                if cancel.turn.local_stop_requested() {
                    // A normal end frame after ready makes the Bridge cancel
                    // playback immediately without reporting a provider failure.
                    if ready {
                        let _ = timeout(Duration::from_millis(100), output.write_all(b"done\n")).await;
                    }
                    log::info!(target:"jarvis::native_status","native_stop_socket_closed ready={ready}");
                    return Ok(());
                }
                if ready && trace && cancel.turn.capture_lost.load(Ordering::Acquire) {
                    let _ = timeout(Duration::from_millis(100), output.write_all(&TRACE_CAPTURE_LOST)).await;
                }
                return Ok(());
            }
            tokio::select! {
                _ = capture_tick.tick() => {},
                _ = input.read(&mut control) => return Ok(()),
                event = rx.recv() => match event {
                    Some(Event::Ready) => {
                        timeout(Duration::from_secs(1), output.write_all(b"ready\n")).await??;
                        ready = true;
                    }
                    Some(Event::DialogState(frame)) => {
                        if ready && cancel.turn.capture_live() {
                            timeout(Duration::from_millis(250), output.write_all(frame)).await??;
                        }
                    }
                    Some(Event::Microphone(frame)) => {
                        if ready && cancel.turn.capture_live() {
                            timeout(Duration::from_millis(250), output.write_all(&frame)).await??;
                        }
                    }
                    Some(Event::Playback(generation, frame)) => {
                        if generation == cancel.turn.playback_generation.load(Ordering::Acquire) {
                            if cancel.turn.capture_live() {
                                timeout(Duration::from_millis(250), output.write_all(&frame)).await??;
                            }
                        }
                    }
                    Some(Event::Done) => {
                        timeout(Duration::from_secs(1), output.write_all(b"done\n")).await??;
                        cancel.restart_cleanup = None;
                        return Ok(());
                    }
                    None => return Ok(()),
                },
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        #[ignore = "requires the isolated Go Bridge interoperability runner"]
        async fn bridge_socket_fixture() {
            let path = std::env::var_os("YAJARVIS_TEST_SOCKET").unwrap();
            let listener = UnixListener::bind(path).unwrap();
            let (socket, _) = timeout(Duration::from_secs(10), listener.accept())
                .await
                .unwrap()
                .unwrap();
            connection(
                socket,
                || None,
                |turn| {
                    turn.observe_audio();
                    assert!(turn.ready());
                    turn.done();
                    true
                },
                |_| panic!("unexpected cancellation by the Go Bridge"),
            )
            .await
            .unwrap();
        }

        #[tokio::test]
        #[ignore = "requires the isolated Go Bridge interoperability runner"]
        async fn bridge_opus_fixture() {
            let path = std::env::var_os("YAJARVIS_TEST_SOCKET").unwrap();
            let listener = UnixListener::bind(path).unwrap();
            let (socket, _) = timeout(Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
            connection(
                socket,
                || None,
                |turn| {
                    assert!(turn.uses_opus());
                    turn.observe_audio();
                    assert!(turn.ready());
                    let mut playback = Playback::new(&turn, 48_000);
                    turn.thinking();
                    let samples: Vec<i16> = (0..4_853)
                        .map(|i| ((i as f64 * std::f64::consts::TAU * 440.0 / 48_000.0).sin() * 10_000.0) as i16)
                        .collect();
                    for pcm in samples.chunks(1000) {
                        assert!(playback.write(pcm, true).unwrap());
                    }
                    turn.microphone(50, 15_680, 320);
                    playback.finish().unwrap();
                    turn.done();
                    true
                },
                |_| panic!("unexpected cancellation by the Go Bridge"),
            ).await.unwrap();
        }

        #[tokio::test]
        async fn bridge_sees_ready_only_with_audio_and_disconnect_cancels_the_same_turn() {
            let (mut bridge, core) = UnixStream::pair().unwrap();
            let (admitted, turn) = tokio::sync::oneshot::channel();
            let (cancelled, seen) = tokio::sync::oneshot::channel();
            let worker = tokio::spawn(connection(
                core,
                || None,
                move |turn| admitted.send(turn).is_ok(),
                move |turn| {
                    let _ = cancelled.send(turn);
                },
            ));
            bridge.write_all(HELLO).await.unwrap();
            let turn = turn.await.unwrap();
            assert!(!turn.ready());
            turn.observe_audio();
            assert!(turn.ready());
            let mut response = [0; 6];
            timeout(Duration::from_secs(2), bridge.read_exact(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&response, b"ready\n");
            drop(bridge);
            let seen = timeout(Duration::from_secs(2), seen)
                .await
                .unwrap()
                .unwrap();
            assert!(Arc::ptr_eq(&turn, &seen));
            assert!(seen.cancelled());
            worker.await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn done_closes_without_cancelling_the_completed_turn() {
            let (mut bridge, core) = UnixStream::pair().unwrap();
            let worker = tokio::spawn(connection(
                core,
                || None,
                |turn| {
                    turn.done();
                    true
                },
                |_| panic!("a completed conversation must not be cancelled"),
            ));
            bridge.write_all(HELLO).await.unwrap();
            let mut response = [0; 5];
            timeout(Duration::from_secs(2), bridge.read_exact(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&response, b"done\n");
            worker.await.unwrap().unwrap();
        }
    }
}

#[cfg(unix)]
pub(crate) use unix::{prepare, serve};
