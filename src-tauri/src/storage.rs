use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};

pub fn private_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    // Windows app-local data inherits the user's profile ACL; chmod is not an ACL.
    #[cfg(windows)]
    let _ = path;
    Ok(())
}
pub fn private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}
pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    return fs::rename(source, destination);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{core::PCWSTR, Win32::Storage::FileSystem::*};
        let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let destination: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(destination.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(std::io::Error::other)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Stats {
    pub transcriptions: u64,
    pub words: u64,
    pub speech_seconds: f64,
    pub saved_seconds: f64,
}
impl Stats {
    pub fn record(&mut self, text: &str, seconds: f64) {
        let words = crate::transcript::count_words(text);
        if words == 0 || !seconds.is_finite() || seconds < 0.0 {
            return;
        }
        self.transcriptions = self.transcriptions.saturating_add(1);
        self.words = self.words.saturating_add(words);
        self.speech_seconds += seconds;
        self.saved_seconds += (words as f64 * 60.0 / 40.0 - seconds).max(0.0);
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Store {
    #[serde(deserialize_with = "read_appearance")]
    pub appearance: Appearance,
    #[serde(deserialize_with = "read_excluded_apps")]
    pub excluded_bundle_ids: Vec<String>,
    #[serde(deserialize_with = "read_compatibility_paste")]
    pub compatibility_paste: bool,
    #[serde(deserialize_with = "read_compatibility_paste")]
    pub voice_activation: bool,
    #[serde(deserialize_with = "read_recording_mode")]
    pub recording_mode: RecordingMode,
    #[serde(deserialize_with = "read_shortcut")]
    pub shortcut: crate::shortcut::Shortcut,
    #[serde(deserialize_with = "read_sound_style")]
    pub sound_style: String,
    pub sounds: bool,
    pub sound_volume: f32,
    #[serde(deserialize_with = "read_recording_limit")]
    pub recording_limit: u32,
    #[serde(deserialize_with = "read_microphone_uid")]
    pub microphone_uid: Option<String>,
    pub stats: Stats,
}
pub fn normalized_exclusions(ids: Vec<String>) -> Result<Vec<String>, String> {
    if ids.len() > 256
        || ids.iter().any(|id| {
            id.len() > 255
                || !id.contains('.')
                || id.split('.').any(str::is_empty)
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
        })
    {
        return Err(
            "Choose at most 256 valid application bundle identifiers (255 bytes each).".into(),
        );
    }
    let mut ids = ids;
    ids.sort();
    ids.dedup();
    Ok(ids)
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}
impl Appearance {
    pub fn native_code(self) -> i32 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }
}
fn read_appearance<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Appearance, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or_default())
}
fn read_excluded_apps<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value)
        .ok()
        .and_then(|ids| normalized_exclusions(ids).ok())
        .unwrap_or_default())
}
pub fn validate_microphone_uid(uid: &str) -> Result<(), String> {
    if uid.trim().is_empty() || uid.len() > 1024 || uid.chars().any(char::is_control) {
        return Err("Invalid microphone identifier.".into());
    }
    Ok(())
}
fn read_microphone_uid<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(value
        .as_str()
        .filter(|uid| validate_microphone_uid(uid).is_ok())
        .map(str::to_owned))
}
fn read_compatibility_paste<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(serde_json::Value::deserialize(d)?.as_bool() == Some(true))
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    #[default]
    Toggle,
    PushToTalk,
}
fn read_recording_mode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<RecordingMode, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(if value.as_str() == Some("push_to_talk") {
        RecordingMode::PushToTalk
    } else {
        RecordingMode::Toggle
    })
}
fn read_sound_style<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .filter(|s| validate_sound_style(s).is_ok())
        .unwrap_or("clean")
        .into())
}
pub fn validate_sound_style(style: &str) -> Result<(), String> {
    if !["clean", "warm"].contains(&style) {
        return Err("Unknown sound profile.".into());
    }
    Ok(())
}
fn read_recording_limit<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| validate_recording_limit(*n).is_ok())
        .unwrap_or(120))
}
fn read_shortcut<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<crate::shortcut::Shortcut, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let shortcut: crate::shortcut::Shortcut = serde_json::from_value(value).unwrap_or_default();
    Ok(if shortcut.validate().is_ok() {
        shortcut
    } else {
        Default::default()
    })
}
impl Default for Store {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            excluded_bundle_ids: Vec::new(),
            compatibility_paste: false,
            voice_activation: false,
            recording_mode: RecordingMode::default(),
            shortcut: crate::shortcut::Shortcut::default(),
            sound_style: "clean".into(),
            sounds: false,
            sound_volume: 50.0,
            recording_limit: 120,
            microphone_uid: None,
            stats: Stats::default(),
        }
    }
}
pub fn load(path: &Path) -> Result<Store, String> {
    match fs::read(path) {
        Ok(bytes) => {
            let mut store: Store = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            store.sound_volume = store.sound_volume.clamp(0.0, 100.0);
            if validate_recording_limit(store.recording_limit).is_err() {
                store.recording_limit = 120;
            }
            if store.shortcut.validate().is_err() {
                store.shortcut = Default::default();
            }
            if validate_sound_style(&store.sound_style).is_err() {
                store.sound_style = "clean".into();
            }
            if !store.stats.speech_seconds.is_finite()
                || store.stats.speech_seconds < 0.0
                || !store.stats.saved_seconds.is_finite()
                || store.stats.saved_seconds < 0.0
            {
                return Err("Invalid usage totals".into());
            }
            Ok(store)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(e) => Err(e.to_string()),
    }
}
pub fn save(path: &Path, store: &Store) -> Result<(), String> {
    let temporary = path.with_extension("json.tmp");
    let write = || -> Result<(), String> {
        let mut file = private_file(&temporary).map_err(|e| e.to_string())?;
        file.write_all(&serde_json::to_vec(store).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        replace_file(&temporary, path).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        fs::File::open(path.parent().ok_or("Missing storage directory")?)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?;
        Ok(())
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

pub fn validate_volume(volume: f32) -> Result<(), String> {
    if !volume.is_finite() || !(0.0..=100.0).contains(&volume) {
        return Err("Sound volume must be between 0 and 100.".into());
    }
    Ok(())
}
pub fn validate_recording_limit(seconds: u32) -> Result<(), String> {
    if ![120, 180, 240, 300].contains(&seconds) {
        return Err("Recording limit must be 2, 3, 4, or 5 minutes.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn appearance_migrates_only_its_field_and_roundtrips_every_choice() {
        use super::*;
        let baseline: Store = serde_json::from_value(serde_json::json!({
            "sounds": true, "sound_volume": 27, "sound_style": "warm",
            "microphone_uid": "saved-input", "recording_limit": 300,
            "recording_mode": "push_to_talk", "compatibility_paste": true,
            "excluded_bundle_ids": ["com.example.Editor"],
            "stats": {"words": 47, "transcriptions": 3, "speech_seconds": 12, "saved_seconds": 20}
        }))
        .unwrap();
        assert_eq!(baseline.appearance, Appearance::System);
        for malformed in [
            serde_json::Value::Null,
            serde_json::json!(true),
            serde_json::json!(3),
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!("Dark"),
            serde_json::json!("unknown"),
        ] {
            let mut json = serde_json::to_value(&baseline).unwrap();
            json["appearance"] = malformed;
            assert_eq!(serde_json::from_value::<Store>(json).unwrap(), baseline);
        }
        let directory =
            std::env::temp_dir().join(format!("handsfree-appearance-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.json");
        for (appearance, wire, code) in [
            (Appearance::System, "system", 0),
            (Appearance::Light, "light", 1),
            (Appearance::Dark, "dark", 2),
        ] {
            let mut updated = baseline.clone();
            updated.appearance = appearance;
            assert_eq!(appearance.native_code(), code);
            assert_eq!(serde_json::to_value(&updated).unwrap()["appearance"], wire);
            save(&path, &updated).unwrap();
            assert_eq!(load(&path).unwrap(), updated);
        }
        fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn exclusions_are_bounded_deduplicated_and_field_isolated() {
        use super::*;
        let good = vec![
            "com.example.Editor".to_string(),
            "org.example.Offline".to_string(),
            "com.example.Editor".to_string(),
        ];
        assert_eq!(
            normalized_exclusions(good).unwrap(),
            ["com.example.Editor", "org.example.Offline"]
        );
        for malformed in [
            serde_json::json!(false),
            serde_json::json!(null),
            serde_json::json!([1]),
            serde_json::json!(["bad id"]),
            serde_json::json!(["com..bad"]),
        ] {
            let store: Store = serde_json::from_value(serde_json::json!({"excluded_bundle_ids":malformed,"sounds":true,"stats":{"words":47},"microphone_uid":"uid", "recording_limit":300})).unwrap();
            assert!(store.excluded_bundle_ids.is_empty());
            assert!(store.sounds);
            assert_eq!(store.stats.words, 47);
            assert_eq!(store.microphone_uid.as_deref(), Some("uid"));
            assert_eq!(store.recording_limit, 300);
        }
        assert!(normalized_exclusions(vec!["a.b".into(); 257]).is_err());
        assert!(normalized_exclusions(vec![format!("com.{}", "a".repeat(256))]).is_err());
        let store: Store = serde_json::from_value(
            serde_json::json!({"excluded_bundle_ids":["com.example.NotRunning"]}),
        )
        .unwrap();
        assert_eq!(
            serde_json::from_value::<Store>(serde_json::to_value(&store).unwrap()).unwrap(),
            store
        );
        assert_eq!(store.excluded_bundle_ids, ["com.example.NotRunning"]);
    }
    #[test]
    fn compatibility_is_explicit_opt_in_and_preserves_existing_preferences() {
        let original = serde_json::json!({"recording_mode":"push_to_talk", "shortcut":{"code":"Space","modifiers":5}, "sound_style":"warm", "sounds":true,"sound_volume":73,"recording_limit":300,"stats":{"words":123,"transcriptions":7}});
        let baseline: super::Store = serde_json::from_value(original.clone()).unwrap();
        assert!(!baseline.compatibility_paste);
        for value in [
            serde_json::json!(false),
            serde_json::json!(null),
            serde_json::json!("true"),
            serde_json::json!(true),
        ] {
            let mut saved = original.clone();
            saved["compatibility_paste"] = value.clone();
            let mut loaded: super::Store = serde_json::from_value(saved).unwrap();
            assert_eq!(loaded.compatibility_paste, value == serde_json::json!(true));
            assert_eq!(
                serde_json::from_str::<super::Store>(&serde_json::to_string(&loaded).unwrap())
                    .unwrap(),
                loaded
            );
            loaded.compatibility_paste = false;
            assert_eq!(loaded, baseline);
        }
    }
    #[test]
    fn recording_mode_is_opt_in_tolerant_and_preserves_saved_data() {
        for mode in [None, Some("unknown"), Some("toggle"), Some("push_to_talk")] {
            let mut value = serde_json::json!({"sounds":true,"sound_volume":73,"recording_limit":300,"stats":{"words":123,"transcriptions":7}});
            if let Some(mode) = mode {
                value["recording_mode"] = mode.into();
            }
            let store: super::Store = serde_json::from_value(value).unwrap();
            assert_eq!(
                store.recording_mode,
                if mode == Some("push_to_talk") {
                    super::RecordingMode::PushToTalk
                } else {
                    super::RecordingMode::Toggle
                }
            );
            assert_eq!(store.stats.words, 123);
            assert_eq!(store.stats.transcriptions, 7);
            assert!(store.sounds);
            assert_eq!(store.sound_volume, 73.);
            assert_eq!(store.recording_limit, 300);
            assert_eq!(
                serde_json::from_str::<super::Store>(&serde_json::to_string(&store).unwrap())
                    .unwrap(),
                store
            );
        }
    }
    use super::*;
    #[test]
    fn microphone_uid_is_stable_optional_and_malformed_fields_are_isolated() {
        for value in [
            serde_json::json!(null),
            serde_json::json!(42),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("bad\u{0}uid"),
        ] {
            let store: Store = serde_json::from_value(serde_json::json!({"microphone_uid":value,"recording_limit":300,"sounds":true,"stats":{"words":17}})).unwrap();
            assert_eq!(store.microphone_uid, None);
            assert_eq!(store.recording_limit, 300);
            assert!(store.sounds);
            assert_eq!(store.stats.words, 17);
        }
        let store: Store =
            serde_json::from_value(serde_json::json!({"microphone_uid":"disconnected-but-valid"}))
                .unwrap();
        assert_eq!(
            store.microphone_uid.as_deref(),
            Some("disconnected-but-valid")
        );
        assert_eq!(
            serde_json::from_value::<Store>(serde_json::to_value(&store).unwrap()).unwrap(),
            store
        );
        assert_eq!(
            serde_json::from_str::<Store>("{}").unwrap().microphone_uid,
            None
        );
    }
    #[test]
    fn shortcuts_are_preserved_and_missing_preferences_use_platform_default() {
        for (code, modifiers) in [("Space", 5), ("KeyJ", 2)] {
            let json = format!(r#"{{"shortcut":{{"code":"{code}","modifiers":{modifiers}}}}}"#);
            let store: Store = serde_json::from_str(&json).unwrap();
            assert_eq!(store.shortcut.code, code);
            assert_eq!(store.shortcut.modifiers, modifiers);
            assert_eq!(
                serde_json::from_str::<Store>(&serde_json::to_string(&store).unwrap()).unwrap(),
                store
            );
        }
        assert_eq!(
            serde_json::from_str::<Store>("{}").unwrap().shortcut,
            crate::shortcut::Shortcut::default()
        );
        #[cfg(windows)]
        {
            assert!(Store::default().shortcut.is_right_control_tap());
            let store: Store =
                serde_json::from_str(r#"{"shortcut":{"code":"ControlRight","modifiers":0}}"#)
                    .unwrap();
            assert_eq!(
                serde_json::from_str::<Store>(&serde_json::to_string(&store).unwrap()).unwrap(),
                store
            );
        }
    }
    #[test]
    #[cfg(windows)]
    fn denied_replacement_preserves_old_settings_and_cleans_temporary() {
        let dir =
            std::env::temp_dir().join(format!("handsfree-store-denied-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        let old = Store::default();
        save(&path, &old).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        let changed = Store {
            sounds: true,
            ..old.clone()
        };
        assert!(save(&path, &changed).is_err());
        assert_eq!(load(&path).unwrap(), old);
        assert!(!path.with_extension("json.tmp").exists());
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)] // This test is Windows-only.
        permissions.set_readonly(false); // Windows read-only attribute, not Unix chmod.
        fs::set_permissions(&path, permissions).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn profiles_migrate_without_resetting_other_preferences() {
        for style in ["tap", "bell", "unknown", "clean", "warm"] {
            let expected = if style == "warm" { "warm" } else { "clean" };
            let store: Store = serde_json::from_str(&format!(
                r#"{{"sound_style":"{style}","sounds":true,"sound_volume":70,"recording_limit":300,"shortcut":{{"code":"Space","modifiers":5}},"stats":{{"words":19}}}}"#
            )).unwrap();
            assert_eq!(store.sound_style, expected);
            assert!(store.sounds);
            assert_eq!(store.sound_volume, 70.0);
            assert_eq!(store.recording_limit, 300);
            assert_eq!(store.shortcut.label(), "Control + Shift + Space");
            assert_eq!(store.stats.words, 19);
            assert_eq!(
                serde_json::from_str::<Store>(&serde_json::to_string(&store).unwrap()).unwrap(),
                store
            );
        }
        for style in ["tap", "bell", "unknown", "", "Warm"] {
            assert!(validate_sound_style(style).is_err());
        }
        for value in ["null", "42", "{}"] {
            let store: Store =
                serde_json::from_str(&format!(r#"{{"sound_style":{value},"sound_volume":70}}"#))
                    .unwrap();
            assert_eq!(store.sound_style, "clean");
            assert_eq!(store.sound_volume, 70.0);
        }
    }
    #[test]
    fn duration_default_validation_and_roundtrip() {
        assert_eq!(
            serde_json::from_str::<Store>("{}").unwrap().recording_limit,
            120
        );
        for seconds in [0, 60, 119, 121, 301, u32::MAX] {
            assert!(validate_recording_limit(seconds).is_err());
        }
        for invalid in ["60", "301", "-1", "null", "\"300\"", "120.5"] {
            let store: Store = serde_json::from_str(&format!(
                r#"{{"recording_limit":{invalid},"sounds":true,"stats":{{"words":17}}}}"#
            ))
            .unwrap();
            assert_eq!(store.recording_limit, 120);
            assert!(store.sounds);
            assert_eq!(store.stats.words, 17);
        }
        for seconds in [120, 180, 240, 300] {
            assert!(validate_recording_limit(seconds).is_ok());
            let s = Store {
                recording_limit: seconds,
                ..Store::default()
            };
            assert_eq!(
                serde_json::from_str::<Store>(&serde_json::to_string(&s).unwrap()).unwrap(),
                s
            );
        }
    }
    #[test]
    fn silent_defaults_preserve_explicit_sound_preferences() {
        assert!(!Store::default().sounds);
        assert!(!serde_json::from_str::<Store>("{}").unwrap().sounds);
        assert!(
            serde_json::from_str::<Store>(r#"{"sounds":true}"#)
                .unwrap()
                .sounds
        );
        assert!(
            !serde_json::from_str::<Store>(r#"{"sounds":false}"#)
                .unwrap()
                .sounds
        );
    }
    #[test]
    fn volume_validation_and_legacy_preferences() {
        let legacy: Store = serde_json::from_str(r#"{"sounds":false}"#).unwrap();
        assert!(!legacy.sounds);
        assert_eq!(legacy.sound_volume, 50.0);
        assert_eq!(legacy.shortcut, Default::default());
        assert_eq!(legacy.sound_style, "clean");
        for value in [f32::NAN, f32::INFINITY, -1.0, 101.0] {
            assert!(validate_volume(value).is_err());
        }
        for value in [0.0, 50.0, 100.0] {
            assert!(validate_volume(value).is_ok());
        }
    }
    #[test]
    fn corrupt_shortcut_preserves_usage_and_legacy_sound() {
        for binding in [
            r#"{"code":"Space","modifiers":8}"#,
            r#"{"code":12}"#,
            "null",
            "42",
        ] {
            let store: Store = serde_json::from_str(&format!(
                r#"{{"shortcut":{binding},"sounds":false,"sound_volume":24,"stats":{{"words":7}}}}"#
            ))
            .unwrap();
            assert_eq!(store.shortcut, Default::default());
            assert_eq!(store.stats.words, 7);
            assert!(!store.sounds);
            assert_eq!(store.sound_volume, 24.0);
            assert_eq!(store.sound_style, "clean");
        }
        let store: Store = serde_json::from_str(
            r#"{"shortcut":{"code":"Space","modifiers":5},"sound_style":"bell"}"#,
        )
        .unwrap();
        assert_eq!(store.shortcut.label(), "Control + Shift + Space");
        assert_eq!(store.sound_style, "clean");
    }
    #[test]
    fn counts_only_nonempty_and_clamps_estimate() {
        let mut stats = Stats::default();
        stats.record("  ", 4.0);
        stats.record("cancelled", f64::NAN);
        assert_eq!(stats, Stats::default());
        stats.record("one two three four", 2.0);
        stats.record("slow", 20.0);
        assert_eq!(stats.transcriptions, 2);
        assert_eq!(stats.words, 5);
        assert_eq!(stats.speech_seconds, 22.0);
        assert_eq!(stats.saved_seconds, 4.0);
    }
    #[test]
    fn artifacts_and_punctuation_never_change_any_usage_total() {
        let mut stats = Stats {
            transcriptions: 59,
            words: 1466,
            speech_seconds: 757.5,
            saved_seconds: 1445.5,
        };
        let previous = stats.clone();
        for text in [
            "[BLANK_AUDIO]",
            "[SILENCE] (music)!",
            "[WHISTLING] (HUMMING)! ♪♫",
            "[PHONE_RINGING] [DOG_BARKING] (rain)",
            "[_NOSP_] <|nospeech|>",
            "... ♪♫ 😀",
            "[00:00:01.000 --> 00:00:02.000]",
        ] {
            stats.record(text, 10.0);
            assert_eq!(stats, previous);
        }
        stats.record("Hello,world! [MUSIC] don't stop.", 2.0);
        assert_eq!(stats.transcriptions, previous.transcriptions + 1);
        assert_eq!(stats.words, previous.words + 4);
        assert_eq!(stats.speech_seconds, previous.speech_seconds + 2.0);
        assert_eq!(stats.saved_seconds, previous.saved_seconds + 4.0);
    }
    #[test]
    fn private_atomic_round_trip_and_reset() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("handsfree-store-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        assert_eq!(load(&path).unwrap(), Store::default());
        let mut store = Store {
            recording_mode: RecordingMode::PushToTalk,
            sounds: false,
            sound_volume: 42.0,
            sound_style: "warm".into(),
            ..Store::default()
        };
        store.stats.record("hello there", 1.0);
        save(&path, &store).unwrap();
        assert_eq!(load(&path).unwrap(), store);
        let json = fs::read_to_string(&path).unwrap();
        assert!(!json.contains("hello there"));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value.get("transcript").is_none());
        assert_eq!(value["stats"].as_object().unwrap().len(), 4);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        store.stats = Stats::default();
        save(&path, &store).unwrap();
        assert_eq!(load(&path).unwrap().stats, Stats::default());
        assert!(!load(&path).unwrap().sounds);
        assert_eq!(load(&path).unwrap().sound_volume, 42.0);
        assert_eq!(load(&path).unwrap().sound_style, "warm");
        assert_eq!(
            load(&path).unwrap().recording_mode,
            RecordingMode::PushToTalk
        );
        fs::write(&path, b"broken").unwrap();
        assert!(load(&path).is_err());
        fs::write(&path, br#"{"stats":{"speech_seconds":-1}}"#).unwrap();
        assert!(load(&path).is_err());
        fs::write(&path, b"{}").unwrap();
        assert_eq!(load(&path).unwrap(), Store::default());
        fs::write(&path, br#"{"sounds":false,"sound_volume":200}"#).unwrap();
        assert_eq!(load(&path).unwrap().sound_volume, 100.0);
        assert!(!load(&path).unwrap().sounds);
        fs::write(&path, br#"{"sound_volume":-3}"#).unwrap();
        assert_eq!(load(&path).unwrap().sound_volume, 0.0);
        let directory_target = dir.join("not-a-file");
        fs::create_dir(&directory_target).unwrap();
        assert!(save(&directory_target, &store).is_err());
        assert!(directory_target.is_dir());
        assert!(!directory_target.with_extension("json.tmp").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
