# Standard voice diagnostics (fork)

The main branch uses the upstream Jarvis wake-word detector, normal conversation lifecycle and standard speaker player. It does not open or take over a stock Alice voice session. The experimental Alice integration is maintained separately. Standard provider WebRTC/Opus encoding is unchanged; the experimental native firmware Opus player is not used.

## Metadata only

During a conversation the diagnostic events `voice_latency` record:
- wake and connection timing, raw microphone RMS/peak and threshold counts, local activity/mute, post-gain core feed and queue depth;
- samples drained from the core queue, actual RTP feeder PCM, compressed packet counts/bytes, catch-up trim and queue depth;
- known protocol boundaries and transcript fragment lengths, not transcript content; a fragment is not necessarily a completed utterance;
- received/enqueued/dropped PCM, output level, playback-loop timing, samples accepted by the standard player, mute/write failures and interruption reasons.

A local numeric trace correlates ChatGPT core/provider records. The engine uses trace 0 before a session exists or for providers without a correlation ID. Reported timestamps and counters are diagnostic observations; a successful player write does not prove sound was audible.

The optional `scripts/voice-diag.sh` collector is independent of experimental integrations. Install it at `/data/opt/jarvisd/voice-diag/voice-diag.sh` (mode 0700), then use `start`, `status`, or `stop`. Use the deployment's normal startup hook if persistence across reboot is desired. It keeps four 256 KiB rotated metadata files, polls ALSA and mixer while active, and stops persistent writes below a 25 MiB free-space floor. The original conversation log is not copied. No audio, transcript bodies, account credentials or VPN endpoints are stored by this collector. It does not configure or restart VPN or firmware services.

Use the same microphone distance and speaking volume when comparing before/after wake behavior. Verify actual audible playback separately; logs are not an acoustic test.
