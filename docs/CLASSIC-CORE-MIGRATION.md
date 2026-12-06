# Migration from experimental native voice to classic Jarvis

Status on 2026-12-06: classic 0.10.32 successfully installed and started on the Lite 1 test station. This is a completed core migration, not completed stock wake-word routing.

## Build and verification

- Core source commit 85cd1434417e0bd11e5be3e3ac02e1846253c140 (ordinary 0.10.32, voice diagnostics, latest VPN regional availability UI and migration).
- Tests: 364 passed, web panel and ARM64 binary built.
- Core SHA-256: 2f7ce8e14f07cd92155d53115453eb09bcfde0f6e6c95d95628ab487794b8fef (8875328 bytes).
- The installed native core was 0.10.31-native, SHA-256 cc48d098f6ca6b5d5d0137803cbc70a3c23df9ae62b0ee206e0e69610347880f; exact rollback artifact verified on the development PC.
- VPN 0.3.7-xhttp.7 binary SHA-256 06a47fad4278e4a7d196169c30941b496334994f709485bf39a22289ee8efe5b, manifest SHA-256 8b30ab095689ec6ba4cdda0a3e5bea81e45ee47b1b687969621733750dd682cc, unchanged.

## Maintenance procedure

Keep source scripts in the tracked scripts directory, not in the generated build directory. CodexPro's default generated-output write restrictions remain unchanged. Use the normal authenticated web upload where available; for owner-authorized local maintenance, the existing supervisor also supports its pending-image protocol. The source helper stage-local-core-update.sh prepares a candidate for this supervisor; it does not modify firmware or the bridge, access passwords or change authentication settings.

Before using it, verify exact device identity, idle status (including any native turn), current binary and plugin checksums, adequate flash and RAM, read-only root filesystem, and a tested rollback artifact off-device. Stage the candidate in a private temporary directory and verify both script and artifact checksums before use. The helper checks health, candidate metadata, pending files and storage, then prepares the supervisor's next image and pending marker. It is intentionally restricted to ARM64 module-free local images. Restart only via the existing service manager. Do not use it as an unattended updater or on unknown hardware. If staging fails, inspect pending state before any retry; do not blindly remove an existing update.

## Observed result

- Supervisor completed the update, pending/error/next/previous files absent.
- Health endpoint: version 0.10.32, ready true, mic true.
- Executing core and VPN images matched expected hashes.
- Bridge process unchanged; native route selected false and native turn socket absent.
- Legacy voice selector retirement recorded at startup through normal app settings migration.
- Temporary transfer directory removed; diagnostic collector still running; approximately 40948 KiB flash free after verification.
- No firmware, VPN binary/configuration or bridge executable modification. No reboot.

The old native image is retained off-device. Reinstalling it alone does not automatically restore the retired native-mode selector: if needed, select the prior mode using that version's supported settings UI. No physical speech test of the new core was performed during this maintenance.

## Remaining gate

Stock wake-word routing remains tracked in issue #4 / PR #5. The classic wake word works through the normal code path, but live acoustic activation is not yet verified after this upgrade. The original spotter callback and prevention of a parallel stock Alice session must be validated separately. Native audio focus is a separate experimental PR, not enabled in this build.
