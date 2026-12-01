#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod cancellation;
#[cfg(any(windows, test))]
mod control_tap;
#[cfg(target_os = "macos")]
mod dashboard;
mod hold;
mod logic;
mod platform;
mod practice;
mod shortcut;
mod storage;
mod streaming;
mod transcript;
#[cfg(target_os = "macos")]
mod updater;
use futures_util::StreamExt;
use platform::*;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    Emitter, Manager,
};
use tokio::io::AsyncWriteExt;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const MODEL_SIZE: u64 = 147_964_211;
const MODEL_HASH: &str = "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002";
const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin";
static APP: OnceLock<tauri::AppHandle> = OnceLock::new();
static GESTURE: Mutex<logic::FnGesture> = Mutex::new(logic::FnGesture::new());
static CANCELLATION: cancellation::CancellationEpoch = cancellation::CancellationEpoch::new();
static CONTROLS: OnceLock<std::sync::mpsc::Sender<(Control, u64)>> = OnceLock::new();
static DIAGNOSTIC_WRITE: Mutex<()> = Mutex::new(());
static EXECUTABLE_HASH: OnceLock<String> = OnceLock::new();
static PERMISSION_REQUESTS: AtomicU32 = AtomicU32::new(0);
// Separate from Inner: native conversion callbacks must never acquire app state.
static INGRESS: Mutex<streaming::Slot> = Mutex::new(streaming::Slot::new());
static HOLDS: OnceLock<Mutex<hold::Coordinator>> = OnceLock::new();
static SESSION_GENERATION: AtomicU64 = AtomicU64::new(0);
static SHORTCUT_CAPTURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PRACTICE: Mutex<practice::Gate> = Mutex::new(practice::Gate::new());
#[cfg(target_os = "macos")]
struct WorkflowTray {
    pause: MenuItem<tauri::Wry>,
    finish: MenuItem<tauri::Wry>,
    generation: Mutex<Option<u64>>,
}
#[cfg(target_os = "macos")]
static WORKFLOW_TRAY: OnceLock<WorkflowTray> = OnceLock::new();
#[cfg(target_os = "macos")]
fn refresh_workflow_tray() {
    let Some(tray) = WORKFLOW_TRAY.get() else {
        return;
    };
    let generation = {
        let s = state();
        let inner = s.inner.lock().unwrap();
        (inner.status.phase == "recording").then_some(inner.generation)
    };
    *tray.generation.lock().unwrap() = generation;
    // Never hold Inner or the tray identity lock across main-thread dispatch.
    let _ = tray.finish.set_enabled(generation.is_some());
    let _ = tray.pause.set_text(if unsafe { hf_is_paused() } {
        "Resume shortcuts"
    } else {
        "Pause shortcuts"
    });
}
#[cfg(target_os = "macos")]
static DASHBOARD: OnceLock<Mutex<dashboard::Router>> = OnceLock::new();
#[cfg(target_os = "macos")]
fn dashboard_router() -> &'static Mutex<dashboard::Router> {
    DASHBOARD.get_or_init(|| Mutex::new(dashboard::Router::default()))
}
#[tauri::command]
fn practice_context(revision: u64, active: bool) {
    #[cfg(target_os = "macos")]
    dashboard_router().lock().unwrap().context(revision, active);
    #[cfg(not(target_os = "macos"))]
    let _ = (revision, active);
}
async fn configure<T: Send + 'static>(
    action: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    enqueue(Control::Configure(Box::new(move || {
        #[cfg(target_os = "macos")]
        if let Err(error) = updater::ensure_not_busy() {
            let _ = sender.send(Err(error));
            return;
        }
        let _ = sender.send(action());
    })));
    tauri::async_runtime::spawn_blocking(move || receiver.recv().map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?
}
#[cfg(target_os = "macos")]
async fn acquire_update_idle() -> Result<updater::InstallLease, String> {
    configure(|| {
        let s = state();
        let inner = s.inner.lock().unwrap();
        if !updater::idle_allowed(
            &inner.status.phase,
            inner.practice.is_some() || PRACTICE.lock().unwrap().active.is_some(),
            SHORTCUT_CAPTURE.load(Ordering::Acquire),
            INGRESS.lock().unwrap().current().is_some(),
        ) {
            return Err("Finish dictation, practice, shortcut capture or the model download before updating. No work has been interrupted.".into());
        }
        // Keep Inner locked until the independent busy lease is acquired. The
        // model downloader checks the lease under Inner, and recording/config
        // starts share this FIFO. No lock survives this closure or native calls.
        let lease = updater::InstallLease::acquire()?;
        drop(inner);
        if !unsafe { hf_voice_suspend() } {
            return Err("Could not stop the voice listener. Turn off voice activation before updating.".into());
        }
        // A tap held before confirmation must never fire after a failed update.
        GESTURE.lock().unwrap().event_with_epoch(6, Instant::now(), CANCELLATION.current());
        Ok(lease)
    }).await
}
fn holds() -> &'static Mutex<hold::Coordinator> {
    HOLDS.get_or_init(|| Mutex::new(hold::Coordinator::new()))
}
extern "C" fn capture_start_allowed(generation: u64) -> bool {
    #[cfg(target_os = "macos")]
    if updater::busy() {
        return false;
    }
    holds().lock().unwrap().can_start(generation)
}
extern "C" fn native_gesture(edge: i32, source: i32, token: u64) {
    #[cfg(target_os = "macos")]
    {
        let own_window = practice_window_ready();
        let routed = dashboard_router()
            .lock()
            .unwrap()
            .physical(edge, source, token, own_window);
        if let Some(input) = routed {
            if let Some(mut input) = input {
                input.receipt = unsafe { hf_shortcut_ticket() };
                if let Some(app) = APP.get() {
                    let _ = app.emit("practice-input", input);
                }
            }
            if edge == 2 {
                unsafe { hf_gesture_complete(token) };
            }
            return;
        }
    }
    #[cfg(target_os = "macos")]
    if updater::busy() {
        if edge == 1 {
            unsafe { hf_gesture_complete(token) };
        }
        return;
    }
    // Release the gate before any synchronous AppKit dispatch.
    let practicing = PRACTICE.lock().unwrap().generation.is_some();
    if practicing {
        if edge == 1 {
            unsafe {
                hf_gesture_complete(token);
            }
        }
        return;
    }
    #[cfg(target_os = "macos")]
    let receipt = unsafe { hf_shortcut_ticket() };
    route_gesture(
        edge,
        hold::Key(source, token),
        holds(),
        &CANCELLATION,
        &SESSION_GENERATION,
        |control, epoch| {
            #[cfg(target_os = "macos")]
            let control = match control {
                Control::Press(key) => Control::ShortcutPress(key, receipt),
                other => other,
            };
            enqueue_at(control, epoch);
        },
    );
}
fn route_gesture(
    edge: i32,
    key: hold::Key,
    coordinator: &Mutex<hold::Coordinator>,
    cancellation: &cancellation::CancellationEpoch,
    generation: &AtomicU64,
    mut send: impl FnMut(Control, u64),
) {
    let mut holds = coordinator.lock().unwrap();
    match edge {
        1 => {
            holds.press(key);
            send(Control::Press(key), cancellation.current());
        }
        2 => {
            holds.receipt_release(key);
            send(Control::Release(key), cancellation.current());
        }
        3 if holds.cancel(key) == Some(generation.load(Ordering::Acquire)) => {
            send(Control::Cancel, cancellation.cancel());
        }
        _ => (),
    }
}
extern "C" fn capture_audio(generation: u64, epoch: u64, samples: *const f32, count: i32) {
    let Some(session) = INGRESS.lock().unwrap().get(generation, epoch) else {
        return;
    };
    if !CANCELLATION.allows(epoch) {
        return;
    }
    if count < 0 {
        session.finish(Some(
            "Microphone capture failed. Please check your input device.".into(),
        ));
        enqueue_at(Control::Finish(Some(generation)), epoch);
    } else if count > 0 && !samples.is_null() {
        // Native owns this slice only for the duration of the callback.
        if session.push(unsafe { std::slice::from_raw_parts(samples, count as usize) }) {
            enqueue_at(Control::Finish(Some(generation)), epoch);
        }
    }
}
extern "C" fn delivery_allowed(epoch: u64) -> bool {
    CANCELLATION.allows(epoch)
}
enum Control {
    #[cfg(target_os = "macos")]
    VoiceStart(u64),
    #[cfg(target_os = "macos")]
    ShortcutPress(hold::Key, u64),
    #[cfg(target_os = "macos")]
    ShortcutToggle(u64),
    #[cfg(target_os = "macos")]
    TogglePause,
    Press(hold::Key),
    Release(hold::Key),
    Configure(Box<dyn FnOnce() + Send>),
    Toggle,
    Cancel,
    Finish(Option<u64>),
    Complete(Arc<streaming::Session>, Result<String, String>),
}
#[cfg(target_os = "macos")]
extern "C" fn voice_eligible() -> i32 {
    if APP.get().is_none() || updater::busy() || SHORTCUT_CAPTURE.load(Ordering::Acquire) {
        return -1;
    }
    // Main-thread timer must never wait on Inner, whose owner can require AppKit.
    match state().inner.try_lock() {
        Ok(inner) if voice_admission(&inner) => 1,
        Err(std::sync::TryLockError::WouldBlock) => 0,
        _ => -1,
    }
}
#[cfg(target_os = "macos")]
fn voice_admission(inner: &Inner) -> bool {
    inner.store.voice_activation
        && inner.store.microphone_uid.is_none()
        && inner.status.model_ready
        && inner.practice.is_none()
        && shortcut_edit_allowed(&inner.status.phase)
}
#[cfg(target_os = "macos")]
extern "C" fn voice_epoch() -> u64 {
    CANCELLATION.current()
}
#[cfg(target_os = "macos")]
extern "C" fn voice_detected(receipt: u64, epoch: u64) {
    if receipt != 0 && CANCELLATION.allows(epoch) && voice_eligible() == 1 {
        enqueue_at(Control::VoiceStart(receipt), epoch);
    }
}
fn enqueue(control: Control) {
    // Invalidate before touching the state mutex or waiting for FIFO execution.
    let epoch = if matches!(control, Control::Cancel) {
        CANCELLATION.cancel()
    } else {
        CANCELLATION.current()
    };
    enqueue_at(control, epoch);
}
fn enqueue_at(control: Control, epoch: u64) {
    if let Some(sender) = CONTROLS.get() {
        let _ = sender.send((control, epoch));
    }
}

#[derive(Clone, Serialize)]
struct Status {
    practice_capture: bool,
    audio_ready: bool,
    audio_reason: String,
    audio_generation: u64,
    audio_diagnostic: Option<serde_json::Value>,
    appearance: storage::Appearance,
    platform: &'static str,
    phase: String,
    message: String,
    progress: f32,
    model_ready: bool,
    microphone: bool,
    accessibility: bool,
    input_monitoring: bool,
    hotkey: bool,
    transcript: String,
    sounds: bool,
    sound_volume: f32,
    sound_style: String,
    recording_limit: u32,
    microphone_uid: Option<String>,
    recording_mode: storage::RecordingMode,
    compatibility_paste: bool,
    voice_activation: bool,
    voice_state: &'static str,
    shortcut: shortcut::Shortcut,
    shortcut_label: String,
    stats: storage::Stats,
    persistence_error: String,
    permission_requests: u32,
}
struct Inner {
    status: Status,
    generation: u64,
    session_epoch: u64,
    practice: Option<u64>, // Immutable destination snapshot for this generation.
    store: storage::Store,
}
struct AppState {
    inner: Mutex<Inner>,
    directory: PathBuf,
}
fn state() -> tauri::State<'static, AppState> {
    APP.get().unwrap().state::<AppState>()
}
fn cstring(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| "Unexpected NUL in text".into())
}
fn model_path(s: &AppState) -> PathBuf {
    s.directory.join("ggml-base.en.bin")
}
fn recording_path(s: &AppState) -> PathBuf {
    s.directory.join("recording.wav")
}
fn verified_model(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    if file.metadata().map(|m| m.len()).unwrap_or(0) != MODEL_SIZE {
        return false;
    }
    let mut hash = Sha256::new();
    let mut bytes = [0u8; 65536];
    loop {
        match file.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => hash.update(&bytes[..n]),
            Err(_) => return false,
        }
    }
    format!("{:x}", hash.finalize()) == MODEL_HASH
}
extern "C" fn native_event(event: i32) {
    #[cfg(target_os = "macos")]
    if updater::busy() {
        return;
    }
    let (practice, generation) = {
        let gate = PRACTICE.lock().unwrap();
        (gate.active.is_some(), gate.generation)
    };
    route_native_event(event, &GESTURE, &CANCELLATION, |control, epoch| {
        #[cfg(target_os = "macos")]
        if matches!(control, Control::Toggle) && practice_window_ready() {
            // Do not hijack a real dictation already started in another app.
            let external_session = !practice && INGRESS.lock().unwrap().current().is_some();
            if !external_session {
                let input = dashboard_router().lock().unwrap().toggle();
                if let (Some(app), Some(mut input)) = (APP.get(), input) {
                    input.receipt = unsafe { hf_shortcut_ticket() };
                    let _ = app.emit("practice-input", input);
                }
                return;
            }
        }
        // The capsule's Finish button must finish only the practice generation
        // visible at receipt, never toggle or restart a later recording.
        if practice && matches!(control, Control::Finish(None)) {
            if let Some(generation) = generation {
                enqueue_at(Control::Finish(Some(generation)), epoch);
            }
            return;
        }
        if !practice || matches!(control, Control::Cancel) {
            #[cfg(target_os = "macos")]
            let control = if matches!(control, Control::Toggle) {
                Control::ShortcutToggle(unsafe { hf_shortcut_ticket() })
            } else {
                control
            };
            enqueue_at(control, epoch);
        }
    });
}
fn route_native_event(
    event: i32,
    gesture: &Mutex<logic::FnGesture>,
    cancellation: &cancellation::CancellationEpoch,
    mut send: impl FnMut(Control, u64),
) {
    if event == 7 {
        send(Control::Toggle, cancellation.current());
        return;
    }
    let receipt_epoch = cancellation.current();
    if event == 4 {
        send(Control::Cancel, cancellation.cancel());
    }
    let toggle = gesture
        .lock()
        .unwrap()
        .event_with_epoch(event, Instant::now(), receipt_epoch);
    if let Some(epoch) = toggle {
        send(Control::Toggle, epoch);
    }
    if event == 5 {
        send(Control::Finish(None), cancellation.current());
    }
}

#[tauri::command]
async fn status() -> Status {
    refresh_status()
}
fn refresh_status() -> Status {
    // Never hold the state mutex while synchronously dispatching to AppKit.
    let p = unsafe { hf_permissions() };
    let hotkey = unsafe { hf_hook(native_event) };
    let hook_state = unsafe { hf_hook_state() };
    let hook_reason = unsafe { hf_hook_reason() };
    let s = state();
    #[cfg(target_os = "macos")]
    let (voice_armed, voice_permission, voice_retiring, voice_reason) = unsafe {
        (
            hf_voice_armed(),
            hf_voice_permission(false),
            hf_voice_retiring(),
            hf_voice_reason(),
        )
    };
    #[cfg(target_os = "macos")]
    let (audio_identity, audio_snapshot) = {
        let identity = {
            let inner = s.inner.lock().unwrap();
            (inner.generation, inner.session_epoch)
        };
        (identity, platform::audio_status(identity.0, identity.1))
    };
    let mut inner = s.inner.lock().unwrap();
    inner.status.audio_ready = false;
    inner.status.audio_reason = "inactive".into();
    inner.status.audio_generation = inner.generation;
    inner.status.audio_diagnostic = None;
    #[cfg(target_os = "macos")]
    if audio_identity == (inner.generation, inner.session_epoch)
        && CANCELLATION.allows(inner.session_epoch)
    {
        if let Some(audio) = audio_snapshot {
            inner.status.audio_ready = inner.status.phase == "recording"
                && audio.get("audioReady").and_then(serde_json::Value::as_bool) == Some(true);
            inner.status.audio_reason = audio
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .into();
            inner.status.audio_diagnostic = Some(audio);
        }
    }
    inner.status.microphone = p & 1 != 0;
    inner.status.accessibility = p & 2 != 0;
    inner.status.input_monitoring = p & 4 != 0;
    inner.status.hotkey = hotkey;
    inner.status.permission_requests = PERMISSION_REQUESTS.load(Ordering::Relaxed);
    if ["idle", "setup_required"].contains(&inner.status.phase.as_str()) {
        if let Some(message) = logic::setup_message(p, inner.status.model_ready, hotkey) {
            inner.status.message = message;
        } else if inner.status.phase == "setup_required"
            || inner.status.message.starts_with("Not ready:")
        {
            inner.status.phase = "idle".into();
            inner.status.message = format!(
                "Select a text field and press {}.",
                inner.store.shortcut.label()
            );
        }
    }
    let mut snapshot = inner.status.clone();
    #[cfg(target_os = "macos")]
    {
        snapshot.voice_activation = inner.store.voice_activation;
        snapshot.voice_state = if voice_retiring {
            "retiring"
        } else {
            match (
                inner.store.voice_activation,
                voice_armed,
                voice_permission,
                inner.store.microphone_uid.is_some(),
            ) {
                (false, _, _, _) => "off",
                (_, _, 3, _) => "denied",
                (_, _, 4, _) => "unavailable",
                (_, _, 2, _) => "permission",
                (_, _, _, true) => "system_input_required",
                (_, _, _, _) if voice_reason == 1 => "unavailable",
                (_, _, _, _) if voice_reason == 2 => "input_error",
                (_, _, _, _) if voice_reason == 3 => "recognition_error",
                (_, _, _, _) if voice_reason == 4 => "field_required",
                (_, true, _, _) => "listening",
                _ => "waiting",
            }
        };
    }
    snapshot.practice_capture =
        inner.practice.is_some() && matches!(snapshot.phase.as_str(), "recording" | "processing");
    drop(inner);
    write_diagnostic(&s, &snapshot, p, hook_state, hook_reason);
    snapshot
}
fn write_diagnostic(
    s: &AppState,
    status: &Status,
    permissions: i32,
    hook_state: i32,
    hook_reason: i32,
) {
    // Exclude transcript, usage, focus contents/identity, and all audio. This file is
    // readable without WebView/IPC and refreshed even when settings is hidden.
    #[cfg(target_os = "macos")]
    let wake_probe = platform::voice_diagnostic();
    #[cfg(not(target_os = "macos"))]
    let wake_probe: Option<serde_json::Value> = None;
    let diagnostic = serde_json::json!({
        "schema": 1,
        "updated_unix_seconds": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
        "pid": std::process::id(),
        "executable": std::env::current_exe().ok(),
        "executable_sha256": EXECUTABLE_HASH.get(),
        "bundle_identifier": "com.handsfree.local",
        "version": env!("CARGO_PKG_VERSION"),
        "permissions_bits": permissions,
        "permission_requests_bits": PERMISSION_REQUESTS.load(Ordering::Relaxed),
        "microphone": status.microphone,
        "microphone_authorization_status": unsafe { hf_microphone_status() },
        "accessibility": status.accessibility,
        "input_monitoring": status.input_monitoring,
        "hook_attempted": hook_reason != 0,
        "hook_connected": status.hotkey,
        "hook_state_bits": hook_state,
        "focus_lookup": platform::focus_diagnostic(),
        "hook_reason": match hook_reason { 1 => "connected", 2 => "input_monitoring_preflight_denied", 3 => "event_tap_creation_failed", 4 => "run_loop_source_creation_failed", 5 => "event_tap_disabled", 101 => "windows_hotkey_registration_failed", 102 => "windows_escape_hook_failed", 103 => "windows_message_loop_failed", _ => "not_attempted" },
        "model_ready": status.model_ready,
        "voice_state": status.voice_state,
        "wake_probe": wake_probe,
        "model_path": model_path(s),
        "model_file_bytes": fs::metadata(model_path(s)).ok().map(|m| m.len()),
        "model_expected_bytes": MODEL_SIZE,
        "model_expected_sha256": MODEL_HASH,
        "phase": status.phase,
        "audio_ready": status.audio_ready,
        "audio_reason": status.audio_reason,
        "audio_generation": status.audio_generation,
        "audio_session": status.audio_diagnostic,
        "activation_policy": unsafe { hf_activation_policy() },
        "message": status.message,
    });
    let _writer = DIAGNOSTIC_WRITE.lock().unwrap();
    use std::io::Write;
    let result = (|| -> std::io::Result<()> {
        let temporary = s.directory.join("diagnostics.json.tmp");
        let mut file = storage::private_file(&temporary)?;
        file.write_all(serde_json::to_string_pretty(&diagnostic)?.as_bytes())?;
        drop(file);
        storage::replace_file(&temporary, &s.directory.join("diagnostics.json"))
    })();
    if let Err(error) = result {
        eprintln!("Cannot write local diagnostics: {error}");
    }
}
#[derive(Serialize)]
struct PermissionsDiagnostic {
    pid: u32,
    permissions: i32,
    hook_state: i32,
}
#[tauri::command]
async fn permissions_diagnostic() -> PermissionsDiagnostic {
    PermissionsDiagnostic {
        pid: std::process::id(),
        permissions: unsafe { hf_permissions() },
        hook_state: unsafe { hf_hook_state() },
    }
}
#[tauri::command]
async fn request_microphone() {
    PERMISSION_REQUESTS.fetch_or(1, Ordering::Relaxed);
    unsafe { hf_request_microphone() }
}
#[tauri::command]
async fn request_permissions() {
    PERMISSION_REQUESTS.fetch_or(2, Ordering::Relaxed);
    unsafe { hf_request_permissions() }
}
#[tauri::command]
async fn open_keyboard() {
    unsafe { hf_keyboard() }
}
#[tauri::command]
async fn cancel() {
    enqueue(Control::Cancel);
}
fn revoke_practice(token: u64) {
    let mut gate = PRACTICE.lock().unwrap();
    let epoch = gate.revoke(token);
    // Revoke the epoch before releasing the lease lock: completion/new normal
    // ingress cannot overtake a delayed practice cancel and inherit its epoch.
    let cancelled = epoch
        .filter(|epoch| CANCELLATION.allows(*epoch))
        .map(|_| CANCELLATION.cancel());
    drop(gate);
    if let Some(epoch) = cancelled {
        enqueue_at(Control::Cancel, epoch);
    }
}
fn close_practice() {
    let token = PRACTICE.lock().unwrap().active;
    if let Some(token) = token {
        revoke_practice(token);
    }
}
#[tauri::command]
async fn practice_cancel(token: u64) {
    // Receipt-time revocation also tombstones a start not yet acknowledged.
    revoke_practice(token);
}
fn practice_window_ready() -> bool {
    APP.get()
        .and_then(|app| app.get_webview_window("main"))
        .is_some_and(|window| {
            window.is_visible().unwrap_or(false) && window.is_focused().unwrap_or(false)
        })
}
#[tauri::command]
async fn practice_start(token: u64, shortcut_receipt: Option<u64>) -> Result<u64, String> {
    #[cfg(target_os = "macos")]
    updater::ensure_not_busy()?;
    if !PRACTICE.lock().unwrap().reserve(token) {
        return Err("Practice request is stale or already active.".into());
    }
    let result = configure(move || {
        if !cfg!(target_os = "macos") || !practice_window_ready() {
            return Err("Keep the HandsFree window visible and focused to practice.".into());
        }
        let permissions = unsafe { hf_permissions() };
        let s = state();
        let inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase)
            || inner.practice.is_some()
            || SHORTCUT_CAPTURE.load(Ordering::Acquire)
            || INGRESS.lock().unwrap().current().is_some()
        {
            return Err("Finish the current operation before practicing.".into());
        }
        if !inner.status.model_ready || permissions & REQUIRED_PERMISSIONS != REQUIRED_PERMISSIONS {
            return Err("Finish microphone, permissions and model setup first.".into());
        }
        drop(inner);
        let epoch = CANCELLATION.current();
        {
            let mut gate = PRACTICE.lock().unwrap();
            if gate.active != Some(token) {
                return Err("Practice was cancelled.".into());
            }
            gate.epoch = Some(epoch);
        }
        recording_command_with_receipt(
            None,
            epoch,
            None,
            Some(token),
            shortcut_receipt.unwrap_or(0),
        );
        let inner = s.inner.lock().unwrap();
        if inner.practice != Some(token) || !CANCELLATION.allows(epoch) {
            return Err("Practice was cancelled before recording started.".into());
        }
        Ok(inner.generation)
    })
    .await;
    if result.is_err() {
        revoke_practice(token);
    }
    result
}
#[tauri::command]
async fn practice_finish(token: u64, generation: u64) -> Result<(), String> {
    configure(move || {
        if !practice_window_ready() {
            revoke_practice(token);
            return Err("Practice lost focus.".into());
        }
        if !PRACTICE.lock().unwrap().can_finish(token, generation) {
            return Err("Practice is no longer recording.".into());
        }
        let epoch = state().inner.lock().unwrap().session_epoch;
        recording_command_with_route(Some(Some(generation)), epoch, None, Some(token));
        Ok(())
    })
    .await
}
#[derive(Serialize)]
struct PracticeStatus {
    generation: Option<u64>,
    phase: String,
    text: String,
    input_level: Option<f32>,
    elapsed_seconds: Option<f64>,
    limit_seconds: Option<u32>,
    audio_ready: Option<bool>,
}
#[tauri::command]
async fn practice_status(token: u64) -> PracticeStatus {
    if !practice_window_ready() {
        close_practice();
    }
    // Snapshot, dispatch without Rust locks, then recheck ownership. A main-thread
    // callback may revoke practice while the native observation is in flight.
    let identity = PRACTICE.lock().unwrap().meter_identity(token);
    #[cfg(target_os = "macos")]
    let audio_ready = identity.and_then(|(generation, epoch)| {
        platform::audio_status(generation, epoch).and_then(|status| {
            status
                .get("audioReady")
                .and_then(serde_json::Value::as_bool)
        })
    });
    #[cfg(not(target_os = "macos"))]
    let audio_ready = None;
    let level = identity.and_then(|(generation, epoch)| {
        let value = unsafe { hf_input_level(generation, epoch, delivery_allowed) };
        (value.is_finite() && (0.0..=1.0).contains(&value)).then_some(value)
    });
    let gate = PRACTICE.lock().unwrap();
    if gate.active != Some(token) {
        return PracticeStatus {
            generation: None,
            phase: "cancelled".into(),
            text: String::new(),
            input_level: None,
            elapsed_seconds: None,
            limit_seconds: None,
            audio_ready: None,
        };
    }
    let progress = identity
        .filter(|(_, epoch)| CANCELLATION.allows(*epoch))
        .filter(|_| gate.meter_identity(token) == identity)
        .and_then(|(generation, epoch)| INGRESS.lock().unwrap().get(generation, epoch))
        .map(|session| (session.seconds(), session.limit_seconds()));
    PracticeStatus {
        generation: gate.generation,
        phase: gate.phase.clone(),
        text: gate.text.clone(),
        elapsed_seconds: progress.map(|p| p.0),
        limit_seconds: progress.map(|p| p.1),
        audio_ready: if identity.is_some_and(|(_, epoch)| CANCELLATION.allows(epoch))
            && gate.meter_identity(token) == identity
        {
            audio_ready
        } else {
            None
        },
        input_level: if identity.is_some_and(|(_, epoch)| CANCELLATION.allows(epoch))
            && gate.meter_identity(token) == identity
        {
            level
        } else {
            None
        },
    }
}
#[tauri::command]
async fn list_microphones() -> Result<serde_json::Value, String> {
    #[cfg(target_os = "macos")]
    return tauri::async_runtime::spawn_blocking(platform::microphones)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(not(target_os = "macos"))]
    Err("Microphone selection is available only on macOS.".into())
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn workflow_status() -> Result<WorkflowStatus, String> {
    tauri::async_runtime::spawn_blocking(platform::workflow_snapshot)
        .await
        .map_err(|e| e.to_string())?
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn set_paused(paused: bool) -> Result<WorkflowStatus, String> {
    configure(move || {
        unsafe { hf_paused(paused) };
        refresh_workflow_tray();
        platform::workflow_snapshot()
    })
    .await
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn set_excluded_apps(bundle_ids: Vec<String>) -> Result<WorkflowStatus, String> {
    let ids = storage::normalized_exclusions(bundle_ids)?;
    configure(move || {
        let s = state();
        // Merge under the Store owner: sound/usage writes cannot be overwritten
        // by a snapshot taken before this FIFO action. No native dispatch here.
        let mut inner = s.inner.lock().unwrap();
        let mut updated = inner.store.clone();
        updated.excluded_bundle_ids = ids;
        let path = s.directory.join("usage.json");
        let result = storage::save(&path, &updated);
        if let Err(error) = &result {
            // rename may have succeeded before directory fsync failed. Reconcile
            // the actual readable field, not a fictional rollback of old disk.
            let disk = storage::load(&path).map_err(|read| format!("Settings save failed: {error}; reconciliation failed: {read}"))?;
            updated.excluded_bundle_ids = disk.excluded_bundle_ids;
            inner.status.persistence_error = format!("Exclusion settings durability error: {error}");
        } else {
            inner.status.persistence_error.clear();
        }
        inner.store.excluded_bundle_ids = updated.excluded_bundle_ids.clone();
        let json = cstring(&serde_json::to_string(&updated.excluded_bundle_ids).map_err(|e| e.to_string())?)?;
        drop(inner);
        unsafe { hf_excluded(json.as_ptr()) };
        result.map_err(|e| format!("Exclusion settings could not be durably saved; live policy reconciled with readable disk: {e}"))?;
        platform::workflow_snapshot()
    }).await
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn running_apps() -> Result<Vec<RunningApp>, String> {
    tauri::async_runtime::spawn_blocking(platform::running_app_metadata)
        .await
        .map_err(|e| e.to_string())?
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn set_launch_at_login(enabled: bool) -> Result<LoginStatus, String> {
    configure(move || platform::change_login(enabled)).await
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn open_login_settings() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| unsafe { hf_login_settings() })
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn set_microphone(uid: Option<String>) -> Result<(), String> {
    if let Some(uid) = &uid {
        storage::validate_microphone_uid(uid)?;
    }
    configure(move || {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase) || SHORTCUT_CAPTURE.load(Ordering::Acquire) {
            return Err(
                "Finish dictation and shortcut recording before changing microphone.".into(),
            );
        }
        let mut updated = inner.store.clone();
        updated.microphone_uid = uid.clone();
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        inner.status.microphone_uid = uid;
        inner.status.persistence_error.clear();
        Ok(())
    })
    .await
}
#[cfg(target_os = "macos")]
#[derive(Serialize)]
struct AppearanceStatus {
    appearance: storage::Appearance,
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn set_appearance(appearance: storage::Appearance) -> Result<AppearanceStatus, String> {
    configure(move || {
        // Presentation only: no cancellation, gesture reset, capture or phase gate.
        // AppKit dispatch must never run while Inner is locked.
        if !unsafe { hf_appearance(appearance.native_code()) } {
            return Err("Native appearance could not be applied.".into());
        }
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        let old = inner.store.appearance;
        let mut updated = inner.store.clone();
        updated.appearance = appearance;
        let path = s.directory.join("usage.json");
        let result = storage::save(&path, &updated);
        let actual = match &result {
            Ok(()) => appearance,
            Err(_) => storage::load(&path).map(|disk| disk.appearance).unwrap_or(old),
        };
        inner.store.appearance = actual;
        inner.status.appearance = actual;
        inner.status.persistence_error = result.as_ref().err()
            .map(|e| format!("Appearance durability error: {e}")).unwrap_or_default();
        drop(inner);
        if actual != appearance && !unsafe { hf_appearance(actual.native_code()) } {
            return Err("Native appearance reconciliation failed.".into());
        }
        result.map_err(|e| format!("Appearance could not be durably saved; live appearance reconciled with readable disk (or last known preference): {e}"))?;
        Ok(AppearanceStatus { appearance: actual })
    }).await
}
#[tauri::command]
async fn set_sounds(enabled: bool) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        #[cfg(target_os = "macos")]
        updater::ensure_not_busy()?;
        let mut updated = inner.store.clone();
        updated.sounds = enabled;
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        inner.status.sounds = enabled;
        inner.status.persistence_error.clear();
        drop(inner);
        unsafe {
            hf_sounds(enabled);
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn set_recording_limit(seconds: u32) -> Result<(), String> {
    storage::validate_recording_limit(seconds)?;
    tauri::async_runtime::spawn_blocking(move || {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        #[cfg(target_os = "macos")]
        updater::ensure_not_busy()?;
        let mut updated = inner.store.clone();
        updated.recording_limit = seconds;
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        inner.status.recording_limit = seconds;
        inner.status.persistence_error.clear();
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn capture_shortcut(active: bool) -> Result<(), String> {
    configure(move || {
        if active && !shortcut_edit_allowed(&state().inner.lock().unwrap().status.phase) {
            return Err("Finish dictation before recording a shortcut.".into());
        }
        CANCELLATION.cancel();
        SHORTCUT_CAPTURE.store(active, Ordering::Release);
        unsafe { hf_capture_shortcut(active) };
        CANCELLATION.cancel();
        Ok(())
    })
    .await
}
#[tauri::command]
async fn set_compatibility_paste(enabled: bool) -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = enabled;
        Err("Compatibility paste is available only on macOS.".into())
    }
    #[cfg(target_os = "macos")]
    configure(move || {
        let s = state();
        let inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase) || SHORTCUT_CAPTURE.load(Ordering::Acquire) {
            return Err("Finish dictation and shortcut recording before changing delivery.".into());
        }
        let old = inner.store.compatibility_paste;
        drop(inner);
        CANCELLATION.cancel();
        if !unsafe { hf_compatibility(enabled) } {
            return Err("Delivery mode could not be changed.".into());
        }
        let mut inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase) || SHORTCUT_CAPTURE.load(Ordering::Acquire) {
            drop(inner);
            unsafe {
                hf_compatibility(old);
            }
            CANCELLATION.cancel();
            return Err("Please wait for the current operation before changing delivery.".into());
        }
        let mut updated = inner.store.clone();
        updated.compatibility_paste = enabled;
        if let Err(error) = storage::save(&s.directory.join("usage.json"), &updated) {
            drop(inner);
            unsafe {
                hf_compatibility(old);
            }
            CANCELLATION.cancel();
            return Err(error);
        }
        CANCELLATION.cancel();
        inner.store = updated;
        inner.status.compatibility_paste = enabled;
        inner.status.persistence_error.clear();
        Ok(())
    })
    .await
}
#[cfg(target_os = "macos")]
#[tauri::command]
async fn set_voice_activation(enabled: bool) -> Result<(), String> {
    configure(move || {
        if enabled && unsafe { hf_voice_permission(false) } == 4 {
            return Err("On-device English speech recognition is unavailable on this Mac.".into());
        }
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase) || SHORTCUT_CAPTURE.load(Ordering::Acquire) {
            return Err("Finish recording before changing voice activation.".into());
        }
        if enabled && inner.store.microphone_uid.is_some() {
            return Err(
                "Select System default as the microphone before enabling voice activation.".into(),
            );
        }
        let mut updated = inner.store.clone();
        updated.voice_activation = enabled;
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        drop(inner);
        unsafe {
            if !hf_voice_listener(enabled, voice_eligible, voice_epoch, voice_detected) {
                return Err(
                    "Voice activation is disabled. The microphone listener is still shutting down."
                        .into(),
                );
            }
            if enabled {
                hf_voice_permission(true);
            }
        }
        Ok(())
    })
    .await
}
#[tauri::command]
async fn set_recording_mode(mode: storage::RecordingMode) -> Result<(), String> {
    configure(move || {
        let s = state();
        let inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase) || SHORTCUT_CAPTURE.load(Ordering::Acquire) {
            return Err("Finish dictation and shortcut recording before changing the mode.".into());
        }
        let old = inner.store.recording_mode;
        drop(inner);
        CANCELLATION.cancel(); // Quarantine already-enqueued physical presses.
        let apply =
            |mode| unsafe { hf_mode(i32::from(mode == storage::RecordingMode::PushToTalk)) };
        if !apply(mode) {
            let restored = apply(old);
            CANCELLATION.cancel();
            return Err(if restored { "Shortcut monitoring is unavailable. Mode was not changed." } else { "Shortcut monitoring is unavailable and could not be restored. Your saved mode was not changed." }.into());
        }
        // Other preferences may have changed while waiting for the native owner.
        // Merge against the fresh store, retaining the disk/state transaction.
        let mut inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase) {
            drop(inner);
            apply(old);
            CANCELLATION.cancel();
            return Err("Please wait for the current operation before changing the mode.".into());
        }
        let mut updated = inner.store.clone();
        updated.recording_mode = mode;
        if let Err(error) = storage::save(&s.directory.join("usage.json"), &updated) {
            drop(inner);
            let restored = apply(old);
            CANCELLATION.cancel();
            return Err(if restored { error } else { format!("{error}. Shortcut monitoring could not be restored; your saved mode was not changed.") });
        }
        CANCELLATION.cancel();
        inner.store = updated;
        inner.status.recording_mode = mode;
        inner.status.persistence_error.clear();
        Ok(())
    })
    .await
}
#[tauri::command]
async fn set_shortcut(shortcut: shortcut::Shortcut) -> Result<(), String> {
    shortcut.validate()?;
    configure(move || {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        if !shortcut_edit_allowed(&inner.status.phase) {
            return Err("Finish dictation before changing the shortcut.".into());
        }
        let mut updated = inner.store.clone();
        updated.shortcut = shortcut.clone();
        #[cfg(windows)]
        shortcut::replace_checked(
            &inner.store.shortcut,
            &shortcut,
            |binding| unsafe { hf_try_shortcut(binding.keycode().unwrap(), binding.modifiers) },
            || storage::save(&s.directory.join("usage.json"), &updated),
        )?;
        #[cfg(not(windows))]
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        inner.status.shortcut = shortcut.clone();
        inner.status.shortcut_label = shortcut.label();
        inner.status.message = format!("Select a text field and press {}.", shortcut.label());
        inner.status.persistence_error.clear();
        drop(inner);
        CANCELLATION.cancel();
        GESTURE
            .lock()
            .unwrap()
            .event_with_epoch(6, Instant::now(), CANCELLATION.current());
        #[cfg(not(windows))]
        unsafe {
            hf_shortcut(shortcut.keycode().unwrap(), shortcut.modifiers);
        }
        CANCELLATION.cancel();
        Ok(())
    })
    .await
}
#[tauri::command]
async fn set_sound_style(style: String) -> Result<(), String> {
    storage::validate_sound_style(&style)?;
    tauri::async_runtime::spawn_blocking(move || {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        #[cfg(target_os = "macos")]
        updater::ensure_not_busy()?;
        if !preview_allowed(&inner.status.phase) {
            return Err("Finish dictation before changing the sound.".into());
        }
        let mut updated = inner.store.clone();
        updated.sound_style = style.clone();
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        inner.status.sound_style = style.clone();
        inner.status.persistence_error.clear();
        drop(inner);
        unsafe {
            hf_sound_style(if style == "warm" { 1 } else { 0 });
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn set_sound_volume(volume: f32) -> Result<(), String> {
    storage::validate_volume(volume)?;
    tauri::async_runtime::spawn_blocking(move || {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        #[cfg(target_os = "macos")]
        updater::ensure_not_busy()?;
        let mut updated = inner.store.clone();
        updated.sound_volume = volume;
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        inner.status.sound_volume = volume;
        inner.status.persistence_error.clear();
        drop(inner);
        unsafe {
            hf_sound_volume(volume / 100.0);
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
fn preview_allowed(phase: &str) -> bool {
    // Output-only preview needs no capture readiness; native ownership is
    // rechecked separately, including sessions that are still retiring.
    matches!(
        phase,
        "idle" | "copied" | "error" | "setup_required" | "not_pasted"
    )
}
fn shortcut_edit_allowed(phase: &str) -> bool {
    matches!(
        phase,
        "idle" | "setup_required" | "not_pasted" | "copied" | "error"
    )
}
#[tauri::command]
async fn preview_sound() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| {
        #[cfg(target_os = "macos")]
        updater::ensure_not_busy()?;
        if !preview_allowed(&state().inner.lock().unwrap().status.phase) {
            return Err("Preview is available only while idle.".into());
        }
        // Native checks again on AppKit's queue: recording may start after the
        // phase snapshot. No state lock is held while dispatching to AppKit.
        if unsafe { hf_preview_sound() } {
            Ok(())
        } else {
            Err("Sound is busy. Try again when idle.".into())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}
#[cfg(test)]
mod sound_tests {
    #[test]
    fn phase_policy_matches_shared_frontend_contract() {
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../tests/fixtures/action-policy.json")).unwrap();
        for row in rows {
            let phase = row["phase"].as_str().unwrap();
            assert_eq!(
                super::shortcut_edit_allowed(phase),
                row["editConfiguration"].as_bool().unwrap(),
                "configuration: {phase}"
            );
            assert_eq!(
                super::preview_allowed(phase),
                row["previewSound"].as_bool().unwrap(),
                "preview: {phase}"
            );
            assert_eq!(
                super::logic::can_cancel(phase),
                row["cancel"].as_bool().unwrap(),
                "cancel: {phase}"
            );
            #[cfg(target_os = "macos")]
            assert_eq!(
                super::updater::idle_allowed(phase, false, false, false),
                row["installUpdate"].as_bool().unwrap(),
                "install: {phase}"
            );
        }
    }
    #[test]
    fn focus_after_release_revokes_processing_epoch_even_after_returning() {
        use super::*;
        for source in [1, 2] {
            let coordinator = Mutex::new(hold::Coordinator::new());
            let cancellation = cancellation::CancellationEpoch::new();
            let generation = AtomicU64::new(10);
            let (tx, rx) = std::sync::mpsc::channel();
            let event = |edge, key| {
                route_gesture(
                    edge,
                    key,
                    &coordinator,
                    &cancellation,
                    &generation,
                    |control, epoch| {
                        tx.send((control, epoch)).unwrap();
                    },
                )
            };
            let key = hold::Key(source, 1);
            event(1, key);
            let (_, session_epoch) = rx.try_recv().unwrap();
            assert!(coordinator.lock().unwrap().accept(key, 10));
            event(2, key);
            rx.try_recv().unwrap();
            assert_eq!(coordinator.lock().unwrap().release(key), Some(10));
            event(3, key); // Observed application/field focus away, during inference.
            assert!(!cancellation.allows(session_epoch));
            assert!(matches!(rx.try_recv().unwrap().0, Control::Cancel));
            event(3, key); // Returning to the original field cannot restore the epoch.
            assert!(rx.try_recv().is_err());
            assert!(!cancellation.allows(session_epoch));
            assert_eq!(coordinator.lock().unwrap().complete(10), vec![key]);
            let new = hold::Key(source, 2);
            generation.store(11, Ordering::Release);
            event(1, new);
            let (_, new_epoch) = rx.try_recv().unwrap();
            assert!(coordinator.lock().unwrap().accept(new, 11));
            event(3, key); // A late old native focus callback is inert.
            assert!(rx.try_recv().is_err());
            assert!(cancellation.allows(new_epoch));
        }
    }
    #[test]
    fn hold_receipt_fifo_identity_cancel_and_configuration_barrier() {
        use super::*;
        let coordinator = Mutex::new(hold::Coordinator::new());
        let cancellation = cancellation::CancellationEpoch::new();
        let generation = AtomicU64::new(20);
        let (tx, rx) = std::sync::mpsc::channel();
        let event = |edge, key| {
            route_gesture(
                edge,
                key,
                &coordinator,
                &cancellation,
                &generation,
                |control, epoch| {
                    tx.send((control, epoch)).unwrap();
                },
            )
        };
        let a = hold::Key(1, 1);
        event(1, a);
        event(2, a);
        let (Control::Press(key), epoch) = rx.try_recv().unwrap() else {
            panic!("FIFO press missing")
        };
        assert_eq!(key, a);
        assert!(cancellation.allows(epoch));
        assert!(coordinator.lock().unwrap().accept(a, 20));
        assert!(!coordinator.lock().unwrap().can_start(20));
        assert!(matches!(rx.try_recv().unwrap().0, Control::Release(k) if k == a));
        assert_eq!(coordinator.lock().unwrap().release(a), Some(20));
        coordinator.lock().unwrap().complete(20);
        // A rejected press while another generation is processing never owns it.
        let b = hold::Key(2, 1);
        event(1, b);
        event(3, b);
        let (_, epoch) = rx.try_recv().unwrap();
        assert!(cancellation.allows(epoch));
        assert!(rx.try_recv().is_err());
        assert!(!coordinator.lock().unwrap().accept(b, 20));
        event(2, b);
        rx.try_recv().unwrap();
        coordinator.lock().unwrap().release(b);
        // An accepted hold cancels immediately, before the FIFO can execute.
        let c = hold::Key(1, 2);
        event(1, c);
        rx.try_recv().unwrap();
        assert!(coordinator.lock().unwrap().accept(c, 20));
        event(3, c);
        assert!(!cancellation.allows(epoch));
        assert!(matches!(rx.try_recv().unwrap().0, Control::Cancel));
        generation.store(21, Ordering::Release);
        event(3, c);
        assert!(rx.try_recv().is_err());
        // A mode/binding reset invalidates a queued press, not a newer session.
        let d = hold::Key(1, 3);
        event(1, d);
        let (_, old_epoch) = rx.try_recv().unwrap();
        cancellation.cancel();
        assert!(!cancellation.allows(old_epoch));
    }
    #[test]
    fn native_finish_inputs_share_fifo_and_cancel_revokes_pending_finish() {
        use super::*;
        // Actual native-event routing, with a mock worker instead of AppKit,
        // microphone, global app state or audio playback.
        let (sender, receiver) = std::sync::mpsc::channel();
        let cancellation = cancellation::CancellationEpoch::new();
        let gesture = Mutex::new(logic::FnGesture::new());
        let event = |value| {
            route_native_event(value, &gesture, &cancellation, |control, epoch| {
                sender.send((control, epoch)).unwrap();
            });
        };
        for events in [&[1, 2][..], &[5][..], &[7][..]] {
            event(6);
            for value in events {
                event(*value);
            }
            let (control, epoch) = receiver.try_recv().unwrap();
            assert!(cancellation.allows(epoch));
            let request = match control {
                Control::Toggle => None,
                Control::Finish(generation) => Some(generation),
                _ => panic!("Not a recording command"),
            };
            assert!(request.is_none_or(|generation| logic::can_finish("recording", 1, generation)));
            // A mock worker changes phase before calling native Finish; a
            // repeated tick/limit cannot trigger the native stop/cue twice.
            assert!(!logic::can_finish("processing", 1, request.flatten()));
            assert!(receiver.try_recv().is_err());
        }
        sender
            .send((Control::Finish(Some(1)), cancellation.current()))
            .unwrap(); // Duration limit.
        event(4); // Receipt-time cancellation, before FIFO execution.
        let (finish, old_epoch) = receiver.try_recv().unwrap();
        assert!(matches!(finish, Control::Finish(Some(1))));
        assert!(!cancellation.allows(old_epoch));
        let (cancel, new_epoch) = receiver.try_recv().unwrap();
        assert!(matches!(cancel, Control::Cancel));
        assert!(cancellation.allows(new_epoch));
        // Finish while the start cue is pending uses the same request, but
        // native CaptureEnd suppresses playback when stop reports not started.
        event(1);
        event(5);
        event(2);
        assert!(matches!(
            receiver.try_recv().unwrap().0,
            Control::Finish(None)
        ));
        assert!(
            receiver.try_recv().is_err(),
            "Tick suppresses held Fn release"
        );
    }
    #[test]
    fn shortcut_setup_does_not_require_a_working_old_shortcut() {
        for phase in ["idle", "setup_required", "not_pasted", "copied", "error"] {
            assert!(super::shortcut_edit_allowed(phase));
        }
        for phase in ["recording", "processing", "downloading", "unknown"] {
            assert!(!super::shortcut_edit_allowed(phase));
        }
    }
    #[test]
    fn preview_allows_quiescent_phases_without_capture_readiness() {
        for phase in ["idle", "copied", "error", "setup_required", "not_pasted"] {
            assert!(super::preview_allowed(phase), "{phase}");
        }
        for phase in [
            "recording",
            "processing",
            "downloading",
            "unknown",
            "",
            "new_phase",
        ] {
            assert!(!super::preview_allowed(phase), "{phase}");
        }
    }
}
#[tauri::command]
async fn reset_stats(confirmed: bool) -> Result<(), String> {
    if !confirmed {
        return Err("Confirm before resetting usage totals.".into());
    }
    tauri::async_runtime::spawn_blocking(|| {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        #[cfg(target_os = "macos")]
        updater::ensure_not_busy()?;
        let mut updated = inner.store.clone();
        updated.stats = storage::Stats::default();
        storage::save(&s.directory.join("usage.json"), &updated)?;
        inner.store = updated;
        inner.status.stats = inner.store.stats.clone();
        inner.status.persistence_error.clear();
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn copy_transcript() -> Result<(), String> {
    let text = state().inner.lock().unwrap().status.transcript.clone();
    if text.is_empty() {
        return Err("No transcript to copy yet.".into());
    }
    #[cfg(windows)]
    if unsafe { hf_copy_checked(cstring(&text)?.as_ptr()) } != 0 {
        return Err(
            "Windows could not copy the transcript. The clipboard may be busy; try again.".into(),
        );
    }
    #[cfg(not(windows))]
    unsafe {
        hf_copy(cstring(&text)?.as_ptr());
    }
    Ok(())
}
fn cancel_inner() {
    let s = state();
    let mut inner = s.inner.lock().unwrap();
    // A cancellation enqueued earlier must not cancel a genuinely newer tap
    // whose receipt epoch already includes that cancellation.
    if CANCELLATION.allows(inner.session_epoch) {
        return;
    }
    if !logic::can_cancel(&inner.status.phase) {
        return;
    }
    inner.status.phase = "processing".into();
    inner.status.message = "Cancelling…".into();
    drop(inner);
    unsafe {
        hf_cancel_audio();
        hf_discard_target();
        hf_overlay(0);
    }
    if let Some(session) = INGRESS.lock().unwrap().current() {
        session.cancel();
    }
}
fn toggle_recording(finish: Option<Option<u64>>, epoch: u64) {
    recording_command(finish, epoch, None);
}
fn recording_command(finish: Option<Option<u64>>, epoch: u64, press: Option<hold::Key>) {
    recording_command_with_route(finish, epoch, press, None);
}
fn recording_command_with_route(
    finish: Option<Option<u64>>,
    epoch: u64,
    press: Option<hold::Key>,
    practice: Option<u64>,
) {
    recording_command_with_receipt(finish, epoch, press, practice, 0);
}
fn recording_command_with_receipt(
    finish: Option<Option<u64>>,
    epoch: u64,
    press: Option<hold::Key>,
    practice: Option<u64>,
    receipt: u64,
) {
    recording_command_with_origin(finish, epoch, press, practice, receipt, false);
}
fn recording_command_with_origin(
    finish: Option<Option<u64>>,
    epoch: u64,
    press: Option<hold::Key>,
    practice: Option<u64>,
    receipt: u64,
    voice: bool,
) {
    #[cfg(not(target_os = "macos"))]
    let _ = receipt;
    if !CANCELLATION.allows(epoch) {
        return;
    }
    let s = state();
    let mut inner = s.inner.lock().unwrap();
    #[cfg(target_os = "macos")]
    if updater::busy() {
        return;
    }
    #[cfg(target_os = "macos")]
    if voice && (!voice_admission(&inner) || SHORTCUT_CAPTURE.load(Ordering::Acquire)) {
        return;
    }
    if practice.is_none() && (inner.practice.is_some() || PRACTICE.lock().unwrap().active.is_some())
    {
        // Only a generation-scoped native limit/failure may finish practice.
        if !(inner.practice.is_some() && finish == Some(Some(inner.generation))) {
            return;
        }
    }
    if let Some(token) = practice {
        if PRACTICE.lock().unwrap().active != Some(token) {
            return;
        }
        if finish.is_none() && (inner.status.phase == "recording" || inner.practice.is_some()) {
            return;
        }
        if finish.is_some() && inner.practice != Some(token) {
            return;
        }
    }
    if let Some(key) = press {
        if inner.store.recording_mode != storage::RecordingMode::PushToTalk
            || SHORTCUT_CAPTURE.load(Ordering::Acquire)
            || inner.status.phase == "recording"
            || !holds().lock().unwrap().pending(key)
        {
            return;
        }
    }
    if !CANCELLATION.allows(epoch) {
        return;
    }
    if let Some(generation) = finish {
        if !logic::can_finish(&inner.status.phase, inner.generation, generation) {
            return;
        }
    }
    if inner.status.phase == "recording" {
        if inner.practice.is_some() {
            PRACTICE.lock().unwrap().phase = "processing".into();
        }
        inner.status.phase = "processing".into();
        inner.status.message = "Transcribing locally…".into();
        drop(inner);
        unsafe {
            hf_finish(epoch, delivery_allowed);
            hf_overlay(2);
        }
        if let Some(session) = INGRESS.lock().unwrap().current() {
            session.finish(None);
        }
        return;
    }
    if ["processing", "downloading"].contains(&inner.status.phase.as_str()) {
        return;
    }
    if INGRESS.lock().unwrap().current().is_some() {
        return;
    }
    let permissions = unsafe { hf_permissions() };
    if !inner.status.model_ready
        || permissions & platform::REQUIRED_PERMISSIONS != platform::REQUIRED_PERMISSIONS
    {
        inner.status.phase = "setup_required".into();
        inner.status.message =
            logic::setup_message(permissions, inner.status.model_ready, inner.status.hotkey)
                .unwrap_or_default();
        unsafe {
            hf_overlay(3);
        }
        return;
    }
    inner.generation += 1;
    inner.session_epoch = epoch;
    let generation = inner.generation;
    if let Some(token) = practice {
        if !PRACTICE.lock().unwrap().bind(token, generation) {
            return;
        }
    }
    inner.practice = practice;
    SESSION_GENERATION.store(generation, Ordering::Release);
    if let Some(key) = press {
        if !holds().lock().unwrap().accept(key, generation) {
            return;
        }
    }
    let limit = inner.store.recording_limit;
    let voice_control = if voice {
        streaming::VoiceControl::WakeStarted
    } else if cfg!(target_os = "macos") && inner.store.voice_activation {
        streaming::VoiceControl::FinishOnly
    } else {
        streaming::VoiceControl::Off
    };
    let session = Arc::new(streaming::Session::with_voice(
        generation,
        epoch,
        limit,
        voice_control,
    ));
    if !INGRESS.lock().unwrap().start(session.clone()) {
        return;
    }
    inner.status.phase = "recording".into();
    inner.status.message = if session.voice_finish_enabled() {
        "Pause, then say Send it to finish. Escape cancels.".into()
    } else if inner.store.recording_mode == storage::RecordingMode::PushToTalk {
        format!(
            "Release {} to finish, Escape to cancel. Maximum {} minutes.",
            inner.store.shortcut.label(),
            limit / 60
        )
    } else {
        format!(
            "Press {} to finish, Escape to cancel. Maximum {} minutes.",
            inner.store.shortcut.label(),
            limit / 60
        )
    };
    #[cfg(target_os = "macos")]
    let microphone_uid = inner
        .store
        .microphone_uid
        .as_ref()
        .map(|uid| std::ffi::CString::new(uid.as_str()).expect("validated microphone UID"));
    drop(inner);
    #[cfg(target_os = "macos")]
    let started = unsafe {
        hf_record(
            generation,
            epoch,
            practice.is_some(),
            receipt,
            microphone_uid
                .as_ref()
                .map_or(std::ptr::null(), |uid| uid.as_ptr()),
            limit,
            recording_elapsed,
            delivery_allowed,
            capture_audio,
            voice,
        )
    };
    #[cfg(not(target_os = "macos"))]
    let started = unsafe { hf_record(generation, epoch, delivery_allowed, capture_audio) };
    if started && CANCELLATION.allows(epoch) {
        unsafe {
            hf_overlay(1);
        }
    } else {
        session.finish(
            if !capture_start_allowed(generation) && CANCELLATION.allows(epoch) {
                None
            } else {
                Some("Microphone could not start. Check permissions and reconnect the selected input, or choose another microphone in Settings.".into())
            },
        );
    }
    std::thread::spawn(move || transcribe(session));
}
fn transcribe(session: Arc<streaming::Session>) {
    let s = state();
    let result = infer(&session, &model_path(&s));
    let epoch = session.epoch;
    enqueue_at(Control::Complete(session, result), epoch);
}
#[cfg(target_os = "macos")]
extern "C" fn recording_elapsed(generation: u64, epoch: u64) -> f64 {
    if !CANCELLATION.allows(epoch) {
        return 0.0;
    }
    let session = INGRESS.lock().unwrap().get(generation, epoch);
    session
        .filter(|s| !s.cancelled.load(Ordering::Acquire))
        .map_or(0.0, |s| s.seconds())
}
fn complete_transcription(session: Arc<streaming::Session>, result: Result<String, String>) {
    let s = state();
    let generation = session.generation;
    let epoch = session.epoch;
    {
        let inner = s.inner.lock().unwrap();
        if inner.generation != generation || inner.session_epoch != epoch {
            return;
        }
    }
    if INGRESS.lock().unwrap().get(generation, epoch).is_none() {
        return;
    }
    // All native teardown and final delivery execute on the same FIFO as
    // start/finish/cancel. An early failure cannot race Finish's overlay, and a
    // stale completion cannot stop or discard a newer session's native target.
    // Even early inference failure/cancellation must drain the native producer
    // before acknowledging teardown and allowing a new session.
    unsafe {
        if CANCELLATION.allows(epoch) {
            hf_stop(); // Preserve an already-playing normal finish cue.
        } else {
            hf_cancel_audio();
            hf_stop(); // Retirement barrier before releasing INGRESS/idle.
        }
    }
    session.finish(None);
    let result = session
        .check()
        .and(result)
        .map(|text| transcript::clean(&text));
    let seconds = session.seconds();
    let practice_destination = s.inner.lock().unwrap().practice.is_some();
    let focused = !practice_destination || practice_window_ready();
    let mut inner = s.inner.lock().unwrap();
    if inner.generation != generation {
        return;
    }
    INGRESS.lock().unwrap().release(generation, epoch);
    if let Some(token) = inner.practice.take() {
        // This destination was fixed before native capture. Never fall through
        // to native delivery, clipboard, normal transcript, or usage persistence.
        let mut gate = PRACTICE.lock().unwrap();
        gate.complete(
            token,
            generation,
            CANCELLATION.allows(epoch) && focused,
            result,
        );
        inner.status.phase = "idle".into();
        inner.status.message = "Practice finished. No text was pasted or saved.".into();
        drop(gate);
        drop(inner);
        unsafe {
            hf_discard_target();
            hf_overlay(0);
        }
        return;
    }
    if !CANCELLATION.allows(epoch) {
        inner.status.phase = "idle".into();
        inner.status.message = "Cancelled.".into();
        unsafe {
            hf_discard_target();
            hf_overlay(0);
        }
        return;
    }
    match result {
        Ok(text) if text.is_empty() => {
            inner.status.phase = "idle".into();
            inner.status.message = logic::NO_SPEECH_MESSAGE.into();
            unsafe {
                hf_discard_target();
                hf_overlay(4);
            }
        }
        Ok(text) => {
            drop(inner);
            let result = match cstring(&text) {
                Ok(p) => unsafe {
                    #[cfg(target_os = "macos")]
                    {
                        hf_paste_generation(p.as_ptr(), generation, epoch, delivery_allowed)
                    }
                    #[cfg(windows)]
                    {
                        hf_paste(p.as_ptr(), epoch, delivery_allowed)
                    }
                },
                Err(_) => {
                    unsafe { hf_discard_target() };
                    -1
                }
            };
            // A focus change between shortcut receipt and capture can still
            // land on our own window. Never turn that test into clipboard/usage.
            if result == 15 {
                let mut inner = s.inner.lock().unwrap();
                if inner.generation != generation {
                    return;
                }
                inner.status.phase = "idle".into();
                inner.status.message =
                    "Use the microphone in the practice panel to test dictation here.".into();
                drop(inner);
                unsafe {
                    hf_discard_target();
                    hf_overlay(0);
                }
                return;
            }
            // Submitted Paste is not acknowledged by macOS: never copy again
            // after submission. Refusals keep the same insertion-safe text.
            let copy_result =
                if !session.voice_started() && logic::should_copy_fallback(&text, result) {
                    match cstring(&text) {
                        Ok(p) => unsafe { hf_copy_fallback(p.as_ptr(), epoch, delivery_allowed) },
                        Err(_) => -1,
                    }
                } else {
                    -1
                };
            let mut inner = s.inner.lock().unwrap();
            if inner.generation != generation {
                return;
            }
            let mut completed_stats = inner.store.stats.clone();
            completed_stats.record(&text, seconds);
            // Cancellation can arrive while hf_paste waits for the main thread,
            // including while inner is locked. Never publish a cancelled result.
            if result == 16
                || copy_result == 16
                || CANCELLATION
                    .accept(epoch, || {
                        inner.store.stats = completed_stats;
                        inner.status.stats = inner.store.stats.clone();
                        inner.status.transcript = text;
                    })
                    .is_none()
            {
                inner.status.phase = "idle".into();
                inner.status.message = "Cancelled.".into();
                unsafe {
                    hf_discard_target();
                    hf_overlay(0);
                }
                return;
            }
            let pasted = result == 0;
            let copied = copy_result == 0;
            inner.status.phase = if pasted {
                "idle"
            } else if copied {
                "copied"
            } else {
                "not_pasted"
            }
            .into();
            inner.status.message = if copied {
                logic::copied_message(result)
            } else {
                logic::paste_message(result)
            };
            unsafe {
                hf_overlay(if pasted {
                    0
                } else if copied {
                    5
                } else {
                    3
                });
            }
            // Disk sync is deliberately after delivery, never between inference
            // completion and the final native focus / cancellation boundary.
            inner.status.persistence_error =
                storage::save(&s.directory.join("usage.json"), &inner.store)
                    .err()
                    .map(|e| format!("Usage couldn’t be saved: {e}"))
                    .unwrap_or_default();
        }
        Err(e) => {
            inner.status.phase = "error".into();
            inner.status.message = e;
            unsafe {
                hf_discard_target();
                hf_overlay(3);
            }
        }
    }
}
// whisper-rs 0.16.0's safe abort trampoline casts Box<Box<dyn FnMut()>>
// to the concrete closure type (and leaks it). Use a typed, borrowed session
// instead; whisper_full invokes this synchronously, and only atomics are read.
unsafe extern "C" fn inference_aborted(data: *mut std::ffi::c_void) -> bool {
    let session = unsafe { &*data.cast::<streaming::Session>() };
    !CANCELLATION.allows(session.epoch) || session.cancelled.load(Ordering::Acquire)
}

fn infer(session: &Arc<streaming::Session>, model: &Path) -> Result<String, String> {
    streaming::run_with_voice(
        session,
        || {
            let mut context_params = WhisperContextParameters::default();
            context_params.use_gpu(cfg!(target_os = "macos"));
            WhisperContext::new_with_params(model, context_params)
                .map_err(|e| format!("Cannot load model: {e}"))
        },
        |context, samples| {
            let mut state = context.create_state().map_err(|e| e.to_string())?;
            let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
            params.set_language(Some("en"));
            params.set_translate(false);
            params.set_n_threads(4);
            params.set_print_special(false);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            params.set_no_context(true);
            params.set_suppress_blank(true);
            // SAFETY: session's Arc outlives this synchronous full() call.
            // The callback never mutates the pointee or retains its pointer.
            unsafe {
                params.set_abort_callback(Some(inference_aborted));
                params.set_abort_callback_user_data(Arc::as_ptr(session).cast_mut().cast());
            }
            // No rewriting, punctuation pass, or filler removal. Whisper can still omit disfluencies.
            params.set_initial_prompt("Um, uh, well, you know, I mean, like, hmm. This is a verbatim transcript, including hesitations and repeated words.");
            state
                .full(params, samples)
                .map_err(|e| {
                    if !CANCELLATION.allows(session.epoch)
                        || session.cancelled.load(Ordering::Acquire)
                    {
                        "Cancelled.".into()
                    } else {
                        format!("Transcription failed: {e}. Try again; if it continues, quit and reopen HandsFree.")
                    }
                })?;
            let mut output = String::new();
            for segment in state.as_iter() {
                if segment.no_speech_probability() > 0.6 {
                    continue;
                }
                output.push_str(segment.to_str().map_err(|e| e.to_string())?);
            }
            Ok(logic::insertion_text(&output))
        },
        || enqueue_at(Control::Finish(Some(session.generation)), session.epoch),
    )
}

#[cfg(test)]
#[test]
fn abort_callback_reads_the_actual_session() {
    let session = Arc::new(streaming::Session::new(1, CANCELLATION.current(), 120));
    let data = Arc::as_ptr(&session).cast_mut().cast();
    assert!(!unsafe { inference_aborted(data) });
    session.cancel();
    assert!(unsafe { inference_aborted(data) });
    let stale = streaming::Session::new(2, CANCELLATION.current().wrapping_sub(1), 120);
    assert!(unsafe { inference_aborted((&stale as *const streaming::Session).cast_mut().cast()) });
}

#[cfg(test)]
#[test]
#[ignore = "requires HANDSFREE_TEST_MODEL pointing at an existing model; no download or microphone"]
fn real_model_pipeline_smoke() {
    let model = std::env::var_os("HANDSFREE_TEST_MODEL").expect("existing local model path");
    let session = Arc::new(streaming::Session::new(1, CANCELLATION.current(), 300));
    // Synthetic signal only: tests backend execution, not recognition accuracy.
    let mut audio: Vec<f32> = (0..8 * streaming::RATE)
        .map(|i| (i as f32 * 0.0864).sin() * 0.02)
        .collect();
    audio.extend(vec![0.; streaming::RATE]);
    audio.extend(vec![0.02; 960]);
    let worker_session = session.clone();
    let worker = std::thread::spawn(move || infer(&worker_session, &PathBuf::from(model)));
    session.push(&audio);
    // The first pause chunk is available before Finish; the short tail is
    // delivered afterward using the same context and a fresh inference state.
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(
        !worker.is_finished(),
        "worker waits for Finish after its early chunk"
    );
    session.finish(None);
    worker
        .join()
        .unwrap()
        .expect("real backend accepts pause chunk and short tail");
}

#[tauri::command]
async fn download_model() -> Result<(), String> {
    {
        let s = state();
        let mut inner = s.inner.lock().unwrap();
        #[cfg(target_os = "macos")]
        updater::ensure_not_busy()?;
        if inner.status.model_ready {
            return Ok(());
        }
        if ["recording", "processing", "downloading"].contains(&inner.status.phase.as_str()) {
            return Err("Please wait for the current operation.".into());
        }
        inner.status.phase = "downloading".into();
        inner.status.progress = 0.;
        inner.status.message = if cfg!(target_os = "macos") {
            "Downloading the speech model from Hugging Face."
        } else {
            "Downloading from Hugging Face. This is the only network operation."
        }
        .into();
    }
    let result = download().await;
    let s = state();
    let mut inner = s.inner.lock().unwrap();
    match &result {
        Ok(_) => {
            inner.status.model_ready = true;
            inner.status.phase = "idle".into();
            inner.status.message =
                "Model verified. Finish permissions, then use your shortcut in a text field."
                    .into();
        }
        Err(e) => {
            inner.status.phase = "error".into();
            inner.status.message = format!("Download failed: {e}. You can retry.");
        }
    }
    result
}
async fn download() -> Result<(), String> {
    let s = state();
    let partial = s.directory.join("model.download");
    let result: Result<(), String> = async {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(1800))
            .build()
            .map_err(|e| e.to_string())?;
        let response = client
            .get(MODEL_URL)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
        let mut stream = response.bytes_stream();
        let mut file = tokio::fs::File::create(&partial)
            .await
            .map_err(|e| e.to_string())?;
        let mut hash = Sha256::new();
        let mut total = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            total += chunk.len() as u64;
            if total > MODEL_SIZE {
                return Err("Unexpected model size".into());
            }
            hash.update(&chunk);
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
            s.inner.lock().unwrap().status.progress = total as f32 / MODEL_SIZE as f32 * 100.;
        }
        file.sync_all().await.map_err(|e| e.to_string())?;
        drop(file);
        if total != MODEL_SIZE || format!("{:x}", hash.finalize()) != MODEL_HASH {
            return Err("Model checksum mismatch".into());
        }
        storage::replace_file(&partial, &model_path(&s)).map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(partial).await;
    }
    result
}
fn show_settings(app: &tauri::AppHandle) {
    show_dashboard_section(app, "overview");
}
fn show_dashboard_section(app: &tauri::AppHandle, section: &'static str) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = handle.get_webview_window("main") {
            unsafe { hf_dashboard_visible(true) };
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            let _ = window.emit("dashboard-navigate", section);
        }
    });
}
fn handle_permission_args(app: &tauri::AppHandle, args: &[String]) {
    let requests = logic::permission_requests(args);
    if !requests.microphone && !requests.accessibility {
        return;
    }
    show_settings(app);
    // Only explicit setup arguments request consent; never start capture/download.
    if requests.accessibility {
        PERMISSION_REQUESTS.fetch_or(2, Ordering::Relaxed);
        unsafe { hf_request_accessibility() };
    }
    if requests.microphone {
        PERMISSION_REQUESTS.fetch_or(1, Ordering::Relaxed);
        unsafe { hf_request_microphone() };
    }
    refresh_status();
}
#[cfg(any(target_os = "macos", test))]
fn release_smoke_invocation(args: &[String]) -> Result<bool, &'static str> {
    if !args.iter().any(|arg| arg.starts_with("--release-smoke")) {
        return Ok(false);
    }
    if args == ["--release-smoke"] {
        Ok(true)
    } else {
        Err("Usage: handsfree --release-smoke")
    }
}
#[cfg(target_os = "macos")]
#[tauri::command]
fn open_project_repository() -> Result<(), String> {
    let status = std::process::Command::new("/usr/bin/open")
        .arg("https://github.com/suhaasbadada/handsfree")
        .status()
        .map_err(|_| "Could not open the HandsFree repository.")?;
    if status.success() {
        Ok(())
    } else {
        Err("Could not open the HandsFree repository.".into())
    }
}

fn main() {
    // Explicit diagnostic dispatch precedes all normal app/plugin/model setup.
    // Reject malformed smoke invocations, never fall through into normal launch.
    #[cfg(target_os = "macos")]
    {
        let args: Vec<_> = std::env::args().skip(1).collect();
        match release_smoke_invocation(&args) {
            Err(usage) => {
                eprintln!("{usage}");
                std::process::exit(64);
            }
            Ok(true) => {
                unsafe extern "C" {
                    fn hf_release_smoke() -> i32;
                }
                std::process::exit(unsafe { hf_release_smoke() });
            }
            Ok(false) => {}
        }
    }
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _| {
            show_settings(app);
            handle_permission_args(app, &args);
        }))
        .invoke_handler(tauri::generate_handler![
            #[cfg(target_os = "macos")]
            open_project_repository,
            #[cfg(target_os = "macos")]
            workflow_status,
            #[cfg(target_os = "macos")]
            set_paused,
            #[cfg(target_os = "macos")]
            set_excluded_apps,
            #[cfg(target_os = "macos")]
            set_appearance,
            #[cfg(target_os = "macos")]
            running_apps,
            #[cfg(target_os = "macos")]
            set_launch_at_login,
            #[cfg(target_os = "macos")]
            open_login_settings,
            practice_context,
            #[cfg(target_os = "macos")]
            updater::update_status,
            #[cfg(target_os = "macos")]
            updater::check_for_updates,
            #[cfg(target_os = "macos")]
            updater::install_update,
            status,
            permissions_diagnostic,
            request_microphone,
            request_permissions,
            open_keyboard,
            download_model,
            cancel,
            practice_start,
            practice_finish,
            practice_cancel,
            practice_status,
            copy_transcript,
            set_sounds,
            set_recording_limit,
            list_microphones,
            set_microphone,
            set_sound_volume,
            set_sound_style,
            set_shortcut,
            set_recording_mode,
            set_compatibility_paste,
            #[cfg(target_os = "macos")]
            set_voice_activation,
            capture_shortcut,
            preview_sound,
            reset_stats
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.handle()
                .plugin(tauri_plugin_updater::Builder::new().build())?;
            // The initial dashboard is visible; LSUIElement remains the quiet
            // background default after its window is closed.
            unsafe { hf_dashboard_visible(true) };
            let directory = app.path().app_local_data_dir()?;
            fs::create_dir_all(&directory)?;
            storage::private_directory(&directory)?;
            let _ = fs::remove_file(directory.join("recording.wav"));
            let _ = fs::remove_file(directory.join("model.download"));
            let ready = verified_model(&directory.join("ggml-base.en.bin"));
            let (store, persistence_error) = match storage::load(&directory.join("usage.json")) {
                Ok(store) => (store, String::new()),
                Err(e) => (
                    storage::Store::default(),
                    format!("Local usage/settings couldn’t be read: {e}"),
                ),
            };
            unsafe {
                #[cfg(target_os = "macos")]
                if !hf_appearance(store.appearance.native_code()) {
                    return Err("Native appearance could not be initialized.".into());
                }
                #[cfg(target_os = "macos")]
                hf_excluded(cstring(&serde_json::to_string(&store.excluded_bundle_ids)?)?.as_ptr());
                hf_sounds(store.sounds);
                #[cfg(target_os = "macos")]
                hf_compatibility(store.compatibility_paste);
                hf_sound_volume(store.sound_volume / 100.0);
                hf_sound_style(if store.sound_style == "warm" { 1 } else { 0 });
                hf_shortcut(store.shortcut.keycode().unwrap(), store.shortcut.modifiers);
                hf_gesture_hook(native_gesture);
                hf_start_gate(capture_start_allowed);
                hf_mode(i32::from(
                    store.recording_mode == storage::RecordingMode::PushToTalk,
                ));
            }
            app.manage(AppState {
                directory,
                inner: Mutex::new(Inner {
                    generation: 0,
                    session_epoch: CANCELLATION.current(),
                    practice: None,
                    status: Status {
                        practice_capture: false,
                        audio_ready: false,
                        audio_reason: "inactive".into(),
                        audio_generation: 0,
                        audio_diagnostic: None,
                        appearance: store.appearance,
                        platform: std::env::consts::OS,
                        phase: "idle".into(),
                        message: if ready {
                            format!("Select a text field and press {}.", store.shortcut.label())
                        } else {
                            "Welcome. Open Settings to finish setup.".into()
                        },
                        progress: 0.,
                        model_ready: ready,
                        microphone: false,
                        accessibility: false,
                        input_monitoring: false,
                        hotkey: false,
                        transcript: String::new(),
                        sounds: store.sounds,
                        sound_volume: store.sound_volume,
                        sound_style: store.sound_style.clone(),
                        recording_limit: store.recording_limit,
                        microphone_uid: store.microphone_uid.clone(),
                        recording_mode: store.recording_mode,
                        compatibility_paste: store.compatibility_paste,
                        voice_activation: store.voice_activation,
                        voice_state: "off",
                        shortcut: store.shortcut.clone(),
                        shortcut_label: store.shortcut.label(),
                        stats: store.stats.clone(),
                        persistence_error,
                        permission_requests: 0,
                    },
                    store,
                }),
            });
            APP.set(app.handle().clone()).unwrap();
            let executable_hash = std::env::current_exe()
                .ok()
                .and_then(|p| fs::read(p).ok())
                .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
                .unwrap_or_default();
            let _ = EXECUTABLE_HASH.set(executable_hash);
            let (sender, receiver) = std::sync::mpsc::channel();
            let _ = CONTROLS.set(sender);
            #[cfg(target_os = "macos")]
            {
                let enabled = state().inner.lock().unwrap().store.voice_activation;
                unsafe {
                    hf_voice_listener(enabled, voice_eligible, voice_epoch, voice_detected);
                }
            }
            // Preserve Fn / Escape ordering; inference runs off this executor.
            std::thread::spawn(move || {
                for (control, epoch) in receiver {
                    match control {
                        #[cfg(target_os = "macos")]
                        Control::VoiceStart(receipt) => {
                            recording_command_with_origin(None, epoch, None, None, receipt, true);
                        }
                        #[cfg(target_os = "macos")]
                        Control::ShortcutToggle(receipt) => {
                            recording_command_with_receipt(None, epoch, None, None, receipt)
                        }
                        #[cfg(target_os = "macos")]
                        Control::ShortcutPress(key, receipt) => {
                            recording_command_with_receipt(None, epoch, Some(key), None, receipt);
                            let mut coordinator = holds().lock().unwrap();
                            if !coordinator.accepted(key) {
                                coordinator.reject(key);
                                drop(coordinator);
                                unsafe {
                                    hf_gesture_complete(key.1);
                                }
                            }
                        }
                        #[cfg(target_os = "macos")]
                        Control::TogglePause => unsafe { hf_paused(!hf_is_paused()) },
                        Control::Configure(action) => action(),
                        Control::Press(key) => {
                            recording_command(None, epoch, Some(key));
                            let mut coordinator = holds().lock().unwrap();
                            if !coordinator.accepted(key) {
                                coordinator.reject(key);
                                drop(coordinator);
                                unsafe {
                                    hf_gesture_complete(key.1);
                                }
                            }
                        }
                        Control::Release(key) => {
                            let generation = holds().lock().unwrap().release(key);
                            if let Some(generation) = generation {
                                toggle_recording(Some(Some(generation)), epoch);
                            }
                        }
                        Control::Toggle => toggle_recording(None, epoch),
                        Control::Cancel => cancel_inner(),
                        Control::Finish(generation) => toggle_recording(Some(generation), epoch),
                        Control::Complete(session, result) => {
                            let generation = session.generation;
                            complete_transcription(session, result);
                            let retired = holds().lock().unwrap().complete(generation);
                            // No Inner/coordinator lock across a native owner call.
                            for key in retired {
                                unsafe {
                                    hf_gesture_complete(key.1);
                                }
                            }
                        }
                    }
                    #[cfg(target_os = "macos")]
                    refresh_workflow_tray();
                }
            });
            let open = MenuItem::with_id(app, "open", "Open HandsFree", true, None::<&str>)?;
            let practice =
                MenuItem::with_id(app, "practice", "Practice dictation…", true, None::<&str>)?;
            let updates = MenuItem::with_id(
                app,
                "updates",
                "App updates…",
                cfg!(target_os = "macos"),
                None::<&str>,
            )?;
            let separator = PredefinedMenuItem::separator(app)?;
            let settings = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
            let cancel = MenuItem::with_id(app, "cancel", "Cancel dictation", true, None::<&str>)?;
            let pause = MenuItem::with_id(
                app,
                "pause",
                "Pause shortcuts",
                cfg!(target_os = "macos"),
                None::<&str>,
            )?;
            let finish = MenuItem::with_id(app, "finish", "Finish dictation", false, None::<&str>)?;
            #[cfg(target_os = "macos")]
            let _ = WORKFLOW_TRAY.set(WorkflowTray {
                pause: pause.clone(),
                finish: finish.clone(),
                generation: Mutex::new(None),
            });
            let quit = MenuItem::with_id(app, "quit", "Quit HandsFree", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &open, &practice, &settings, &updates, &separator, &pause, &finish, &cancel,
                    &quit,
                ],
            )?;
            TrayIconBuilder::new()
                .icon(tauri::image::Image::from_bytes(include_bytes!(
                    "../icons/tray.png"
                ))?)
                .icon_as_template(true)
                .tooltip("HandsFree · Dictation")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_settings(app),
                    "practice" => show_dashboard_section(app, "practice"),
                    "settings" => show_dashboard_section(app, "settings"),
                    "updates" => show_dashboard_section(app, "updates"),
                    #[cfg(target_os = "macos")]
                    "pause" => enqueue(Control::TogglePause),
                    #[cfg(target_os = "macos")]
                    "finish" => {
                        let generation = WORKFLOW_TRAY
                            .get()
                            .and_then(|tray| *tray.generation.lock().unwrap());
                        if let Some(generation) = generation {
                            enqueue(Control::Finish(Some(generation)));
                        }
                    }
                    "cancel" => {
                        enqueue(Control::Cancel);
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            unsafe {
                hf_hook(native_event);
            }
            refresh_status();
            handle_permission_args(app.handle(), &std::env::args().collect::<Vec<_>>());
            std::thread::spawn(|| loop {
                std::thread::sleep(Duration::from_secs(2));
                refresh_status();
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main"
                && matches!(
                    event,
                    tauri::WindowEvent::Focused(false)
                        | tauri::WindowEvent::CloseRequested { .. }
                        | tauri::WindowEvent::Destroyed
                )
            {
                #[cfg(target_os = "macos")]
                dashboard_router().lock().unwrap().deactivate();
                close_practice();
                let _ = window.emit("practice-cleared", ());
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
                if window.label() == "main" {
                    unsafe { hf_dashboard_visible(false) };
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("Could not start HandsFree");
    app.run(|app, event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::ExitRequested { api, code, .. } = &event {
            if !updater::accept_exit_code(*code) {
                api.prevent_exit();
            }
        }
        if let tauri::RunEvent::Exit = event {
            unsafe {
                hf_cleanup();
            }
            let _ = fs::remove_file(recording_path(&app.state::<AppState>()));
        }
    });
}

#[cfg(test)]
mod audio_tests {
    use super::*;
    #[test]
    fn release_probe_is_explicit_and_strict_before_normal_setup() {
        let parse = |args: &[&str]| {
            release_smoke_invocation(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(parse(&[]), Ok(false));
        assert_eq!(parse(&["--request-microphone"]), Ok(false));
        assert_eq!(parse(&["--release-smoke"]), Ok(true));
        for args in [
            vec!["--release-smoke=1"],
            vec!["--release-smoke", "--skip"],
            vec!["--release-smoke", "--release-smoke"],
            vec!["--request-microphone", "--release-smoke"],
        ] {
            assert!(parse(&args).is_err());
        }
    }
    #[test]
    fn resetting_without_confirmation_never_touches_state() {
        assert!(tauri::async_runtime::block_on(reset_stats(false)).is_err());
    }
    #[test]
    fn silence_never_loads_a_model() {
        let session = Arc::new(streaming::Session::new(1, CANCELLATION.current(), 120));
        session.push(&vec![0.; 16000]);
        session.finish(None);
        let result = infer(&session, Path::new("/nonexistent-model.bin"));
        assert_eq!(result.unwrap(), "");
    }
    #[test]
    fn missing_model_fails_verification() {
        assert!(!verified_model(Path::new("/nonexistent-model.bin")));
    }
}
