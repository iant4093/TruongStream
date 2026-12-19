//! The look (LUT, intensity, mirror, flip, crop) and output choices (resolution, frame rate,
//! auto-sleep) that TruongStream remembers between launches.
//!
//! They live in the app's own folder (`settings.json` under the `stream` key, and the custom
//! `.cube` text in `data/custom-lut.cube`), so they survive updates and reinstalls. Earlier
//! versions kept them in the web view's storage; the window moves them here once on the first
//! start of this version and keeps the old copy for 30 days.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};
use tauri::{AppHandle, Manager};

const SETTINGS_FILE: &str = "settings.json";
const KEY: &str = "stream";
const CUBE_FILE: &str = "custom-lut.cube";
/// Largest custom LUT kept (a 65-point .cube is about 8 MB of text).
const MAX_CUBE_BYTES: usize = 32 * 1024 * 1024;
/// The look and output choices are a few hundred bytes; anything far bigger isn't ours.
const MAX_SETTINGS_BYTES: usize = 64 * 1024;

/// One writer at a time for `settings.json`, which other parts of the app also keep keys in.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// `TruongStream` in Application Support on Mac and in Local app data on Windows.
pub fn home_dir(app: &AppHandle) -> Option<PathBuf> {
    let base = app.path().local_data_dir().ok()?;
    let name = app
        .config()
        .product_name
        .clone()
        .unwrap_or_else(|| "TruongStream".into());
    Some(base.join(name))
}

fn read_json(path: &Path) -> Map<String, Value> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

/// Writes a temporary file and renames it over the old one, so a crash never leaves half a file.
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn load_from(home: &Path) -> Option<Value> {
    let mut saved = match read_json(&home.join(SETTINGS_FILE)).remove(KEY)? {
        Value::Object(map) => map,
        _ => return None,
    };
    let custom = saved
        .get("lut")
        .and_then(|lut| lut.get("isCustomCube"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if custom {
        if let Ok(cube) = std::fs::read_to_string(home.join("data").join(CUBE_FILE)) {
            saved.insert("cube".into(), Value::String(cube));
        }
    }
    Some(Value::Object(saved))
}

fn save_to(home: &Path, settings: Value, cube: Option<String>) -> Result<(), String> {
    let Value::Object(mut settings) = settings else {
        return Err("Settings must be an object".into());
    };
    settings.remove("cube");
    let small = Value::Object(settings);
    if serde_json::to_vec(&small).map_or(true, |b| b.len() > MAX_SETTINGS_BYTES) {
        return Err("Settings are too large".into());
    }
    if let Some(cube) = cube {
        if cube.len() > MAX_CUBE_BYTES {
            return Err("This LUT file is too large".into());
        }
        write_atomically(&home.join("data").join(CUBE_FILE), cube.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = home.join(SETTINGS_FILE);
    let mut all = read_json(&path);
    all.insert(KEY.into(), small);
    let bytes = serde_json::to_vec_pretty(&Value::Object(all)).map_err(|e| e.to_string())?;
    write_atomically(&path, &bytes).map_err(|e| e.to_string())
}

/// The saved look and output choices (`{ lut, system, cube? }`), or `None` before the first save.
#[tauri::command]
pub fn load_stream_settings(app: AppHandle) -> Option<Value> {
    load_from(&home_dir(&app)?)
}

/// Saves the look and output choices. `cube` is the custom LUT's text, sent only when it changed.
#[tauri::command]
pub async fn save_stream_settings(
    app: AppHandle,
    settings: Value,
    cube: Option<String>,
) -> Result<(), String> {
    let home = home_dir(&app).ok_or("No settings folder")?;
    tauri::async_runtime::spawn_blocking(move || save_to(&home, settings, cube))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ts-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn saves_and_loads_with_custom_cube_and_keeps_other_keys() {
        let home = temp_home("roundtrip");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(SETTINGS_FILE), br#"{"theme":"nord"}"#).unwrap();
        assert_eq!(load_from(&home), None);

        let settings = json!({
            "lut": { "presetOrCube": "", "isCustomCube": true, "intensity": 0.5 },
            "system": { "resolution": "1080p", "fpsCap": 60, "autoSleepSensor": true },
        });
        save_to(&home, settings, Some("LUT_3D_SIZE 2".into())).unwrap();
        let loaded = load_from(&home).unwrap();
        assert_eq!(loaded["system"]["fpsCap"], 60);
        assert_eq!(loaded["cube"], "LUT_3D_SIZE 2");
        assert_eq!(read_json(&home.join(SETTINGS_FILE))["theme"], "nord");

        // A slider move rewrites the small entry only; the cube stays.
        let moved = json!({ "lut": { "presetOrCube": "", "isCustomCube": true, "intensity": 0.7 }, "system": {} });
        save_to(&home, moved, None).unwrap();
        let loaded = load_from(&home).unwrap();
        assert_eq!(loaded["lut"]["intensity"], 0.7);
        assert_eq!(loaded["cube"], "LUT_3D_SIZE 2");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rejects_oversized_input_and_ignores_a_broken_file() {
        let home = temp_home("limits");
        let huge = "x".repeat(MAX_SETTINGS_BYTES + 1);
        assert!(save_to(&home, json!({ "lut": huge }), None).is_err());
        assert!(save_to(&home, json!([1, 2]), None).is_err());
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(SETTINGS_FILE), b"not json").unwrap();
        assert_eq!(load_from(&home), None);
        let _ = std::fs::remove_dir_all(&home);
    }
}
