use crate::{
    audio,
    engine::{Engine, Status},
    library,
    media::{command, Media},
    model::{AudioSource, Settings},
    winutil,
};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, Mutex, RwLock},
    thread,
};
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    Emitter, Manager, State,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
type Reply<T> = Result<T, String>;
/// Persistent clip index plus background-probe bookkeeping.
struct Library {
    index: library::Index,
    path: PathBuf,
    probing: bool,
    last_index_ms: u64,
}
impl Library {
    fn save(&mut self) -> anyhow::Result<()> {
        self.index.save(&self.path)
    }
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
#[derive(Clone)]
struct AppState {
    engine: Engine,
    updating: Arc<RwLock<bool>>,
    /// Update checks, downloads and installs (see `update_flow`).
    updates: Arc<crate::update_flow::UpdateRuntime>,
    icons: Arc<Mutex<HashMap<String, Option<String>>>>,
    testing_audio: Arc<Mutex<bool>>,
    /// Set by "Stop test" to end a microphone/source test early.
    test_stop: Arc<std::sync::atomic::AtomicBool>,
    /// Set to end live microphone monitoring ("hear yourself").
    monitor_stop: Arc<std::sync::atomic::AtomicBool>,
    /// Live monitoring gain (f32 bits), adjustable while listening.
    monitor_gain: Arc<std::sync::atomic::AtomicU32>,
    /// Meter of the running live monitor (Voice Enhancer updates, A/B).
    monitor_meter: Arc<Mutex<Option<Arc<audio::Meter>>>>,
    /// Raw microphone sample for the original/enhanced comparison (memory only).
    voice_sample: Arc<Mutex<Option<Vec<f32>>>>,
    app: tauri::AppHandle,
    library: Arc<Mutex<Library>>,
    thumbnail_gate: Arc<Mutex<()>>,
    /// Local playtime tracker (fed by the 1 s loop; never under engine locks).
    playtime: Arc<Mutex<crate::playtime::Tracker>>,
    /// Executables seen per game (their icons are the game artwork).
    games_seen: Arc<Mutex<crate::game_art::Registry>>,
    /// Native notices (game detected, capture events); capturable unless
    /// the overlay settings hide REPLAYX overlays from capture.
    notices: crate::overlay::Overlay,
    /// Crosshair Studio's on-screen crosshair (a native window; none while off).
    crosshair: Arc<crate::crosshair_overlay::CrosshairRuntime>,
    data_dir: PathBuf,
    tour_origin: &'static str,
}
impl AppState {
    fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }
    /// Record an error for the UI (the engine lock is held only for the assignment).
    fn report(&self, error: String) {
        self.engine.update(|i| i.status.error = Some(error));
    }
}
// Synchronous Tauri commands run on the window's UI thread. `status` and
// `settings` never wait for the engine lock (published snapshots), so a busy
// engine can no longer freeze the window. Every command that may lock the
// engine is async and runs on a worker thread.
#[tauri::command]
fn status(state: State<AppState>) -> Status {
    state.engine.status()
}
#[tauri::command]
fn settings(state: State<AppState>) -> Settings {
    state.engine.settings()
}
#[tauri::command]
async fn action(name: String, state: State<'_, AppState>) -> Reply<serde_json::Value> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || perform(&state, &name))
        .await
        .map_err(err)?
}
fn perform(state: &AppState, name: &str) -> Reply<serde_json::Value> {
    // Shared guards allow Stop/Cancel alongside Start. Installation takes the
    // exclusive guard before its final safety check, closing the check/start race.
    let updating = state.updating.read().unwrap();
    if *updating {
        return Err("Update installation is in progress".into());
    }
    let engine = &state.engine;
    let result = match name {
        "start_replay" => engine.start_replay(),
        "stop_replay" => engine.stop_replay(),
        "start_recording" => engine.start_recording(),
        "stop_recording" if engine.cancel_pending_recording() => {
            // Stop pressed while capture was still starting: nothing recorded.
            return Ok(serde_json::json!({"cancelled": true}));
        }
        "save_replay" | "stop_recording" => {
            // Acknowledge at once: progress and the finished clip arrive as
            // clip-save events, so saves never block the UI or each other.
            let id = uuid::Uuid::new_v4().to_string();
            let began = std::time::Instant::now();
            let emitter = state.clone();
            let save_id = id.clone();
            let replay_save = name == "save_replay";
            let emit = move |stage: &str, clip: Option<library::Clip>, error: Option<String>| {
                // A short bar on screen once the clip is really saved (or failed).
                if emitter.engine.settings().capture_notices && matches!(stage, "Ready" | "Failed")
                {
                    use crate::overlay::{capture_notice, CaptureEvent};
                    let event = match (stage, replay_save) {
                        ("Failed", _) => CaptureEvent::SaveFailed,
                        (_, true) => CaptureEvent::ReplaySaved,
                        _ => CaptureEvent::RecordingSaved,
                    };
                    emitter.notices.show(capture_notice(
                        event,
                        clip.as_ref().map(|c| c.category.as_str()),
                        clip.as_ref()
                            .and_then(|c| c.probe.as_ref())
                            .map(|p| p.duration),
                        "",
                    ));
                }
                let _ = emitter.app.emit(
                    "clip-save",
                    serde_json::json!({"id":save_id,"stage":stage,"clip":clip,"error":error,"elapsed_ms":began.elapsed().as_millis() as u64}),
                );
            };
            emit(
                if name == "save_replay" {
                    "Saving"
                } else {
                    "Finishing recording"
                },
                None,
                None,
            );
            let job = if name == "save_replay" {
                engine.save_replay()
            } else {
                engine.stop_recording()
            };
            let job = match job {
                Ok(job) => job,
                Err(e) => {
                    emit("Failed", None, Some(e.to_string()));
                    return Err(err(e));
                }
            };
            let worker = state.clone();
            thread::spawn(move || {
                let result = job.run_progress(|stage| {
                    if stage != "Ready" {
                        emit(stage, None, None);
                    }
                });
                worker.engine.complete_save(&result);
                match &result {
                    Ok((path, probe)) => {
                        let root = worker.engine.settings().output_dir;
                        let clip = library::id_for(&root, path).and_then(|id| {
                            let meta = fs::metadata(path).ok()?;
                            let mut lib = worker.library.lock().unwrap();
                            lib.index.insert(&id, &meta, probe.clone());
                            let _ = lib.save();
                            lib.index.clip(&root, &id)
                        });
                        emit("Ready", clip, None);
                    }
                    Err(e) => emit("Failed", None, Some(format!("{e:#}"))),
                }
            });
            return Ok(serde_json::json!({"id": id, "accepted": true}));
        }
        "stop_all" => engine.shutdown(),
        "recover" => return engine.recover().map(|v| serde_json::json!(v)).map_err(err),
        "discard_sessions" => {
            return engine
                .discard_sessions()
                .map(|n| serde_json::json!({"moved": n}))
                .map_err(err)
        }
        _ => return Err("Unknown action".into()),
    };
    result.map(|_| serde_json::json!({"ok":true})).map_err(err)
}
/// REPLAYX's own shortcuts, always registered.
const HOTKEYS: usize = 5;
const HOTKEY_LABELS: [&str; HOTKEYS + 1] = [
    "Save replay",
    "Start/stop recording",
    "Mute microphone",
    "Instant Replay on/off",
    "Open/hide REPLAYX",
    "Show/hide crosshair",
];
/// The shortcuts to register: REPLAYX's five, plus the crosshair's while the
/// crosshair is on (off: it is not registered, so the key stays free).
fn hotkey_keys(s: &Settings) -> Vec<String> {
    let mut keys = vec![
        s.replay_hotkey.clone(),
        s.recording_hotkey.clone(),
        s.mute_hotkey.clone(),
        s.pause_hotkey.clone(),
        s.window_hotkey.clone(),
    ];
    if s.crosshair.enabled && !s.crosshair.hotkey.is_empty() {
        keys.push(s.crosshair.hotkey.clone());
    }
    keys
}
fn set_hotkey_keys(s: &mut Settings, k: Vec<String>) {
    let mut k = k.into_iter();
    for slot in [
        &mut s.replay_hotkey,
        &mut s.recording_hotkey,
        &mut s.mute_hotkey,
        &mut s.pause_hotkey,
        &mut s.window_hotkey,
        &mut s.crosshair.hotkey,
    ] {
        if let Some(v) = k.next() {
            *slot = v;
        }
    }
}
/// "Control+Alt+F10" as people write it.
pub fn hotkey_label(k: &str) -> String {
    k.replace("Control", "Ctrl").replace("Super", "Win")
}
/// The message when Windows refuses a shortcut (another program owns it).
pub fn hotkey_taken(k: &str) -> String {
    format!(
        "{} is already used by another application. Change that application's hotkey or choose another shortcut.",
        hotkey_label(k)
    )
}
/// Decide each action's shortcut: the wanted one if it registers, otherwise
/// the previous one (if it still registers). Pure; `register` tries one.
pub fn plan_hotkeys(
    wanted: &[String],
    previous: Option<&[String]>,
    mut register: impl FnMut(&str) -> bool,
) -> (Vec<String>, Vec<String>) {
    let mut effective = wanted.to_vec();
    let mut problems = Vec::new();
    for i in 0..wanted.len() {
        if register(&wanted[i]) {
            continue;
        }
        let mut message = format!("{}: {}", HOTKEY_LABELS[i], hotkey_taken(&wanted[i]));
        if let Some(prev) = previous.and_then(|p| p.get(i)).filter(|p| **p != wanted[i]) {
            if register(prev) {
                effective[i] = prev.clone();
                message += &format!(" {} stays on {}.", HOTKEY_LABELS[i], hotkey_label(prev));
            }
        }
        problems.push(message);
    }
    (effective, problems)
}
/// Register the shortcuts in `wanted`; refused ones keep `previous` when it
/// works. Returns the settings with the shortcuts actually active, and a
/// warning for the UI.
fn bind_hotkeys_keeping(
    app: &tauri::AppHandle,
    wanted: &Settings,
    previous: Option<&Settings>,
) -> Reply<(Settings, Option<String>)> {
    let keys = hotkey_keys(wanted);
    let shortcuts: Vec<_> = keys
        .iter()
        .map(|key| Shortcut::from_str(key).map_err(err))
        .collect::<Reply<_>>()?;
    for (index, shortcut) in shortcuts.iter().enumerate() {
        if shortcuts[..index].contains(shortcut) {
            return Err(
                "Hotkeys resolve to the same shortcut; choose distinct combinations".into(),
            );
        }
    }
    // Every registration is replaced: never a duplicate, and the crosshair's
    // is released when the crosshair is turned off.
    app.global_shortcut().unregister_all().map_err(err)?;
    let prev = previous.map(|p| {
        let mut k = hotkey_keys(p);
        k.truncate(HOTKEYS);
        if keys.len() > HOTKEYS {
            k.push(p.crosshair.hotkey.clone());
        }
        k
    });
    let (effective, problems) = plan_hotkeys(&keys, prev.as_deref(), |k| {
        Shortcut::from_str(k).is_ok_and(|s| app.global_shortcut().register(s).is_ok())
    });
    let mut out = wanted.clone();
    set_hotkey_keys(&mut out, effective);
    Ok((out, (!problems.is_empty()).then(|| problems.join(" "))))
}
/// Can this shortcut be registered right now? REPLAYX's own shortcuts count
/// as available. Never keeps a registration.
#[tauri::command]
fn test_hotkey(combo: String, app: tauri::AppHandle) -> Reply<()> {
    let shortcut = Shortcut::from_str(&combo)
        .map_err(|_| format!("{} is not a valid shortcut", hotkey_label(&combo)))?;
    let gs = app.global_shortcut();
    if gs.is_registered(shortcut) {
        return Ok(());
    }
    gs.register(shortcut).map_err(|_| hotkey_taken(&combo))?;
    let _ = gs.unregister(shortcut);
    Ok(())
}
/// Try the saved shortcuts again (after freeing one in another program).
#[tauri::command]
async fn retry_hotkeys(app: tauri::AppHandle, state: State<'_, AppState>) -> Reply<Option<String>> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let current = state.engine.settings();
        let (_, warning) = bind_hotkeys_keeping(&app, &current, None)?;
        state
            .engine
            .update(|i| i.status.hotkey_error = warning.clone());
        Ok(warning)
    })
    .await
    .map_err(err)?
}
#[tauri::command]
async fn save_settings(
    settings: Settings,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Reply<Settings> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || save_settings_blocking(settings, &app, &state))
        .await
        .map_err(err)?
}
fn save_settings_blocking(
    mut settings: Settings,
    app: &tauri::AppHandle,
    state: &AppState,
) -> Reply<Settings> {
    settings.normalize_paths();
    settings.validate().map_err(err)?;
    let previous = state.engine.settings();
    let mut settings = settings;
    settings.tray_hint_shown |= previous.tray_hint_shown;
    settings.tour_done |= previous.tour_done;
    // Playtime has its own live command (also during capture).
    settings.playtime = previous.playtime.clone();
    // So do update preferences and the crosshair.
    settings.updates = previous.updates.clone();
    settings.crosshair = previous.crosshair.clone();
    if state.engine.status().replay
        || state.engine.status().recording
        || state.engine.status().saving > 0
    {
        return Err("Stop capture before changing settings".into());
    }
    // Only the installed app registers itself; development builds never do.
    if !crate::native_alpha_enabled() {
        winutil::sync_autostart(settings.launch_at_startup).map_err(err)?;
    }
    // A shortcut another program owns is refused; that action keeps its
    // previous working shortcut, and the saved settings say so.
    let (settings, warning) = bind_hotkeys_keeping(app, &settings, Some(&previous))?;
    if let Err(e) = state.engine.set_settings(settings.clone()) {
        let _ = bind_hotkeys_keeping(app, &previous, None);
        return Err(err(e));
    }
    state.engine.update(|i| i.status.hotkey_error = warning);
    Ok(settings)
}
#[tauri::command]
async fn set_mix(index: usize, volume: f32, muted: bool, state: State<'_, AppState>) -> Reply<()> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state.engine.set_mix(index, volume, muted))
        .await
        .map_err(err)?
        .map_err(err)
}
#[tauri::command]
async fn capabilities() -> Reply<serde_json::Value> {
    tauri::async_runtime::spawn_blocking(||{
    let devices=crate::audio::devices().map_err(err)?;
    let available=Media::discover().and_then(|m|{m.preflight()?;Ok(m)});
    let (encoders,codecs,media_error)=match available {Ok(m)=>(m.encoders(),m.codecs(),None),Err(e)=>(Vec::new(),Vec::new(),Some(format!("{e:#}")))};
    Ok(serde_json::json!({"encoders":encoders,"codecs":codecs,"media_error":media_error,"displays":crate::geometry::displays(),"devices":devices,"wgc":false,"pause_recording":false,"monitoring":false,"updates_configured":update_configured(),"native_engine_available":crate::native_engine_available()}))
}).await.map_err(err)?
}
#[tauri::command]
async fn processes() -> Reply<serde_json::Value> {
    tauri::async_runtime::spawn_blocking(||{
    let sys=sysinfo::System::new_all();let mut list:Vec<_>=sys.processes().iter().filter(|(pid,_)|pid.as_u32()>4).map(|(pid,p)|serde_json::json!({"pid":pid.as_u32(),"name":p.name().to_string_lossy(),"started":p.start_time()})).collect();list.sort_by_key(|p|p["name"].as_str().unwrap_or("").to_lowercase());Ok(serde_json::json!(list))
}).await.map_err(err)?
}
#[tauri::command]
async fn audio_sessions() -> Reply<Vec<winutil::AudioSession>> {
    tauri::async_runtime::spawn_blocking(|| winutil::audio_sessions().map_err(err))
        .await
        .map_err(err)?
}
/// PNG data URL of an executable's icon. Only existing local .exe files.
#[tauri::command]
async fn app_icon(path: String, state: State<'_, AppState>) -> Reply<Option<String>> {
    if let Some(hit) = state.icons.lock().unwrap().get(&path) {
        return Ok(hit.clone());
    }
    let icons = state.icons.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let p = std::path::Path::new(&path);
        let url = (p.is_absolute()
            && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
            && p.is_file())
        .then(|| winutil::exe_icon_png(p))
        .flatten()
        .map(|png| format!("data:image/png;base64,{}", winutil::base64(&png)));
        icons.lock().unwrap().insert(path, url.clone());
        Ok(url)
    })
    .await
    .map_err(err)?
}
/// Cached JPEG thumbnail of a clip as a data URL. Cache hits never wait for
/// another thumbnail being generated; only generation is serialized.
#[tauri::command]
async fn clip_thumbnail(id: String, state: State<'_, AppState>) -> Reply<String> {
    let root = state.engine.settings().output_dir;
    let cache = state.data_dir().join("thumbnails");
    let gate = state.thumbnail_gate.clone();
    let library = state.library.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = library::resolve(&root, &id).map_err(err)?;
        let meta = fs::metadata(&path).map_err(err)?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // Cache key: the clip's identity (full id hash, so long ids never
        // collide), size and modification time, plus the generator version.
        let file = cache.join(library::thumbnail_file_name(&id, meta.len(), modified));
        if let Ok(bytes) = fs::read(&file) {
            return Ok(format!(
                "data:image/jpeg;base64,{}",
                winutil::base64(&bytes)
            ));
        }
        // A grid of visible cards must not start dozens of decoders at once.
        let _permit = gate.lock().unwrap();
        if let Ok(bytes) = fs::read(&file) {
            return Ok(format!(
                "data:image/jpeg;base64,{}",
                winutil::base64(&bytes)
            ));
        }
        let media = Media::discover().map_err(err)?;
        let duration = library
            .lock()
            .unwrap()
            .index
            .clip(&root, &id)
            .and_then(|c| c.probe)
            .map(|p| p.duration)
            .unwrap_or(0.);
        let bytes = media.thumbnail(&path, duration, 640).map_err(err)?;
        fs::create_dir_all(&cache).map_err(err)?;
        prune_cache(&cache, 400);
        fs::write(&file, &bytes).map_err(err)?;
        Ok(format!(
            "data:image/jpeg;base64,{}",
            winutil::base64(&bytes)
        ))
    })
    .await
    .map_err(err)?
}
/// Keep at most `keep` files, removing the least recently modified.
fn prune_cache(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for (_, path) in files.iter().take(files.len() - keep) {
        let _ = fs::remove_file(path);
    }
}
/// Voice comparison: record a short sample of the raw microphone (only on
/// an explicit click), kept in memory only, never written to disk.
#[tauri::command]
async fn voice_sample_record(
    source: AudioSource,
    seconds: u64,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Reply<f32> {
    {
        let mut busy = state.testing_audio.lock().unwrap();
        if *busy {
            return Err("A microphone test is already running".into());
        }
        *busy = true;
    }
    let flag = state.testing_audio.clone();
    let stop = state.test_stop.clone();
    let slot = state.voice_sample.clone();
    stop.store(false, std::sync::atomic::Ordering::Relaxed);
    let result = tauri::async_runtime::spawn_blocking(move || {
        // Raw capture: the comparison processes it afterwards, so original and
        // enhanced are the same performance.
        let raw = AudioSource {
            voice: crate::voice::preset("raw").unwrap(),
            boost_db: 0.0,
            volume: 1.0,
            muted: false,
            enabled: true,
            ..source
        };
        let capture = audio::record_test(raw, seconds.clamp(3, 15), &stop, |peak, elapsed| {
            let _ = app.emit("voice-sample-level", (peak, elapsed));
        })
        .map_err(err)?;
        let mono: Vec<f32> = capture.pcm.chunks(2).map(|f| (f[0] + f[1]) * 0.5).collect();
        *slot.lock().unwrap() = Some(mono);
        Ok(capture.peak)
    })
    .await
    .map_err(err);
    *flag.lock().unwrap() = false;
    result?
}
/// Original and enhanced versions of the recorded sample, level-matched,
/// as WAV (base64) for in-app playback, with peak and noise statistics.
#[tauri::command]
async fn voice_sample_render(
    voice: crate::voice::VoiceConfig,
    boost_db: f32,
    state: State<'_, AppState>,
) -> Reply<serde_json::Value> {
    voice.validate().map_err(err)?;
    let sample = state.voice_sample.lock().unwrap().clone();
    let Some(raw) = sample else {
        return Err("Record a sample first".into());
    };
    tauri::async_runtime::spawn_blocking(move || {
        let (enhanced, matched) = crate::voice::process_buffer(&voice, boost_db, &raw);
        let original: Vec<f32> = raw
            .iter()
            .map(|v| (v * matched).clamp(-0.99, 0.99))
            .collect();
        let peak = |x: &[f32]| 20.0 * x.iter().fold(0f32, |m, v| m.max(v.abs())).max(1e-9).log10();
        // Noise floor: the quietest 10% of 10 ms frames.
        let floor = |x: &[f32]| {
            let mut f: Vec<f32> = x
                .chunks(480)
                .map(|c| {
                    10.0 * (c.iter().map(|v| v * v).sum::<f32>() / c.len() as f32)
                        .max(1e-12)
                        .log10()
                })
                .collect();
            f.sort_by(|a, b| a.total_cmp(b));
            f.get(f.len() / 10).copied().unwrap_or(-120.0)
        };
        let stereo = |x: &[f32]| x.iter().flat_map(|v| [*v, *v]).collect::<Vec<f32>>();
        Ok(serde_json::json!({
            "original": winutil::base64(&audio::wav16_bytes(&stereo(&original))),
            "enhanced": winutil::base64(&audio::wav16_bytes(&stereo(&enhanced))),
            "input_peak_db": peak(&raw),
            "enhanced_peak_db": peak(&enhanced),
            "input_clipped": raw.iter().any(|v| v.abs() >= 0.99),
            "noise_floor_db": floor(&original),
            "enhanced_noise_floor_db": floor(&enhanced),
            "match_db": 20.0 * matched.log10(),
            "seconds": raw.len() as f32 / 48_000.0,
        }))
    })
    .await
    .map_err(err)?
}
/// Artwork for games: a custom image if the user chose one, otherwise the
/// icon of the game's executable (as seen on this PC), otherwise none (the
/// app draws a default tile). Nothing is downloaded.
#[tauri::command]
async fn game_art(games: Vec<String>, state: State<'_, AppState>) -> Reply<serde_json::Value> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let data = state.data_dir();
        let seen = state.games_seen.lock().unwrap().seen.clone();
        let mut out = serde_json::Map::new();
        for game in games.into_iter().take(500) {
            let custom = crate::game_art::custom_data_url(&data, &game);
            let icon = if custom.is_some() {
                None
            } else {
                // The executable seen in front, else the installed game's own
                // icon (Windows' installed-apps list, Epic manifests).
                let source = seen
                    .get(&game)
                    .map(|s| std::path::PathBuf::from(&s.exe))
                    .filter(|p| p.is_file())
                    .or_else(|| crate::installed_games::icon_source(&game));
                source.and_then(|p| {
                    let key = format!("art256:{}", p.display());
                    if let Some(hit) = state.icons.lock().unwrap().get(&key) {
                        return hit.clone();
                    }
                    let url = winutil::exe_icon_png_sized(&p, 256)
                        .map(|png| format!("data:image/png;base64,{}", winutil::base64(&png)));
                    state.icons.lock().unwrap().insert(key, url.clone());
                    url
                })
            };
            let id = crate::games::catalog().by_name(&game).map(|g| g.id.clone());
            out.insert(
                game,
                serde_json::json!({"custom": custom, "icon": icon, "id": id}),
            );
        }
        Ok(serde_json::Value::Object(out))
    })
    .await
    .map_err(err)?
}
/// Use an image the user picked (data URL from a file input) for a game.
#[tauri::command]
fn game_art_set(game: String, image: String, state: State<AppState>) -> Reply<()> {
    let b64 = image.split_once(',').map(|x| x.1).ok_or("Not an image")?;
    let bytes = winutil::base64_decode(b64).ok_or("Not an image")?;
    crate::game_art::set_custom(&state.data_dir(), &game, &bytes).map_err(err)
}
#[tauri::command]
fn game_art_clear(game: String, state: State<AppState>) {
    crate::game_art::clear_custom(&state.data_dir(), &game);
}
/// Playtime sessions, the session being tracked now, and the settings.
#[tauri::command]
fn playtime_data(state: State<AppState>) -> serde_json::Value {
    let dir = state.data_dir().join("playtime");
    let current = state.playtime.lock().unwrap().current();
    serde_json::json!({
        "sessions": crate::playtime::sessions(&dir),
        "current": current.map(|(game, start, seconds)| serde_json::json!({"game": game, "start": start, "seconds": seconds})),
        "settings": state.engine.settings().playtime,
    })
}
/// Change playtime settings at once (opt-in, pause, idle, exclusions).
#[tauri::command]
fn playtime_configure(
    settings: crate::playtime::PlaytimeSettings,
    state: State<AppState>,
) -> Reply<()> {
    if !settings.enabled || settings.paused {
        state.playtime.lock().unwrap().stop();
    }
    state.engine.set_playtime(settings).map_err(err)
}
/// Write the playtime history as CSV into the Downloads folder.
#[tauri::command]
fn playtime_export(state: State<AppState>) -> Reply<String> {
    let csv = crate::playtime::export_csv(&state.data_dir().join("playtime"));
    let dir = std::env::var_os("USERPROFILE")
        .map(|h| PathBuf::from(h).join("Downloads"))
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| state.data_dir());
    let file = dir.join(format!(
        "REPLAYX-playtime-{}.csv",
        chrono::Local::now().format("%Y-%m-%d")
    ));
    fs::write(&file, csv).map_err(err)?;
    let _ = command("explorer.exe").arg("/select,").arg(&file).spawn();
    Ok(file.display().to_string())
}
/// Clear the playtime history (after the user confirmed): the file goes to
/// the Recycle Bin, so it can still be restored.
#[tauri::command]
fn playtime_clear(state: State<AppState>) -> Reply<()> {
    state.playtime.lock().unwrap().stop();
    let file = state.data_dir().join("playtime").join("sessions.jsonl");
    if file.is_file() {
        winutil::recycle(&file).map_err(err)?;
    }
    Ok(())
}
/// The first-run tour was finished or skipped.
/// Crosshair Studio: save the crosshair (made safe), register or release its
/// shortcut, and update the on-screen crosshair at once. Works during
/// capture. A shortcut Windows refuses keeps the previous one, with a warning.
#[tauri::command]
async fn set_crosshair(
    crosshair: crate::crosshair::CrosshairSettings,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Reply<serde_json::Value> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let previous = state.engine.settings();
        let mut wanted = previous.clone();
        wanted.crosshair = crosshair.sanitized();
        wanted.validate().map_err(err)?;
        let shortcut_changed = (wanted.crosshair.enabled, &wanted.crosshair.hotkey)
            != (previous.crosshair.enabled, &previous.crosshair.hotkey);
        let (effective, warning) = if shortcut_changed {
            bind_hotkeys_keeping(&app, &wanted, Some(&previous))?
        } else {
            (wanted, None)
        };
        let saved = match state.engine.set_crosshair(effective.crosshair.clone()) {
            Ok(saved) => saved,
            Err(e) => {
                if shortcut_changed {
                    let _ = bind_hotkeys_keeping(&app, &previous, None);
                }
                return Err(err(e));
            }
        };
        if saved.enabled && !previous.crosshair.enabled {
            state.crosshair.reset_hidden();
        }
        if shortcut_changed {
            state
                .engine
                .update(|i| i.status.hotkey_error = warning.clone());
        }
        let game = state.engine.status().foreground_game.is_some();
        state.crosshair.sync(&saved, game);
        Ok(serde_json::json!({ "crosshair": saved, "warning": warning }))
    })
    .await
    .map_err(err)?
}
/// What the on-screen crosshair is doing, the displays it can use, and the
/// games it can see: the one in front, and recognized games running behind
/// other windows (started before REPLAYX, say), so the page can tell the
/// player to switch to the game rather than wait.
#[tauri::command]
async fn crosshair_status(state: State<'_, AppState>) -> Reply<serde_json::Value> {
    let engine = state.engine.clone();
    let overlay = state.crosshair.overlay.state();
    let (in_front, running) = tauri::async_runtime::spawn_blocking(move || {
        let mappings = engine.settings().game_mappings;
        (
            engine.status().foreground_game,
            crate::games::running_games(&mappings),
        )
    })
    .await
    .map_err(err)?;
    let exclusive = state.crosshair.exclusive_game();
    let displays: Vec<_> = crate::crosshair_overlay::displays()
        .iter()
        .map(|d| {
            serde_json::json!({
                "index": d.index,
                "label": crate::crosshair_overlay::display_label(d),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "overlay": overlay,
        "displays": displays,
        "game": { "in_front": in_front, "running": running, "exclusive": exclusive },
    }))
}
/// The user closed the message on Home (only that occurrence).
#[tauri::command]
async fn dismiss_notice(id: u64, state: State<'_, AppState>) -> Reply<()> {
    let engine = state.engine.clone();
    tauri::async_runtime::spawn_blocking(move || engine.dismiss_notice(id))
        .await
        .map_err(err)
}
#[tauri::command]
fn tour_install_origin(state: State<AppState>) -> &'static str {
    state.tour_origin
}

fn tour_origin(data: &std::path::Path) -> &'static str {
    match std::fs::read(data.join("settings.json")) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(settings)) if !settings.contains_key("crosshair") => {
                "pre-0.4"
            }
            _ => "existing",
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::read_dir(data) {
                Ok(mut entries) => {
                    if entries.next().is_none() {
                        "fresh"
                    } else {
                        "existing"
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => "fresh",
                Err(_) => "existing",
            }
        }
        Err(_) => "existing",
    }
}

#[tauri::command]
fn installed_release_notes(all: bool, app: tauri::AppHandle) -> Reply<()> {
    let base = crate::updates::RELEASES_PAGE;
    let url = if all {
        base.to_owned()
    } else {
        format!("{base}/tag/v{}", app.package_info().version)
    };
    winutil::open_url(&url).map_err(err)
}

#[cfg(test)]
#[test]
fn tour_origin_distinguishes_fresh_legacy_and_damaged_settings() {
    let data = tempfile::tempdir().unwrap();
    assert_eq!(tour_origin(data.path()), "fresh");
    let settings = data.path().join("settings.json");
    std::fs::write(&settings, "{}").unwrap();
    assert_eq!(tour_origin(data.path()), "pre-0.4");
    std::fs::write(&settings, r#"{"crosshair":{}}"#).unwrap();
    assert_eq!(tour_origin(data.path()), "existing");
    std::fs::write(&settings, "{oops").unwrap();
    assert_eq!(tour_origin(data.path()), "existing");
    std::fs::rename(&settings, data.path().join("settings.unreadable.json")).unwrap();
    assert_eq!(tour_origin(data.path()), "existing");
}

#[tauri::command]
fn mark_tour_done(state: State<AppState>) {
    state.engine.mark_tour_done();
}
/// The built-in Voice Enhancer presets (the UI fills its controls from these).
#[tauri::command]
fn voice_presets() -> serde_json::Value {
    let map: serde_json::Map<String, serde_json::Value> = crate::voice::PRESETS
        .iter()
        .map(|p| {
            (
                p.to_string(),
                serde_json::json!(crate::voice::preset(p).unwrap()),
            )
        })
        .collect();
    serde_json::Value::Object(map)
}
/// Forget the comparison sample (closing the panel).
#[tauri::command]
fn voice_sample_discard(state: State<AppState>) {
    *state.voice_sample.lock().unwrap() = None;
}
/// End a running sample recording early.
#[tauri::command]
fn audio_test_stop(state: State<AppState>) {
    state
        .test_stop
        .store(true, std::sync::atomic::Ordering::Relaxed);
}
/// Open Windows' sound settings (where the microphone's hardware input level
/// lives). REPLAYX never changes it itself.
#[tauri::command]
fn open_sound_settings() -> Reply<()> {
    open_windows_settings("sound".into())
}
/// Windows Settings pages that error cards link to. Only these fixed pages
/// can be opened (never an arbitrary URI from the interface).
fn windows_settings_uri(page: &str) -> Option<&'static str> {
    Some(match page {
        "sound" => "ms-settings:sound",
        "microphone-privacy" => "ms-settings:privacy-microphone",
        "display" => "ms-settings:display",
        "storage" => "ms-settings:storagesense",
        "graphics" => "ms-settings:display-advancedgraphics",
        _ => return None,
    })
}
#[tauri::command]
fn open_windows_settings(page: String) -> Reply<()> {
    let uri =
        windows_settings_uri(&page).ok_or_else(|| format!("Unknown settings page: {page}"))?;
    command("explorer.exe").arg(uri).spawn().map_err(err)?;
    Ok(())
}
/// Audio devices right now (cheap; no encoder probes).
#[tauri::command]
async fn audio_devices() -> Reply<Vec<audio::AudioDevice>> {
    tauri::async_runtime::spawn_blocking(|| audio::devices().map_err(err))
        .await
        .map_err(err)?
}
/// Start "hear yourself": the microphone played live on `output` ("" = the
/// Windows default) through the Voice Enhancer, exactly as recorded. Emits
/// `mic-monitor-level` and, when it ends, `mic-monitor-ended`. Nothing is
/// recorded.
#[tauri::command]
fn mic_monitor_start(
    source: AudioSource,
    output: String,
    app: tauri::AppHandle,
    state: State<AppState>,
) -> Reply<()> {
    let status = state.engine.status();
    if (status.replay || status.recording) && audio::monitor_leaks(&state.engine.settings().audio) {
        return Err("While capture records System audio, hearing yourself would end up in the clip. Turn off Instant Replay to test your mic.".into());
    }
    source.voice.validate().map_err(err)?;
    {
        let mut busy = state.testing_audio.lock().unwrap();
        if *busy {
            return Err("A microphone test or monitor is already running".into());
        }
        *busy = true;
    }
    let flag = state.testing_audio.clone();
    let stop = state.monitor_stop.clone();
    stop.store(false, std::sync::atomic::Ordering::Relaxed);
    let gain = state.monitor_gain.clone();
    gain.store(
        audio::monitor_level(source.volume).to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
    let slot = state.monitor_meter.clone();
    thread::spawn(move || {
        let level_app = app.clone();
        let result = audio::monitor(source, &output, &stop, &gain, &slot, |peak| {
            let _ = level_app.emit("mic-monitor-level", peak);
        });
        *flag.lock().unwrap() = false;
        let _ = app.emit(
            "mic-monitor-ended",
            serde_json::json!({"error": result.err().map(|e| format!("{e:#}"))}),
        );
    });
    Ok(())
}
/// Change volume, Voice Enhancer settings or original/enhanced while
/// listening; applied on the next 10 ms chunk.
#[tauri::command]
fn mic_monitor_set(
    volume: f32,
    voice: crate::voice::VoiceConfig,
    boost_db: f32,
    original: bool,
    state: State<AppState>,
) -> Reply<()> {
    voice.validate().map_err(err)?;
    state.monitor_gain.store(
        audio::monitor_level(volume).to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
    if let Some(meter) = state.monitor_meter.lock().unwrap().as_ref() {
        *meter.voice_update.lock().unwrap() = Some((voice, boost_db.clamp(0.0, 24.0)));
        meter
            .bypass
            .store(original, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}
#[tauri::command]
fn mic_monitor_stop(state: State<AppState>) {
    state
        .monitor_stop
        .store(true, std::sync::atomic::Ordering::Relaxed);
}
/// Remove test recordings left by older versions (they wrote WAV files).
fn discard_audio_tests(data: &std::path::Path) {
    for name in ["audio-test.wav", "audio-test-raw.wav"] {
        let _ = fs::remove_file(data.join("tests").join(name));
    }
}
#[tauri::command]
fn open_folder(state: State<AppState>) -> Reply<()> {
    // Exactly the clips folder (Explorer falls back to Documents for a path
    // it can't parse, such as one with forward slashes).
    let root = crate::model::normalize_dir(&state.engine.settings().output_dir);
    fs::create_dir_all(&root).map_err(err)?;
    command("explorer.exe").arg(&root).spawn().map_err(err)?;
    Ok(())
}
/// Clip list from the persistent index. Returns immediately; clips whose
/// metadata is missing or stale are probed in the background and the whole
/// list is re-sent as a `library-updated` event when they are done.
#[tauri::command]
async fn clips(state: State<'_, AppState>) -> Reply<Vec<library::Clip>> {
    let root = state.engine.settings().output_dir;
    let library = state.library.clone();
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let started = std::time::Instant::now();
        fs::create_dir_all(&root).map_err(err)?;
        let found = library::scan(&root).map_err(err)?;
        let (clips, stale) = {
            let mut lib = library.lock().unwrap();
            let stale = lib.index.stale(&found);
            (lib.index.clips(&found), stale)
        };
        library.lock().unwrap().last_index_ms = started.elapsed().as_millis() as u64;
        let busy = !stale.is_empty() && !library.lock().unwrap().probing;
        if busy {
            library.lock().unwrap().probing = true;
            thread::spawn(move || {
                let started = std::time::Instant::now();
                let results = Media::discover()
                    .map(|media| {
                        library::probe_parallel(&found, &stale, 4, |p| media.probe(p).ok())
                    })
                    .unwrap_or_default();
                let mut lib = library.lock().unwrap();
                lib.index.apply(&found, results);
                let clips = lib.index.clips(&found);
                let _ = lib.save();
                lib.probing = false;
                lib.last_index_ms = started.elapsed().as_millis() as u64;
                drop(lib);
                let _ = app.emit("library-updated", clips);
            });
        } else {
            let _ = library.lock().unwrap().save();
        }
        Ok(clips)
    })
    .await
    .map_err(err)?
}
#[tauri::command]
async fn clip_action(
    id: String,
    operation: String,
    value: Option<String>,
    state: State<'_, AppState>,
) -> Reply<String> {
    let root = state.engine.settings().output_dir;
    let library = state.library.clone();
    let gate = state.thumbnail_gate.clone();
    let updating = state.updating.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let permit = updating.read().unwrap();
        if *permit { return Err("Update installation is in progress".into()); }
        match operation.as_str() {
            "delete" => {
                // Wait for any thumbnail decode that may be reading this file.
                let _permit = gate.lock().unwrap();
                library::delete_clip(&root, &id, winutil::recycle).map_err(err)?;
                let mut lib = library.lock().unwrap();
                lib.index.remove(&id);
                let _ = lib.save();
                Ok(id)
            }
            "rename" => {
                let path = library::resolve(&root, &id).map_err(err)?;
                let wanted = value.ok_or("New name required")?;
                let ext = path.extension().unwrap().to_string_lossy().to_string();
                let stem = wanted.trim().trim_end_matches(&format!(".{ext}")).to_string();
                let clean = library::sanitize_component(&stem);
                if stem.is_empty() || clean != stem || stem.len() > 150 {
                    return Err("Use letters, numbers, spaces and dashes; these are not allowed: \\ / : * ? \" < > |".into());
                }
                let to = path.with_file_name(format!("{clean}.{ext}"));
                if to.exists() {
                    return Err("A clip with that name already exists in this folder".into());
                }
                if library::in_use(&path) {
                    return Err("The clip is open in another program. Close it and try again.".into());
                }
                fs::rename(&path, &to).map_err(err)?;
                let new_id = match id.split_once('/') {
                    Some((folder, _)) => format!("{folder}/{clean}.{ext}"),
                    None => format!("{clean}.{ext}"),
                };
                library.lock().unwrap().index.remove(&id);
                Ok(new_id)
            }
            "move" => {
                let category = value.ok_or("Choose a game or category")?;
                let _permit = gate.lock().unwrap();
                let new_id = library::move_to_category(&root, &id, &category).map_err(err)?;
                library.lock().unwrap().index.remove(&id);
                Ok(new_id)
            }
            "folder" => {
                let path = library::resolve(&root, &id).map_err(err)?;
                command("explorer.exe")
                    .arg(format!("/select,{}", path.display()))
                    .spawn()
                    .map_err(err)?;
                Ok(id)
            }
            "play" => {
                let path = library::resolve(&root, &id).map_err(err)?;
                open_local(&path)?;
                Ok(id)
            }
            "mp4" => {
                let path = library::resolve(&root, &id).map_err(err)?;
                let stem = path.file_stem().unwrap().to_string_lossy().to_string();
                let dir = path.parent().unwrap();
                let output = library::unique_path(dir, &format!("{stem}-export"), "mp4");
                Media::discover()
                    .map_err(err)?
                    .export_mp4(&path, &output)
                    .map_err(err)?;
                let name = output.file_name().unwrap().to_string_lossy().to_string();
                Ok(match id.split_once('/') {
                    Some((folder, _)) => format!("{folder}/{name}"),
                    None => name,
                })
            }
            _ => Err("Unknown clip action".into()),
        }
    })
    .await
    .map_err(err)?
}
fn open_local(path: &std::path::Path) -> Reply<()> {
    use windows::{
        core::PCWSTR,
        Win32::{UI::Shell::ShellExecuteW, UI::WindowsAndMessaging::SW_SHOWNORMAL},
    };
    let file: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        return Err("Windows could not open the clip. Install a player supporting MKV.".into());
    }
    Ok(())
}
/// A public key is built in (tauri.conf.json), so signed updates can be verified.
fn update_configured() -> bool {
    if crate::native_alpha_enabled() {
        return false;
    }
    // The updater's public key from tauri.conf.json (compiled in). Only the
    // public half is ever in the repository or the app.
    static KEY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEY.get_or_init(|| {
        serde_json::from_str::<serde_json::Value>(include_str!("../tauri.conf.json"))
            .ok()
            .and_then(|v| {
                v["plugins"]["updater"]["pubkey"]
                    .as_str()
                    .map(str::to_owned)
            })
            .is_some_and(|key| !key.trim().is_empty())
    })
}
#[tauri::command]
fn update_status(state: State<AppState>) -> crate::updates::UpdateStatus {
    state.updates.status()
}
/// "Check now": ask GitHub whether a newer signed release exists.
#[tauri::command]
async fn check_update(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Reply<crate::updates::UpdateStatus> {
    Ok(crate::update_flow::check(app, state.updates.clone()).await)
}
/// Download the found update; with `install`, install it once verified.
#[tauri::command]
fn update_download(install: bool, app: tauri::AppHandle, state: State<AppState>) {
    crate::update_flow::start(app, state.updates.clone(), install);
}
/// Install the downloaded update now. Never interrupts a recording or a save;
/// Instant Replay is paused only with `pause_replay`.
#[tauri::command]
async fn install_update(
    pause_replay: bool,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Reply<()> {
    let updates = state.updates.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::update_flow::install(&app, &updates, pause_replay)
    })
    .await
    .map_err(err)?
}
/// "Not now": don't show the pop-up for this version again for a few days.
#[tauri::command]
fn update_dismiss(app: tauri::AppHandle, state: State<AppState>) -> crate::updates::UpdateStatus {
    crate::update_flow::dismiss(&app, &state.updates)
}
/// Update preferences apply at once (also during capture).
#[tauri::command]
async fn update_configure(
    settings: crate::updates::UpdateSettings,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Reply<Settings> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        state.engine.set_updates(settings).map_err(err)?;
        state.updates.refresh(&app);
        Ok(state.engine.settings())
    })
    .await
    .map_err(err)?
}
/// Open the release page of the offered version in the browser.
#[tauri::command]
fn update_open_notes(state: State<AppState>) -> Reply<()> {
    let url = state
        .updates
        .status()
        .release_url
        .unwrap_or_else(|| crate::updates::RELEASES_PAGE.to_string());
    if !url.starts_with(crate::updates::RELEASES_PAGE) {
        return Err("Unexpected address".into());
    }
    winutil::open_url(&url).map_err(err)
}
/// Development builds only: preview the update interface with test data.
#[tauri::command]
fn update_simulate(
    scenario: String,
    app: tauri::AppHandle,
    state: State<AppState>,
) -> Reply<crate::updates::UpdateStatus> {
    crate::update_flow::simulate(&app, &state.updates, &scenario)
}
/// The homepage switch, the tray item and the mute shortcut: one microphone
/// state. Returns the settings the engine confirmed and tells every window.
fn apply_microphone(app: &tauri::AppHandle, state: &AppState, on: bool) -> Reply<Settings> {
    let settings = state.engine.set_microphone(on).map_err(err)?;
    let _ = app.emit("audio-settings", &settings.audio);
    Ok(settings)
}
/// Is the microphone heard in recordings (set up, recorded and not muted)?
fn microphone_on(settings: &Settings) -> Option<bool> {
    let mics: Vec<_> = settings
        .audio
        .iter()
        .filter(|a| a.kind == "microphone")
        .collect();
    (!mics.is_empty()).then(|| mics.iter().any(|a| a.enabled && !a.muted))
}
#[tauri::command]
async fn set_microphone(
    on: bool,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Reply<Settings> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || apply_microphone(&app, &state, on))
        .await
        .map_err(err)?
}
/// Tell WebView2 whether the page can be seen. Hiding or minimising the
/// window alone doesn't: the page kept polling 4 times a second and redrawing
/// while REPLAYX sat in the tray during a game. Marked hidden, it throttles
/// timers and stops drawing (the status poll slows to every 2 s). Only the
/// web content's child window is hidden; the window and taskbar entry are not.
/// Whether REPLAYX's window is out of sight (tray, minimised). Background
/// work that only feeds the window slows down or stops while it is.
static PAGE_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn page_hidden() -> bool {
    PAGE_HIDDEN.load(std::sync::atomic::Ordering::Relaxed)
}
fn set_page_visible(w: &tauri::WebviewWindow, visible: bool) {
    if PAGE_HIDDEN.swap(!visible, std::sync::atomic::Ordering::Relaxed) == visible {
        let page: &tauri::Webview = w.as_ref();
        let _ = if visible { page.show() } else { page.hide() };
        // Hidden: let WebView2 release caches and memory it can rebuild
        // (MemoryUsageTargetLevel Low); back to Normal when shown.
        let _ = w.with_webview(move |webview| unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
            };
            use windows::core::Interface;
            if let Ok(core) = webview.controller().CoreWebView2() {
                if let Ok(core) = core.cast::<ICoreWebView2_19>() {
                    let _ = core.SetMemoryUsageTargetLevel(if visible {
                        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                    } else {
                        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                    });
                }
            }
        });
    }
}
fn state_notices(app: &tauri::AppHandle) -> crate::overlay::Overlay {
    app.state::<AppState>().notices.clone()
}
/// Close button, or the Open/hide shortcut: into the tray (the notification
/// area's hidden icons), with a one-time explanation.
fn hide_to_tray(app: &tauri::AppHandle) {
    let Some(w) = app.get_webview_window("main") else {
        return;
    };
    let _ = w.hide();
    set_page_visible(&w, false);
    let state = app.state::<AppState>();
    if !state.engine.settings().tray_hint_shown {
        state.engine.mark_tray_hint_shown();
        state.notices.show(crate::overlay::Notice {
            title: "REPLAYX is still running in the background.".into(),
            subtitle: "Open it from the system tray or with your shortcut.".into(),
            active: true,
            ..Default::default()
        });
    }
}
/// The Open/hide shortcut: hide when REPLAYX is the window in use,
/// otherwise bring it forward (from the tray, minimised or behind a game).
fn toggle_main(app: &tauri::AppHandle) {
    let Some(w) = app.get_webview_window("main") else {
        return;
    };
    let in_use = w.is_visible().unwrap_or(false)
        && !w.is_minimized().unwrap_or(false)
        && w.is_focused().unwrap_or(false);
    if in_use {
        hide_to_tray(app);
    } else {
        show_main(app, None);
    }
}
/// Bring the main window forward, optionally on a page.
fn show_main(app: &tauri::AppHandle, page: Option<&str>) {
    if let Some(w) = app.get_webview_window("main") {
        set_page_visible(&w, true);
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
    if let Some(page) = page {
        let _ = app.emit("navigate", page);
    }
}
/// Tray texts: (replay on, replay label, save enabled, recording label, mic
/// label, mic can be switched).
fn tray_labels(status: &Status, settings: &Settings) -> (bool, String, bool, String, String, bool) {
    let view = crate::status_overlay::view(status, settings);
    use crate::status_overlay::{MicState, ReplayState};
    let replay = match view.replay {
        ReplayState::Off => "Instant Replay: off",
        ReplayState::Starting => "Instant Replay: starting…",
        ReplayState::On => "Instant Replay: on",
        ReplayState::Saving => "Instant Replay: saving…",
        ReplayState::Error => "Instant Replay: error",
    };
    let recording = match (status.recording, view.recording) {
        (true, Some(s)) => format!("Stop recording ({}:{:02})", s / 60, s % 60),
        (true, None) => "Stop recording (starting…)".into(),
        _ => "Start recording".into(),
    };
    let mic = match view.mic {
        MicState::None => "Microphone: not added",
        MicState::Off => "Microphone: off (click to turn on)",
        MicState::Muted => "Microphone: off (click to turn on)",
        MicState::Ready => "Microphone: on (click to turn off)",
        MicState::Live => "Microphone: on, recording (click to turn off)",
        MicState::Error => "Microphone: error",
    };
    let mic_switch = !matches!(view.mic, MicState::None | MicState::Error);
    (
        status.replay,
        replay.into(),
        status.replay && matches!(status.state.as_str(), "Buffering" | "Recording"),
        recording,
        mic.into(),
        mic_switch,
    )
}
/// Quit from the tray or the close button. While a recording or a save is in
/// progress the window asks first (the frontend calls `exit_app`); otherwise
/// capture is stopped, the recording finalized and the encoder ended.
fn request_quit(app: tauri::AppHandle) {
    thread::spawn(move || {
        let state = app.state::<AppState>();
        let status = state.engine.status();
        if status.recording || status.saving > 0 {
            show_main(&app, None);
            let _ = app.emit(
                "confirm-quit",
                serde_json::json!({"recording": status.recording, "saving": status.saving}),
            );
            return;
        }
        match shutdown(&state) {
            Ok(()) => app.exit(0),
            Err(e) => state.report(err(e)),
        }
    });
}
/// Stop everything before exiting: the playtime session is saved, capture
/// stopped, the recording finalized and the encoder ended.
fn shutdown(state: &AppState) -> anyhow::Result<()> {
    state.playtime.lock().unwrap().stop();
    state.crosshair.stop();
    state.engine.shutdown()
}
#[tauri::command]
async fn exit_app(app: tauri::AppHandle, state: State<'_, AppState>) -> Reply<()> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if state.engine.status().saving > 0 {
            return Err("Wait for clip verification to finish".into());
        }
        // Finalizing a recording can take seconds: never on the UI thread.
        shutdown(&state).map_err(err)?;
        app.exit(0);
        Ok(())
    })
    .await
    .map_err(err)?
}
fn background_action(app: tauri::AppHandle, name: &'static str) {
    thread::spawn(move || {
        let state = app.state::<AppState>();
        if let Err(e) = perform(&state, name) {
            state.report(e);
        }
    });
}
/// Recording toggles treat a recording that is still starting as on, so a
/// second press cancels it instead of failing with "already active".
fn recording_toggle(s: &Status) -> &'static str {
    if s.recording || s.pending_recording {
        "stop_recording"
    } else {
        "start_recording"
    }
}
pub fn run() {
    tauri::Builder::default()
        // A second launch focuses the running instance instead of failing on
        // the data-directory lock.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                set_page_visible(&w, true);
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    let state = app.state::<AppState>();
                    let settings = state.engine.settings();
                    let matches = |s: &str| Shortcut::from_str(s).is_ok_and(|s| s == *shortcut);
                    if matches(&settings.replay_hotkey) {
                        background_action(app.clone(), "save_replay");
                    } else if matches(&settings.recording_hotkey) {
                        background_action(app.clone(), recording_toggle(&state.engine.status()));
                    } else if matches(&settings.pause_hotkey) {
                        background_action(
                            app.clone(),
                            if state.engine.status().replay {
                                "stop_replay"
                            } else {
                                "start_replay"
                            },
                        );
                    } else if matches(&settings.window_hotkey) {
                        toggle_main(app);
                    } else if settings.crosshair.enabled && matches(&settings.crosshair.hotkey) {
                        state.crosshair.toggle_hidden();
                        let game = state.engine.status().foreground_game.is_some();
                        state.crosshair.sync(&settings.crosshair, game);
                    } else if matches(&settings.mute_hotkey) {
                        // This handler runs on the UI thread: change the mix on a worker.
                        let app = app.clone();
                        thread::spawn(move || {
                            let state = app.state::<AppState>();
                            let on = microphone_on(&state.engine.settings()).unwrap_or(false);
                            if let Err(e) = apply_microphone(&app, &state, !on) {
                                state.report(e);
                            }
                        });
                    }
                })
                .build(),
        )
        .setup(|app| {
            let data = if let Some(dir) = std::env::var_os("REPLAYX_DATA_DIR") {
                PathBuf::from(dir)
            } else {
                app.path().app_local_data_dir()?
            };
            let tour_origin = tour_origin(&data);
            let (settings, settings_problem) =
                Settings::load_or_recover(&data.join("settings.json"));
            discard_audio_tests(&data);
            let engine = Engine::new(data.clone(), settings.clone())?;
            if let Some(problem) = settings_problem {
                engine.report_settings_problem(problem);
            }
            let updating = Arc::new(RwLock::new(false));
            let updates = crate::update_flow::UpdateRuntime::new(
                data.clone(),
                engine.clone(),
                app.package_info().version.to_string(),
                update_configured(),
                updating.clone(),
            );
            app.manage(AppState {
                engine,
                updating,
                updates: updates.clone(),
                icons: Arc::new(Mutex::new(HashMap::new())),
                testing_audio: Arc::new(Mutex::new(false)),
                test_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                monitor_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                monitor_gain: Arc::new(std::sync::atomic::AtomicU32::new(1f32.to_bits())),
                monitor_meter: Arc::new(Mutex::new(None)),
                voice_sample: Arc::new(Mutex::new(None)),
                app: app.handle().clone(),
                library: Arc::new(Mutex::new(Library {
                    index: library::Index::load(&data.join("library-index.json")),
                    path: data.join("library-index.json"),
                    probing: false,
                    last_index_ms: 0,
                })),
                thumbnail_gate: Arc::new(Mutex::new(())),
                playtime: Arc::new(Mutex::new(crate::playtime::Tracker::open(
                    &data.join("playtime"),
                ))),
                games_seen: Arc::new(Mutex::new(crate::game_art::Registry::open(&data))),
                notices: crate::overlay::Overlay::spawn(),
                crosshair: Arc::new(crate::crosshair_overlay::CrosshairRuntime::default()),
                data_dir: data.clone(),
                tour_origin,
            });
            {
                // Before the installer replaces the app: stop playtime, finalize
                // capture and end the encoder, exactly as on Quit.
                let state = app.state::<AppState>().inner().clone();
                updates.set_before_exit(move || {
                    let _ = shutdown(&state);
                });
                if !crate::native_alpha_enabled() {
                    crate::update_flow::spawn_loop(
                        app.handle().clone(),
                        updates,
                        state_notices(app.handle()),
                    );
                }
            }
            // Make the sign-in entry match the setting: the installed app points
            // it at itself (or removes it when off); development builds never
            // register and clean up an entry an older dev run left behind.
            if let Ok(action) = if crate::native_alpha_enabled() {
                Ok(winutil::AutostartAction::Leave)
            } else {
                winutil::sync_autostart(settings.launch_at_startup)
            } {
                if action != winutil::AutostartAction::Leave {
                    eprintln!("Start with Windows: {action:?}");
                }
            }
            // Sign-in launches start in the tray; everything else shows the window.
            if let Some(w) = app.get_webview_window("main") {
                if crate::native_alpha_enabled()
                    && std::env::var_os("REPLAYX_ALPHA_SYNTHETIC").is_some_and(|v| v == "1")
                {
                    let _ =
                        w.set_title("REPLAYX Native Alpha ? GENERATED TEST (no device capture)");
                }
                if std::env::args().any(|a| a == "--background") {
                    set_page_visible(&w, false);
                } else {
                    let _ = w.show();
                }
            }
            let hotkeys = match bind_hotkeys_keeping(app.handle(), &settings, None) {
                Ok((_, warning)) => warning,
                Err(error) => Some(error),
            };
            app.state::<AppState>()
                .engine
                .update(|i| i.status.hotkey_error = hotkeys);
            {
                let state = app.state::<AppState>();
                state
                    .crosshair
                    .sync(&state.engine.settings().crosshair, false);
            }
            let show = MenuItem::with_id(app, "show", "Open REPLAYX", true, None::<&str>)?;
            let replay =
                CheckMenuItem::with_id(app, "replay", "Instant Replay", true, false, None::<&str>)?;
            let save = MenuItem::with_id(app, "save", "Save replay", false, None::<&str>)?;
            let recording =
                MenuItem::with_id(app, "recording", "Start recording", true, None::<&str>)?;
            let mic = MenuItem::with_id(app, "mic", "Microphone: not added", false, None::<&str>)?;
            let update_item =
                MenuItem::with_id(app, "update", "Check for updates…", true, None::<&str>)?;
            let clips = MenuItem::with_id(app, "clips", "Open Clips", true, None::<&str>)?;
            let open_settings =
                MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit REPLAYX", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &show,
                    &PredefinedMenuItem::separator(app)?,
                    &replay,
                    &save,
                    &recording,
                    &mic,
                    &PredefinedMenuItem::separator(app)?,
                    &clips,
                    &open_settings,
                    &update_item,
                    &PredefinedMenuItem::separator(app)?,
                    &quit,
                ],
            )?;
            let tray_items = (replay.clone(), save.clone(), recording.clone(), mic.clone());
            let tray_update = update_item.clone();
            TrayIconBuilder::with_id("main-tray")
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("REPLAYX — Stopped")
                .menu(&menu)
                // Left click opens REPLAYX; right click shows the menu.
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Left,
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main(tray.app_handle(), None);
                    }
                })
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main(app, None),
                    "settings" => show_main(app, Some("settings")),
                    "clips" => show_main(app, Some("clips")),
                    "save" => background_action(app.clone(), "save_replay"),
                    "replay" => background_action(
                        app.clone(),
                        if app.state::<AppState>().engine.status().replay {
                            "stop_replay"
                        } else {
                            "start_replay"
                        },
                    ),
                    "recording" => background_action(
                        app.clone(),
                        recording_toggle(&app.state::<AppState>().engine.status()),
                    ),
                    "mic" => {
                        let app = app.clone();
                        thread::spawn(move || {
                            let state = app.state::<AppState>();
                            let on = microphone_on(&state.engine.settings()).unwrap_or(false);
                            if let Err(e) = apply_microphone(&app, &state, !on) {
                                state.report(e);
                            }
                        });
                    }
                    "update" => show_main(app, Some("settings:updates")),
                    "quit" => request_quit(app.clone()),
                    _ => {}
                })
                .build(app)?;
            let handle = app.handle().clone();
            thread::spawn(move || {
                let mut sys = sysinfo::System::new();
                let own = sysinfo::Pid::from_u32(std::process::id());
                let mut family = vec![own];
                let mut tick = 0u64;
                let notices = handle.state::<AppState>().notices.clone();
                let mut recording_shown = false;
                let status_overlay = crate::status_overlay::StatusOverlay::spawn();
                // Audio device watcher: an endpoint list check every 2 s (a few
                // ms of COM calls); the window gets the new list only on change.
                {
                    let handle = handle.clone();
                    thread::spawn(move || {
                        let mut last: Option<Vec<(String, String, String)>> = None;
                        loop {
                            if let Ok(list) = audio::devices() {
                                let key: Vec<_> = list
                                    .iter()
                                    .map(|d| (d.id.clone(), d.name.clone(), d.kind.clone()))
                                    .collect();
                                if last.as_ref().is_some_and(|l| *l != key) {
                                    let _ = handle.emit("audio-devices", &list);
                                }
                                last = Some(key);
                            }
                            // Hidden and idle: nobody sees the list, and a capture
                            // start reads devices itself. Check less often.
                            let idle = !handle.state::<AppState>().engine.status().replay
                                && !handle.state::<AppState>().engine.status().recording;
                            thread::sleep(std::time::Duration::from_secs(
                                if page_hidden() && idle { 10 } else { 2 },
                            ));
                        }
                    });
                }
                let mut tray_shown = Default::default();
                let mut tooltip_shown = String::new();
                let mut update_shown = String::new();
                let mut last_game: Option<String> = None;
                let mut overlay_frame: Option<crate::status_overlay::Frame> = None;
                let mut announcer = crate::overlay::Announcer::default();
                loop {
                    thread::sleep(std::time::Duration::from_secs(1));
                    let state = handle.state::<AppState>();
                    let status = state.engine.status();
                    // The tray says when an update is waiting (only changes on news).
                    let update = state.updates.status();
                    let update_label = match (&update.latest, update.has_update()) {
                        (Some(v), true) if update.stage == crate::updates::Stage::Ready => {
                            format!("Update ready to install — v{v}")
                        }
                        (Some(v), true) => format!("Update available — v{v}"),
                        _ => "Check for updates…".to_string(),
                    };
                    if update_label != update_shown {
                        let _ = tray_update.set_text(&update_label);
                        update_shown = update_label;
                    }
                    // Only when the text changes (a shell call each time).
                    let tooltip = format!(
                        "REPLAYX — {}{}",
                        status.state,
                        if update.has_update() {
                            " · update available"
                        } else {
                            ""
                        }
                    );
                    if tooltip != tooltip_shown {
                        if let Some(tray) = handle.tray_by_id("main-tray") {
                            let _ = tray.set_tooltip(Some(tooltip.clone()));
                        }
                        tooltip_shown = tooltip;
                    }
                    // Tray menu mirrors the real state (texts only change on news).
                    {
                        let settings = state.engine.settings();
                        let labels = tray_labels(&status, &settings);
                        if labels != tray_shown {
                            let (replay, save, recording, mic) = &tray_items;
                            let _ = replay.set_checked(labels.0);
                            let _ = replay.set_text(&labels.1);
                            let _ = save.set_enabled(labels.2);
                            let _ = recording.set_text(&labels.3);
                            let _ = mic.set_text(&labels.4);
                            let _ = mic.set_enabled(labels.5);
                            tray_shown = labels;
                        }
                    }
                    // "Game detected" notice, from the same detector that files
                    // clips (sampled by the engine without its lock).
                    let settings = state.engine.settings();
                    notices.set_hide_from_capture(settings.overlay.hide_from_capture);
                    // "Recording started" once video is really being written.
                    let recording_live = status.recording
                        && status.state == "Recording"
                        && !status.pending_recording
                        && status.recording_elapsed > 0.0;
                    if recording_live && !recording_shown && settings.capture_notices {
                        notices.show(crate::overlay::capture_notice(
                            crate::overlay::CaptureEvent::RecordingStarted,
                            None,
                            None,
                            &settings.recording_hotkey,
                        ));
                    }
                    // Reset only when the recording ends, so a capture restart
                    // mid-recording doesn't announce it again.
                    recording_shown = if status.recording {
                        recording_shown || recording_live
                    } else {
                        false
                    };
                    // Playtime: one sample per second, outside every engine lock.
                    {
                        let wall = chrono::Utc::now().timestamp_millis();
                        let game = status.foreground_game.as_deref();
                        let idle = if settings.playtime.enabled {
                            crate::playtime::idle_seconds()
                        } else {
                            0
                        };
                        state.playtime.lock().unwrap().tick(
                            std::time::Instant::now(),
                            wall,
                            game,
                            idle,
                            &settings.playtime,
                        );
                        // Remember the game's executable (its icon is the
                        // tile art) when the game in front changes.
                        // In-game only: follow the game in front (cheap; the
                        // window hears only about real changes).
                        let shown = state.crosshair.sync(&settings.crosshair, game.is_some());
                        if let (true, Some(g)) = (shown, game) {
                            // Exclusive full screen hides every window,
                            // the crosshair too: tell the page why.
                            state
                                .crosshair
                                .note_exclusive(g, crate::games::exclusive_fullscreen());
                            if game == last_game.as_deref() {
                                // The same game, still in front: it may have
                                // put itself on top since (full screen, a new
                                // window).
                                state.crosshair.overlay.raise_if_covered();
                            }
                        }
                        if game != last_game.as_deref() {
                            // A new window in front may have come up on top.
                            state.crosshair.overlay.raise_if_covered();
                            if let (Some(g), Some((_, path, _))) =
                                (game, game.and(crate::games::foreground_process()))
                            {
                                state.games_seen.lock().unwrap().note(g, &path, wall);
                            }
                            last_game = game.map(str::to_owned);
                        }
                    }
                    // In-game status overlay: only sent when what it shows changes.
                    let frame = crate::status_overlay::visible(&settings.overlay)
                        .then(|| crate::status_overlay::Frame {
                            tiles: crate::status_overlay::tiles(
                                &crate::status_overlay::view(&status, &settings),
                                &settings.overlay,
                            ),
                            position: settings.overlay.position.clone(),
                            opacity: settings.overlay.opacity,
                            capturable: !settings.overlay.hide_from_capture,
                        })
                        .filter(|f| !f.tiles.is_empty());
                    if frame != overlay_frame || frame.is_some() {
                        // Re-sent while visible so it follows the active monitor
                        // and stays on top; the overlay thread skips repaints.
                        status_overlay.update(frame.clone());
                        overlay_frame = frame;
                    }
                    // The process in front is the game just classified: its id and
                    // creation time identify the game session (Alt+Tab never starts a
                    // new one), and its executable's icon decorates the notice.
                    // Never queries REPLAYX's own windows.
                    let front = status
                        .foreground_game
                        .as_deref()
                        .filter(|_| settings.game_notifications)
                        .and_then(|game| {
                            let (pid, path, _) = crate::games::foreground_process()?;
                            // A protected game may refuse its creation time:
                            // still announce it, identified by its id alone.
                            let started = crate::games::process_started(pid).unwrap_or(0);
                            Some((game, crate::overlay::ProcessId { pid, started }, path))
                        });
                    let news = announcer.observe(
                        front.as_ref().map(|(game, id, _)| (*game, *id)),
                        std::time::Instant::now(),
                        |p| crate::games::process_running(p.pid, p.started),
                    );
                    if let Some(game) = news {
                        let icon_exe = front.as_ref().map(|(_, _, path)| PathBuf::from(path));
                        notices.show(crate::overlay::Notice {
                            eyebrow: "Game detected".into(),
                            title: game.clone(),
                            subtitle: crate::overlay::capture_line(
                                status.replay,
                                status.recording,
                                &status.state,
                                &settings.replay_hotkey,
                            ),
                            active: (status.replay && status.state == "Buffering")
                                || (status.recording && status.state == "Recording"),
                            icon_exe,
                            ..Default::default()
                        });
                        let _ = handle.emit("game-detected", serde_json::json!({"game": game}));
                    }
                    // CPU/memory figures feed the Performance page only: skip
                    // the process scans while the window is hidden and nothing
                    // is captured (an idle REPLAYX in the tray does no work).
                    let capturing = status.replay
                        || status.recording
                        || status.saving > 0
                        || status.state == "Starting";
                    if page_hidden() && !capturing {
                        continue;
                    }
                    // Rediscover child processes (encoder, WebView) every 5s; refresh
                    // only REPLAYX's own processes every second.
                    if tick.is_multiple_of(5) {
                        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
                        family = vec![own];
                        loop {
                            let before = family.len();
                            for (pid, process) in sys.processes() {
                                if !family.contains(pid)
                                    && process.parent().is_some_and(|p| family.contains(&p))
                                {
                                    family.push(*pid);
                                }
                            }
                            if family.len() == before {
                                break;
                            }
                        }
                    } else {
                        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&family), true);
                    }
                    tick += 1;
                    let mut memory = 0;
                    let mut cpu = 0.;
                    for (pid, p) in sys.processes() {
                        if family.contains(pid) {
                            memory += p.memory();
                            cpu += p.cpu_usage();
                        }
                    }
                    let cores = std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(1) as f64;
                    state.engine.update(|inner| {
                        inner.status.memory_mb = memory as f64 / 1048576.;
                        inner.status.cpu_percent = cpu as f64 / cores;
                    });
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Minimised or restored: the page throttles itself while it can't be seen.
            if let tauri::WindowEvent::Resized(_) = event {
                if let Some(w) = window.app_handle().get_webview_window("main") {
                    if w.is_visible().unwrap_or(false) {
                        set_page_visible(&w, !w.is_minimized().unwrap_or(false));
                    }
                }
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                api.prevent_close();
                if state.engine.settings().close_to_tray {
                    hide_to_tray(window.app_handle());
                } else {
                    request_quit(window.app_handle().clone());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            status,
            settings,
            action,
            save_settings,
            set_mix,
            capabilities,
            processes,
            clips,
            clip_action,
            check_update,
            install_update,
            exit_app,
            audio_sessions,
            app_icon,
            clip_thumbnail,
            audio_test_stop,
            voice_sample_record,
            game_art,
            game_art_set,
            game_art_clear,
            playtime_data,
            playtime_configure,
            playtime_export,
            playtime_clear,
            test_hotkey,
            retry_hotkeys,
            voice_presets,
            mark_tour_done,
            tour_install_origin,
            installed_release_notes,
            dismiss_notice,
            set_crosshair,
            crosshair_status,
            voice_sample_render,
            voice_sample_discard,
            open_sound_settings,
            open_windows_settings,
            audio_devices,
            mic_monitor_start,
            mic_monitor_set,
            mic_monitor_stop,
            open_folder,
            update_status,
            update_download,
            update_dismiss,
            update_configure,
            update_open_notes,
            update_simulate,
            set_microphone
        ])
        .run(tauri::generate_context!())
        .expect("REPLAYX could not start; check FFmpeg installation and settings.json");
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_fixed_windows_settings_pages_can_be_opened() {
        assert_eq!(windows_settings_uri("sound"), Some("ms-settings:sound"));
        assert_eq!(
            windows_settings_uri("microphone-privacy"),
            Some("ms-settings:privacy-microphone")
        );
        for bad in [
            "",
            "ms-settings:sound",
            "https://example.com",
            "sound;calc",
            "file:///c:/",
        ] {
            assert_eq!(windows_settings_uri(bad), None, "{bad}");
        }
    }
    #[test]
    fn a_taken_shortcut_keeps_the_previous_one_and_says_so() {
        let k = |a: &str, b: &str, c: &str, d: &str| {
            [a, b, c, d, "Control+Shift+F11"].map(str::to_string)
        };
        let previous = k(
            "Control+Shift+F10",
            "Control+Shift+F9",
            "Control+Shift+M",
            "Control+Shift+F8",
        );
        let wanted = k(
            "Alt+F10",
            "Control+Shift+F9",
            "Control+Shift+M",
            "Control+Shift+F8",
        );
        // NVIDIA owns Alt+F10.
        let (effective, problems) = plan_hotkeys(&wanted, Some(&previous[..]), |s| s != "Alt+F10");
        assert_eq!(
            effective[0], "Control+Shift+F10",
            "previous working shortcut kept"
        );
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("Alt+F10 is already used by another application. Change that application's hotkey or choose another shortcut."));
        assert!(problems[0].contains("stays on Ctrl+Shift+F10"));
        // Free: Alt+F10 is used.
        let (effective, problems) = plan_hotkeys(&wanted, Some(&previous[..]), |_| true);
        assert_eq!(effective[0], "Alt+F10");
        assert!(problems.is_empty());
        // Nothing to fall back to (first start): reported, nothing claimed.
        let (_, problems) = plan_hotkeys(&wanted, None, |s| s != "Alt+F10");
        assert_eq!(problems.len(), 1);
        assert!(Shortcut::from_str("Alt+F10").is_ok(), "Alt+F10 parses");
        assert_eq!(hotkey_label("Control+Alt+F10"), "Ctrl+Alt+F10");
    }
    #[test]
    fn tray_and_shortcut_follow_the_one_microphone_state() {
        let status = Status::default();
        let mut settings = Settings::default();
        assert_eq!(microphone_on(&settings), Some(true));
        let on = tray_labels(&status, &settings);
        assert!(on.4.starts_with("Microphone: on") && on.5, "{}", on.4);
        // Switched off on the home page: the tray says off and can turn it on.
        for a in settings.audio.iter_mut().filter(|a| a.kind == "microphone") {
            a.muted = true;
        }
        assert_eq!(microphone_on(&settings), Some(false));
        let off = tray_labels(&status, &settings);
        assert!(off.4.starts_with("Microphone: off") && off.5, "{}", off.4);
        // Not recorded at all (Audio page): also off.
        for a in settings.audio.iter_mut().filter(|a| a.kind == "microphone") {
            a.muted = false;
            a.enabled = false;
        }
        assert_eq!(microphone_on(&settings), Some(false));
        // No microphone set up: nothing to switch.
        settings.audio.retain(|a| a.kind != "microphone");
        assert_eq!(microphone_on(&settings), None);
        let none = tray_labels(&status, &settings);
        assert!(none.4.contains("not added") && !none.5);
    }
    #[test]
    fn the_crosshair_shortcut_is_registered_only_while_the_crosshair_is_on() {
        let mut s = Settings::default();
        assert_eq!(hotkey_keys(&s).len(), HOTKEYS, "off: not registered");
        s.crosshair.enabled = true;
        let keys = hotkey_keys(&s);
        assert_eq!(keys.len(), HOTKEYS + 1);
        assert_eq!(keys[HOTKEYS], s.crosshair.hotkey);
        // No shortcut chosen: nothing extra registered.
        s.crosshair.hotkey.clear();
        assert_eq!(hotkey_keys(&s).len(), HOTKEYS);
        // The planner reports a refused crosshair shortcut by name and keeps
        // the previous one.
        s.crosshair.hotkey = "Control+Shift+F5".into();
        let wanted = hotkey_keys(&s);
        let mut previous = wanted.clone();
        previous[HOTKEYS] = crate::crosshair::DEFAULT_HOTKEY.into();
        let (effective, problems) =
            plan_hotkeys(&wanted, Some(&previous), |k| k != "Control+Shift+F5");
        assert_eq!(effective[HOTKEYS], crate::crosshair::DEFAULT_HOTKEY);
        assert!(problems[0].starts_with("Show/hide crosshair:"));
        let mut back = s.clone();
        set_hotkey_keys(&mut back, effective);
        assert_eq!(back.crosshair.hotkey, crate::crosshair::DEFAULT_HOTKEY);
        assert_eq!(back.replay_hotkey, s.replay_hotkey);
    }
    #[test]
    fn recommended_shortcuts_parse_and_are_distinct() {
        let s = Settings::default();
        let keys = [
            s.replay_hotkey,
            s.recording_hotkey,
            s.mute_hotkey,
            s.pause_hotkey,
            s.window_hotkey,
            s.crosshair.hotkey,
        ];
        let parsed: Vec<_> = keys
            .iter()
            .map(|k| Shortcut::from_str(k).unwrap())
            .collect();
        for (n, key) in parsed.iter().enumerate() {
            assert!(!parsed[..n].contains(key));
        }
    }
}
