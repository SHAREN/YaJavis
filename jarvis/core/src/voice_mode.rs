use crate::settings::Store;
use serde::{Deserialize, Serialize};
use std::{
    io,
    sync::{Arc, Mutex},
};

pub const ALICE_ONLY: &str = "В режиме «Только Алиса» голосовые функции Джарвиса выключены";
const NATIVE_ONLY: &str = "В нативном режиме разговор начинается со штатного слова активации";
pub const BUSY: &str = "Дождитесь окончания разговора или проверки звука и повторите переключение";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    #[default]
    Classic,
    AliceOnly,
    NativeReplacement,
}

pub(crate) fn native_profile(profile: &crate::settings::Profile) -> bool {
    !profile.is_classic()
        && matches!(profile.engine.as_str(), "live" | "openai" | "chatgpt" | "gemini" | "grok" | "eleven_realtime")
}

/// A stale native setting must be normalized before the Quasar Bridge reads it.
pub(crate) fn normalize_incompatible_native_profile(store: &Store) -> io::Result<bool> {
    let incompatible = store.with(|s| {
        s.voice_mode == VoiceMode::NativeReplacement && !native_profile(&s.active_profile())
    });
    if !incompatible {
        return Ok(false);
    }
    let mut changed = false;
    store.update(|s| {
        if s.voice_mode == VoiceMode::NativeReplacement && !native_profile(&s.active_profile()) {
            s.voice_mode = VoiceMode::Classic;
            changed = true;
        }
        Ok::<_, io::Error>(())
    })?;
    Ok(changed)
}

#[derive(Default)]
pub struct VoiceGate(Arc<Mutex<usize>>);

/// Holds the current integration mode until this operation has finished using station resources.
pub struct VoiceUse(Arc<Mutex<usize>>);

impl Drop for VoiceUse {
    fn drop(&mut self) {
        *self.0.lock().unwrap() -= 1;
    }
}

impl VoiceGate {
    pub fn enter(&self, store: &Store) -> Result<VoiceUse, &'static str> {
        self.enter_if(store, |mode| mode == VoiceMode::Classic, NATIVE_ONLY)
    }

    pub fn input(&self, store: &Store) -> Result<VoiceUse, &'static str> {
        self.enter_if(store, |mode| mode != VoiceMode::AliceOnly, ALICE_ONLY)
    }

    pub fn native(&self, store: &Store) -> Result<VoiceUse, &'static str> {
        self.enter_if(store, |mode| mode == VoiceMode::NativeReplacement, NATIVE_ONLY)
    }

    fn enter_if(&self, store: &Store, allowed: impl FnOnce(VoiceMode) -> bool, error: &'static str) -> Result<VoiceUse, &'static str> {
        let mut users = self.0.lock().unwrap();
        let mode = store.with(|s| s.voice_mode);
        if !allowed(mode) {
            return Err(if mode == VoiceMode::AliceOnly { ALICE_ONLY } else { error });
        }
        *users += 1;
        Ok(VoiceUse(self.0.clone()))
    }

    pub fn switch(
        &self,
        store: &Store,
        target: VoiceMode,
        busy: impl FnOnce() -> bool,
        release: impl FnOnce(),
    ) -> io::Result<()> {
        let users = self.0.lock().unwrap();
        if store.with(|s| s.voice_mode) == target {
            return Ok(());
        }
        if *users != 0 || busy() {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, BUSY));
        }
        // Store publishes the new mode only after a successful atomic write.
        store.update(|s| {
            s.voice_mode = target;
            Ok::<_, io::Error>(())
        })?;
        release();
        Ok(())
    }
}

// Installed model list describes available wake words, not the user's active choice.
fn activation_models(config: &str) -> Option<(bool, bool)> {
    let data: serde_json::Value = serde_json::from_str(config).ok()?;
    let models = data.get("models")?.as_array()?;
    Some((models.iter().any(|model| model["type"] == "activation/alisa"),
          models.iter().any(|model| model["type"] == "activation/yandex")))
}

fn activation_supported(config: &str) -> bool {
    activation_models(config).is_some_and(|(alice, yandex)| alice || yandex)
}

pub(crate) fn stock_activation_supported() -> bool {
    std::fs::read_to_string("/data/quasar/data/spotter.json").is_ok_and(|config| activation_supported(&config))
}

fn activation_word(config: &str) -> Option<&'static str> {
    match activation_models(config)? {
        (true, false) => Some("Алиса"),
        (false, true) => Some("Яндекс"),
        _ => None,
    }
}

pub fn stock_activation_word() -> Option<&'static str> {
    activation_word(&std::fs::read_to_string("/data/quasar/data/spotter.json").ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_switch_waits_for_voice_and_survives_reopen() {
        let dir = std::env::temp_dir().join(format!("jarvis-mode-{}", crate::settings::rand_hex(8)));
        let path = dir.join("settings.json");
        let store = Store::open(&path).unwrap();
        let gate = VoiceGate::default();
        assert_eq!(store.with(|s| s.voice_mode), VoiceMode::Classic);
        let voice = gate.enter(&store).unwrap();
        let error = gate.switch(&store, VoiceMode::AliceOnly, || false, || panic!("must not release")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        drop(voice);
        gate.switch(&store, VoiceMode::AliceOnly, || false, || {}).unwrap();
        assert!(gate.enter(&store).is_err());
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.with(|s| s.voice_mode), VoiceMode::AliceOnly);
        assert!(reopened.wake_enabled());
        gate.switch(&reopened, VoiceMode::Classic, || false, || {}).unwrap();
        assert!(gate.enter(&reopened).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_stock_activation_model() {
        assert_eq!(activation_word(r#"{"models":[{"type":"activation/alisa"}]}"#), Some("Алиса"));
        assert_eq!(activation_word(r#"{"models":[{"type":"activation/yandex"}]}"#), Some("Яндекс"));
        assert_eq!(activation_word(r#"{"models":[{"type":"custom/activation/alisa"}]}"#), None);
        assert_eq!(activation_word(r#"{"models":[{"type":"activation/yandex"},{"type":"activation/alisa"}]}"#), None);
    }

    #[test]
    fn both_installed_wake_models_are_supported_without_guessing_active_word() {
        let both = r#"{"models":[{"type":"activation/alisa"},{"type":"activation/yandex"},{"type":"activation/alisa"}]}"#;
        assert!(activation_supported(both));
        assert_eq!(activation_word(both), None);
        assert!(activation_supported(r#"{"models":[{"type":"activation/yandex"}]}"#));
        assert!(!activation_supported(r#"{"models":[{"type":"command"}]}"#));
        assert!(!activation_supported("invalid"));
    }

    #[test]
    fn failed_save_keeps_the_previous_mode_and_resources() {
        let dir = std::env::temp_dir().join(format!("jarvis-mode-{}", crate::settings::rand_hex(8)));
        let path = dir.join("settings.json");
        let store = Store::open(&path).unwrap();
        let gate = VoiceGate::default();
        std::fs::rename(&path, dir.join("original.json")).unwrap();
        std::fs::create_dir(&path).unwrap();

        let result = gate.switch(&store, VoiceMode::AliceOnly, || false, || panic!("must not release"));
        assert!(result.is_err());
        assert_eq!(store.with(|s| s.voice_mode), VoiceMode::Classic);
        assert!(gate.enter(&store).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_native_mode_is_persistently_normalized_for_an_incompatible_profile() {
        let dir = std::env::temp_dir().join(format!("jarvis-native-mode-{}", crate::settings::rand_hex(8)));
        let path = dir.join("settings.json");
        let store = Store::open(&path).unwrap();
        store.update(|s| {
            s.voice_mode = VoiceMode::NativeReplacement;
            s.profiles[0].engine = "classic".into();
            s.profiles[0].mode = "classic".into();
            Ok::<_, io::Error>(())
        }).unwrap();

        assert!(normalize_incompatible_native_profile(&store).unwrap());
        assert_eq!(store.with(|s| s.voice_mode), VoiceMode::Classic);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.with(|s| s.voice_mode), VoiceMode::Classic);
        assert!(!normalize_incompatible_native_profile(&store).unwrap());

        store.update(|s| {
            s.voice_mode = VoiceMode::NativeReplacement;
            s.profiles[0].engine = "chatgpt".into();
            s.profiles[0].mode = "live".into();
            Ok::<_, io::Error>(())
        }).unwrap();
        assert!(!normalize_incompatible_native_profile(&store).unwrap());
        assert_eq!(store.with(|s| s.voice_mode), VoiceMode::NativeReplacement);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
