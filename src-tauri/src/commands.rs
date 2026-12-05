// Phase 2 backend skeleton.
//
// Every command here corresponds 1:1 to a `window.api.*` method in the frontend
// shim (src/lib/tauriApi.ts), which itself mirrors the Electron preload bridge.
// Bodies are SAFE STUBS that return type-correct defaults so the existing React
// UI (Settings.tsx in particular) renders without crashing under Tauri. Real
// logic is filled in per TAURI_MIGRATION.md phases:
//   • settings/store/history/stats  → Phase 2
//   • windows/mic-bar/mute          → Phase 3
//   • transcribe/paste/whisper      → Phase 4
//   • auth/update                   → Phase 5
//
// Return types use serde_json::Value to avoid prematurely freezing 20+ structs;
// they get replaced with typed structs as each command is implemented.

use serde_json::{json, Value};
use std::sync::Mutex;
use tauri::{Manager, Window};
use tauri_plugin_store::StoreExt;

const SETTINGS_STORE: &str = "settings.json";
const SETTINGS_KEY: &str = "settings";
const REFINED_CACHE_KEY: &str = "refinedCache";

// ─────────────────────────────────────────────────────────────────────────────
// Global hotkeys (Phase 3)
// ─────────────────────────────────────────────────────────────────────────────

/// The three currently-registered shortcuts, kept in managed state so the
/// global-shortcut handler can map an incoming `Shortcut` back to its action
/// (toggle / push-to-talk / cycle). Mirrors `registerHotkey()` in
/// electron/main/index.ts, which reads `S.hotkey`/`S.pttHotkey`/`S.cycleHotkey`.
#[derive(Default)]
pub struct Hotkeys {
    pub toggle: Option<tauri_plugin_global_shortcut::Shortcut>,
    pub ptt: Option<tauri_plugin_global_shortcut::Shortcut>,
    pub cycle: Option<tauri_plugin_global_shortcut::Shortcut>,
}

pub type HotkeyState = Mutex<Hotkeys>;

/// Read the three hotkey strings from settings, (re-)register them with the OS,
/// and record them in `HotkeyState`. Safe to call repeatedly — unregisters the
/// previous set first. Called once at startup and again from `set_settings`
/// whenever a hotkey field changes.
pub fn register_hotkeys(app: &tauri::AppHandle) {
    use std::str::FromStr;
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

    let Ok(store) = app.store(SETTINGS_STORE) else {
        return;
    };
    let s = store.get(SETTINGS_KEY).unwrap_or_else(default_settings);
    let parse = |key: &str, default: &str| -> Option<Shortcut> {
        let raw = s
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or(default)
            .trim()
            .to_string();
        if raw.is_empty() {
            return None;
        }
        Shortcut::from_str(&raw).ok()
    };
    let toggle = parse("hotkey", "Alt+Q");
    let ptt = parse("pttHotkey", "Alt+W");
    let cycle = parse("cycleHotkey", "Alt+E");

    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    for sc in [toggle.clone(), ptt.clone(), cycle.clone()]
        .into_iter()
        .flatten()
    {
        let _ = gs.register(sc);
    }
    if let Some(state) = app.try_state::<HotkeyState>() {
        if let Ok(mut hk) = state.lock() {
            hk.toggle = toggle;
            hk.ptt = ptt;
            hk.cycle = cycle;
        }
    }
}

/// Shallow-merge `patch` (object) into `base` (object): each key in patch
/// replaces the one in base. Arrays (modes/dictionary/history) replace wholesale,
/// matching the Electron app's object-spread behavior.
fn merge_into(base: &mut Value, patch: &Value) {
    if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            b.insert(k.clone(), v.clone());
        }
    }
}

/// Add the `hasKey`/`hasGroqKey`/`hasOpenrouterKey`/`hasCustomKey` booleans the
/// Settings UI reads, derived from whether the encrypted key fields are present.
fn add_key_flags(s: &mut Value) {
    let (has_key, has_groq, has_or, has_custom) = {
        let flag = |k: &str| s.get(k).and_then(|v| v.as_str()).map_or(false, |v| !v.is_empty());
        (
            flag("openaiKeyEncrypted"),
            flag("groqKeyEncrypted"),
            flag("openrouterKeyEncrypted"),
            flag("customKeyEncrypted"),
        )
    };
    // Whether premium STT can actually run. Counted from the decodable keys
    // rather than the row count, so a row the user added but never saved
    // doesn't make the mic bar think it's ready.
    let has_eleven = !decode_elevenlabs_keys(s).is_empty();
    let has_gemini = s.get("geminiKeyEncrypted").and_then(|v| v.as_str()).map_or(false, |v| !v.is_empty());

    if let Some(o) = s.as_object_mut() {
        o.insert("hasKey".into(), Value::Bool(has_key));
        o.insert("hasGroqKey".into(), Value::Bool(has_groq));
        o.insert("hasGeminiKey".into(), Value::Bool(has_gemini));
        o.insert("hasOpenrouterKey".into(), Value::Bool(has_or));
        o.insert("hasCustomKey".into(), Value::Bool(has_custom));
        o.insert("hasElevenlabsKeys".into(), Value::Bool(has_eleven));
    }
}

const KEY_FIELDS: [(&str, &str); 5] = [
    ("geminiKey", "geminiKeyEncrypted"),
    ("openaiKey", "openaiKeyEncrypted"),
    ("groqKey", "groqKeyEncrypted"),
    ("openrouterKey", "openrouterKeyEncrypted"),
    ("customKey", "customKeyEncrypted"),
];

/// Move plaintext provider keys from a settings patch into base64-obfuscated
/// `*Encrypted` fields and drop the plaintext. Mirrors index.ts
/// persistEncryptedKey, minus DPAPI (TODO: real OS-keyring in Phase 2 cont.).
fn obfuscate_keys(patch: &mut Value) {
    use base64::Engine;
    let Some(obj) = patch.as_object_mut() else {
        return;
    };
    for (plain, enc) in KEY_FIELDS {
        if let Some(v) = obj.remove(plain) {
            if let Some(raw) = v.as_str() {
                let stored = if raw.is_empty() {
                    String::new()
                } else {
                    base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
                };
                obj.insert(enc.to_string(), Value::String(stored));
            }
        }
    }
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── ElevenLabs keys (user-supplied, multiple, with failover) ────────────────
//
// Unlike the single-string provider keys above, premium Scribe holds a LIST of
// the user's own ElevenLabs keys so dictation can fail over when one account
// runs out of credits. Stored under `elevenlabsKeys` as
//   [{ id, label, keyEncrypted, status, tier, charsUsed, charsLimit, testedAt }]
// The plaintext never reaches the WebView: `get_settings` swaps `keyEncrypted`
// for a masked `hint`, and `set_settings` restores the stored value by `id` for
// any row the UI sends back unchanged.

pub const EL_KEYS_FIELD: &str = "elevenlabsKeys";

/// "sk_1••••••cdef" — enough to tell two accounts apart, useless if leaked.
fn mask_key(raw: &str) -> String {
    let n = raw.chars().count();
    if n <= 8 {
        return "•".repeat(n);
    }
    let head: String = raw.chars().take(4).collect();
    let tail: String = raw.chars().skip(n - 4).collect();
    format!("{head}{}{tail}", "•".repeat(6))
}

/// Strip decryptable material out of the ElevenLabs key list before it is handed
/// to the WebView, replacing each `keyEncrypted` with a display-only `hint`.
fn sanitize_elevenlabs_keys(s: &mut Value) {
    use base64::Engine;
    let Some(arr) = s.get_mut(EL_KEYS_FIELD).and_then(|v| v.as_array_mut()) else {
        return;
    };
    for entry in arr.iter_mut() {
        let Some(obj) = entry.as_object_mut() else { continue };
        let plain = obj
            .remove("keyEncrypted")
            .and_then(|v| v.as_str().map(str::to_string))
            .and_then(|enc| {
                base64::engine::general_purpose::STANDARD
                    .decode(enc.as_bytes())
                    .ok()
            })
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default();
        obj.insert("hint".into(), Value::String(mask_key(&plain)));
    }
}

/// Reconcile an incoming `elevenlabsKeys` patch with what is already stored.
///
/// The UI only ever holds masked hints, so a row it sends back without a `key`
/// means "unchanged" — its stored ciphertext is looked up by `id` and carried
/// over. A row carrying a plaintext `key` is newly entered and gets encoded.
/// Rows the UI omitted are simply gone (the array replaces wholesale), which is
/// how deletion works.
fn merge_elevenlabs_keys(existing: &Value, patch: &mut Value) {
    use base64::Engine;
    let stored = existing
        .get(EL_KEYS_FIELD)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let Some(incoming) = patch.get_mut(EL_KEYS_FIELD).and_then(|v| v.as_array_mut()) else {
        return;
    };

    for entry in incoming.iter_mut() {
        let Some(obj) = entry.as_object_mut() else { continue };
        // `hint` is display-only; never let it round-trip into storage.
        obj.remove("hint");
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        match obj.remove("key").and_then(|v| v.as_str().map(str::to_string)) {
            Some(raw) if !raw.is_empty() => {
                let enc = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
                obj.insert("keyEncrypted".into(), Value::String(enc));
            }
            _ => {
                let carried = stored
                    .iter()
                    .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                    .and_then(|e| e.get("keyEncrypted"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                obj.insert("keyEncrypted".into(), Value::String(carried));
            }
        }
    }
}

/// The user's ElevenLabs keys as `(label, plaintext)`, in stored order — which
/// is the order the transcription pipeline tries them in. Rows whose ciphertext
/// is missing or corrupt are skipped rather than attempted and failed.
///
/// The label is derived from position and the masked key rather than stored,
/// since it exists only to make error messages traceable ("which key failed?")
/// and asking the user to name each account earned nothing.
pub fn decode_elevenlabs_keys(settings: &Value) -> Vec<(String, String)> {
    use base64::Engine;
    settings
        .get(EL_KEYS_FIELD)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(i, e)| {
                    let enc = e.get("keyEncrypted")?.as_str()?;
                    if enc.is_empty() {
                        return None;
                    }
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(enc.as_bytes())
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())?;
                    if raw.is_empty() {
                        return None;
                    }
                    Some((format!("key {} ({})", i + 1, mask_key(&raw)), raw))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Decode a base64-obfuscated `*Encrypted` key field back to plaintext.
fn decode_key(settings: &Value, enc_field: &str) -> String {
    use base64::Engine;
    let enc = settings.get(enc_field).and_then(|v| v.as_str()).unwrap_or("");
    if enc.is_empty() {
        return String::new();
    }
    base64::engine::general_purpose::STANDARD
        .decode(enc.as_bytes())
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default()
}

/// Open the webview DevTools for the window the call came from (bound to F12 in
/// the frontend). Available because the tauri `devtools` feature is enabled in
/// Cargo.toml (so it works in release builds too, not just `tauri dev`).
#[tauri::command]
pub fn open_devtools_cmd(window: tauri::WebviewWindow) {
    window.open_devtools();
}

// ─────────────────────────────────────────────────────────────────────────────
// Settings & windows
// ─────────────────────────────────────────────────────────────────────────────

/// Default Settings object — mirrors the `Settings` type in electron/main/index.ts.
/// Used until the real tauri-plugin-store load lands (Phase 2).
fn default_settings() -> Value {
    json!({
        "openaiKeyEncrypted": "",
        "groqKeyEncrypted": "",
        "openrouterKeyEncrypted": "",
        "customKeyEncrypted": "",
        "useBetterBangla": false,
        "useScribe": false,
        // Groq Whisper takes over when every ElevenLabs key fails.
        "sttFallback": true,
        // Scribe drops fillers (আ, um, আরকি) and false starts.
        "noVerbatim": true,
        // Store dictated text in diagnostics.jsonl (off: metadata only).
        "diagLogText": false,
        // The user's own ElevenLabs keys, tried in order with failover.
        "elevenlabsKeys": [],
        "scribeMigratedV2": false,
        // Stream to the realtime socket and show partials while speaking.
        "liveTranscript": false,
        "customBaseUrl": "",
        "customChatModel": "",
        "customHeaders": "",
        "hotkey": "Alt+Q",
        "pttHotkey": "Alt+W",
        "cycleHotkey": "Alt+E",
        "inputLang": "auto",
        "outputLang": "auto",
        "gptModel": "gpt-4o-mini",
        "gptProvider": "openai",
        "sttModel": "whisper-1",
        "sttProvider": "openai",
        // AI Formatting OFF by default: paste the exact raw transcript, and only
        // run the GPT refine step when the user explicitly turns AI Formatting on.
        "skipGpt": true,
        "launchOnStartup": false,
        "micDeviceId": "",
        "vocabulary": "",
        "modes": default_modes(),
        "activeMode": "transcript",
        "silenceMs": 1200,
        "autoStop": true,
        // Live dictation: keep the VAD running and transcribe + type each phrase
        // the moment the user pauses, instead of one utterance then stop.
        "liveDictation": false,
        "useLocalWhisper": false,
        "localModel": "",
        "micFallbackId": "",
        "muteWhileRecording": false,
        "dictionary": [],
        "theme": "dark",
        "widgetStyle": "logoText",
        "instructions": "",
        "history": [],
        "stats": { "recordings": 0, "words": 0, "durationMs": 0 }
    })
}

fn default_modes() -> Value {
    json!([
        { "id": "transcript", "name": "Transcript", "color": "sky",
          "prompt": "You are a transcription corrector. Fix ONLY spelling and grammar mistakes." },
        { "id": "ai", "name": "AI Prompt", "color": "purple",
          "prompt": "Convert raw voice dictation into a concise, direct AI prompt." },
        { "id": "client", "name": "Client", "color": "emerald",
          "prompt": "Convert raw voice dictation into a polite, professional client message." }
    ])
}

/// Verify one stored ElevenLabs key against the live API and report its credit
/// balance. Takes an `id` rather than the key itself so the plaintext never has
/// to travel back out through the WebView just to be checked.
///
/// Returns `{ ok, tier?, charsUsed?, charsLimit?, error? }` — never an Err for a
/// rejected key, since "this key is bad" is a result the UI renders, not a
/// command failure.
#[tauri::command(rename_all = "camelCase")]
pub async fn test_elevenlabs_key(app: tauri::AppHandle, id: String) -> Result<Value, String> {
    let settings = {
        let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
        let mut s = default_settings();
        if let Some(stored) = store.get(SETTINGS_KEY) {
            merge_into(&mut s, &stored);
        }
        s
    };

    let key = settings
        .get(EL_KEYS_FIELD)
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
        })
        .map(|e| {
            use base64::Engine;
            let enc = e.get("keyEncrypted").and_then(|v| v.as_str()).unwrap_or("");
            base64::engine::general_purpose::STANDARD
                .decode(enc.as_bytes())
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_default()
        })
        .unwrap_or_default();

    if key.is_empty() {
        return Ok(json!({ "ok": false, "error": "No key saved for this row" }));
    }

    let mut res = crate::pipeline::probe_elevenlabs_key(&key).await;
    if res.get("ok").and_then(|v| v.as_bool()) == Some(true) && res.get("restricted").is_none() {
        let left = match (res.get("charsLimit").and_then(|v| v.as_u64()), res.get("charsUsed").and_then(|v| v.as_u64())) {
            (Some(l), Some(u)) => Some(l.saturating_sub(u)),
            _ => None,
        };
        crate::keys::record_probe(&mask_key(&key), left, res.get("resetAt").and_then(|v| v.as_u64()));
    }
    // A scope-restricted key can't show its balance, so add what the last
    // real dictation learned about it (see keys::record_usage).
    if res.get("restricted").and_then(|v| v.as_bool()).unwrap_or(false) {
        if let Some(u) = crate::keys::load_usage().get(&mask_key(&key)) {
            let at = u.get("at").and_then(|v| v.as_str()).unwrap_or("");
            let left = u.get("remaining").and_then(|v| v.as_u64());
            match u.get("state").and_then(|v| v.as_str()) {
                Some("quota") => {
                    res = json!({
                        "ok": false,
                        "spent": true,
                        "error": match left {
                            Some(n) => format!("Out of credits: {n} left (seen {at}). Too few for a dictation."),
                            None => format!("Out of credits (seen {at})."),
                        },
                    });
                }
                Some("flagged") => {
                    res = json!({ "ok": false, "spent": true, "error": format!("ElevenLabs blocked this free account for unusual activity (seen {at}).") });
                }
                Some("ok") => {
                    res["note"] = json!(format!("Valid key. Last dictation with it worked ({at}). Credits hidden: enable \"User: Read\" to see the balance."));
                }
                _ => {}
            }
        }
    }
    Ok(res)
}

// ── Live transcription (Mode 1: preview) ────────────────────────────────────
//
// Holds the one in-flight realtime session. Only the mic bar starts these, and
// only one recording runs at a time, so a single slot is enough; starting a new
// session drops any previous one, which closes its socket.

#[derive(Default)]
pub struct LiveState(pub std::sync::Mutex<Option<crate::realtime::LiveSession>>);

/// The merged settings object, unsanitized — callers here need the real keys.
fn current_settings(app: &tauri::AppHandle) -> Value {
    let mut s = default_settings();
    if let Ok(store) = app.store(SETTINGS_STORE) {
        if let Some(stored) = store.get(SETTINGS_KEY) {
            merge_into(&mut s, &stored);
        }
    }
    s
}

/// Open a live session. Fails loudly rather than silently falling back to the
/// batch path: the caller decides whether to retry without live.
#[tauri::command(rename_all = "camelCase")]
pub async fn live_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, LiveState>,
    force_lang: Option<String>,
) -> Result<(), String> {
    let s = current_settings(&app);
    let keys = decode_elevenlabs_keys(&s);
    let lang = match force_lang {
        Some(v) if !v.trim().is_empty() && v != "auto" => v,
        _ => s
            .get("inputLang")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string(),
    };

    let vocab = s.get("vocabulary").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let session = crate::realtime::start(app.clone(), keys, lang, vocab).await?;
    if let Ok(mut slot) = state.0.lock() {
        *slot = Some(session);
    }
    Ok(())
}

/// Feed one chunk of base64 16 kHz mono PCM16. Deliberately infallible from the
/// UI's perspective — audio arriving after the socket died is dropped, and the
/// error surfaces once, from live_stop.
#[tauri::command(rename_all = "camelCase")]
pub fn live_push(state: tauri::State<'_, LiveState>, chunk: String) {
    use base64::Engine;
    let Ok(pcm) = base64::engine::general_purpose::STANDARD.decode(chunk.as_bytes()) else {
        return;
    };
    if let Ok(slot) = state.0.lock() {
        if let Some(session) = slot.as_ref() {
            session.push_audio(pcm);
        }
    }
}

/// Close the session and return the finished text, applying the same refine,
/// dictionary and history steps the batch `transcribe` path does — so the
/// caller still pastes exactly once, with output of the same shape.
#[tauri::command(rename_all = "camelCase")]
pub async fn live_stop(
    app: tauri::AppHandle,
    state: tauri::State<'_, LiveState>,
    force_lang: Option<String>,
    duration_ms: Option<i64>,
) -> Result<String, String> {
    let session = state.0.lock().ok().and_then(|mut slot| slot.take());
    let Some(session) = session else {
        return Ok(String::new()); // never started, or already stopped
    };

    // A `failure` alongside text means the socket died partway and this
    // transcript is truncated. We still return it — losing it too would be
    // worse — and the mic bar already knows: every path that records a failure
    // emits `live:error` at the moment it happens, which is what stops the
    // recording. Re-emitting here would only risk the duplicate landing inside
    // a *later* session and cutting that one short.
    let crate::realtime::LiveResult { text: raw, pcm, failure } = session.finish().await;

    // The final text always comes from batch Scribe on the whole session
    // audio. The realtime model is only the preview: on long Bangla
    // dictation it invents phrases and loses VAD segments without reporting
    // any error (a 69s test lost its second half), while batch on the same
    // audio was complete and correct in ~4s. The live committed text is kept
    // only as a last resort if batch fails on every key and provider.
    let min_speech_bytes = (crate::realtime::SAMPLE_RATE as usize) * 2 / 2; // 0.5s
    if let Some(err) = &failure {
        applog!("[live] socket reported: {err}");
    }
    if pcm.len() < min_speech_bytes {
        return Ok(String::new());
    }
    {
        use base64::Engine;
        let wav = crate::realtime::pcm16_to_wav(&pcm);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
        let dur = duration_ms.map(|d| d.max(0) as u64);
        crate::diag::stash_live(&raw, failure.clone());
        match Box::pin(transcribe(app.clone(), b64, dur)).await {
            Ok(text) => return Ok(text),
            Err(e) if !raw.is_empty() && failure.is_none() => {
                applog!("[live] batch final failed ({e}); using live text");
            }
            Err(e) => return Err(e),
        }
    }

    save_last_audio(&app, &crate::realtime::pcm16_to_wav(&pcm));
    if raw.is_empty() {
        return Ok(String::new());
    }

    let s = current_settings(&app);
    // Empty audio: build_opts only needs the non-audio fields for the refine
    // step, since the transcript already exists.
    let opts = build_opts(&s, &[], false, force_lang.as_deref());

    // Banglish always refines even with AI formatting off — the LLM is what
    // romanizes the Bangla script (mirrors run_pipeline).
    let text = if opts.skip_gpt && !opts.input_lang.eq_ignore_ascii_case("banglish") {
        raw
    } else {
        crate::pipeline::gpt_refine(&opts, raw).await
    };

    let final_text = apply_dictionary(&text, &s);

    if !final_text.is_empty() {
        record_history(&app, &final_text, duration_ms.unwrap_or(0) as i64);
    }
    Ok(final_text)
}

/// One-time migration for the move to user-supplied ElevenLabs keys.
///
/// Premium STT used to run on a server-side key, so `useScribe` alone was
/// enough to enable it. Now it needs the user's own key, and an upgraded
/// install would otherwise sit with premium "on" and nothing behind it —
/// every dictation failing. Turn it back off once; the user re-enables it
/// after adding a key. Anyone who already has a key is left alone.
fn migrate_scribe_settings(store: &std::sync::Arc<tauri_plugin_store::Store<tauri::Wry>>, settings: &mut Value) {
    let done = settings
        .get("scribeMigratedV2")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if done {
        return;
    }

    let on = settings.get("useScribe").and_then(|v| v.as_bool()).unwrap_or(false);
    let has_keys = !decode_elevenlabs_keys(settings).is_empty();

    if let Some(obj) = settings.as_object_mut() {
        if on && !has_keys {
            obj.insert("useScribe".into(), Value::Bool(false));
        }
        obj.insert("scribeMigratedV2".into(), Value::Bool(true));
    }
    store.set(SETTINGS_KEY, settings.clone());
    let _ = store.save();
}

#[tauri::command]
pub fn get_settings(app: tauri::AppHandle) -> Result<Value, String> {
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    let mut settings = default_settings();
    match store.get(SETTINGS_KEY) {
        Some(stored) => merge_into(&mut settings, &stored),
        None => {
            // Seed the store with defaults on first run so persistence is visible.
            store.set(SETTINGS_KEY, settings.clone());
            let _ = store.save();
        }
    }
    migrate_scribe_settings(&store, &mut settings);
    add_key_flags(&mut settings);
    // Must be the last step: swaps every ElevenLabs ciphertext for a masked
    // hint, so no usable key is ever handed to the WebView.
    sanitize_elevenlabs_keys(&mut settings);
    Ok(settings)
}

#[tauri::command]
pub fn set_settings(app: tauri::AppHandle, mut patch: Value) -> Result<Value, String> {
    // Keys may have been added, removed or fixed: re-learn their health.
    crate::keys::reset();
    obfuscate_keys(&mut patch);
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    let mut current = store.get(SETTINGS_KEY).unwrap_or_else(default_settings);
    // Resolve the ElevenLabs list against what's stored BEFORE merging, since
    // the array replaces wholesale and the UI only ever holds masked hints.
    merge_elevenlabs_keys(&current, &mut patch);
    merge_into(&mut current, &patch);
    // Capture appearance values from the merged result before it's moved into the
    // store, so we can push them to the mic bar below.
    let theme = current
        .get("theme")
        .and_then(|v| v.as_str())
        .unwrap_or("dark")
        .to_string();
    let widget_style = current
        .get("widgetStyle")
        .and_then(|v| v.as_str())
        .unwrap_or("logoText")
        .to_string();
    store.set(SETTINGS_KEY, current);
    store.save().map_err(|e| e.to_string())?;
    // Apply the OS autostart toggle when launchOnStartup is in the patch
    // (the Electron app stored this but never applied it — porting fixes that).
    if let Some(enable) = patch.get("launchOnStartup").and_then(|v| v.as_bool()) {
        use tauri_plugin_autostart::ManagerExt;
        let mgr = app.autolaunch();
        let _ = if enable { mgr.enable() } else { mgr.disable() };
    }
    // Re-register global shortcuts when any hotkey changed (mirrors index.ts
    // calling registerHotkey() after a hotkey edit).
    if patch.get("hotkey").is_some()
        || patch.get("pttHotkey").is_some()
        || patch.get("cycleHotkey").is_some()
    {
        register_hotkeys(&app);
    }
    // Notify the mic bar of a theme/widget change so it restyles live
    // (mirrors the `appearance:changed` push in index.ts).
    if patch.get("theme").is_some() || patch.get("widgetStyle").is_some() {
        use tauri::Emitter;
        let _ = app.emit_to(
            "micbar",
            "appearance:changed",
            json!({ "theme": theme, "widgetStyle": widget_style }),
        );
    }
    // Any settings write can change whether the mic bar is able to record (a
    // key added or removed, premium toggled). It re-reads settings on window
    // focus, but it is deliberately non-focusable, so that never fires — without
    // this push it would keep showing "No API Key" until the app restarts.
    {
        use tauri::Emitter;
        let _ = app.emit_to("micbar", "settings:changed", ());
    }
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub fn open_settings(app: tauri::AppHandle) -> Result<(), String> {
    focus_or_open_settings(&app)
}

/// Focus the existing settings window or build it from `settings.html`.
/// Mirrors the JS-singleton `openSettings()` in electron/main/index.ts (focus if
/// it already exists, otherwise create). The conf-declared window uses label
/// "main"; a window we rebuild after the user closed it uses label "settings".
pub fn focus_or_open_settings(app: &tauri::AppHandle) -> Result<(), String> {
    use tauri::{WebviewUrl, WebviewWindowBuilder};
    if let Some(w) = app
        .get_webview_window("main")
        .or_else(|| app.get_webview_window("settings"))
    {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return Ok(());
    }
    WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("settings.html".into()))
        .title("BizVoice — Settings")
        .inner_size(720.0, 580.0)
        .min_inner_size(600.0, 420.0)
        .resizable(true)
        .center()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Reveal and focus the mic bar (tray click / "Show Mic Bar").
pub fn show_micbar(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("micbar") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// Startup: the app needs no account, so the mic bar shows right away.
pub fn startup_gate(app: &tauri::AppHandle) {
    show_micbar(app);
}

#[tauri::command]
pub fn close_window(window: Window) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn minimize_window(window: Window) -> Result<(), String> {
    // Electron's window:minimize hides the window rather than minimizing.
    window.hide().map_err(|e| e.to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// Core transcribe + paste (Phase 4)
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command(rename_all = "camelCase")]
pub async fn transcribe(
    app: tauri::AppHandle,
    audio_base64: String,
    duration_ms: Option<u64>,
) -> Result<String, String> {
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    let s = store.get(SETTINGS_KEY).unwrap_or_else(default_settings);

    let str_field = |k: &str, default: &str| -> String {
        match s.get(k).and_then(|v| v.as_str()) {
            Some(v) if !v.is_empty() => v.to_string(),
            _ => default.to_string(),
        }
    };

    // Active mode's prompt + optional custom instructions → the style system prompt.
    let active = str_field("activeMode", "transcript");
    let mode_prompt = s
        .get("modes")
        .and_then(|m| m.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(active.as_str()))
        })
        .and_then(|m| m.get("prompt"))
        .and_then(|p| p.as_str())
        .unwrap_or("Fix ONLY spelling and grammar. Output ONLY the corrected text.")
        .to_string();
    let instructions = s
        .get("instructions")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let style_prompt = if instructions.is_empty() {
        mode_prompt
    } else {
        format!("{mode_prompt}\n\nAdditional user instructions: {instructions}")
    };

    let gpt_provider = str_field("gptProvider", "openai");
    // Custom provider uses its own chat-model field when set.
    let gpt_model = if gpt_provider == "custom" {
        let cm = str_field("customChatModel", "");
        if cm.is_empty() {
            str_field("gptModel", "gpt-4o-mini")
        } else {
            cm
        }
    } else {
        str_field("gptModel", "gpt-4o-mini")
    };

    {
        use base64::Engine;
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(audio_base64.as_bytes()) {
            save_last_audio(&app, &bytes);
        }
    }

    let opts = crate::pipeline::PipelineOpts {
        audio_base64,
        openai_key: decode_key(&s, "openaiKeyEncrypted"),
        groq_key: decode_key(&s, "groqKeyEncrypted"),
        stt_provider: str_field("sttProvider", "openai"),
        stt_model: str_field("sttModel", "whisper-1"),
        gpt_provider,
        gpt_model,
        openrouter_key: decode_key(&s, "openrouterKeyEncrypted"),
        custom_key: decode_key(&s, "customKeyEncrypted"),
        custom_base_url: str_field("customBaseUrl", ""),
        custom_headers: str_field("customHeaders", ""),
        input_lang: str_field("inputLang", "auto"),
        // Absent key → skip refine (AI Formatting defaults off), matching default_settings.
        skip_gpt: s.get("skipGpt").and_then(|v| v.as_bool()).unwrap_or(true),
        style_prompt,
        vocabulary: str_field("vocabulary", ""),
        use_scribe: s.get("useScribe").and_then(|v| v.as_bool()).unwrap_or(false),
        elevenlabs_keys: decode_elevenlabs_keys(&s),
        stt_fallback: s.get("sttFallback").and_then(|v| v.as_bool()).unwrap_or(true),
        no_verbatim: s.get("noVerbatim").and_then(|v| v.as_bool()).unwrap_or(true),
        gemini_key: decode_key(&s, "geminiKeyEncrypted"),
    };

    // Local whisper path: when enabled with a downloaded model, run STT via
    // whisper-rs instead of the cloud, then apply the SAME GPT formatting
    // (mirrors pipeline.ts choosing local STT but still refining). Otherwise the
    // cloud pipeline does STT + GPT together.
    let use_local = s.get("useLocalWhisper").and_then(|v| v.as_bool()).unwrap_or(false);
    let local_model = str_field("localModel", "");
    let local_path = if use_local && !local_model.is_empty() {
        model_file(&local_model).and_then(|f| {
            let p = whisper_dir(&app).ok()?.join(f);
            p.exists().then_some(p)
        })
    } else {
        None
    };

    let include_text = s.get("diagLogText").and_then(|v| v.as_bool()).unwrap_or(false);
    crate::diag::begin(
        "batch",
        duration_ms.unwrap_or(0),
        &opts.input_lang,
        if local_path.is_some() { "local_whisper" } else if opts.use_scribe && !opts.elevenlabs_keys.is_empty() { "elevenlabs" } else { opts.stt_provider.as_str() },
    );
    let result: Result<String, String> = async {
    let text = if let Some(model_path) = local_path {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(opts.audio_base64.as_bytes())
            .map_err(|e| format!("bad audio base64: {e}"))?;
        let cache = app.state::<crate::whisper::WhisperCache>().inner().clone();
        let mp = model_path.to_string_lossy().to_string();
        let lang = opts.input_lang.clone();
        // whisper.cpp inference is CPU-blocking — run it off the async runtime.
        let raw = tauri::async_runtime::spawn_blocking(move || {
            cache.transcribe_local(&mp, &bytes, Some(&lang))
        })
        .await
        .map_err(|e| e.to_string())??;
        if raw.is_empty() || opts.skip_gpt {
            raw
        } else {
            crate::pipeline::gpt_refine(&opts, raw).await
        }
    } else {
        crate::pipeline::run_pipeline(opts).await?
    };
    Ok(apply_dictionary(&text, &s))
    }.await;
    if let (Some(fb), Ok(t)) = (crate::diag::current_fallback(), &result) {
        if !t.is_empty() {
            use tauri::Emitter;
            let msg = if fb == "groq" {
                "ElevenLabs credits are used up, so Groq Whisper wrote this. Its Bangla is weak: check the text, or add a Gemini key / new ElevenLabs key in Settings."
            } else {
                "ElevenLabs credits are used up, so Gemini wrote this. Add a new ElevenLabs key in Settings for the best accuracy."
            };
            // After the mic bar has pasted and gone idle, or its state change
            // would hide the card straight away.
            let app2 = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                let _ = app2.emit_to("micbar", "dictation:notice", msg);
            });
        }
    }
    crate::diag::finish(&result, include_text);
    let final_text = result?;
    if let Ok(mut l) = LAST_TEXT.lock() {
        *l = final_text.clone();
    }

    if !final_text.is_empty() {
        record_history(&app, &final_text, duration_ms.unwrap_or(0) as i64);
    }
    Ok(final_text)
}

/// Word-boundary, case-insensitive find/replace from the user's dictionary.
/// Mirrors index.ts applyDictionary.
fn apply_dictionary(text: &str, settings: &Value) -> String {
    let Some(dict) = settings.get("dictionary").and_then(|d| d.as_array()) else {
        return text.to_string();
    };
    let mut out = text.to_string();
    for entry in dict {
        let from = entry
            .get("from")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if from.is_empty() {
            continue;
        }
        let to = entry.get("to").and_then(|v| v.as_str()).unwrap_or("");
        let pattern = format!(r"\b{}\b", regex::escape(from));
        if let Ok(re) = regex::RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
        {
            out = re.replace_all(&out, to).into_owned();
        }
    }
    out
}

#[tauri::command]
pub fn paste(app: tauri::AppHandle, text: String) -> Result<(), String> {
    // Per-app SendInput injection via the resident PowerShell worker
    // (Shift+Insert for editors/terminals, char-type for browsers, Ctrl+V
    // otherwise). See src/paste.rs — a faithful port of index.ts TYPE_PS_SCRIPT.
    crate::paste::paste_text(&app, text)
}

/// `bizvoice transcribe <audio> [--out <file>] [--lang <language>]`
///
/// Headless speech-to-text for other programs, chiefly Hermes Agent's STT
/// command provider. Runs the same pipeline as a dictation (the user's
/// ElevenLabs keys with rotation, Gemini/Groq fallback, vocabulary,
/// dictionary, selected language) without opening any window. Reads the
/// settings file directly, so the app does not need to be running.
///
/// The transcript goes to `--out` and to stdout. Exit code 0 on success
/// (an empty transcript is still success), 1 on failure with the reason on
/// stderr, 2 on bad arguments. `--lang` overrides Settings > Language; it is
/// ignored when it is "en"/"auto" so Hermes' English default does not
/// override a Bangla setting.
pub fn cli_transcribe(args: &[String]) -> i32 {
    let mut input: Option<String> = None;
    let mut out: Option<String> = None;
    let mut lang: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--out" | "-o" => out = it.next().cloned(),
            "--lang" | "-l" => lang = it.next().cloned(),
            "-h" | "--help" => {
                println!("usage: bizvoice transcribe <audio-file> [--out <transcript.txt>] [--lang <language>]");
                return 0;
            }
            x if input.is_none() && !x.starts_with('-') => input = Some(x.to_string()),
            x => {
                eprintln!("bizvoice transcribe: unexpected argument {x:?}");
                return 2;
            }
        }
    }
    let Some(input) = input else {
        eprintln!("usage: bizvoice transcribe <audio-file> [--out <transcript.txt>] [--lang <language>]");
        return 2;
    };
    let audio = match std::fs::read(&input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("bizvoice transcribe: cannot read {input}: {e}");
            return 1;
        }
    };

    let mut s = default_settings();
    if let Some(stored) = crate::applog::data_dir()
        .and_then(|d| std::fs::read_to_string(d.join(SETTINGS_STORE)).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get(SETTINGS_KEY).cloned())
    {
        merge_into(&mut s, &stored);
    }
    let lang = lang.filter(|l| !matches!(l.trim().to_lowercase().as_str(), "" | "en" | "auto"));
    let audio_len = audio.len();
    let opts = build_opts(&s, &audio, false, lang.as_deref());

    crate::diag::begin("hermes_cli", 0, &opts.input_lang, if opts.use_scribe && !opts.elevenlabs_keys.is_empty() { "elevenlabs" } else { opts.stt_provider.as_str() });
    crate::diag::note("audio_bytes", serde_json::json!(audio_len));
    let result = tauri::async_runtime::block_on(crate::pipeline::run_pipeline(opts)).map(|t| apply_dictionary(&t, &s));
    let include_text = s.get("diagLogText").and_then(|v| v.as_bool()).unwrap_or(false);
    crate::diag::finish(&result, include_text);

    match result {
        // Hermes treats an empty transcript file as "wrote no output file",
        // which hides the real reason. Fail with a clear message instead.
        Ok(text) if text.trim().is_empty() => {
            eprintln!("No speech detected in the recording ({} KB). Speak a little longer, or check the microphone.", audio_len / 1024);
            1
        }
        Ok(text) => {
            if let Some(o) = out {
                if let Err(e) = std::fs::write(&o, &text) {
                    eprintln!("bizvoice transcribe: cannot write {o}: {e}");
                    return 1;
                }
            }
            println!("{text}");
            0
        }
        Err(e) => {
            applog!("[cli] transcribe failed: {e}");
            eprintln!("bizvoice transcribe: {e}");
            1
        }
    }
}

/// Absolute path of this executable, for the "Use in Hermes" command.
#[tauri::command]
pub fn cli_path() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

/// Called when a recording starts. On macOS, pasting needs the Accessibility
/// permission; asking at the start of the first dictation (not at launch)
/// gives the user the length of the recording to allow it, so that very
/// dictation can still paste. Always true on other platforms.
#[tauri::command]
pub fn ensure_paste_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::macos::accessibility_trusted(false) || crate::macos::accessibility_trusted(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Text of the last dictation, for "Fix last".
static LAST_TEXT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

#[tauri::command]
pub fn last_dictation_text() -> String {
    LAST_TEXT.lock().map(|s| s.clone()).unwrap_or_default()
}

/// The user's corrected version of the last dictation. Records which words
/// were mis-heard; returns vocabulary suggestions for any fix seen 2+ times.
#[tauri::command]
pub fn submit_correction(original: String, corrected: String) -> Value {
    let subs = crate::diag::record_correction(&original, &corrected);
    serde_json::json!({ "substitutions": subs, "suggestions": correction_suggestions() })
}

#[tauri::command]
pub fn correction_suggestions() -> Value {
    let m = crate::diag::load_corrections();
    let dismissed: Vec<String> = m.get("dismissed").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let mut out: Vec<(String, u64)> = m.get("pairs").and_then(|v| v.as_object()).map(|p| {
        p.iter().filter_map(|(k, v)| { let n = v.as_u64()?; (n >= 2 && !dismissed.contains(k)).then(|| (k.clone(), n)) }).collect()
    }).unwrap_or_default();
    out.sort_by(|a, b| b.1.cmp(&a.1));
    Value::Array(out.into_iter().map(|(k, n)| {
        let (f, t) = k.split_once('\u{2192}').unwrap_or((&k, ""));
        serde_json::json!({ "key": k, "from": f, "to": t, "count": n })
    }).collect())
}

#[tauri::command]
pub fn dismiss_suggestion(key: String) {
    let mut m = crate::diag::load_corrections();
    let d = m.entry("dismissed").or_insert_with(|| serde_json::json!([]));
    if let Some(a) = d.as_array_mut() { a.push(serde_json::json!(key)); }
    crate::diag::save_corrections(&m);
}

/// Zip of everything an AI agent needs to diagnose the app. Returns its path.
#[tauri::command]
pub fn export_diagnostics(app: tauri::AppHandle) -> Result<String, String> {
    let p = crate::diag::export(&current_settings(&app))?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer.exe").arg(format!("/select,{}", p.display())).creation_flags(0x0800_0000).spawn();
    }
    // Reveal the zip in Finder.
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("/usr/bin/open").arg("-R").arg(&p).spawn();
    Ok(p.display().to_string())
}

/// Ask the user's LLM to read recent diagnostics and write a short report.
#[tauri::command]
pub async fn review_diagnostics(app: tauri::AppHandle) -> Result<String, String> {
    let s = current_settings(&app);
    let key = decode_key(&s, "groqKeyEncrypted");
    if key.is_empty() {
        return Err("Add a Groq key (Settings > General) to use AI review.".into());
    }
    let lines = crate::diag::recent_lines(40);
    if lines.is_empty() {
        return Err("No diagnostics yet. Dictate a few times first.".into());
    }
    let prompt = format!("{}\n\nRecent diagnostics (JSONL, newest last):\n{}", crate::diag::REVIEW_PROMPT, lines.join("\n"));
    let body = serde_json::json!({
        "model": "llama-3.3-70b-versatile",
        "temperature": 0.2,
        "messages": [{"role": "user", "content": prompt}],
    });
    let resp = crate::pipeline::http()
        .post("https://api.groq.com/openai/v1/chat/completions")
        .bearer_auth(key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(60))
        .send().await.map_err(|e| format!("Could not reach Groq: {e}"))?;
    let st = resp.status();
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if !st.is_success() {
        return Err(format!("Groq {st}: {}", v.to_string().chars().take(200).collect::<String>()));
    }
    let report = v.pointer("/choices/0/message/content").and_then(|c| c.as_str()).unwrap_or("").to_string();
    crate::diag::append(serde_json::json!({"event": "ai_review", "report": report}));
    Ok(report)
}

/// Errors shown in the mic bar, so they also end up in the log file.
#[tauri::command]
pub fn log_error(message: String) {
    let m: String = message.chars().take(500).collect();
    applog!("[ui] {m}");
    crate::diag::append(serde_json::json!({"event": "ui_error", "message": m}));
}

const LAST_AUDIO_FILE: &str = "last-dictation.wav";

/// Keep the most recent recording on disk so a failed or wrong transcription
/// can be retried without speaking again. Overwritten on every dictation.
fn save_last_audio(app: &tauri::AppHandle, wav: &[u8]) {
    if wav.len() <= 44 {
        return;
    }
    if let Ok(dir) = app.path().app_data_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(LAST_AUDIO_FILE), wav);
    }
}

/// Transcribe the last recording again (tray "Retry Last Dictation").
#[tauri::command]
pub async fn retry_last(app: tauri::AppHandle) -> Result<String, String> {
    use base64::Engine;
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join(LAST_AUDIO_FILE);
    let wav = std::fs::read(&path).map_err(|_| "No recording to retry yet.".to_string())?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
    // 16 kHz mono PCM16 = 32 bytes per ms; other rates only skew the stat.
    let dur = (wav.len().saturating_sub(44) / 32) as u64;
    Box::pin(transcribe(app, b64, Some(dur))).await
}

// ─────────────────────────────────────────────────────────────────────────────
// Mic bar window (Phase 3)
// ─────────────────────────────────────────────────────────────────────────────

/// Right-click menu on the mic bar: Settings / Hide / Quit. Mirrors the
/// `micBar:contextMenu` popup in electron/main/index.ts. Menu clicks are routed
/// to `handle_menu` via the app-level menu-event handler registered in lib.rs.
#[tauri::command]
pub fn mic_bar_context_menu(app: tauri::AppHandle, window: Window) -> Result<(), String> {
    use tauri::menu::{ContextMenu, Menu, MenuItem, PredefinedMenuItem};
    let settings = MenuItem::with_id(&app, "ctx_settings", "Settings", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let hide = MenuItem::with_id(&app, "ctx_hide", "Hide", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let sep = PredefinedMenuItem::separator(&app).map_err(|e| e.to_string())?;
    let quit = MenuItem::with_id(&app, "ctx_quit", "Quit BizVoice", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let menu = Menu::with_items(&app, &[&settings, &hide, &sep, &quit])
        .map_err(|e| e.to_string())?;
    menu.popup(window).map_err(|e| e.to_string())?;
    Ok(())
}

/// Grow the mic bar window upward to show an error card above the pill, or
/// shrink it back. The bottom-centre stays put, so the pill does not jump.
/// The normal 210x46 window is too small for any real error message, which is
/// why errors used to show as a truncated "Scribe fa…" or not at all.
#[tauri::command]
pub fn set_mic_bar_expanded(window: Window, expanded: bool) -> Result<(), String> {
    const NORMAL: (f64, f64) = (210.0, 46.0);
    const EXPANDED: (f64, f64) = (320.0, 150.0);
    let (w, h) = if expanded { EXPANDED } else { NORMAL };
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let pos = window.outer_position().map_err(|e| e.to_string())?;
    let size = window.outer_size().map_err(|e| e.to_string())?;
    let (nw, nh) = ((w * scale).round() as i32, (h * scale).round() as i32);
    if nw == size.width as i32 && nh == size.height as i32 {
        return Ok(());
    }
    let cx = pos.x + size.width as i32 / 2;
    let bottom = pos.y + size.height as i32;
    window
        .set_size(tauri::PhysicalSize::new(nw as u32, nh as u32))
        .map_err(|e| e.to_string())?;
    window
        .set_position(tauri::PhysicalPosition::new(cx - nw / 2, bottom - nh))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn resize_mic_bar(active: bool) {
    // DEAD CHANNEL — Electron's main process never handled `micBar:resize`
    // (see PORT_SPEC.md). Kept as a no-op so the fire-and-forget call site in
    // MicBar.tsx doesn't reject under Tauri.
    let _ = active;
}

/// Current window position in physical pixels. Drives frameless drag for both
/// the mic bar and settings (mirrors the generic `micBar:getPos` in index.ts,
/// which returned the position of whichever window invoked it).
#[tauri::command]
pub fn get_win_pos(window: Window) -> Result<[i32; 2], String> {
    let p = window.outer_position().map_err(|e| e.to_string())?;
    Ok([p.x, p.y])
}

#[tauri::command]
pub fn set_win_pos(window: Window, x: i32, y: i32) -> Result<(), String> {
    window
        .set_position(tauri::PhysicalPosition::new(x, y))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn mute_system(mute: bool) {
    let _ = mute;
}

/// Advance `activeMode` to the next mode and emit `mode:changed` to the mic bar.
/// Called from the Alt+E global-shortcut handler (not an invoke command).
pub fn cycle_mode(app: &tauri::AppHandle) {
    use tauri::Emitter;
    let Ok(store) = app.store(SETTINGS_STORE) else {
        return;
    };
    let Some(mut s) = store.get(SETTINGS_KEY) else {
        return;
    };
    let modes = match s.get("modes").and_then(|m| m.as_array()) {
        Some(m) if !m.is_empty() => m.clone(),
        _ => return,
    };
    let active = s
        .get("activeMode")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let idx = modes
        .iter()
        .position(|m| m.get("id").and_then(|i| i.as_str()) == Some(active.as_str()))
        .unwrap_or(0);
    let next = modes[(idx + 1) % modes.len()].clone();
    let next_id = next
        .get("id")
        .and_then(|i| i.as_str())
        .unwrap_or("")
        .to_string();
    if let Some(obj) = s.as_object_mut() {
        obj.insert("activeMode".into(), json!(next_id));
    }
    store.set(SETTINGS_KEY, s);
    let _ = store.save();
    let _ = app.emit_to("micbar", "mode:changed", next);
}

// ─────────────────────────────────────────────────────────────────────────────
// System tray + menu routing (Phase 3)
// ─────────────────────────────────────────────────────────────────────────────

/// Build the system tray icon + menu. Mirrors `createTray()` in
/// electron/main/index.ts: Show Mic Bar / Settings / Check for Updates / Quit,
/// with a left-click that reveals the mic bar.
pub fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::with_id(app, "show_micbar", "Show Mic Bar", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
    let retry = MenuItem::with_id(app, "retry_last", "Retry Last Dictation", true, None::<&str>)?;
    let open_log = MenuItem::with_id(app, "open_log", "Open Log", true, None::<&str>)?;
    let export_diag = MenuItem::with_id(app, "export_diag", "Export Diagnostics", true, None::<&str>)?;
    let updates = MenuItem::with_id(app, "check_updates", "Check for Updates", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &retry, &settings, &open_log, &export_diag, &updates, &sep, &quit])?;

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .tooltip("BizVoice")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| handle_menu(app, event.id.as_ref()))
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_micbar(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

/// Central handler for both the tray menu and the mic-bar context menu, keyed by
/// menu-item id. Registered app-wide via `Builder::on_menu_event` (context menu)
/// and the tray's own `on_menu_event`.
pub fn handle_menu(app: &tauri::AppHandle, id: &str) {
    match id {
        "show_micbar" => show_micbar(app),
        "export_diag" => {
            if let Err(e) = export_diagnostics(app.clone()) {
                applog!("[diag] export failed: {e}");
            }
        }
        "open_log" => {
            if let Some(p) = crate::applog::path() {
                if !p.exists() {
                    crate::applog::write("[log] opened");
                }
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    let _ = std::process::Command::new("notepad.exe")
                        .arg(&p)
                        .creation_flags(0x0800_0000)
                        .spawn();
                }
                // -t: open in the default text editor (TextEdit).
                #[cfg(target_os = "macos")]
                let _ = std::process::Command::new("/usr/bin/open").arg("-t").arg(&p).spawn();
            }
        }
        "retry_last" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                match retry_last(app.clone()).await {
                    Ok(text) if !text.is_empty() => {
                        let _ = crate::paste::paste_text(&app, text);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        use tauri::Emitter;
                        let _ = app.emit_to("micbar", "dictation:notice", e);
                    }
                }
            });
        }
        "settings" | "ctx_settings" => {
            let _ = focus_or_open_settings(app);
        }
        "check_updates" => {
            // Phase 5: trigger tauri-plugin-updater check here.
        }
        "ctx_hide" => {
            if let Some(w) = app.get_webview_window("micbar") {
                let _ = w.hide();
            }
        }
        "quit" | "ctx_quit" => app.exit(0),
        _ => {}
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// History & stats (Phase 2)
// ─────────────────────────────────────────────────────────────────────────────

const HISTORY_STORE: &str = "history.json";
const HISTORY_LIMIT: usize = 500;

/// Append one dictation to the local history and bump the running stats.
/// Everything stays on this PC; there is no backend.
fn record_history(app: &tauri::AppHandle, text: &str, duration_ms: i64) {
    let Ok(store) = app.store(HISTORY_STORE) else {
        return;
    };
    let words = text.split_whitespace().count() as i64;
    let mut list = store
        .get("history")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    list.insert(
        0,
        json!({ "ts": now_ms(), "text": text, "words": words, "durationMs": duration_ms }),
    );
    list.truncate(HISTORY_LIMIT);
    store.set("history", Value::Array(list));

    let stats = store.get("stats").unwrap_or_else(|| json!({}));
    let get = |k: &str| stats.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    store.set(
        "stats",
        json!({
            "recordings": get("recordings") + 1,
            "words": get("words") + words,
            "durationMs": get("durationMs") + duration_ms.max(0),
        }),
    );
    let _ = store.save();
}

/// Dictation history, newest first, read from the local history store.
#[tauri::command]
pub async fn get_history(app: tauri::AppHandle) -> Value {
    app.store(HISTORY_STORE)
        .ok()
        .and_then(|s| s.get("history"))
        .unwrap_or_else(|| json!([]))
}

#[tauri::command]
pub async fn clear_history(app: tauri::AppHandle) -> Result<(), String> {
    // Clear the history list (stats are lifetime totals and stay) and the
    // refined-correction cache.
    let hist = app.store(HISTORY_STORE).map_err(|e| e.to_string())?;
    hist.set("history", json!([]));
    hist.save().map_err(|e| e.to_string())?;
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    store.set(REFINED_CACHE_KEY, json!({}));
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

const REFINE_SYSTEM_PROMPT: &str = "You correct grammar, spelling, and punctuation in the user's transcribed speech. Keep the original meaning, tone, and language. Do NOT translate. Do NOT add greetings, explanations, or commentary. Return ONLY the corrected sentence — nothing else.";

/// Resolve a chat-completions provider (chosen → groq → openai → openrouter →
/// custom fallback) from settings and refine `text`. Mirrors buildRefineClient
/// + callRefine in electron/main/index.ts.
async fn refine_via_provider(s: &Value, text: &str) -> Result<String, String> {
    use std::time::Duration;
    let str_field = |k: &str, d: &str| -> String {
        s.get(k)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .unwrap_or(d)
            .to_string()
    };
    let want = str_field("gptProvider", "openai");
    let openai = decode_key(s, "openaiKeyEncrypted");
    let groq = decode_key(s, "groqKeyEncrypted");
    let openrouter = decode_key(s, "openrouterKeyEncrypted");
    let custom = decode_key(s, "customKeyEncrypted");
    let custom_base = str_field("customBaseUrl", "");
    let gpt_model = str_field("gptModel", "");

    let build = |p: &str| -> Option<(String, String, String, Vec<(String, String)>)> {
        match p {
            "openai" if !openai.is_empty() => Some((
                "https://api.openai.com/v1".into(),
                openai.clone(),
                if gpt_model.is_empty() { "gpt-4o-mini".into() } else { gpt_model.clone() },
                vec![],
            )),
            "groq" if !groq.is_empty() => Some((
                "https://api.groq.com/openai/v1".into(),
                groq.clone(),
                "llama-3.1-8b-instant".into(),
                vec![],
            )),
            "openrouter" if !openrouter.is_empty() => Some((
                "https://openrouter.ai/api/v1".into(),
                openrouter.clone(),
                if gpt_model.is_empty() {
                    "meta-llama/llama-3.1-8b-instruct".into()
                } else {
                    gpt_model.clone()
                },
                vec![
                    ("HTTP-Referer".into(), "https://github.com/webdevarif/BizVoice".into()),
                    ("X-Title".into(), "BizVoice".into()),
                ],
            )),
            "custom" if !custom.is_empty() && !custom_base.is_empty() => {
                let mut h = vec![];
                if let Ok(Value::Object(m)) =
                    serde_json::from_str::<Value>(&str_field("customHeaders", ""))
                {
                    for (k, v) in m {
                        if let Some(sv) = v.as_str() {
                            h.push((k, sv.to_string()));
                        }
                    }
                }
                let cm = str_field("customChatModel", "");
                let model = if !cm.is_empty() {
                    cm
                } else if !gpt_model.is_empty() {
                    gpt_model.clone()
                } else {
                    "auto".into()
                };
                Some((custom_base.clone(), custom.clone(), model, h))
            }
            _ => None,
        }
    };

    let mut order = vec![want.clone()];
    for p in ["groq", "openai", "openrouter", "custom"] {
        if p != want {
            order.push(p.to_string());
        }
    }
    let (base, key, model, headers) = order
        .iter()
        .find_map(|p| build(p))
        .ok_or("Refine needs an API key (OpenAI, Groq, OpenRouter, or Custom). Open Settings → Transcription.")?;

    let max_tokens = std::cmp::min(1024usize, (text.len() as f64 * 1.5).ceil() as usize + 64);
    let body = json!({
        "model": model,
        "temperature": 0.2,
        "max_tokens": max_tokens,
        "messages": [
            { "role": "system", "content": REFINE_SYSTEM_PROMPT },
            { "role": "user", "content": text }
        ]
    });
    let mut req = reqwest::Client::new()
        .post(format!("{base}/chat/completions"))
        .bearer_auth(&key)
        .json(&body)
        .timeout(Duration::from_secs(20));
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.map_err(|e| format!("refine request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Refine failed (HTTP {})", resp.status()));
    }
    let data: Value = resp.json().await.map_err(|e| e.to_string())?;
    let raw = data
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // Strip any "Here is the corrected sentence:"-style preamble the model leaks.
    let refined = crate::pipeline::sanitize_refined(raw);
    if refined.is_empty() {
        return Err("Empty refinement result".into());
    }
    Ok(refined)
}

/// On-demand grammar refine of a past transcription, cached locally by entry ts
/// (mirrors the `history:refine` handler in index.ts).
#[tauri::command]
pub async fn refine_text(app: tauri::AppHandle, text: String, ts: i64) -> Result<String, String> {
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    let mut cache = store.get(REFINED_CACHE_KEY).unwrap_or_else(|| json!({}));
    let key = ts.to_string();
    if let Some(cached) = cache.get(&key).and_then(|v| v.as_str()) {
        if !cached.is_empty() {
            return Ok(cached.to_string());
        }
    }
    let s = store.get(SETTINGS_KEY).unwrap_or_else(default_settings);
    let refined = refine_via_provider(&s, &text).await?;
    if let Some(obj) = cache.as_object_mut() {
        obj.insert(key, json!(refined));
    }
    store.set(REFINED_CACHE_KEY, cache);
    let _ = store.save();
    Ok(refined)
}

#[tauri::command]
pub fn get_refined_cache(app: tauri::AppHandle) -> Result<Value, String> {
    // Local refined-correction cache (keyed by entry ts), mirrors index.ts:929.
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    Ok(store.get(REFINED_CACHE_KEY).unwrap_or_else(|| json!({})))
}

#[tauri::command]
pub async fn get_stats(app: tauri::AppHandle) -> Value {
    app.store(HISTORY_STORE)
        .ok()
        .and_then(|s| s.get("stats"))
        .unwrap_or_else(|| json!({ "recordings": 0, "words": 0, "durationMs": 0 }))
}

// ─────────────────────────────────────────────────────────────────────────────
// Local whisper models (Phase 4)
// ─────────────────────────────────────────────────────────────────────────────

/// (name, on-disk filename, display size) — mirrors MODEL_META in
/// electron/main/localWhisper.ts. Filenames are byte-identical to the HF
/// `ggerganov/whisper.cpp` assets so whisper-rs (Phase 4 inference) can consume
/// them with no re-download.
const MODELS: [(&str, &str, &str); 9] = [
    ("tiny", "ggml-tiny.bin", "75 MB"),
    ("tiny.en", "ggml-tiny.en.bin", "75 MB"),
    ("base", "ggml-base.bin", "142 MB"),
    ("base.en", "ggml-base.en.bin", "142 MB"),
    ("small", "ggml-small.bin", "466 MB"),
    ("small.en", "ggml-small.en.bin", "466 MB"),
    ("medium", "ggml-medium.bin", "1.5 GB"),
    ("medium.en", "ggml-medium.en.bin", "1.5 GB"),
    ("large-v3-turbo", "ggml-large-v3-turbo.bin", "1.5 GB"),
];

fn model_file(name: &str) -> Option<&'static str> {
    MODELS.iter().find(|(n, _, _)| *n == name).map(|(_, f, _)| *f)
}

/// `<app_data_dir>/whisper-models`. NOTE: Electron stored these under
/// `userData/whisper-models` (= %APPDATA%/BizVoice); Tauri's app_data_dir is
/// %APPDATA%/com.bizvoice.app, so previously-downloaded models live elsewhere —
/// a one-time migration/move is a Phase 6 follow-up (see PORT_SPEC.md).
fn whisper_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("whisper-models"))
}

#[tauri::command]
pub fn whisper_list_models(app: tauri::AppHandle) -> Value {
    let dir = whisper_dir(&app).ok();
    let out: Vec<Value> = MODELS
        .iter()
        .map(|(name, file, size)| {
            let downloaded = dir.as_ref().map_or(false, |d| d.join(file).exists());
            json!({ "name": name, "size": size, "downloaded": downloaded })
        })
        .collect();
    json!(out)
}

/// Stream a ggml model from HuggingFace to disk, emitting
/// `whisper:downloadProgress {model, pct}` (throttled to integer pct). Writes to
/// a `.tmp` then renames for atomicity. Mirrors localWhisper.ts downloadModel,
/// but streams to disk instead of buffering the whole (up to ~1.5 GB) file.
#[tauri::command]
pub async fn whisper_download_model(app: tauri::AppHandle, name: String) -> Result<Value, String> {
    use std::io::Write;
    use tauri::Emitter;

    let Some(file) = model_file(&name) else {
        return Ok(json!({ "ok": false, "error": format!("Unknown model: {name}") }));
    };
    let dir = whisper_dir(&app)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dest = dir.join(file);
    if dest.exists() {
        return Ok(json!({ "ok": true }));
    }

    let url = format!(
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{file}"
    );
    let mut resp = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("download request failed: {e}"))?;
    if !resp.status().is_success() {
        return Ok(json!({ "ok": false, "error": format!("HTTP {}", resp.status()) }));
    }

    let total = resp.content_length().unwrap_or(0);
    let tmp = dest.with_extension("bin.tmp");
    let mut out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut received: u64 = 0;
    let mut last_pct: i64 = -1;
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        out.write_all(&chunk).map_err(|e| e.to_string())?;
        received += chunk.len() as u64;
        if total > 0 {
            let pct = ((received as f64 / total as f64) * 100.0) as i64;
            if pct != last_pct {
                last_pct = pct;
                let _ = app.emit("whisper:downloadProgress", json!({ "model": name, "pct": pct }));
            }
        }
    }
    drop(out);
    std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
    let _ = app.emit("whisper:downloadProgress", json!({ "model": name, "pct": 100 }));
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub fn whisper_delete_model(app: tauri::AppHandle, name: String) -> bool {
    let Some(file) = model_file(&name) else {
        return false;
    };
    let Ok(dir) = whisper_dir(&app) else {
        return false;
    };
    let p = dir.join(file);
    p.exists() && std::fs::remove_file(&p).is_ok()
}

// ─────────────────────────────────────────────────────────────────────────────
// App updates (Phase 5)
// ─────────────────────────────────────────────────────────────────────────────

/// Holds the `Update` returned by a check between the `update_info` →
/// `update_download` → `update_install` calls (the two-step "ask before
/// download / ask before restart" UX), plus the downloaded bytes.
#[derive(Default)]
pub struct PendingUpdate {
    pub update: Mutex<Option<tauri_plugin_updater::Update>>,
    pub bytes: Mutex<Option<Vec<u8>>>,
}

/// Check GitHub for a newer release (tauri-plugin-updater). Caches the `Update`
/// so download/install can use it. Mirrors `update:info` in index.ts.
#[tauri::command(rename_all = "camelCase")]
pub async fn update_info(app: tauri::AppHandle, force_check: Option<bool>) -> Result<Value, String> {
    use tauri_plugin_updater::UpdaterExt;
    let _ = force_check;
    let current = app.package_info().version.to_string();
    let pending = app.state::<PendingUpdate>();

    let result = match app.updater() {
        Ok(u) => u.check().await,
        Err(e) => return Err(e.to_string()),
    };
    match result {
        Ok(Some(update)) => {
            let version = update.version.clone();
            let notes: Vec<String> = update
                .body
                .clone()
                .map(|b| b.lines().map(str::to_string).filter(|l| !l.is_empty()).collect())
                .unwrap_or_default();
            let date = update.date.map(|d| d.to_string()).unwrap_or_default();
            if let Ok(mut g) = pending.update.lock() {
                *g = Some(update);
            }
            Ok(json!({
                "current": current,
                "latest": { "version": version, "notes": notes, "releasedAt": date },
                "updateAvailable": true,
                "downloaded": false
            }))
        }
        Ok(None) => {
            if let Ok(mut g) = pending.update.lock() {
                *g = None;
            }
            Ok(json!({ "current": current, "latest": Value::Null, "updateAvailable": false, "downloaded": false }))
        }
        // No feed / offline / parse error — report no update (matches Electron's
        // best-effort check that simply leaves latestUpdate null).
        Err(_) => Ok(json!({ "current": current, "latest": Value::Null, "updateAvailable": false, "downloaded": false })),
    }
}

/// Download the pending update, emitting `update:progress` per chunk and
/// `update:downloaded` on completion (mirrors index.ts download-progress flow).
#[tauri::command]
pub async fn update_download(app: tauri::AppHandle) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tauri::Emitter;

    // Take the cached Update out (can't hold the MutexGuard across .await).
    let update = app
        .state::<PendingUpdate>()
        .update
        .lock()
        .map_err(|_| "update lock poisoned")?
        .take();
    let Some(update) = update else {
        return Err("No update available — run update_info first.".into());
    };

    let total = Arc::new(AtomicU64::new(0));
    let transferred = Arc::new(AtomicU64::new(0));
    let app_ev = app.clone();
    let (t1, x1) = (total.clone(), transferred.clone());
    let bytes = update
        .download(
            move |chunk: usize, content_len: Option<u64>| {
                if let Some(cl) = content_len {
                    t1.store(cl, Ordering::Relaxed);
                }
                let x = x1.fetch_add(chunk as u64, Ordering::Relaxed) + chunk as u64;
                let tot = t1.load(Ordering::Relaxed);
                let percent = if tot > 0 { (x as f64 / tot as f64) * 100.0 } else { 0.0 };
                let _ = app_ev.emit_to(
                    "update",
                    "update:progress",
                    json!({ "percent": percent, "transferred": x, "total": tot }),
                );
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;

    // Stash bytes + put the Update back for the install step.
    let pending = app.state::<PendingUpdate>();
    if let Ok(mut g) = pending.bytes.lock() {
        *g = Some(bytes);
    }
    if let Ok(mut g) = pending.update.lock() {
        *g = Some(update);
    }
    let _ = app.emit_to("update", "update:downloaded", ());
    Ok(())
}

/// Install the downloaded update and restart (mirrors `quitAndInstall`).
#[tauri::command]
pub fn update_install(app: tauri::AppHandle) -> Result<(), String> {
    let pending = app.state::<PendingUpdate>();
    let update = pending.update.lock().map_err(|_| "update lock poisoned")?.take();
    let bytes = pending.bytes.lock().map_err(|_| "update lock poisoned")?.take();
    let (Some(update), Some(bytes)) = (update, bytes) else {
        return Err("Nothing downloaded to install.".into());
    };
    update.install(bytes).map_err(|e| e.to_string())?;
    app.restart();
}

#[tauri::command]
pub fn update_later(window: Window) {
    // Electron closes the update window. Mirror that loosely.
    if let Some(w) = window.get_webview_window("update") {
        let _ = w.close();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Live streaming (VoiceEngine) — 3-Tier Hybrid Transcription
// ─────────────────────────────────────────────────────────────────────────────
//
// Tier 1 (LIVE PARTIAL, blue text):
//   Every ~2s of accumulated audio, run the FASTEST available STT engine
//   (Groq / Local Whisper / OpenAI fallback). Scribe is
//   explicitly SKIPPED here because their batch requests have 10-60s
//   latency. No GPT refine — raw STT is fine for a live tentative preview.
//   → emits `transcript:partial`
//
// Tier 2 (ACCURATE FINAL, black text):
//   Triggered by EITHER:
//     (a) VAD silence heuristic: ~3.5s since the last "meaningful" partial
//         (user paused speaking). Runs the premium-accurate pipeline on the
//         utterance accumulated so far, locks it in as final, then resets the
//         rolling buffer for the next utterance.
//     (b) is_final=true from the frontend (user pressed Stop). Same accurate
//         pipeline, but clears the whole session.
//   Respects ALL user settings: Scribe → ImprovedBangla (for Bangla) → provider.
//   → emits `transcript:final`
//
// Tier 3 (misc):
//   • dedupe: never run two partial/final jobs in parallel for the same session.
//   • silence gate: tiny/empty partials don't reset the "last voice" timestamp.
//
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

/// Minimum bytes to accumulate before we're willing to kick off a fast partial
/// pass.  Kept deliberately small: one ~500 ms 16 kHz mono 16-bit WAV chunk is
/// roughly 16 KB, so one single chunk is enough to start.  We want the user to
/// see SOMETHING within ~1 s of starting to talk.
const MIN_PARTIAL_BYTES: usize = 14_000;
/// Minimum wall-clock gap between successive partial passes.  The provider-side
/// Whisper inference itself is ~0.7-1.2 s for short clips on Groq, so a ~900 ms
/// cadence means we're effectively streaming: next result comes back almost as
/// soon as the previous one rendered.  Google Live Transcribe targets ~300 ms;
/// 900 ms is the sweet spot between API rate limits and perceived live-ness.
const PARTIAL_INTERVAL_MS: i64 = 900;
/// Silence = "user finished this sentence".  Tuned quite tight: natural Bangla
/// speech has ~150-400 ms gaps between words, so anything >1.8 s without a
/// *new* meaningful partial is almost certainly the end of an utterance.  We
/// used to wait 3.5 s which felt like forever.
const SILENCE_TRIGGER_MS: i64 = 1800;
/// Minimum transcript length (chars) we consider "actual voice" for the
/// silence heuristic. Short blips ("ok", "uh", "ওহে") are ignored.
const MIN_MEANINGFUL_LEN: usize = 4;
/// Sliding window for FAST partials — transcribe only the last ~5s so interim
/// text stays snappy no matter how long the current utterance runs (Tier-1).
const PARTIAL_WINDOW_BYTES: usize = 160_000; // ~5s @ 16 kHz mono 16-bit PCM
/// Hard cap on the un-committed buffer. If speech runs this long without a
/// natural ≥SILENCE_TRIGGER_MS pause, force an accurate final (commit + clear)
/// so NO pass ever transcribes more than ~10s — this is what stops the
/// escalating latency on long, pause-free dictation.
const MAX_BUFFER_BYTES: usize = 320_000; // ~10s

#[derive(Default)]
pub(crate) struct StreamSession {
    /// All WAV chunks received since the last "final utterance boundary".
    /// Gets cleared after a silence-triggered final pass so the next sentence
    /// starts with a clean buffer (stop-triggered final removes the session).
    chunks: Vec<Vec<u8>>,
    /// Language the USER PICKED in the VoiceEngine dropdown — NOT the global
    /// settings `input_lang` default.  We ALWAYS prefer this over settings for
    /// live work, otherwise "Bangla" chosen in the window is silently ignored
    /// and Whisper wastes 500+ ms on auto-detect (often guessing English).
    language: String,
    provider: String,
    model: String,
    /// `now_ms()` timestamp of the last partial STT we actually kicked off
    /// (used with PARTIAL_INTERVAL_MS to rate-limit).
    last_partial_ms: i64,
    /// `now_ms()` timestamp of the last partial result that exceeded
    /// MIN_MEANINGFUL_LEN (used with SILENCE_TRIGGER_MS for VAD).
    last_voice_ms: i64,
    /// Guards against running two in-flight STT jobs (partial or final) for
    /// the same session.  Set to true under the lock just before spawning
    /// the task, set back to false under the lock after the task joins.
    in_flight: bool,
    /// Guards against running a silence-triggered final pass more than once
    /// while waiting for the accurate Tier-2 network round trip.  Once we
    /// emit a final for a given chunk window we consider the utterance
    /// "locked in" and stop re-triggering from the silence window.
    final_pending: bool,
}

#[derive(Default)]
pub(crate) struct StreamSessions(pub(crate) StdMutex<HashMap<String, StreamSession>>);

/// Concatenate a slice of WAV chunks into one contiguous byte buffer.
fn concat_chunks(chunks: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = chunks.iter().map(|c| c.len()).sum();
    let mut buf = Vec::with_capacity(total);
    for c in chunks {
        buf.extend(c.as_slice());
    }
    buf
}

/// Byte offset where PCM data starts in a (multi-chunk) WAV buffer. Locates the
/// "data" sub-chunk near the front; falls back to the canonical 44-byte header.
fn wav_pcm_start(all: &[u8]) -> usize {
    let scan = &all[..all.len().min(256)];
    scan.windows(4)
        .position(|w| w == b"data")
        .map(|p| p + 8)
        .unwrap_or(44)
}

/// Build ONE self-consistent WAV from the session's chunks. The wav encoder
/// emits chunk[0] with the header and the rest as raw PCM continuation, so a
/// plain concat has stale RIFF/data sizes (some server decoders truncate on
/// that → dropped audio). We rewrite both size fields to match the real PCM.
/// When `tail_bytes` is set, only the last N bytes of PCM are kept — a sliding
/// window that keeps fast partials cheap on a long utterance.
fn build_wav(chunks: &[Vec<u8>], tail_bytes: Option<usize>) -> Vec<u8> {
    let all = concat_chunks(chunks);
    let hdr = wav_pcm_start(&all);
    if all.len() <= hdr {
        return all;
    }
    let header = &all[..hdr];
    let pcm_full = &all[hdr..];
    let pcm = match tail_bytes {
        Some(n) if pcm_full.len() > n => {
            let mut start = pcm_full.len() - n;
            start -= start % 2; // keep 16-bit sample alignment
            &pcm_full[start..]
        }
        _ => pcm_full,
    };
    let mut buf = Vec::with_capacity(hdr + pcm.len());
    buf.extend_from_slice(header);
    buf.extend_from_slice(pcm);
    let pcm_len = pcm.len() as u32;
    // RIFF chunk size = whole file minus the 8-byte "RIFF"+size prefix.
    let riff = ((hdr as u32).saturating_sub(8)).wrapping_add(pcm_len);
    buf[4..8].copy_from_slice(&riff.to_le_bytes());
    // data sub-chunk size sits in the 4 bytes immediately before the PCM.
    buf[hdr - 4..hdr].copy_from_slice(&pcm_len.to_le_bytes());
    buf
}

/// Build a PipelineOpts from the current settings + a raw WAV buffer.
///
/// `force_fast_partial_mode` = true disables Scribe, ImprovedBangla, and GPT
/// refine so the call comes back as fast as possible for Tier-1 live text.
///
/// `force_lang_override` = the VoiceEngine window's dropdown selection, if the
/// user explicitly picked one there.  When non-empty it ALWAYS wins over the
/// global settings `input_lang` default; otherwise we fall back to settings.
fn build_opts(
    s: &Value,
    buf: &[u8],
    force_fast_partial_mode: bool,
    force_lang_override: Option<&str>,
) -> crate::pipeline::PipelineOpts {
    use base64::Engine;
    let str_field = |k: &str, default: &str| -> String {
        match s.get(k).and_then(|v| v.as_str()) {
            Some(v) if !v.is_empty() => v.to_string(),
            _ => default.to_string(),
        }
    };

    let active = str_field("activeMode", "transcript");
    let mode_prompt = s
        .get("modes")
        .and_then(|m| m.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(active.as_str()))
        })
        .and_then(|m| m.get("prompt"))
        .and_then(|p| p.as_str())
        .unwrap_or("Fix ONLY spelling and grammar. Output ONLY the corrected text.")
        .to_string();
    let instructions = s
        .get("instructions")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let style_prompt = if instructions.is_empty() {
        mode_prompt
    } else {
        format!("{mode_prompt}\n\nAdditional user instructions: {instructions}")
    };

    let gpt_provider = str_field("gptProvider", "openai");
    let gpt_model = if gpt_provider == "custom" {
        let cm = str_field("customChatModel", "");
        if cm.is_empty() {
            str_field("gptModel", "gpt-4o-mini")
        } else {
            cm
        }
    } else {
        str_field("gptModel", "gpt-4o-mini")
    };

    let (use_scribe, skip_gpt) = if force_fast_partial_mode {
        (false, true)
    } else {
        (
            s.get("useScribe").and_then(|v| v.as_bool()).unwrap_or(false),
            s.get("skipGpt").and_then(|v| v.as_bool()).unwrap_or(true),
        )
    };

    // CRITICAL for perceived speed: VoiceEngine dropdown > global settings.
    // Without this, a user who picked "Bangla (বাংলা)" in the live window
    // gets auto-detect, and Whisper wastes 300-800 ms disambiguating, often
    // landing on English first and emitting a wrong partial.
    let settings_lang = str_field("inputLang", "auto");
    let input_lang = match force_lang_override {
        Some(v) if !v.trim().is_empty() && v != "auto" => v.trim().to_string(),
        _ => settings_lang,
    };

    // Custom vocabulary (names/jargon like "Next.js, Supabase, Prisma") is a
    // useful STT prompt bias but adds form-building overhead; for live
    // partials we skip it — the ~50 ms saved per call × 20 calls/min helps.
    let vocabulary = if force_fast_partial_mode {
        String::new()
    } else {
        str_field("vocabulary", "")
    };

    crate::pipeline::PipelineOpts {
        audio_base64: base64::engine::general_purpose::STANDARD.encode(buf),
        openai_key: decode_key(s, "openaiKeyEncrypted"),
        groq_key: decode_key(s, "groqKeyEncrypted"),
        stt_provider: str_field("sttProvider", "openai"),
        stt_model: str_field("sttModel", "whisper-1"),
        gpt_provider,
        gpt_model,
        openrouter_key: decode_key(s, "openrouterKeyEncrypted"),
        custom_key: decode_key(s, "customKeyEncrypted"),
        custom_base_url: str_field("customBaseUrl", ""),
        custom_headers: str_field("customHeaders", ""),
        input_lang,
        skip_gpt,
        style_prompt,
        vocabulary,
        use_scribe,
        // Empty in fast-partial mode, where use_scribe is forced off anyway.
        elevenlabs_keys: if use_scribe {
            decode_elevenlabs_keys(s)
        } else {
            Vec::new()
        },
        stt_fallback: s.get("sttFallback").and_then(|v| v.as_bool()).unwrap_or(true),
        no_verbatim: s.get("noVerbatim").and_then(|v| v.as_bool()).unwrap_or(true),
        gemini_key: decode_key(&s, "geminiKeyEncrypted"),
    }
}

/// Tier 1 — fast partial STT. Returns the raw transcript text.
///
/// Priority order (fastest → slowest):
///   1. Local Whisper tiny/base (no network at all) if configured + downloaded
///   2. Groq whisper-large-v3 when a Groq key is present (~1s cloud STT)
///   3. OpenAI whisper-1 as last resort
///
/// Falls back to Ok("") when no provider has credentials available.
/// `pref_lang` comes from `StreamSession.language` set by the VoiceEngine start
/// call and overrides any global default.
async fn run_fast_partial(
    app: &tauri::AppHandle,
    buf: Vec<u8>,
    s: Value,
    pref_lang: String,
) -> Result<String, String> {
    let str_field = |k: &str, default: &str| -> String {
        match s.get(k).and_then(|v| v.as_str()) {
            Some(v) if !v.is_empty() => v.to_string(),
            _ => default.to_string(),
        }
    };

    // Apply the same dropdown > settings precedence here too.
    let resolved_lang = if pref_lang.trim().is_empty() || pref_lang == "auto" {
        str_field("inputLang", "auto")
    } else {
        pref_lang.clone()
    };

    // 1) Local whisper?
    let use_local = s
        .get("useLocalWhisper")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let local_model = str_field("localModel", "");
    let local_path = if use_local && !local_model.is_empty() {
        model_file(&local_model).and_then(|f| {
            let p = whisper_dir(app).ok()?.join(f);
            p.exists().then_some(p)
        })
    } else {
        None
    };
    if let Some(model_path) = local_path {
        let cache = app.state::<crate::whisper::WhisperCache>().inner().clone();
        let mp = model_path.to_string_lossy().to_string();
        let lang = resolved_lang.clone();
        return tauri::async_runtime::spawn_blocking(move || {
            cache.transcribe_local(&mp, &buf, Some(&lang))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
    }

    // 2) Groq? (fastest cloud STT — whisper-large-v3, ~1s latency)
    let groq_key = decode_key(&s, "groqKeyEncrypted");
    if !groq_key.is_empty() {
        let mut opts = build_opts(&s, &buf, true, Some(&pref_lang));
        opts.stt_provider = "groq".to_string();
        opts.stt_model = "whisper-large-v3".to_string();
        // Force-set language explicitly — Groq's Whisper benefits hugely from
        // a pinned "bn" for Bangla clips instead of auto-detect.
        if !resolved_lang.is_empty() && resolved_lang != "auto" {
            opts.input_lang = resolved_lang.clone();
        }
        if opts.groq_key.is_empty() {
            opts.groq_key = groq_key;
        }
        return crate::pipeline::run_pipeline(opts).await;
    }

    // 3) OpenAI whisper-1 fallback.
    let openai_key = decode_key(&s, "openaiKeyEncrypted");
    if !openai_key.is_empty() {
        let mut opts = build_opts(&s, &buf, true, Some(&pref_lang));
        opts.stt_provider = "openai".to_string();
        if !resolved_lang.is_empty() && resolved_lang != "auto" {
            opts.input_lang = resolved_lang.clone();
        }
        if opts.openai_key.is_empty() {
            opts.openai_key = openai_key;
        }
        return crate::pipeline::run_pipeline(opts).await;
    }

    Ok(String::new())
}

/// Tier 2 — accurate final STT. Uses the EXISTING full `run_pipeline` contract
/// exactly as the old code did: respects Scribe → ImprovedBangla → user STT
/// provider priority AND runs GPT refine / dictionary post-processing.
async fn run_accurate_final(
    app: &tauri::AppHandle,
    buf: Vec<u8>,
    s: Value,
    pref_lang: String,
) -> Result<String, String> {
    let str_field = |k: &str, default: &str| -> String {
        match s.get(k).and_then(|v| v.as_str()) {
            Some(v) if !v.is_empty() => v.to_string(),
            _ => default.to_string(),
        }
    };

    let use_local = s
        .get("useLocalWhisper")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let local_model = str_field("localModel", "");
    let local_path = if use_local && !local_model.is_empty() {
        model_file(&local_model).and_then(|f| {
            let p = whisper_dir(app).ok()?.join(f);
            p.exists().then_some(p)
        })
    } else {
        None
    };

    let opts = build_opts(&s, &buf, false, Some(&pref_lang));
    if let Some(model_path) = local_path {
        let cache = app.state::<crate::whisper::WhisperCache>().inner().clone();
        let mp = model_path.to_string_lossy().to_string();
        let lang = opts.input_lang.clone();
        let raw_res = tauri::async_runtime::spawn_blocking(move || {
            cache.transcribe_local(&mp, &buf, Some(&lang))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        return match raw_res {
            Ok(raw) => {
                if raw.is_empty() || opts.skip_gpt {
                    Ok(raw)
                } else {
                    Ok(crate::pipeline::gpt_refine(&opts, raw).await)
                }
            }
            Err(e) => Err(e),
        };
    }
    crate::pipeline::run_pipeline(opts).await
}

#[tauri::command(rename_all = "camelCase")]
pub fn start_stream_session(
    app: tauri::AppHandle,
    session_id: String,
    opts: Option<Value>,
) -> Result<Value, String> {
    let mut sess = StreamSession::default();
    if let Some(o) = opts {
        sess.language = o
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string();
        sess.provider = o
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("openai")
            .to_string();
        sess.model = o
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("whisper-1")
            .to_string();
    }
    let t0 = now_ms();
    // Seed "now" so the first chunk won't immediately fire a partial (we
    // want MIN_PARTIAL_BYTES + PARTIAL_INTERVAL_MS to accumulate first).
    sess.last_partial_ms = t0;
    sess.last_voice_ms = t0;
    if let Ok(mut map) = app.state::<StreamSessions>().0.lock() {
        map.insert(session_id, sess);
    }
    Ok(json!({ "ok": true }))
}

#[tauri::command(rename_all = "camelCase")]
pub async fn stream_audio_chunk(
    app: tauri::AppHandle,
    window: Window,
    audio_base64: String,
    session_id: String,
    meta: Option<Value>,
) -> Result<Value, String> {
    use tauri::Emitter;
    use base64::Engine;
    let _ = window;

    let is_final = meta
        .as_ref()
        .and_then(|m| m.get("isFinal"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // ── Step 1: decode + append chunk, capture session snapshot ──────────
    let now = now_ms();
    let sessions = app.state::<StreamSessions>();
    let (partial_ready, silence_ready, final_stop) = {
        let Ok(mut map) = sessions.0.lock() else {
            return Ok(json!({ "ok": true }));
        };
        let Some(sess) = map.get_mut(&session_id) else {
            return Ok(json!({ "ok": true }));
        };
        // On the stop marker (is_final) the frontend no longer resends the whole
        // recording — the backend already holds every incremental chunk, so we
        // must NOT append here (that doubled the tail audio → slow, garbled
        // finals). Only accumulate live chunks.
        if !is_final {
            if let Some(bytes) = base64::engine::general_purpose::STANDARD
                .decode(audio_base64.as_bytes())
                .ok()
                .filter(|b| !b.is_empty())
            {
                sess.chunks.push(bytes);
            }
        }
        let total_bytes: usize = sess.chunks.iter().map(|c| c.len()).sum();
        let interval_gap = now - sess.last_partial_ms;
        let silence_gap = now - sess.last_voice_ms;
        let pr = !sess.in_flight
            && !sess.final_pending
            && total_bytes >= MIN_PARTIAL_BYTES
            && interval_gap >= PARTIAL_INTERVAL_MS;
        let sr = !sess.in_flight
            && !sess.final_pending
            && total_bytes >= MIN_PARTIAL_BYTES
            && (silence_gap >= SILENCE_TRIGGER_MS || total_bytes >= MAX_BUFFER_BYTES);
        if pr {
            sess.in_flight = true;
            sess.last_partial_ms = now;
        }
        if sr {
            sess.final_pending = true;
            sess.in_flight = true;
        }
        (pr, sr, is_final)
    };

    // ── Step 2a: Tier 1 — kick off a fast partial pass ────────────────────
    if partial_ready && !silence_ready && !final_stop {
        let app = app.clone();
        let sid = session_id.clone();
        let (buf, settings_snapshot, pref_lang) = {
            let sessions_inner = app.state::<StreamSessions>();
            let Ok(map) = sessions_inner.0.lock() else {
                let ss = app.state::<StreamSessions>();
                if let Ok(mut m) = ss.0.lock() {
                    if let Some(s) = m.get_mut(&sid) {
                        s.in_flight = false;
                    }
                }
                return Ok(json!({ "ok": true }));
            };
            let Some(sess) = map.get(&sid) else {
                return Ok(json!({ "ok": true }));
            };
            let buf = build_wav(&sess.chunks, Some(PARTIAL_WINDOW_BYTES));
            let lang = sess.language.clone();
            let store = match app.store(SETTINGS_STORE).map_err(|e| e.to_string()) {
                Ok(st) => st,
                Err(_) => {
                    let ss = app.state::<StreamSessions>();
                    if let Ok(mut m) = ss.0.lock() {
                        if let Some(s) = m.get_mut(&sid) {
                            s.in_flight = false;
                        }
                    }
                    return Ok(json!({ "ok": true }));
                }
            };
            let snap = store.get(SETTINGS_KEY).unwrap_or_else(default_settings);
            (buf, snap, lang)
        };

        tauri::async_runtime::spawn(async move {
            let text = run_fast_partial(&app, buf, settings_snapshot, pref_lang)
                .await
                .unwrap_or_default()
                .trim()
                .to_string();

            let emit_partial = {
                let sessions_inner = app.state::<StreamSessions>();
                let Ok(mut map) = sessions_inner.0.lock() else {
                    return;
                };
                let Some(sess) = map.get_mut(&sid) else {
                    return;
                };
                sess.in_flight = false;
                let meaningful = text.chars().count() >= MIN_MEANINGFUL_LEN;
                if meaningful {
                    sess.last_voice_ms = now_ms();
                }
                let silence_now = now_ms() - sess.last_voice_ms >= SILENCE_TRIGGER_MS
                    && !meaningful;
                if silence_now && !sess.final_pending {
                    sess.final_pending = true;
                }
                !text.is_empty()
            };

            if emit_partial {
                let _ = app.emit_to(
                    "voiceengine",
                    "transcript:partial",
                    json!({ "sessionId": sid, "text": text }),
                );
            }
        });
    }

    // ── Step 2b: Tier 2 — silence-triggered accurate final pass ───────────
    if silence_ready && !final_stop {
        let app = app.clone();
        let sid = session_id.clone();
        let (buf, settings_snapshot, pref_lang) = {
            let sessions_inner = app.state::<StreamSessions>();
            let Ok(map) = sessions_inner.0.lock() else {
                let ss = app.state::<StreamSessions>();
                if let Ok(mut m) = ss.0.lock() {
                    if let Some(s) = m.get_mut(&sid) {
                        s.in_flight = false;
                        s.final_pending = false;
                    }
                }
                return Ok(json!({ "ok": true }));
            };
            let Some(sess) = map.get(&sid) else {
                return Ok(json!({ "ok": true }));
            };
            let buf = build_wav(&sess.chunks, None);
            let lang = sess.language.clone();
            if buf.len() < 1000 {
                drop(map);
                let ss = app.state::<StreamSessions>();
                if let Ok(mut m) = ss.0.lock() {
                    if let Some(s) = m.get_mut(&sid) {
                        s.in_flight = false;
                        s.final_pending = false;
                    }
                }
                return Ok(json!({ "ok": true }));
            }
            let store = match app.store(SETTINGS_STORE).map_err(|e| e.to_string()) {
                Ok(st) => st,
                Err(_) => {
                    let ss = app.state::<StreamSessions>();
                    if let Ok(mut m) = ss.0.lock() {
                        if let Some(s) = m.get_mut(&sid) {
                            s.in_flight = false;
                            s.final_pending = false;
                        }
                    }
                    return Ok(json!({ "ok": true }));
                }
            };
            let snap = store.get(SETTINGS_KEY).unwrap_or_else(default_settings);
            (buf, snap, lang)
        };

        tauri::async_runtime::spawn(async move {
            let raw = run_accurate_final(&app, buf, settings_snapshot.clone(), pref_lang)
                .await
                .unwrap_or_default();
            let final_text = apply_dictionary(&raw, &settings_snapshot);

            if !final_text.trim().is_empty() {
                let _ = app.emit_to(
                    "voiceengine",
                    "transcript:final",
                    json!({ "sessionId": sid, "text": final_text }),
                );
            }

            let t = now_ms();
            let ss = app.state::<StreamSessions>();
            let lock_res = ss.0.lock();
            if let Ok(mut map) = lock_res {
                if let Some(sess) = map.get_mut(&sid) {
                    sess.chunks.clear();
                    sess.last_partial_ms = t;
                    sess.last_voice_ms = t;
                    sess.in_flight = false;
                    sess.final_pending = false;
                }
            }
        });
    }

    // ── Step 2c: Tier 2 — stop-triggered accurate final pass (is_final) ───
    if final_stop {
        let store = app
            .store(SETTINGS_STORE)
            .map_err(|e| e.to_string())?;
        let s = store.get(SETTINGS_KEY).unwrap_or_else(default_settings);
        let sessions = app.state::<StreamSessions>();

        let maybe_buf = if let Ok(mut map) = sessions.0.lock() {
            map.remove(&session_id).map(|sess| {
                let pref_lang = sess.language.clone();
                (build_wav(&sess.chunks, None), pref_lang)
            })
        } else {
            None
        };

        // Always emit a final for the stop marker (even empty text) so the
        // window leaves "processing" as soon as the tail is done instead of
        // waiting out its safety cap.
        let has_tail = maybe_buf.as_ref().map_or(false, |(b, _)| b.len() > 1000);
        if let (true, Some((buf, pref_lang))) = (has_tail, maybe_buf) {
            let sid = session_id.clone();
            let app = app.clone();
            let snap = s.clone();
            tauri::async_runtime::spawn(async move {
                let raw = run_accurate_final(&app, buf, snap.clone(), pref_lang)
                    .await
                    .unwrap_or_default();
                let final_text = apply_dictionary(&raw, &snap);
                let _ = app.emit_to(
                    "voiceengine",
                    "transcript:final",
                    json!({ "sessionId": sid, "text": final_text }),
                );
            });
        } else {
            let _ = app.emit_to(
                "voiceengine",
                "transcript:final",
                json!({ "sessionId": session_id, "text": "" }),
            );
        }
    }

    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub fn end_stream_session(app: tauri::AppHandle, session_id: String) -> Result<Value, String> {
    if let Ok(mut map) = app.state::<StreamSessions>().0.lock() {
        map.remove(&session_id);
    }
    Ok(json!({ "ok": true }))
}

/// Focus or open the VoiceEngine live-transcript window. Exposed as a
/// dedicated command so Settings / tray / context-menu entries can summon it.
pub fn focus_or_open_voiceengine(app: &tauri::AppHandle) -> Result<(), String> {
    use tauri::{WebviewUrl, WebviewWindowBuilder};
    if let Some(w) = app.get_webview_window("voiceengine") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return Ok(());
    }
    WebviewWindowBuilder::new(app, "voiceengine", WebviewUrl::App("voiceEngine.html".into()))
        .title("BizVoice — Live Transcript")
        .inner_size(900.0, 680.0)
        .min_inner_size(620.0, 480.0)
        .resizable(true)
        .center()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn open_voice_engine(app: tauri::AppHandle) -> Result<(), String> {
    focus_or_open_voiceengine(&app)
}
