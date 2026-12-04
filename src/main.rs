#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod assets;
mod error;
mod fsutil;
mod index;
mod window;

use std::sync::Arc;
use tauri::Manager;

fn random_token() -> String {
    let mut bytes = [0u8; 24];
    if getrandom::getrandom(&mut bytes).is_err() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = ((now >> ((index % 16) * 8)) & 0xff) as u8;
        }
    }
    bytes.iter().map(|byte| format!("{:02x}", byte)).collect()
}

/// WebView2 stores localStorage under the bundle identifier, so changing the
/// identifier from `com.filedock.desktop` to `com.loupe.desktop` also moves the
/// profile. Copy the old leveldb over once, otherwise settings, recent files and
/// the restored session would be lost.
#[cfg(windows)]
fn migrate_webview_storage() {
    use std::fs;
    use std::path::{Path, PathBuf};

    fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_dir(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), &target)?;
            }
        }
        Ok(())
    }

    let base = fsutil::local_app_data();
    let storage = |id: &str| -> PathBuf {
        base.join(id)
            .join("EBWebView")
            .join("Default")
            .join("Local Storage")
            .join("leveldb")
    };
    let legacy = storage("com.filedock.desktop");
    let current = storage("com.loupe.desktop");
    if !legacy.exists() {
        return;
    }
    // Skip when the new profile already holds real data; a fresh profile only
    // has CURRENT / MANIFEST / LOCK and a nearly empty log.
    let has_data = fs::read_dir(&current)
        .map(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let len = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                (name.ends_with(".ldb") && len > 0) || (name.ends_with(".log") && len > 1024)
            })
        })
        .unwrap_or(false);
    if has_data {
        return;
    }
    let _ = copy_dir(&legacy, &current);
}

fn main() {
    let local_app = fsutil::local_app_data();
    let local = local_app.join("Loupe");
    let demo_root = local.join("demo");
    let _ = std::fs::create_dir_all(&local);
    // Carry over the demo folder from the previous name so local edits survive.
    let legacy_demo = local_app.join("FileDock").join("demo");
    if !demo_root.exists() && legacy_demo.exists() {
        let _ = std::fs::rename(&legacy_demo, &demo_root);
    }
    assets::ensure_demo(&demo_root);

    let app_root = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    let allowed_root = std::env::var("LOUPE_ROOT")
        .or_else(|_| std::env::var("FILEDOCK_ROOT"))
        .or_else(|_| std::env::var("TWINPAD_ROOT"))
        .ok()
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| fsutil::resolve_path(Some(&value), None).ok());

    let state = Arc::new(api::AppState::new(
        random_token(),
        env!("CARGO_PKG_VERSION").to_string(),
        allowed_root,
        demo_root,
        app_root,
    ));

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .setup(move |app| {
            {
                let mut handle = state.app.lock().unwrap_or_else(|e| e.into_inner());
                *handle = Some(app.handle().clone());
            }

            let port = match api::start_server(state.clone()) {
                Ok(port) => port,
                Err(err) => {
                    eprintln!("[desktop] 本地服务无法启动：{}", err);
                    return Err(err.into());
                }
            };

            #[cfg(windows)]
            migrate_webview_storage();

            let window = window::create_main_window(app.handle(), &state, port)?;
            window::attach_events(&window, state.clone());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Loupe 启动失败");
}
