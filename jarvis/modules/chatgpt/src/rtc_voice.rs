use super::{Callback,ChatGpt,opus,rtc_runtime::RoutedRuntime,live_stats::Meter};
use std::{sync::{Arc,Mutex,atomic::{AtomicBool,AtomicUsize,Ordering}},collections::BTreeMap,time::{Duration,Instant}};
use serde_json::{Value,json};
use base64::{Engine,engine::general_purpose::STANDARD as B64};
use webrtc::{peer_connection::{PeerConnection,PeerConnectionBuilder,PeerConnectionEventHandler,RTCIceGatheringState,RTCIceConnectionState,RTCPeerConnectionState},data_channel::{DataChannel,DataChannelEvent},media_stream::{track_local::{TrackLocal,static_sample::TrackLocalStaticSample},track_remote::{TrackRemote,TrackRemoteEvent}}};
use rtc::{peer_connection::{configuration::{RTCConfigurationBuilder,media_engine::MediaEngine,interceptor_registry::register_default_interceptors,setting_engine::SettingEngineBuilder},sdp::RTCSessionDescription},rtp_transceiver::rtp_sender::{RTCRtpCodec,RTCRtpCodecParameters,RTCRtpEncodingParameters,RTCRtpCodingParameters,RtpCodecKind},media_stream::MediaStreamTrack};
pub const LIVE_11: &str = "gpt-live-1.1-codex";
const LIVE_1: &str = "gpt-live-1-codex";
const MIN_PLAYOUT_BUFFER: Duration = Duration::from_millis(120);
const MAX_PLAYOUT_BUFFER: Duration = Duration::from_millis(240);
const LATE_PACKET_GRACE: Duration = Duration::from_millis(40);
const REBUFFER_STEP: Duration = Duration::from_millis(40);
const STREAM_RESET_GAP: Duration = Duration::from_millis(500);
const MAX_SEQ_JUMP: u16 = 8;
const AUDIO_PAYLOAD: u8 = 111;
const AUDIO_SSRC: u32 = 0x4a415256;
const CHATGPT_VOICES: &[&str] = &[
    "cove", "juniper", "maple", "spruce", "ember", "vale", "breeze", "arbor", "sol",
    "aube", "rivage", "bubbie", "haetsal", "hanul", "himari", "rindo", "leher", "neer",
    "miko", "sonna", "rio", "viola", "tinta",
];
pub struct RtcVoice {pub id:String,pub requested_model:&'static str,meter:Arc<Meter>,pc:Arc<dyn PeerConnection>,dc:Arc<dyn DataChannel>,dc_state:tokio::sync::watch::Receiver<u8>,session_ready:tokio::sync::watch::Receiver<bool>,pending:Arc<Mutex<Vec<i16>>>,overflow_samples:AtomicUsize,stop:tokio::sync::watch::Sender<bool>,tasks:Mutex<Vec<tokio::task::JoinHandle<()>>>,latency:Arc<Mutex<RtcLatency>>}
struct Guard(Option<Arc<dyn PeerConnection>>);
impl Drop for Guard{fn drop(&mut self){if let Some(pc)=self.0.take() && let Ok(rt)=tokio::runtime::Handle::try_current(){rt.spawn(async move{let _=pc.close().await;});}}}
struct StandbyInner{
    network:Value,
    runtime:Arc<RoutedRuntime>,
    tcp_only:bool,
    pc:Arc<dyn PeerConnection>,
    track:Arc<TrackLocalStaticSample>,
    dc:Arc<dyn DataChannel>,
    offer:String,
    handler:Arc<Handler>,
    conn_rx:tokio::sync::watch::Receiver<u8>,
    stop:tokio::sync::watch::Sender<bool>,
    stop_rx:tokio::sync::watch::Receiver<bool>,
    created:Instant,
}
pub struct StandbyPeer(Option<StandbyInner>);
impl StandbyPeer{
    pub fn matches(&self,network:&Value)->bool{
        self.0.as_ref().is_some_and(|inner|{
            inner.network==*network
                && !inner.handler.broken.load(Ordering::Acquire)
                && inner.created.elapsed()<Duration::from_secs(600)
        })
    }
    pub fn fresh_for_warm(&self, network: &Value) -> bool {
        self.0.as_ref().is_some_and(|inner| {
            inner.network == *network
                && !inner.handler.broken.load(Ordering::Acquire)
                && inner.created.elapsed() < Duration::from_secs(480)
        })
    }
    pub async fn build(services:&Callback,network:Value)->Result<Self,String>{
        let runtime=Arc::new(RoutedRuntime::new_standby(&network)?);
        let tcp_only=runtime.proxied() && !runtime.udp();
        let mut media=MediaEngine::default();
        let codec=RTCRtpCodec{mime_type:"audio/opus".into(),clock_rate:48000,channels:2,sdp_fmtp_line:"minptime=10;useinbandfec=1;maxplaybackrate=48000;maxaveragebitrate=128000".into(),rtcp_feedback:vec![]};
        media.register_codec(RTCRtpCodecParameters{rtp_codec:codec.clone(),payload_type:AUDIO_PAYLOAD,..Default::default()},RtpCodecKind::Audio).map_err(|e|e.to_string())?;
        let registry=register_default_interceptors(rtc::interceptor::Registry::new(),&mut media).map_err(|e|e.to_string())?;
        let mut setting=SettingEngineBuilder::new()
            .with_network_types(if tcp_only{vec![rtc::ice::network_type::NetworkType::Tcp4]}else{vec![rtc::ice::network_type::NetworkType::Udp4,rtc::ice::network_type::NetworkType::Tcp4]})
            .with_ice_connection_attempts(Some(Duration::from_millis(25)),Some(80))
            .with_host_acceptance_min_wait(Some(Duration::ZERO))
            .with_srflx_acceptance_min_wait(Some(Duration::ZERO))
            .with_prflx_acceptance_min_wait(Some(Duration::ZERO))
            .with_relay_acceptance_min_wait(Some(Duration::ZERO));
        if runtime.proxied() {
            // mDNS is local multicast and cannot follow the authenticated SOCKS route.
            setting = setting.with_multicast_dns_mode(rtc::ice::mdns::MulticastDnsMode::Disabled);
        }
        let setting = setting.build();
        let (stop,stop_rx)=tokio::sync::watch::channel(false);
        let (conn_tx,conn_rx)=tokio::sync::watch::channel(0u8);
        let gathered=Arc::new(tokio::sync::Notify::new());
        let handler=Arc::new(Handler{gathered:gathered.clone(),services:services.clone(),id:Mutex::new(None),meter:Mutex::new(None),stop:stop_rx.clone(),conn_tx,track:AtomicBool::new(false),broken:AtomicBool::new(false),latency:Arc::new(Mutex::new(RtcLatency::default()))});
        // The proxied TCP stream's local endpoint is loopback. Advertise the same
        // IP for ICE active candidates; NoAccept still prevents incoming direct traffic.
        let pc:Arc<dyn PeerConnection>=Arc::new(PeerConnectionBuilder::new().with_configuration(RTCConfigurationBuilder::new().build()).with_setting_engine(setting).with_media_engine(media).with_interceptor_registry(registry).with_runtime(runtime.clone()).with_handler(handler.clone()).with_udp_addrs(if tcp_only{vec![]}else{vec!["0.0.0.0:0".to_string()]}).with_tcp_addrs(vec![if runtime.proxied() { "127.0.0.1:0".to_string() } else { "0.0.0.0:0".to_string() }]).build().await.map_err(|e|e.to_string())?);
        let mut guard=Guard(Some(pc.clone()));
        let ssrc = AUDIO_SSRC;
        let track=Arc::new(TrackLocalStaticSample::new(Instant::now(),MediaStreamTrack::new("jarvis".into(),"audio".into(),"jarvis".into(),RtpCodecKind::Audio,vec![RTCRtpEncodingParameters{rtp_coding_parameters:RTCRtpCodingParameters{ssrc:Some(ssrc),..Default::default()},codec,..Default::default()}])).map_err(|e|e.to_string())?);
        pc.add_track(track.clone() as Arc<dyn TrackLocal>).await.map_err(|e|e.to_string())?;
        let dc=pc.create_data_channel("oai-events",None).await.map_err(|e|e.to_string())?;
        let offer=pc.create_offer(None).await.map_err(|e|e.to_string())?;
        pc.set_local_description(offer).await.map_err(|e|e.to_string())?;
        let _=tokio::time::timeout(Duration::from_secs(3),gathered.notified()).await;
        let offer=pc.local_description().await.ok_or("Нет предложения SDP")?.sdp;
        guard.0.take();
        Ok(Self(Some(StandbyInner{network,runtime,tcp_only,pc,track,dc,offer,handler,conn_rx,stop,stop_rx,created:Instant::now()})))
    }
    pub async fn close(mut self){
        if let Some(inner)=self.0.take(){
            let _=inner.stop.send_replace(true);
            let _=inner.pc.close().await;
        }
    }
}
impl Drop for StandbyPeer{
    fn drop(&mut self){
        if let Some(inner)=self.0.take(){
            let _=inner.stop.send_replace(true);
            if let Ok(rt)=tokio::runtime::Handle::try_current(){
                rt.spawn(async move{let _=inner.pc.close().await;});
            }
        }
    }
}
async fn emit(services:&Callback,id:&str,kind:&str,value:Value){let _=services("voice.event".into(),json!({"id":id,"kind":kind,"value":value})).await;}
async fn emit_user_final(services:&Callback,id:&str,text:&str){let _=services("voice.event".into(),json!({"id":id,"kind":"user","value":text,"final":true})).await;}
fn selected_voice(value: &Value) -> Result<&str, String> {
    let voice = value.as_str().filter(|voice| !voice.is_empty()).unwrap_or("cove");
    CHATGPT_VOICES
        .contains(&voice)
        .then_some(voice)
        .ok_or_else(|| "Этот голос недоступен для подписки ChatGPT".into())
}

async fn rejected_model(mut response: reqwest::Response) -> bool {
    if !matches!(response.status().as_u16(), 400 | 404 | 422) { return false; }
    let mut bytes = Vec::new();
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => return false,
        };
        if bytes.len() + chunk.len() > 8192 { return false; }
        bytes.extend_from_slice(&chunk);
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else { return false };
    let error = &payload["error"];
    matches!(error["code"].as_str(), Some("model_not_found" | "unsupported_model" | "model_not_available" | "invalid_model"))
        || error["param"] == "model"
}

fn audio_bitrate(sdp: &str) -> i32 {
    let mut in_audio = false;
    let mut bitrate = opus::SPEECH_BITRATE;
    let prefix = format!("a=fmtp:{AUDIO_PAYLOAD} ");
    for line in sdp.lines() {
        if let Some(media) = line.strip_prefix("m=") {
            in_audio = media.starts_with("audio ");
        } else if in_audio && let Some(params) = line.strip_prefix(&prefix) {
            for param in params.split(';') {
                if let Some((key, value)) = param.trim().split_once('=')
                    && key.trim().eq_ignore_ascii_case("maxaveragebitrate")
                    && let Ok(limit @ 6000..=510000) = value.trim().parse::<i32>()
                {
                    bitrate = bitrate.min(limit);
                }
            }
        }
    }
    bitrate
}

async fn forward_audio(
    services: Callback,
    id: String,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut audio: tokio::sync::mpsc::Receiver<Vec<i16>>,
) {
    let mut last_heard = None::<Instant>;
    while let Some(pcm) = audio.recv().await {
        let send = async {
            let now = Instant::now();
            if last_heard.is_none_or(|time| now.duration_since(time) >= Duration::from_millis(200))
                && pcm.iter().any(|v| v.unsigned_abs() > 400)
            {
                emit(&services, &id, "heard", Value::Null).await;
                last_heard = Some(now);
            }
            let data: Vec<u8> = pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
            emit(&services, &id, "audio", B64.encode(data).into()).await;
        };
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = send => {}
        }
    }
}
#[derive(Default)]
struct RtcLatency {
    trace: u64,
    native: bool,
    turn: u64,
    vad_stop: Option<Instant>,
    opened: Option<Instant>,
    last_decoded_voice: Option<Instant>,
    onset: u64,
    mic_max: usize,
    mic_queue: usize,
    mic_skipped: usize,
    mic_received: usize,
    mic_sent: usize,
    mic_overflow: usize,
    report_at: Option<Instant>,
    report_counts: [usize;4],
    report_backlog: bool,
}
impl RtcLatency {
    fn mode(&self)->&'static str { if self.native { "native" } else { "classic" } }
    fn stop(&mut self) {
        self.turn+=1; self.vad_stop=Some(Instant::now());
        if self.trace!=0 { eprintln!("voice_latency trace={} mode={} turn={} stage=provider_vad_stop rtp_mic_queue_ms={} rtp_mic_max_ms={} rtp_mic_trimmed_ms={}",self.trace,self.mode(),self.turn,self.mic_queue/16,self.mic_max/16,self.mic_skipped/16); }
    }
    fn transcript(&self) {
        if self.trace!=0 { eprintln!("voice_latency trace={} mode={} stage=provider_input_transcript elapsed_ms={:?} rtp_mic_queue_ms={} rtp_mic_max_ms={} rtp_mic_trimmed_ms={}",self.trace,self.mode(),self.opened.map(|t|t.elapsed().as_millis()),self.mic_queue/16,self.mic_max/16,self.mic_skipped/16); }
    }
    fn report_mic(&mut self, now:Instant) {
        if self.trace==0 { return; }
        let previous=*self.report_at.get_or_insert(now);
        let elapsed=now.saturating_duration_since(previous);
        if elapsed < Duration::from_secs(2) { return; }
        let totals=[self.mic_received,self.mic_sent,self.mic_skipped,self.mic_overflow];
        let delta=std::array::from_fn::<usize,4,_>(|i|totals[i].saturating_sub(self.report_counts[i]));
        let backlog=self.mic_queue>9600;
        if backlog || self.report_backlog || delta[2]>0 || delta[3]>0 {
            eprintln!("voice_latency trace={} mode={} stage=mic_clock interval_ms={} received_ms={} sent_capture_ms={} trimmed_ms={} overflow_ms={} queue_ms={}",self.trace,self.mode(),elapsed.as_millis(),delta[0]/16,delta[1]/16,delta[2]/16,delta[3]/16,self.mic_queue/16);
        }
        self.report_at=Some(now);self.report_counts=totals;self.report_backlog=backlog;
    }
    fn mark(&self,stage:&str) {
        if self.trace!=0 && let Some(t)=self.vad_stop { eprintln!("voice_latency trace={} mode={} turn={} stage={} since_vad_ms={}",self.trace,self.mode(),self.turn,stage,t.elapsed().as_millis()); }
    }
}
struct Handler {gathered:Arc<tokio::sync::Notify>,services:Callback,id:Mutex<Option<String>>,meter:Mutex<Option<Arc<Meter>>>,stop:tokio::sync::watch::Receiver<bool>,conn_tx:tokio::sync::watch::Sender<u8>,track:AtomicBool,broken:AtomicBool,latency:Arc<Mutex<RtcLatency>>}
impl Handler {
    fn claim(&self, id: String) { *self.id.lock().unwrap() = Some(id); }
    fn current_id(&self) -> Option<String> { self.id.lock().unwrap().clone() }
}
#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self,state:RTCIceGatheringState){if state==RTCIceGatheringState::Complete{self.gathered.notify_one();}}
    async fn on_ice_connection_state_change(&self,state:RTCIceConnectionState){
        if self.current_id().is_some() { eprintln!("chatgpt_voice_connect stage=ice state={state:?}"); }
    }
    async fn on_connection_state_change(&self,state:RTCPeerConnectionState){
        if self.current_id().is_some() { eprintln!("chatgpt_voice_connect stage=peer state={state:?}"); }
        match state {
            RTCPeerConnectionState::Connected => {
                let _ = self.conn_tx.send_if_modified(|s| if *s == 0 { *s = 1; true } else { false });
            }
            RTCPeerConnectionState::Failed|RTCPeerConnectionState::Closed => {
                self.broken.store(true,Ordering::Release);
                if let Some(m)=self.meter.lock().unwrap().as_ref(){m.finish_background();}
                let _ = self.conn_tx.send_replace(2);
                if let Some(id)=self.current_id(){emit(&self.services,&id,"closed",Value::Null).await;}
            }
            _ => {}
        }
    }
    async fn on_track(&self,track:Arc<dyn TrackRemote>){
        if track.kind().await!=RtpCodecKind::Audio || self.track.swap(true,Ordering::SeqCst){return;}
        let Some(id)=self.current_id() else {return;};
        let services=self.services.clone();let mut stop=self.stop.clone();let meter=self.meter.lock().unwrap().clone();
        let latency=self.latency.clone();
        let (audio, receiver) = tokio::sync::mpsc::channel(16);
        tokio::spawn(forward_audio(services.clone(), id.clone(), stop.clone(), receiver));
        tokio::spawn(async move {
            let mut decoder=match opus::Decoder::new(){Ok(d)=>d,Err(e)=>{emit(&services,&id,"error",e.into()).await;return;}};
            let mut packets=BTreeMap::<u16,(Vec<u8>,Instant)>::new();let mut expected=None;let mut due=None;let mut last=Instant::now();let mut frame=960;
            let mut target_buf = MIN_PLAYOUT_BUFFER;
            let mut rebuffering = true;
            let mut clean_streak = 0u32;
            let mut underruns = 0u32;
            let mut concealed = 0u32;
            let mut late = 0u32;
            let mut dropped = 0u32;
            let mut decoded = 0u32;
            let mut peak_gap = Duration::ZERO;
            loop {tokio::select!{
                biased;
                _=stop.changed()=>break,
                event=track.poll()=>match event{
                    Some(TrackRemoteEvent::OnRtpPacket(packet))=>{
                        let sequence=packet.header.sequence_number;
                        if packet.payload.len()>65535{break;}
                        let now=Instant::now();
                        if due.is_none() && now.duration_since(last) > STREAM_RESET_GAP {
                            expected = None;
                        }
                        let next=*expected.get_or_insert(sequence);
                        if sequence.wrapping_sub(next)>=32768{late+=1;continue;}
                        if due.is_some() && now.duration_since(last)<STREAM_RESET_GAP {
                            peak_gap=peak_gap.max(now.duration_since(last));
                        }
                        packets.insert(sequence,(packet.payload.to_vec(),now));
                        last=now;
                        if !packets.contains_key(&next) {
                            let earliest = packets.keys().min_by_key(|k| k.wrapping_sub(next)).copied();
                            if earliest.is_some_and(|e| e.wrapping_sub(next) > MAX_SEQ_JUMP) {
                                expected = earliest;
                            }
                        }
                        let target_frames = ((target_buf.as_millis() as usize) / 20).max(2);
                        if due.is_none(){
                            due=Some(now+target_buf);
                            rebuffering = true;
                        }
                        if rebuffering && packets.len() >= target_frames && due.is_some_and(|d| d > now) {
                            due = Some(now);
                        }
                        if packets.len()>64{
                            let cur = expected.unwrap_or(sequence);
                            if let Some(farthest)=packets.keys().max_by_key(|k|k.wrapping_sub(cur)).copied(){
                                packets.remove(&farthest);
                            }
                        }
                    },Some(TrackRemoteEvent::OnEnded)|None=>break,_=>{},
                },
                _=async {
                    if let Some(deadline) = due {
                        let grace = if expected.is_some_and(|next| !packets.contains_key(&next))
                            && (packets.is_empty() || packets.len() < 3)
                        {
                            LATE_PACKET_GRACE
                        } else {
                            Duration::ZERO
                        };
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline + grace)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }=>{
                    let now=Instant::now();
                    if packets.is_empty() {
                        rebuffering = true;
                        if now.duration_since(last) > STREAM_RESET_GAP {
                            due=None;
                            expected=None;
                        } else {
                            underruns += 1;
                            clean_streak = 0;
                            target_buf = (target_buf + REBUFFER_STEP).min(MAX_PLAYOUT_BUFFER);
                            due = None;
                        }
                        continue;
                    }
                    rebuffering = false;
                    let next=expected.unwrap();let packet=packets.remove(&next);let fec=packet.is_none() && packets.contains_key(&next.wrapping_add(1));
                    if packet.is_some() {
                        decoded += 1;
                        clean_streak += 1;
                        if clean_streak >= 500 && target_buf > MIN_PLAYOUT_BUFFER {
                            target_buf = target_buf.saturating_sub(Duration::from_millis(20)).max(MIN_PLAYOUT_BUFFER);
                            clean_streak = 0;
                        }
                    } else {
                        concealed += 1;
                        clean_streak = 0;
                    }
                    let input=packet.as_ref().map(|p|p.0.as_slice()).or_else(||if fec{packets.get(&next.wrapping_add(1)).map(|p|p.0.as_slice())}else{None});
                    let pcm=match decoder.decode(input,fec,if packet.is_some(){5760}else{frame}){Ok(p)=>p,Err(_)=>{emit(&services,&id,"error",json!("Повреждённый пакет Opus")).await;break;}};
                    if packet.is_some(){if let Some(m)=&meter{m.received(pcm.len());}}
                    frame=pcm.len().max(120);expected=Some(next.wrapping_add(1));
                    // Keep the RTP playout clock anchored. Scheduling from `now` adds
                    // every timer's lateness to all subsequent packets and builds seconds of lag.
                    let elapsed = Duration::from_secs_f64(frame as f64 / 48_000.0);
                    let next_due = due.unwrap() + elapsed;
                    due = Some(if now.saturating_duration_since(next_due) > Duration::from_millis(120) {
                        now + elapsed
                    } else {
                        next_due
                    });
                    let target_frames = ((target_buf.as_millis() as usize) / 20).max(2);
                    if decoded > 5 && packets.len() > target_frames + 8 && pcm.iter().all(|v| v.unsigned_abs() < 150) {
                        due = Some(now);
                        continue;
                    }
                    if pcm.iter().any(|v|v.unsigned_abs()>600) && let Some((_,arrival))=packet.as_ref() {
                        let mut d=latency.lock().unwrap();
                        let now=Instant::now();
                        let onset=d.last_decoded_voice.is_none_or(|t|now.saturating_duration_since(t)>=Duration::from_millis(700));
                        d.last_decoded_voice=Some(now);
                        if d.trace!=0 && onset {
                            d.onset+=1;
                            eprintln!("voice_latency trace={} mode={} onset={} stage=first_voiced_rtp arrival_elapsed_ms={:?} decode_elapsed_ms={:?} arrival_since_vad_ms={:?} jitter_decode_ms={} target_buffer_ms={} rtp_mic_queue_ms={} rtp_mic_trimmed_ms={}",d.trace,d.mode(),d.onset,d.opened.and_then(|t|arrival.checked_duration_since(t)).map(|t|t.as_millis()),d.opened.map(|t|t.elapsed().as_millis()),d.vad_stop.and_then(|t|arrival.checked_duration_since(t)).map(|t|t.as_millis()),arrival.elapsed().as_millis(),target_buf.as_millis(),d.mic_queue/16,d.mic_skipped/16);
                        }
                    }
                    if audio.try_send(pcm).is_err() {
                        if audio.is_closed() { break; }
                        dropped += 1;
                    }
                },
            }}
            if decoded > 0 {
                eprintln!("ChatGPT: звук RTP: {decoded} пакетов, опоздали {late}, замаскировано пропусков {concealed}, добуферизаций {underruns} (буфер {} мс), очередь PCM пропустила {dropped}, интервал пакетов до {} мс", target_buf.as_millis(), peak_gap.as_millis());
            }
        });
    }
}
struct ConnectedRtc {
    requested_model: &'static str,
    pc: Arc<dyn PeerConnection>,
    track: Arc<TrackLocalStaticSample>,
    dc: Arc<dyn DataChannel>,
    bitrate: i32,
    guard: Guard,
    t_dtls: Duration,
    stop: tokio::sync::watch::Sender<bool>,
    receiver: tokio::sync::watch::Receiver<bool>,
    latency: Arc<Mutex<RtcLatency>>,
}

// Count only transport types, not candidate addresses, SDP or user data.
fn candidate_counts(answer: &str) -> (usize, usize) {
    let mut counts = (0, 0);
    for line in answer.lines().filter(|line| line.starts_with("a=candidate:")) {
        match line.split_ascii_whitespace().nth(2) {
            Some(p) if p.eq_ignore_ascii_case("tcp") => counts.0 += 1,
            Some(p) if p.eq_ignore_ascii_case("udp") => counts.1 += 1,
            _ => {}
        }
    }
    counts
}

#[cfg(test)]
#[test]
fn candidate_counts_ignores_addresses_and_non_candidates() {
    assert_eq!(candidate_counts("a=candidate:1 1 TCP 123 192.0.2.1 443 typ host\r\na=candidate:2 1 udp 123 192.0.2.2 9999 typ host\r\na=other: tcp "), (1, 1));
    assert_eq!(candidate_counts("a=candidate:1 1 UDP 123 192.0.2.1 443 typ host"), (0, 1));
}

// webrtc 0.21.1 parses inline SDP candidates, but only add_ice_candidate
// queues an outbound TCP connect for passive candidates. Re-submit each
// usable endpoint once (audio/data m-lines may carry duplicate candidates).
fn passive_tcp_candidates(answer: &str) -> Vec<rtc::peer_connection::transport::RTCIceCandidateInit> {
    use rtc::ice::{candidate::unmarshal_candidate, tcp_type::TcpType};
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for line in answer.lines().filter_map(|line| line.strip_prefix("a=candidate:")) {
        let Ok(candidate) = unmarshal_candidate(line) else { continue };
        if candidate.network_type() != rtc::ice::network_type::NetworkType::Tcp4
            || candidate.tcp_type() != TcpType::Passive { continue; }
        let Ok(ip) = candidate.address().parse::<std::net::Ipv4Addr>() else { continue };
        if candidate.port() == 0 || !seen.insert((ip, candidate.port())) { continue; }
        result.push(rtc::peer_connection::transport::RTCIceCandidateInit {
            candidate: format!("candidate:{line}"),
            ..Default::default()
        });
    }
    result
}

#[cfg(test)]
#[test]
fn passive_tcp_candidates_ignore_active_udp_and_duplicate_endpoints() {
    let answer = concat!(
        "a=candidate:1 1 TCP 123 192.0.2.1 443 typ host tcptype passive\r\n",
        "a=candidate:2 1 tcp 122 192.0.2.1 443 typ host tcptype passive\r\n",
        "a=candidate:3 1 tcp 123 192.0.2.1 9 typ host tcptype active\r\n",
        "a=candidate:4 1 udp 123 192.0.2.2 9999 typ host\r\n",
        "a=candidate:5 1 tcp 123 192.0.2.3 8443 typ host tcptype passive\r\n"
    );
    let candidates=passive_tcp_candidates(answer);
    assert_eq!(candidates.len(),2);
    assert!(candidates.iter().all(|c| c.candidate.contains("tcptype passive")));
}

async fn connect_rtc_call(
    provider: &ChatGpt,
    id: &str,
    voice: &str,
    thread: &str,
    instructions: &str,
    claim_call_id: Option<&str>,
    auth: &Value,
    meter: Option<&Arc<Meter>>,
    capture_owner: Option<u32>,
    latency_trace: u64,
    t0: Instant,
) -> Result<ConnectedRtc, String> {
    if capture_owner.is_some() && capture_owner != jarvis_station::lite_capture::owner() {
        return Err("Штатный тракт микрофонов остановлен".into());
    }
    let network = (provider.services)("network".into(), json!({})).await?;
    if let Some(error) = network["error"].as_str() {
        return Err(error.into());
    }
    let (peer, peer_source) = match provider.take_standby(&network) {
        Some(peer) => (peer, "standby"),
        None => (StandbyPeer::build(&provider.services, network.clone()).await?, "cold"),
    };
    let t_peer = t0.elapsed();
    let mut peer = peer;
    let StandbyInner {
        runtime,
        tcp_only,
        pc,
        track,
        dc,
        offer,
        handler,
        mut conn_rx,
        stop,
        stop_rx: receiver,
        ..
    } = peer.0.take().unwrap();
    let guard = Guard(Some(pc.clone()));
    let latency = handler.latency.clone();
    {
        let mut d = latency.lock().unwrap();
        d.trace = latency_trace;
        d.native = capture_owner.is_some();
        d.opened = Some(t0);
    }
    if let Some(claim_id) = claim_call_id {
        handler.claim(claim_id.to_owned());
    } else {
        handler.track.store(true, Ordering::SeqCst);
    }
    if let Some(m) = meter {
        *handler.meter.lock().unwrap() = Some(m.clone());
    }
    runtime.arm();
    let access = auth["access"].as_str().ok_or("Нет токена")?;
    let account = auth["account"].as_str().ok_or("Нет аккаунта")?;
    let client = provider.client_for(&network)?;
    let send = |model| {
        let session = json!({
            "model": model,
            "instructions": instructions,
            "audio": {"output": {"voice": voice}},
            "delegation": {"type": "client"},
            "initial_items": [{"type": "message", "role": "developer", "content": [{"type": "input_text", "text": instructions}]}]
        });
        client
            .post(&provider.call_url)
            .bearer_auth(access)
            .header("ChatGPT-Account-ID", account)
            .header("OpenAI-Alpha", "quicksilver=v2")
            .header("session-id", thread)
            .header("thread-id", thread)
            .header("x-session-id", id)
            .header("originator", "codex_cli_rs")
            .json(&json!({"sdp": offer, "session": session}))
            .send()
    };
    let mut requested_model = LIVE_11;
    let mut response = send(requested_model).await.map_err(|e| {
        let detail = super::net_error("Не создать звонок ChatGPT", &e);
        eprintln!("chatgpt_voice_connect stage=signaling outcome=network_error proxy={} tcp_only={tcp_only}", runtime.proxied());
        detail
    })?;
    if matches!(response.status().as_u16(), 400 | 404 | 422) {
        let status = response.status();
        if !rejected_model(response).await {
            return Err(format!("ChatGPT отклонил голос {voice} или параметры звонка ({status})"));
        }
        requested_model = LIVE_1;
        response = send(requested_model).await.map_err(|e| {
            eprintln!("chatgpt_voice_connect stage=signaling_fallback outcome=network_error proxy={} tcp_only={tcp_only}", runtime.proxied());
            super::net_error("Не создать резервный звонок ChatGPT", &e)
        })?;
    }
    let status = response.status();
    if !status.is_success() {
        let error = super::account_error::rejected(response).await;
        if let Some(m) = meter
            && super::account_error::Failure::parse(&error).is_some_and(|f| f.reason == "limit")
        {
            m.limit();
            m.finish_background();
        }
        return Err(error);
    }
    let answer = response.text().await.map_err(|_| "Нет ответа SDP")?;
    if answer.len() > 1024 * 1024 {
        return Err("Слишком большой SDP".into());
    }
    let t_http = t0.elapsed();
    let (tcp_candidates, udp_candidates) = candidate_counts(&answer);
    eprintln!("chatgpt_voice_connect stage=signaling outcome=ok proxy={} tcp_only={tcp_only} tcp_candidates={tcp_candidates} udp_candidates={udp_candidates}", runtime.proxied());
    let passive_candidates = if tcp_only { passive_tcp_candidates(&answer) } else { Vec::new() };
    if tcp_only && passive_candidates.is_empty() {
        return Err("VPN не поддерживает UDP, а ChatGPT не предложил подходящий пассивный TCP ICE".into());
    }
    let bitrate = audio_bitrate(&answer);
    if claim_call_id.is_some() {
        eprintln!(
            "ChatGPT: Opus, микрофон 16 кГц моно, целевой битрейт {} кбит/с, ответ 48 кГц",
            bitrate / 1000
        );
    }
    pc.set_remote_description(RTCSessionDescription::answer(answer).map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?;
    for candidate in passive_candidates {
        pc.add_ice_candidate(candidate).await.map_err(|_| "[rtc_ice_dtls] Не удалось активировать TCP ICE".to_string())?;
    }
    let connected = tokio::time::timeout(Duration::from_secs(12), async {
        let state = *conn_rx
            .wait_for(|&s| s != 0)
            .await
            .map_err(|_| "Канал ChatGPT закрылся".to_string())?;
        if state == 1 {
            Ok(())
        } else {
            Err("Канал ChatGPT закрылся".to_string())
        }
    }).await;
    let (attempts, successes, failures, timeouts) = runtime.tcp_diagnostics();
    let outcome = match &connected { Ok(Ok(())) => "ok", Ok(Err(_)) => "closed", Err(_) => "timeout" };
    eprintln!("chatgpt_voice_connect stage=ice_dtls outcome={outcome} proxy={} tcp_only={tcp_only} socks_attempts={attempts} socks_successes={successes} socks_failures={failures} socks_timeouts={timeouts}", runtime.proxied());
    if !matches!(&connected, Ok(Ok(()))) {
        if runtime.proxied() && tcp_only && attempts > 0 && successes == 0 && failures + timeouts == attempts {
            return Err("ошибка VPN-прокси: не удалось открыть TCP ICE через SOCKS".into());
        }
        return Err("[rtc_ice_dtls] Голосовой канал ChatGPT не установился".into());
    }
    let t_dtls = t0.elapsed();
    let tag = if claim_call_id.is_some() { "ChatGPT" } else { "ChatGPT (STT)" };
    eprintln!(
        "{tag}: open breakdown: peer={}ms ({peer_source}) http={}ms dtls={}ms total={}ms",
        t_peer.as_millis(),
        (t_http - t_peer).as_millis(),
        (t_dtls - t_http).as_millis(),
        t_dtls.as_millis()
    );
    Ok(ConnectedRtc {
        requested_model,
        pc,
        track,
        dc,
        bitrate,
        guard,
        t_dtls,
        stop,
        receiver,
        latency,
    })
}

impl RtcVoice {
    pub async fn transcribe(provider: &ChatGpt, params: &Value) -> Result<Value, String> {
        let audio_b64 = params["audio"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Пустые данные аудио")?;
        let raw = B64
            .decode(audio_b64)
            .map_err(|_| "Некорректные данные аудио base64".to_string())?;
        if raw.is_empty() || raw.len() > 4 * 1024 * 1024 {
            return Err("Размер голосового сообщения: от 1 байта до 4 МБ".into());
        }
        let fmt = params["format"].as_str().unwrap_or("ogg").trim().to_ascii_lowercase();
        let pcm16k = match fmt.as_str() {
            "ogg" | "oga" | "opus" => super::ogg::decode_ogg_opus_to_pcm16k(&raw)?,
            "wav" => super::ogg::decode_wav_to_pcm16k(&raw)?,
            _ => return Err("Подписка ChatGPT расшифровывает только OGG/Opus и WAV".into()),
        };

        let voice = selected_voice(&params["voice"]).unwrap_or("cove");
        let lang = params["language"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let mut instructions =
            String::from("Слушай аудио пользователя. Ответь одним коротким словом «ок». Ничего не делегируй.");
        if let Some(lang) = lang {
            instructions.push_str(&format!(" Язык речи пользователя: {lang}."));
        }

        static NEXT_TRANSCRIBE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let t0 = Instant::now();
        let seq = NEXT_TRANSCRIBE_ID.fetch_add(1, Ordering::Relaxed);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let fallback_id = format!("stt-{ts:x}-{seq}");
        let id = params["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .unwrap_or(&fallback_id);
        let auth = provider.token_available().await?;
        let scoped_thread = format!(
            "{}-{}",
            auth["_local_id"].as_str().unwrap_or("legacy"),
            id.chars().take(90).collect::<String>()
        );
        let mut conn = connect_rtc_call(
            provider,
            id,
            voice,
            &scoped_thread,
            &instructions,
            None,
            &auth,
            None,
            None,
            0,
            t0,
        )
        .await?;

        let overall = Duration::from_secs(((pcm16k.len() / 16000) as u64 + 25).clamp(25, 85));
        let audio_done = Arc::new(AtomicBool::new(false));
        let audio_done_at: Arc<Mutex<Option<Instant>>> = Arc::default();
        let mut feeder: Option<tokio::task::JoinHandle<()>> = None;

        let bitrate = conn.bitrate;
        let track = conn.track.clone();
        let receiver = conn.receiver.clone();
        let pcm_shared = Arc::new(pcm16k);

        let start_feeder = |feeder: &mut Option<tokio::task::JoinHandle<()>>| {
            if feeder.is_some() {
                return;
            }
            let track = track.clone();
            let mut receiver = receiver.clone();
            let pcm = pcm_shared.clone();
            let audio_done = audio_done.clone();
            let audio_done_at = audio_done_at.clone();
            *feeder = Some(tokio::spawn(async move {
                let Ok(mut encoder) = opus::Encoder::with_bitrate(bitrate) else {
                    audio_done.store(true, Ordering::Release);
                    *audio_done_at.lock().unwrap() = Some(Instant::now());
                    return;
                };
                let mut tick = tokio::time::interval(Duration::from_millis(20));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let silence = [0i16; 320];

                for _ in 0..10 {
                    tokio::select! {
                        _ = receiver.changed() => return,
                        _ = tick.tick() => {
                            let Ok(pkt) = encoder.encode(&silence) else { return };
                            if track.write_sample(AUDIO_SSRC, AUDIO_PAYLOAD, &rtc::media::Sample {
                                data: pkt.into(),
                                duration: Duration::from_millis(20),
                                ..rtc::media::Sample::new(Instant::now())
                            }, &[]).await.is_err() {
                                return;
                            }
                        }
                    }
                }

                let total_chunks = pcm.len().div_ceil(320);
                for idx in 0..total_chunks {
                    tokio::select! {
                        _ = receiver.changed() => return,
                        _ = tick.tick() => {
                            let start = idx * 320;
                            let end = (start + 320).min(pcm.len());
                            let mut frame = [0i16; 320];
                            frame[..end - start].copy_from_slice(&pcm[start..end]);
                            let Ok(pkt) = encoder.encode(&frame) else { return };
                            if track.write_sample(AUDIO_SSRC, AUDIO_PAYLOAD, &rtc::media::Sample {
                                data: pkt.into(),
                                duration: Duration::from_millis(20),
                                ..rtc::media::Sample::new(Instant::now())
                            }, &[]).await.is_err() {
                                return;
                            }
                        }
                    }
                }

                audio_done.store(true, Ordering::Release);
                *audio_done_at.lock().unwrap() = Some(Instant::now());

                loop {
                    tokio::select! {
                        _ = receiver.changed() => break,
                        _ = tick.tick() => {
                            let Ok(pkt) = encoder.encode(&silence) else { break };
                            if track.write_sample(AUDIO_SSRC, AUDIO_PAYLOAD, &rtc::media::Sample {
                                data: pkt.into(),
                                duration: Duration::from_millis(20),
                                ..rtc::media::Sample::new(Instant::now())
                            }, &[]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }));
        };

        let work = async {
            let mut dc_opened = false;
            let dc_deadline = tokio::time::sleep(Duration::from_secs(10));
            tokio::pin!(dc_deadline);
            let mut check = tokio::time::interval(Duration::from_millis(100));
            let mut transcript = String::new();
            let mut transcript_completed = false;
            let mut last_transcript_at: Option<Instant> = None;
            let mut response_started_at: Option<Instant> = None;
            let mut session_error: Option<String> = None;

            loop {
                tokio::select! {
                    biased;
                    _ = &mut dc_deadline, if !dc_opened => {
                        session_error = Some("Канал ChatGPT не открылся вовремя".into());
                        break;
                    }
                    _ = check.tick() => {
                        if let Some(done_at) = *audio_done_at.lock().unwrap() {
                            let has_text = !transcript.trim().is_empty();
                            if transcript_completed && has_text {
                                break;
                            }
                            if has_text && (
                                response_started_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(600))
                                || last_transcript_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(1600))
                            ) {
                                break;
                            }
                            if done_at.elapsed() >= Duration::from_secs(9) {
                                break;
                            }
                        }
                    }
                    event = conn.dc.poll() => match event {
                        Some(DataChannelEvent::OnOpen) => {
                            if !dc_opened {
                                dc_opened = true;
                                start_feeder(&mut feeder);
                            }
                        }
                        Some(DataChannelEvent::OnMessage(message)) => {
                            if !dc_opened {
                                dc_opened = true;
                                start_feeder(&mut feeder);
                            }
                            if message.data.len() > 4 * 1024 * 1024 {
                                break;
                            }
                            let Ok(ev) = serde_json::from_slice::<Value>(&message.data) else {
                                continue;
                            };
                            let kind = ev["type"].as_str().unwrap_or("");
                            match kind {
                                "session.input_transcript.delta"
                                | "input_transcript.delta"
                                | "conversation.item.input_audio_transcription.delta" => {
                                    let part = ev["delta"].as_str().or_else(|| ev["item"]["text"].as_str()).unwrap_or("");
                                    if !part.is_empty() {
                                        transcript.push_str(part);
                                        last_transcript_at = Some(Instant::now());
                                    }
                                }
                                "session.input_transcript.added"
                                | "input_transcript.added"
                                | "conversation.item.input_audio_transcription.completed" => {
                                    let text = ev["item"]["text"]
                                        .as_str()
                                        .or_else(|| ev["transcript"].as_str())
                                        .or_else(|| ev["delta"].as_str())
                                        .unwrap_or("")
                                        .trim();
                                    if !text.is_empty() {
                                        let cur = transcript.trim();
                                        if cur.is_empty() || text.starts_with(cur) {
                                            transcript = text.to_string();
                                        } else if !cur.ends_with(text) {
                                            transcript = format!("{cur} {text}");
                                        }
                                        last_transcript_at = Some(Instant::now());
                                    }
                                    if kind.ends_with(".completed") {
                                        transcript_completed = true;
                                        if audio_done.load(Ordering::Acquire) && !transcript.trim().is_empty() {
                                            break;
                                        }
                                    }
                                }
                                "session.output_transcript.delta"
                                | "output_transcript.delta"
                                | "session.output_transcript.added"
                                | "output_transcript.added"
                                | "response.done"
                                | "response.output_item.added"
                                | "response.created"
                                | "response.output_audio_transcript.delta" => {
                                    response_started_at.get_or_insert(Instant::now());
                                }
                                "session.closed" => break,
                                "error" => {
                                    let detail = ev["error"]["message"]
                                        .as_str()
                                        .or_else(|| ev["error"]["code"].as_str())
                                        .unwrap_or("Ошибка расшифровки речи ChatGPT");
                                    session_error = Some(detail.chars().take(240).collect());
                                    break;
                                }
                                _ => {}
                            }
                        }
                        Some(DataChannelEvent::OnClose) | None => break,
                        _ => {}
                    }
                }
            }

            if let Some(err) = session_error {
                return Err(err);
            }
            let clean = transcript.trim().to_string();
            if clean.is_empty() {
                Err("Речь не распознана (ChatGPT не вернул расшифровку)".into())
            } else {
                Ok(json!({"text": clean}))
            }
        };

        let result = tokio::time::timeout(overall, work)
            .await
            .unwrap_or_else(|_| Err("Время расшифровки через ChatGPT истекло".into()));

        let _ = conn.stop.send_replace(true);
        if let Some(f) = feeder.take() {
            f.abort();
            let _ = f.await;
        }
        conn.guard.0.take();
        let _ = conn.pc.close().await;
        result
    }

    #[cfg(test)]
    pub async fn open(provider: &ChatGpt, params: &Value) -> Result<Arc<Self>, String> {
        Self::open_auth(provider, params, provider.token().await?).await
    }

    pub async fn open_auth(provider: &ChatGpt, params: &Value, auth: Value) -> Result<Arc<Self>, String> {
        let t0 = Instant::now();
        let id = params["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .ok_or("Неверный ID звонка")?
            .to_string();
        let voice = selected_voice(&params["profile"]["voice"])?;
        let capture_owner = match params.get("station_capture_owner") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                u32::try_from(value.as_u64().ok_or_else(|| "Неверный владелец микрофона".to_string())?)
                    .map_err(|_| "Неверный владелец микрофона".to_string())?,
            ),
        };
        let instructions = params["instructions"].as_str().unwrap_or("");
        let thread = params["profile"]["thread"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .unwrap_or(&id);
        let scoped_thread = format!(
            "{}-{}",
            auth["_local_id"].as_str().unwrap_or("legacy"),
            thread.chars().take(90).collect::<String>()
        );
        let meter = Meter::new(provider.services.clone(), &auth, &id);
        let mut conn = connect_rtc_call(
            provider,
            &id,
            voice,
            &scoped_thread,
            instructions,
            Some(&id),
            &auth,
            Some(&meter),
            capture_owner,
            params["latency_trace"].as_u64().unwrap_or(0),
            t0,
        )
        .await?;
        meter.start();
        meter.background();
        let requested_model = conn.requested_model;
        let bitrate = conn.bitrate;
        let t_dtls = conn.t_dtls;
        let stop = conn.stop.clone();
        let latency = conn.latency.clone();
        let pc = conn.pc;
        let track = conn.track;
        let dc = conn.dc;
        let receiver = conn.receiver;
        let ssrc = AUDIO_SSRC;
        let (dc_tx,dc_state)=tokio::sync::watch::channel(0u8);
        let (ready_tx,session_ready)=tokio::sync::watch::channel(false);
        let pending=Arc::new(Mutex::new(Vec::<i16>::new()));let mut receiver_feed=receiver.clone();let feed=pending.clone();let services=provider.services.clone();let feed_id=id.clone();
        let feed_meter=meter.clone();
        let stop_feed = stop.clone();
        let (mic_report_tx, mut mic_reports) = tokio::sync::mpsc::channel(1);
        let feed_latency=latency.clone();
        let session_latency=latency.clone();
        let feeder=tokio::spawn(async move{
            let mut encoder=match opus::Encoder::with_bitrate(bitrate){Ok(e)=>e,Err(e)=>{emit(&services,&feed_id,"error",e.into()).await;return;}};
            let mut mic = if capture_owner.is_some() { super::mic::MicClock::native_catchup() } else { super::mic::MicClock::new() };
            let mut report_at = Instant::now();
            let mut sent_packets = 0u64;
            let mut capture_samples = 0usize;
            let mut padding_samples = 0usize;
            let mut rtp_energy=0u64;
            let mut rtp_peak=0u16;
            let mut rtp_quiet=0u64;
            let mut rtp_above_220=0u64;
            let mut tick=tokio::time::interval(Duration::from_millis(20));tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {tokio::select!{biased;_=receiver_feed.changed()=>break,_=tick.tick()=>{
                if capture_owner.is_some() && capture_owner != jarvis_station::lite_capture::owner() {
                    stop_feed.send_replace(true);
                    feed.lock().unwrap().clear();
                    emit(&services, &feed_id, "closed", Value::Null).await;
                    break;
                }
                let (pcm,captured)={let mut q=feed.lock().unwrap();let before=q.len();let (pcm,captured)=mic.take_with_count(&mut q);let after=q.len();
                    let mut d=feed_latency.lock().unwrap();d.mic_max=d.mic_max.max(before);d.mic_queue=after;d.mic_skipped+=before.saturating_sub(after+captured);d.mic_sent+=captured;d.report_mic(Instant::now());(pcm,captured)};
                let packet=match encoder.encode(&pcm){Ok(p)=>p,Err(_)=>break};
                if track.write_sample(ssrc,AUDIO_PAYLOAD,&rtc::media::Sample{data:packet.into(),duration:Duration::from_millis(20),..rtc::media::Sample::new(Instant::now())},&[]).await.is_err(){break;}
                feed_meter.sent(20);
                if capture_owner.is_some() {
                    sent_packets += 1;
                    capture_samples += captured;
                    padding_samples += pcm.len() - captured;
                    for &sample in &pcm {
                        let a=sample.unsigned_abs();
                        rtp_energy+=u64::from(a)*u64::from(a);
                        rtp_peak=rtp_peak.max(a);
                        rtp_quiet+=u64::from(a<=16);
                        rtp_above_220+=u64::from(a>220);
                    }
                    if report_at.elapsed() >= Duration::from_secs(1) {
                        if mic_report_tx.try_send((sent_packets, capture_samples, padding_samples)).is_ok() {
                            let samples=(capture_samples+padding_samples) as u64;
                            let rms=if samples==0{0}else{((rtp_energy as f64/samples as f64).sqrt()) as u64};
                            let trace=feed_latency.lock().unwrap().trace;
                            eprintln!("voice_latency trace={trace} mode=native stage=mic_rtp_level samples={samples} rms={rms} peak={rtp_peak} quiet_samples={rtp_quiet} above_220={rtp_above_220} capture_samples={capture_samples} padding_samples={padding_samples}");
                            (rtp_energy,rtp_peak,rtp_quiet,rtp_above_220)=(0,0,0,0);
                            report_at = Instant::now();
                            (sent_packets, capture_samples, padding_samples) = (0, 0, 0);
                        }
                    }
                }
            }}}
            if mic.skipped_zero_samples > 0 {
                eprintln!("ChatGPT: при разборе очереди пропущено {} нулевых отсчётов", mic.skipped_zero_samples);
            }
        });
        let mut events_stop=receiver.clone();let channel=dc.clone();let services=provider.services.clone();let event_id=id.clone();let event_auth=auth.clone();
        let event_meter=meter.clone();
        let reader=tokio::spawn(async move{
            let mut work=tokio::task::JoinSet::new();let mut seen=std::collections::HashSet::new();
            let mut event_types = std::collections::HashSet::new();
            let mut dc_opened=false;
            let mut logged_ready=false;
            let mut user_deltas=false;
            let dc_deadline=tokio::time::sleep(Duration::from_secs(10));
            tokio::pin!(dc_deadline);
            let mut reporting = capture_owner.is_some();
            loop{tokio::select!{
                biased;_=events_stop.changed()=>break,
                report=mic_reports.recv(),if reporting=>match report {
                    Some((packets, samples, padding))=>emit(&services,&event_id,"native_mic_uplink",json!([packets,samples,padding])).await,
                    None=>reporting=false,
                },
                _=work.join_next(),if !work.is_empty()=>{},
                _=&mut dc_deadline,if !dc_opened=>break,
                event=channel.poll()=>match event{
                    Some(DataChannelEvent::OnOpen)=>{
                        if !dc_opened {
                            dc_opened=true;
                            let _=dc_tx.send_replace(1);
                            eprintln!("ChatGPT: oai-events открыт через {}ms после DTLS ({}ms всего)",t0.elapsed().saturating_sub(t_dtls).as_millis(),t0.elapsed().as_millis());
                        }
                    },
                    Some(DataChannelEvent::OnMessage(message))=>{
                        if !dc_opened {
                            dc_opened=true;
                            let _=dc_tx.send_replace(1);
                        }
                        if message.data.len()>4*1024*1024{break;}let Ok(event)=serde_json::from_slice::<Value>(&message.data)else{continue;};let _=ready_tx.send_replace(true);let kind=event["type"].as_str().unwrap_or("");let text=event["item"]["text"].as_str().or_else(||event["delta"].as_str()).unwrap_or("");
                        if capture_owner.is_some() {
                            // Log every semantic boundary (rather than only the first occurrence).
                            // Only fixed classifications; no transcript, payload or remote identifier.
                            let boundary = match kind {
                                "input_audio_buffer.speech_started"|"session.input_audio.speech_started"=>"speech_started",
                                "input_audio_buffer.speech_stopped"|"session.input_audio.speech_stopped"=>"speech_stopped",
                                "response.created"|"response.started"|"session.response.created"|"session.response.started"=>"response_started",
                                "response.done"|"response.completed"|"response.cancelled"|"session.response.completed"|"session.response.done"|"session.response.cancelled"|"response.failed"|"response.incomplete"|"session.response.failed"|"session.response.incomplete"=>"response_finished",
                                "output_audio_buffer.started"|"session.output_audio.started"=>"output_started",
                                "output_audio_buffer.stopped"|"session.output_audio.stopped"=>"output_stopped",
                                "output_audio_buffer.cleared"=>"output_cleared",
                                "input_transcript.added"|"session.input_transcript.added"|"conversation.item.input_audio_transcription.completed"=>"input_transcript_complete",
                                "session.closed"=>"closed",
                                _=>"",
                            };
                            if !boundary.is_empty() {
                                let d=latency.lock().unwrap();
                                eprintln!("voice_latency trace={} mode=native stage=rtc_boundary elapsed_ms={} kind={boundary}",d.trace,t0.elapsed().as_millis());
                            }
                            // Only protocol event names, never payload, IDs, transcripts, or search terms.
                            if kind.len() <= 80 && !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_')
                                && ["session.", "response.", "delegation.", "input_audio_buffer.", "output_audio_buffer.", "input_transcript.", "output_transcript."].iter().any(|prefix| kind.starts_with(prefix))
                                && event_types.len() < 128 && event_types.insert(kind.to_owned())
                            {
                                eprintln!("native_rtc_event type={kind}");
                            }
                        }
                        match kind {
                            "session.started"|"session.created"|"session.updated"=>{
                                if !logged_ready && matches!(kind, "session.started" | "session.created") {
                                    logged_ready = true;
                                    eprintln!("ChatGPT: сессия готова ({kind}) через {}ms", t0.elapsed().as_millis());
                                }
                                if let Some(model)=event["session"]["model"].as_str().filter(|model|model.starts_with("gpt-live-") && model.len()<=80 && model.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'-'|b'.'|b'_'))){
                                    emit(&services,&event_id,"model",model.into()).await;
                                }
                            },
                            "input_audio_buffer.speech_started"|"session.input_audio.speech_started"=>emit(&services,&event_id,"speech_started",Value::Null).await,
                            "input_audio_buffer.speech_stopped"|"session.input_audio.speech_stopped"=>{latency.lock().unwrap().stop();emit(&services,&event_id,"speech_stopped",Value::Null).await;},
                            "response.created"|"response.started"|"session.response.created"|"session.response.started"=>{latency.lock().unwrap().mark("provider_response_start");emit(&services,&event_id,"response_started",Value::Null).await;},
                            "response.done"|"response.completed"|"response.cancelled"|"session.response.completed"|"session.response.done"|"session.response.cancelled"=>{
                                emit(&services,&event_id,"response_finished",Value::Null).await;
                                if capture_owner.is_some() && matches!(event["response"]["status"].as_str(), Some("failed"|"incomplete")) {
                                    emit(&services,&event_id,"native_result_failed",Value::Null).await;
                                }
                            },
                            "response.failed"|"response.incomplete"|"session.response.failed"|"session.response.incomplete"=>{
                                emit(&services,&event_id,"response_finished",Value::Null).await;
                                if capture_owner.is_some() { emit(&services,&event_id,"native_result_failed",Value::Null).await; }
                            },
                            "output_audio_buffer.started"|"session.output_audio.started"=>{latency.lock().unwrap().mark("provider_output_start");emit(&services,&event_id,"output_started",Value::Null).await;},
                            "input_transcript.added"|"session.input_transcript.added"|"conversation.item.input_audio_transcription.completed"=>{
                                latency.lock().unwrap().transcript();
                                emit(&services,&event_id,"input_transcript_complete",Value::Null).await;
                                let final_text = event["item"]["text"].as_str().or_else(||event["transcript"].as_str()).or_else(||event["delta"].as_str()).unwrap_or("");
                                if user_deltas || kind.starts_with("conversation.") {
                                    emit_user_final(&services,&event_id,final_text).await;
                                } else if !final_text.is_empty() {
                                    emit(&services,&event_id,"user",final_text.into()).await;
                                }
                            },
                            "session.input_transcript.delta"|"input_transcript.delta"=>{user_deltas=true;emit(&services,&event_id,"user",text.into()).await},
                            "session.output_transcript.delta"|"output_transcript.delta"|"output_transcript.added"|"session.output_transcript.added"=>emit(&services,&event_id,"bot",text.into()).await,
                            "delegation.created"|"session.delegation.created"=>{
                                let item=event.get("item").or_else(|| event.get("delegation")).unwrap_or(&event);
                                let task=item["content"].as_str().or_else(||item["task"].as_str()).map(str::to_owned)
                                    .unwrap_or_else(|| item["content"].as_array().into_iter().flatten().filter_map(|v|v["text"].as_str()).collect::<String>());
                                let delegation=item["id"].as_str().or_else(||item["delegation_item_id"].as_str()).or_else(||event["delegation_item_id"].as_str()).unwrap_or("").to_string();
                                if task.is_empty() || delegation.is_empty() {
                                    if capture_owner.is_some() {
                                        eprintln!("native_tool_invalid_envelope");
                                        emit(&services,&event_id,"native_result_failed",Value::Null).await;
                                    }
                                    continue;
                                }
                                if !seen.insert(delegation.clone()){continue;}
                                if seen.len()>1024 || work.len()>=8{
                                    if capture_owner.is_some() {
                                        eprintln!("native_tool_capacity_exceeded");
                                        emit(&services,&event_id,"native_result_failed",Value::Null).await;
                                        continue;
                                    }
                                    break;
                                }
                                let services=services.clone();let id=event_id.clone();let dc=channel.clone();emit(&services,&id,"working",json!(1)).await;
                                work.spawn(async move {
                                    let started = Instant::now();
                                    // The core applies its own deadline; leave time to send its error back.
                                    let limit = if capture_owner.is_some() { 80 } else { 45 };
                                    let answer=tokio::time::timeout(Duration::from_secs(limit),(services)("voice.brain".into(),json!({"id":id,"task":task}))).await;
                                    let (text, outcome) = match answer {
                                        Ok(Ok(value)) if value.as_str().is_some_and(|s| !s.trim().is_empty()) => (value.as_str().unwrap().to_owned(), "ok"),
                                        Ok(Ok(_)) => ("Не удалось получить ответ от инструмента.".into(), "empty"),
                                        Ok(Err(_)) => ("Не удалось выполнить запрос. Сообщи пользователю об ошибке.".into(), "error"),
                                        Err(_) => ("Не удалось дождаться результата инструмента. Сообщи пользователю об ошибке.".into(), "timeout"),
                                    };
                                    let mut delivered = true;
                                    for chunk in chunks(&text,500) {
                                        if dc.send_text(&json!({"type":"delegation.context.append","delegation_item_id":delegation,"channel":"speakable","content":[{"type":"input_text","text":chunk}]}).to_string()).await.is_err(){
                                            delivered=false;
                                            break;
                                        }
                                    }
                                    if capture_owner.is_some() {
                                        eprintln!("native_tool_finished outcome={outcome} delivered={delivered} elapsed_ms={}", started.elapsed().as_millis());
                                    }
                                    emit(&services,&id,"working",json!(-1)).await;
                                    if !delivered && capture_owner.is_some() {
                                        emit(&services,&id,"native_result_failed",Value::Null).await;
                                    }
                                });
                            },
                            "session.closed"=>break,
                            "error"=>{
                                let detail=event["error"]["message"].as_str().or_else(||event["error"]["code"].as_str()).unwrap_or("Ошибка голосовой сессии ChatGPT");
                                emit(&services,&event_id,"error",json!(detail.chars().take(240).collect::<String>())).await;
                                if let Some(f)=super::account_error::classify(0,&event,60){
                                    if f.reason=="limit"{event_meter.limit();}
                                    let _=(services)("accounts.failover".into(),json!({"before":event_auth,"reason":f.reason,"retry_s":f.retry,"scope":"voice","tried":[event_auth["_local_id"]]})).await;
                                    break;
                                }
                            },_=>{},
                        }
                    },Some(DataChannelEvent::OnClose)|None=>break,_=>{},
                }
            }}event_meter.finish_background();let _=dc_tx.send_replace(2);let _=ready_tx.send_replace(true);emit(&services,&event_id,"closed",Value::Null).await;
        });
        conn.guard.0.take();Ok(Arc::new(Self{id,requested_model,meter,pc,dc,dc_state,session_ready,pending,overflow_samples:AtomicUsize::default(),stop,tasks:Mutex::new(vec![feeder,reader]),latency:session_latency}))
    }
    pub fn feed(&self,data:&str)->Result<(),String>{
        if data.len()>256*1024{return Err("Слишком большой кадр микрофона".into());}let bytes=B64.decode(data).map_err(|_|"Неверный PCM")?;if bytes.len()%2!=0{return Err("Неверный PCM".into());}
        let mut queue = self.pending.lock().unwrap();
        if *self.stop.borrow() { return Err("Голосовой тракт уже закрыт".into()); }
        let mut d=self.latency.lock().unwrap();
        let received=bytes.len()/2;
        d.mic_received+=received;
        let remaining = (20 * 16_000usize).saturating_sub(queue.len());
        let accepted=received.min(remaining);
        let dropped=received-accepted;
        if dropped > 0 { self.overflow_samples.fetch_add(dropped, Ordering::Relaxed); d.mic_overflow+=dropped; }
        queue.extend(bytes.chunks_exact(2).take(remaining).map(|b| i16::from_le_bytes([b[0], b[1]])));
        d.mic_max=d.mic_max.max(queue.len());
        if d.native && queue.len()>160000 { d.mic_skipped+=super::mic::compact_native_queue(&mut queue); }
        let limit=if d.native { 160000 } else { 20*16_000usize };
        if queue.len()>limit {
            let count=queue.len()-limit;
            queue.drain(..count);
            self.overflow_samples.fetch_add(count,Ordering::Relaxed);
            d.mic_overflow+=count;
        }
        d.mic_queue=queue.len();Ok(())
    }
    pub async fn say(&self,text:&str)->Result<(),String>{
        let mut dc_state=self.dc_state.clone();
        let ready={
            let state=tokio::time::timeout(Duration::from_secs(10),dc_state.wait_for(|&s|s!=0)).await
                .map_err(|_|"Канал ChatGPT не открылся вовремя".to_string())?
                .map_err(|_|"Канал ChatGPT закрылся".to_string())?;
            *state
        };
        if ready!=1{return Err("Канал ChatGPT закрылся".into());}
        let mut session_ready = self.session_ready.clone();
        let _ = tokio::time::timeout(Duration::from_millis(800), session_ready.wait_for(|&r| r)).await;
        if *self.dc_state.borrow() != 1 {
            return Err("Канал ChatGPT закрылся".into());
        }
        for part in chunks(text,500){self.dc.send_text(&json!({"type":"session.context.append","channel":"speakable","content":[{"type":"input_text","text":part}]}).to_string()).await.map_err(|e|e.to_string())?;}
        Ok(())
    }
    pub async fn close(&self){
        let dropped = self.overflow_samples.swap(0, Ordering::Relaxed);
        if dropped > 0 { eprintln!("ChatGPT: переполнение очереди RTP, пропущено {dropped} отсчётов микрофона"); }
        self.stop.send_replace(true);self.pending.lock().unwrap().clear();self.meter.finish();self.meter.flush().await;let _=self.pc.close().await;let tasks=std::mem::take(&mut*self.tasks.lock().unwrap());for task in tasks{task.abort();let _=task.await;}}
}
impl Drop for RtcVoice{fn drop(&mut self){self.meter.finish_background();self.stop.send_replace(true);for task in self.tasks.lock().unwrap().drain(..){task.abort();}let pc=self.pc.clone();if let Ok(rt)=tokio::runtime::Handle::try_current(){rt.spawn(async move{let _=pc.close().await;});}}}
fn chunks(text:&str,max:usize)->Vec<&str>{let mut result=vec![];let mut rest=text;while !rest.is_empty(){let mut end=rest.len().min(max);while !rest.is_char_boundary(end){end-=1;}if end==0{end=rest.chars().next().unwrap().len_utf8();}result.push(&rest[..end]);rest=&rest[end..];}result}
#[cfg(test)]mod tests;
