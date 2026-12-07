# Stock wake word research — 2026-12-06

Scope: Lite 1 (station-micro), ordinary Jarvis dialog and PCM player, no concurrent Alice voice session. This records findings, not a released feature.

## A. Native callback / session suppression

On the target's maind binary (SHA-256 2dad0ffc61ba73d15ea813b754d7a56866d0477c321dcad9138b8d06e14ddbf1), strings confirm ActivationSpotterCapability, enableOnActivationPhraseSpotted, phraseSpotterActivationBlocked, exclusiveCustomActivationSpotter, and log messages for blocked activations. None establishes a supported runtime control or its semantics. The selected keys were not found in the inspected stock quasar.cfg/spotter.json. Do not toggle them by guess or apply a blanket Alice BLOCK/CANCEL_DIALOG: native wake and quick commands may be affected. The passive observer received three initial metadata messages and no callback. The separate active subscription probe is built and has four mock tests; no live callback has been confirmed. No new firmware setting has been applied.

## B. Independent native model execution (new, promising alternative)

This still uses original Yandex models and library, but does not depend on the stock assistant's wake event. Pulsar demonstrates it on Lite 1:
- [Lite hardware and tests](https://github.com/Morvex885/pulsar/blob/df2cc5a960b2fdaba81e3e426b1ecd8a074e5e19/docs/lite.md): native VQE yandexmicro, 4 mic + 2 reference channels at 48 kHz, output blocks 512 at 16 kHz. Alice model uses omni(6) and main_mic_sync(2). Contributor reported two confirmed Alice hits on synthetic six-channel input and actual HA dialog. Yandex live voice and native echo cancellation during playback were not verified in the original Lite contribution.
- [Engine and channel mapping](https://github.com/Morvex885/pulsar/blob/df2cc5a960b2fdaba81e3e426b1ecd8a074e5e19/satellite/crates/pulsar-audio/src/engine/mod.rs), [library ABI](https://github.com/Morvex885/pulsar/blob/df2cc5a960b2fdaba81e3e426b1ecd8a074e5e19/satellite/crates/pulsar-audio/src/engine/ffi.rs), [voice/pre-roll observations](https://github.com/Morvex885/pulsar/blob/df2cc5a960b2fdaba81e3e426b1ecd8a074e5e19/docs/voice.md).
- Pulsar replaces the stock daemon, which we do NOT intend to do. Pulsar is AGPL-3.0 and Jarvis is MIT; do not copy implementation into the MIT project without resolving license obligations. Use documented ABI facts and existing own implementation.
- [Firmware research](https://hackalice.me/internals/voice/): local activation, command and counteractivation are distinct; stock cloud request and earcon are subsequent. Stock custom activation configuration is not proof of standalone callback routing.

### Actual test on Lite 1 (2026-12-06)

All nine inspected native spotter symbol names present in libyandex_evil.so: conf_read, conf_native_sample_rate, conf_get_required_channel_count, create_multichannel, submit_raw_data, get_next_event, get_current_phrase, get_unhandled_nbytes, destroy (with spotter_ prefixes).

Existing installed Jarvis spotcmd, which already loads firmware library in a separate process, was invoked with each factory activation model directory, first with EOF, then one second of synthetic zero PCM. No live microphone or conversation data were recorded.

| Model | Initialization | Zero PCM | Reported inputs |
|---|---|---|---|
| activation/alisa | exit 0 | exit 0, no HIT | 16000 Hz, 2 channels |
| activation/yandex | exit 0 | exit 0, no HIT | 16000 Hz, 2 channels |

Both printed a missing multiflags.txt INFO message, followed by ready; no fatal error. Both are chen14 models. This is **model loading and negative-input smoke test only**, not a positive detection or sensitivity result. Existing spotcmd duplicates mono into each requested input; this is not equivalent to the original multichannel wake path.

Live VQE tap channel metadata already contains kinds 6, 9, 8, 2 (index 0, blocks 512) as well as kinds 1 (indices 0–3) and 4 (indices 0–1). Thus the Alice channels reported by Pulsar (6:0 and 2:0) are observed on the target without opening a second ALSA capture. Need query the required channel types for each model, especially Yandex, before implementing the final layout. Ordinary mic socket remains mono and is not sufficient for faithful independent wake detection.

Jarvis health remained ready, mic true, same installed 0.10.31-native version and boot ID after tests. No firmware, service, network or configuration was changed.

## Decision and next test gates

1. Investigate both A and B. B is currently better evidenced; native callback still an open question. Do not label B a stock callback implementation.
2. Develop a separate, bounded multichannel feed for the independent detector, using synchronized existing VQE outputs, without altering the ordinary mono mic or speaker path. Use actual channel requirements, not duplicated mono, and preserve mute, bounded queues and pre-roll. Validate on synthetic recordings and then real near/far speech. No uploading voice samples to third parties.
3. Prevent the original assistant from reacting to the same word. A possible reversible configuration for B is assigning a different activation word to stock Alice (e.g. stock Yandex / Jarvis Alice, or vice versa) through its normal settings. That is a hypothesis, permits Alice on the other word, and is not full stock suppression. It must not be silently presented as such. For full suppression find a supported way to disable only the stock activation handler; if unavailable, keep the experimental option off and report the limitation.
4. Native counteractivation and online validation may change sensitivity/false-positive behavior; compare the independent detector with stock on the same distances, volumes and noise, and measure false activations.
5. Keep standard Jarvis conversation, VPN, diagnostic collection and separate Audio Focus feature untouched. Do not install full Pulsar or replace maind. No production enablement before positive detection, single-session evidence, normal native quick commands and recovery.

Current status: successful native model initialization, synthetic silence test, and actual availability of Alice model VQE channels. Live subscription, positive wake recognition and exclusive wake routing remain unverified.
