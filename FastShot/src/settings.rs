//! Portable user preferences stored in %APPDATA%\FastShot\settings.json.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use windows::{core::w, Win32::System::Registry::*};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureMode {
    Screenshot,
    Record,
}

impl Default for CaptureMode {
    fn default() -> Self {
        Self::Screenshot
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceType {
    Rectangle,
    Freeform,
    Window,
    Screen,
    All,
}

impl Default for SourceType {
    fn default() -> Self {
        Self::Rectangle
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioSource {
    None,
    System,
    Mic,
    Both,
}

impl Default for AudioSource {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub save_folder: String,
    pub filename_pattern: String,
    pub auto_copy: bool,
    pub auto_save: bool,
    pub open_editor_directly: bool,
    pub screenshot_key: u8,
    pub record_key: u8,
    pub last_mode: CaptureMode,
    pub last_source: SourceType,
    pub recording_fps: u32,
    pub recording_quality: u8,
    pub countdown_enabled: bool,
    pub audio_source: AudioSource,
    pub force_gdi: bool,
    pub force_sw_encoder: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_default();
        Self {
            save_folder: home.join("Pictures").join("FastShot").display().to_string(),
            filename_pattern: "FastShot-{timestamp}.png".into(),
            auto_copy: true,
            auto_save: false,
            open_editor_directly: false,
            screenshot_key: b'S',
            record_key: b'R',
            last_mode: CaptureMode::Screenshot,
            last_source: SourceType::Rectangle,
            recording_fps: 30,
            recording_quality: 85,
            countdown_enabled: true,
            audio_source: AudioSource::None,
            force_gdi: false,
            force_sw_encoder: false,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("FastShot")
            .join("settings.json")
    }

    pub fn load() -> Self {
        std::fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn next_output_path(&self, ext: &str) -> PathBuf {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let name = self
            .filename_pattern
            .replace("{timestamp}", &ts.to_string())
            .replace(".png", &format!(".{ext}"));
        let dir = PathBuf::from(&self.save_folder);
        let _ = std::fs::create_dir_all(&dir);
        dir.join(name)
    }
}

#[allow(dead_code)]
pub fn startup_enabled() -> bool {
    let key: Vec<u16> = RUN_KEY.encode_utf16().chain(Some(0)).collect();
    let mut size = 0;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(key.as_ptr()),
            w!("FastShot"),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
        .0 == 0
    }
}

#[allow(dead_code)]
pub fn set_startup(enabled: bool) -> anyhow::Result<()> {
    let path: Vec<u16> = RUN_KEY.encode_utf16().chain(Some(0)).collect();
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(path.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut key,
        )
    };
    anyhow::ensure!(
        status.0 == 0,
        "Open startup registry key failed ({})",
        status.0
    );
    let result = if enabled {
        let exe = std::env::current_exe()?;
        let command: Vec<u8> = format!("\"{}\"", exe.display())
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        unsafe { RegSetValueExW(key, w!("FastShot"), None, REG_SZ, Some(&command)) }
    } else {
        unsafe { RegDeleteValueW(key, w!("FastShot")) }
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    anyhow::ensure!(
        result.0 == 0 || (!enabled && result.0 == 2),
        "Update startup entry failed ({})",
        result.0
    );
    Ok(())
}
