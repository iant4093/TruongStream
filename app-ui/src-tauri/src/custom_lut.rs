//! The custom `.cube` LUT the user loaded, kept in `data/custom-lut.cube` in TruongStream's own
//! folder (`data_home.rs`). The rest of the look and the output choices are small and live in
//! `settings.json` (`stream.settings`, written by the window through `settings_file.rs`); the
//! cube text can be megabytes, so it gets a file of its own.

use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

use crate::data_home::DataFolder;

const CUBE_FILE: &str = "custom-lut.cube";
/// Largest custom LUT kept (a 65-point .cube is about 8 MB of text).
const MAX_CUBE_BYTES: usize = 32 * 1024 * 1024;

fn cube_path(app: &AppHandle) -> Option<PathBuf> {
    let root = app.try_state::<DataFolder>()?.0.clone();
    Some(root.join("data").join(CUBE_FILE))
}

fn save_to(path: &Path, cube: &str) -> Result<(), String> {
    if cube.len() > MAX_CUBE_BYTES {
        return Err("This LUT file is too large".into());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    // A temporary file and a rename, so a crash never leaves half a LUT.
    let tmp = path.with_extension("cube.tmp");
    std::fs::write(&tmp, cube.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// The saved custom LUT's text, or `None` when none was saved.
#[tauri::command]
pub async fn load_custom_lut(app: AppHandle) -> Option<String> {
    let path = cube_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || std::fs::read_to_string(path).ok())
        .await
        .ok()
        .flatten()
}

/// Saves the custom LUT's text (sent only when a new one is loaded).
#[tauri::command]
pub async fn save_custom_lut(app: AppHandle, cube: String) -> Result<(), String> {
    let path = cube_path(&app).ok_or("No data folder")?;
    tauri::async_runtime::spawn_blocking(move || save_to(&path, &cube))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_a_cube_and_refuses_a_huge_one() {
        let dir = std::env::temp_dir().join(format!("ts-cube-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("data").join(CUBE_FILE);
        save_to(&path, "LUT_3D_SIZE 2").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "LUT_3D_SIZE 2");
        assert!(save_to(&path, &"x".repeat(MAX_CUBE_BYTES + 1)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "LUT_3D_SIZE 2");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
