# Stock wake-word integration — research stage

Target: select Jarvis, Alice or Yandex as the wake word, but always start the usual Jarvis dialog with its standard PCM/ALSA output. Do not open or hold a parallel Alice VoiceInput session. Native audio focus is independent (issue #2 — native music ducking).

## Verified and unverified

The Lite 1 firmware contains the original Alice and Yandex models. The protobuf definitions contain Remoting.SpotterCapabilityListenerMethod (field 15), ON_PHRASE_SPOTTED (method 2), spotter_type (field 2) and spotted_phrase (field 3). ActivationSpotterCapability is present in firmware symbols. Existing Jarvis uses local Quasar IPC on port 9875 for Alice commands and capability subscriptions. A previous passive observer connected successfully, but no wake callback was observed; this does not establish a working subscription.

The candidate subscription in scripts/native-wake-probe requests only add-listener (Remoting field 20) for ActivationSpotterCapability. It has not been verified against live callbacks. Actual callback identity/encoding and the supported method of preventing the stock dialog are not yet known. The probe never activates Jarvis, changes the selected firmware model, cancels Alice or changes firmware settings. It is not installed or started by Jarvis.

## Diagnostic tool

Build from the script directory with Go (Linux ARM64: GOOS=linux GOARCH=arm64 CGO_ENABLED=0 go build -o native-wake-probe main.go). Run tests with go test main.go main_test.go. Run the resulting probe on a supported test station for a bounded observation window with -seconds 60. It prints only subscription status and timestamped allowlisted wake events. It never saves raw IPC frames, transcripts or audio. The loopback endpoint is fixed. A successful mock test does not prove the candidate firmware subscription works.

## Integration acceptance gate

1. Verify the actual live callback for each selected stock word. Confirm that activation is observable locally before any stock VoiceInput.
2. Discover and test a supported independent activation-only mode: keep the native detector running, prevent stock dialog/earcons, retain normal mute and native quick commands. Do not assume BLOCK or CANCEL_DIALOG has these semantics.
3. Integrate the event into the existing Jarvis wake lifecycle with pre-roll and deduplication. The existing watch_alice handler currently stops Jarvis on a stock wake; do not enable forwarding without reconciling this behavior. Model selection must be reflected accurately in the UI (firmware normally loads one selected activation model).
4. Test normal/distant/quiet speech, immediate follow-on speech, duplicate activation, hardware mute, offline detection, interruption, fallback and no concurrent Alice session. Check no extra earcons, ordinary PCM playback, and unchanged VPN.
5. Until gates 1–2 are passed, keep the existing Jarvis wake word and do not offer an active stock-word setting.

Reference: https://hackalice.me/internals/voice/ (community firmware research, including the native model format and activation lifecycle).
