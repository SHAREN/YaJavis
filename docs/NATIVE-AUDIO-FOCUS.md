# Experimental native audio focus (fork)

The ordinary Jarvis dialog and PCM/ALSA playback remain unchanged. The independent experimental focus worker requests a VOICE descriptor in DIALOG_CHANNEL from the local mediad service (observed loopback port 9906 on Lite 1). The normal music-plugin ducking loop is retained. No Alice VoiceInput, native Opus player, master volume change or global CurrentFocusedChannel command is used.

## Status and enablement

Disabled by default: create an empty file named `experimental-native-audio-focus` in the Jarvis data directory and restart Jarvis **only on a test device**. Remove the file to disable and release any outstanding lease; restart to re-enable if it was absent on boot. This is a draft integration, not a validated firmware contract. The protobuf schema and listening service were inspected, but the firmware's interpretation of a new descriptor, acceptance of direct QuasarMessage framing and whether focus is scoped to the descriptor/connection have not been proven on hardware. Do not enable in production until they are verified.

## Lifecycle

- A separate worker detects the existing dialog's active state and stable wake identity. It makes one bounded attempt per turn, never on a Jarvis alarm or an already aborted turn.
- Request: MediaRequest (QuasarMessage field 8), descriptor field 22, type VOICE (2), channel DIALOG_CHANNEL (1), unique player ID, TakeAudioFocus field 8.
- Confirmation: AudioClientEvent (field 127), FOCUS_CHANGED (6), matching descriptor and explicit HasAudioFocus (17). Unknown or mismatched events are not accepted as a grant.
- Release: FreeAudioFocus (field 7), same descriptor and same connection. Attempt on stop, normal end, error, timeout, lost/revoked focus, disabled marker or worker termination. No forced channel switching, no repeated acquisition within the same turn after denial/revocation.
- A disconnected or crashed client cannot guarantee server-side release; native disconnect cleanup and native alarm priority must be tested separately.
- Logs: `native_audio_focus event=request_sent/granted/unconfirmed/denied_or_revoked/connection_lost/unavailable/release_sent`. A successful write is not evidence that the volume was restored.

## Acceptance checklist

1. Confirm real mediad recognizes the descriptor and emits a matching focus acknowledgment; record only safe metadata.
2. With native Yandex Music playing, verify audible attenuation without pausing playback or changing Master; verify original volume returns on normal end, stop, provider error and timeout.
3. Verify other channels (especially native alarm/timer and Bluetooth) retain the firmware's correct priority. A revoked focus must never be forcibly reacquired.
4. Test disconnect/crash recovery and a subsequent conversation, no music and absent/unsupported mediad, wake interrupt, and no stock Alice session.
5. Compare ordinary PCM playback and microphone behavior before/after. Only enable by default after all hardware checks pass.

Mock TCP tests exercise wire fields, matching identity, fragmentation, release, no confirmation and revocation without retry. They do not establish native media behavior.
