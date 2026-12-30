use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Shell::{SHChangeNotify, ShellExecuteW, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
use winreg::enums::*;
use winreg::RegKey;

pub const CLSID: &str = "{B7A4F2C1-8D3E-4A91-9C24-6E5F8A1B3D09}";
pub const THUMB_HANDLER_IID: &str = "{e357fccd-a995-4576-b01f-234630154e96}";
pub const CONFIG_REG_KEY: &str = r"Software\ThumbARM";
pub const GITHUB_URL: &str = "https://github.com/youshouldsmile/ThumbARM";

pub const DEFAULT_EXTENSIONS: &[&str] = &[
    ".mov", ".mp4", ".m4v", ".mkv", ".webm", ".mts", ".m2ts", ".mxf",
    ".avi", ".ts", ".flv", ".3gp", ".ogv", ".mpg", ".mpeg", ".wmv",
];

pub const CAMERA_EXTENSIONS: &[&str] = &[".mov", ".mp4", ".mxf", ".mts", ".m2ts"];

const EMBEDDED_DLL: &[u8] = include_bytes!("../embedded/ThumbARMProvider.dll");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct ProviderSettings {
    pub enable_tier1: bool,
    pub enable_tier2: bool,
    pub enable_tier3: bool,
    pub seek_seconds: u32,
    pub ffmpeg_path: String,
    pub extensions: BTreeSet<String>,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            enable_tier1: true,
            enable_tier2: true,
            enable_tier3: true,
            seek_seconds: 1,
            ffmpeg_path: detect_ffmpeg().unwrap_or_default(),
            extensions: DEFAULT_EXTENSIONS.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SystemStatus {
    pub is_enabled: bool,
    pub arch: String,
    pub installed_dll: PathBuf,
    pub registered_count: usize,
}

#[derive(Clone)]
pub struct ExtractResult {
    pub file_name: String,
    pub width: u32,
    pub height: u32,
    pub tier: i32,
    pub elapsed_ms: f64,
    pub rgba: Vec<u8>,
}

pub fn install_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Programs").join("ThumbARM")
}

pub fn installed_dll_path() -> PathBuf {
    install_dir().join("ThumbARMProvider.dll")
}

pub fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn detect_arch() -> String {
    std::env::var("PROCESSOR_ARCHITECTURE").unwrap_or_else(|_| std::env::consts::ARCH.to_uppercase())
}

pub fn detect_ffmpeg() -> Option<String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok(cfg) = hkcu.open_subkey(CONFIG_REG_KEY) {
        if let Ok(path) = cfg.get_value::<String, _>("FFmpegPath") {
            if !path.is_empty() && Path::new(&path).is_file() {
                return Some(path);
            }
        }
    }

    // Check ThumbARM local directory
    let dir = install_dir();
    for rel in ["ffmpeg.exe", r"ffmpeg\ffmpeg.exe", r"ffmpeg\bin\ffmpeg.exe"] {
        let p = dir.join(rel);
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
    }

    // Check PATH
    if let Some(paths) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&paths) {
            let cand = p.join("ffmpeg.exe");
            if cand.is_file() {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }

    // Check %LOCALAPPDATA%\Programs\FFmpeg* and WinGet packages
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let programs = PathBuf::from(&local).join("Programs");
        if let Ok(entries) = fs::read_dir(&programs) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name.contains("ffmpeg") {
                    for sub in ["ffmpeg.exe", r"bin\ffmpeg.exe"] {
                        let c = entry.path().join(sub);
                        if c.is_file() {
                            return Some(c.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
        let winget_links = PathBuf::from(&local).join(r"Microsoft\WinGet\Links\ffmpeg.exe");
        if winget_links.is_file() {
            return Some(winget_links.to_string_lossy().into_owned());
        }
    }

    None
}

pub fn load_settings_and_status() -> (ProviderSettings, SystemStatus) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut settings = ProviderSettings::default();

    if let Ok(cfg) = hkcu.open_subkey(CONFIG_REG_KEY) {
        if let Ok(v) = cfg.get_value::<u32, _>("EnableTier1") {
            settings.enable_tier1 = v != 0;
        }
        if let Ok(v) = cfg.get_value::<u32, _>("EnableTier2") {
            settings.enable_tier2 = v != 0;
        }
        if let Ok(v) = cfg.get_value::<u32, _>("EnableTier3") {
            settings.enable_tier3 = v != 0;
        }
        if let Ok(v) = cfg.get_value::<u32, _>("SeekSeconds") {
            settings.seek_seconds = v.min(60);
        }
        if let Ok(v) = cfg.get_value::<String, _>("FFmpegPath") {
            if !v.is_empty() && Path::new(&v).is_file() {
                settings.ffmpeg_path = v;
            }
        }
        if let Ok(exts) = cfg.get_value::<String, _>("Extensions") {
            let parsed: BTreeSet<String> = exts
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| s.starts_with('.') && s.len() > 1)
                .collect();
            if !parsed.is_empty() {
                settings.extensions = parsed;
            }
        }
    }

    if settings.ffmpeg_path.is_empty() {
        settings.ffmpeg_path = detect_ffmpeg().unwrap_or_default();
    }

    // Inspect live COM registration
    let clsid_key_path = format!(r"Software\Classes\CLSID\{CLSID}\InprocServer32");
    let mut is_enabled = false;
    let mut registered_dll = installed_dll_path();
    if let Ok(inproc) = hkcu.open_subkey(&clsid_key_path) {
        if let Ok(dll_str) = inproc.get_value::<String, _>("") {
            if !dll_str.is_empty() {
                registered_dll = PathBuf::from(&dll_str);
                is_enabled = registered_dll.is_file();
            }
        }
    }

    // Count currently registered extensions pointing to our CLSID
    let mut registered_count = 0usize;
    let mut live_exts = BTreeSet::new();
    for ext in DEFAULT_EXTENSIONS {
        let k = format!(r"Software\Classes\{ext}\ShellEx\{THUMB_HANDLER_IID}");
        if let Ok(sub) = hkcu.open_subkey(&k) {
            if let Ok(val) = sub.get_value::<String, _>("") {
                if val.eq_ignore_ascii_case(CLSID) {
                    registered_count += 1;
                    live_exts.insert((*ext).to_string());
                }
            }
        }
    }
    if is_enabled && !live_exts.is_empty() && settings.extensions.is_empty() {
        settings.extensions = live_exts;
    }

    let status = SystemStatus {
        is_enabled,
        arch: detect_arch(),
        installed_dll: registered_dll,
        registered_count,
    };

    (settings, status)
}

fn write_dll_with_hotswap(target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create install folder: {e}"))?;
        // Clean up older hot-swapped copies if no longer locked
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name.starts_with("thumbarmprovider.old.") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    // Skip rewrite if identical bytes are already installed
    if let Ok(existing) = fs::read(target) {
        if existing == EMBEDDED_DLL {
            return Ok(());
        }
    }

    match fs::write(target, EMBEDDED_DLL) {
        Ok(()) => Ok(()),
        Err(_) => {
            // DLL is currently mapped into Explorer — NTFS allows renaming a loaded DLL!
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let backup = target
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("ThumbARMProvider.old.{ts}.dll"));
            fs::rename(target, &backup)
                .map_err(|e| format!("Could not hot-swap loaded DLL: {e}"))?;
            fs::write(target, EMBEDDED_DLL)
                .map_err(|e| format!("Could not write new DLL after rename: {e}"))?;
            Ok(())
        }
    }
}

pub fn save_config_only(settings: &ProviderSettings) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (cfg, _) = hkcu
        .create_subkey(CONFIG_REG_KEY)
        .map_err(|e| format!("Registry error: {e}"))?;
    cfg.set_value("EnableTier1", &(settings.enable_tier1 as u32))
        .map_err(|e| e.to_string())?;
    cfg.set_value("EnableTier2", &(settings.enable_tier2 as u32))
        .map_err(|e| e.to_string())?;
    cfg.set_value("EnableTier3", &(settings.enable_tier3 as u32))
        .map_err(|e| e.to_string())?;
    cfg.set_value("SeekSeconds", &settings.seek_seconds)
        .map_err(|e| e.to_string())?;
    cfg.set_value("FFmpegPath", &settings.ffmpeg_path)
        .map_err(|e| e.to_string())?;
    let ext_csv: String = settings
        .extensions
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join(",");
    cfg.set_value("Extensions", &ext_csv)
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn apply_and_enable(settings: &ProviderSettings) -> Result<(), String> {
    let dll_path = installed_dll_path();
    write_dll_with_hotswap(&dll_path)?;
    save_config_only(settings)?;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    // Register COM CLSID per-user
    let clsid_path = format!(r"Software\Classes\CLSID\{CLSID}");
    let (clsid_key, _) = hkcu
        .create_subkey(&clsid_path)
        .map_err(|e| format!("Failed to register CLSID: {e}"))?;
    clsid_key
        .set_value("", &"ThumbARM Video Thumbnail Provider")
        .map_err(|e| e.to_string())?;
    clsid_key
        .set_value("DisableProcessIsolation", &1u32)
        .map_err(|e| e.to_string())?;

    let (inproc, _) = clsid_key
        .create_subkey("InprocServer32")
        .map_err(|e| e.to_string())?;
    inproc
        .set_value("", &dll_path.to_string_lossy().into_owned())
        .map_err(|e| e.to_string())?;
    inproc
        .set_value("ThreadingModel", &"Both")
        .map_err(|e| e.to_string())?;

    // Unregister any default extension no longer selected
    for ext in DEFAULT_EXTENSIONS {
        if !settings.extensions.contains(*ext) {
            remove_ext_registration(&hkcu, ext);
        }
    }

    // Register all selected extensions
    for ext in &settings.extensions {
        if !ext.starts_with('.') || ext.len() < 2 {
            continue;
        }
        let k1 = format!(r"Software\Classes\{ext}\ShellEx\{THUMB_HANDLER_IID}");
        let (sub1, _) = hkcu.create_subkey(&k1).map_err(|e| e.to_string())?;
        sub1.set_value("", &CLSID).map_err(|e| e.to_string())?;

        let k2 = format!(r"Software\Classes\SystemFileAssociations\{ext}\ShellEx\{THUMB_HANDLER_IID}");
        let (sub2, _) = hkcu.create_subkey(&k2).map_err(|e| e.to_string())?;
        sub2.set_value("", &CLSID).map_err(|e| e.to_string())?;
    }

    // Clean up legacy prototype key if present
    let _ = hkcu.delete_subkey_all(r"Software\Arm64VideoThumb");

    notify_shell_assoc_changed();
    Ok(())
}

fn remove_ext_registration(hkcu: &RegKey, ext: &str) {
    for path in [
        format!(r"Software\Classes\{ext}\ShellEx\{THUMB_HANDLER_IID}"),
        format!(r"Software\Classes\SystemFileAssociations\{ext}\ShellEx\{THUMB_HANDLER_IID}"),
    ] {
        if let Ok(sub) = hkcu.open_subkey(&path) {
            if let Ok(val) = sub.get_value::<String, _>("") {
                if val.eq_ignore_ascii_case(CLSID) {
                    drop(sub);
                    let _ = hkcu.delete_subkey_all(&path);
                }
            }
        }
    }
}

pub fn disable_and_uninstall(settings: &ProviderSettings) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    let mut all_exts: BTreeSet<String> = DEFAULT_EXTENSIONS.iter().map(|s| (*s).to_string()).collect();
    for e in &settings.extensions {
        all_exts.insert(e.clone());
    }
    for ext in &all_exts {
        remove_ext_registration(&hkcu, ext);
    }

    let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\CLSID\{CLSID}"));
    let _ = hkcu.delete_subkey_all(CONFIG_REG_KEY);
    let _ = hkcu.delete_subkey_all(r"Software\Arm64VideoThumb");

    let dir = install_dir();
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }

    notify_shell_assoc_changed();
    Ok(())
}

pub fn notify_shell_assoc_changed() {
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
}

pub fn clear_thumbnail_cache_and_restart_explorer() -> Result<usize, String> {
    let _ = Command::new("taskkill")
        .args(["/F", "/IM", "explorer.exe"])
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    std::thread::sleep(Duration::from_millis(1200));

    let mut removed = 0usize;
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let cache_dir = PathBuf::from(local).join(r"Microsoft\Windows\Explorer");
        if let Ok(entries) = fs::read_dir(&cache_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name.starts_with("thumbcache_") && name.ends_with(".db") {
                    if fs::remove_file(entry.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
    }

    let _ = Command::new("explorer.exe").spawn();
    Ok(removed)
}

pub fn install_ffmpeg_via_winget() -> Result<Option<String>, String> {
    let output = Command::new("winget")
        .args([
            "install",
            "--id",
            "BtbN.FFmpeg.GPL",
            "--exact",
            "--source",
            "winget",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to run winget: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Check if already installed
        if !stdout.contains("already installed") && !stderr.contains("already installed") {
            return Err(format!("Winget exited with code {:?}", output.status.code()));
        }
    }
    Ok(detect_ffmpeg())
}

pub fn open_url(url: &str) {
    let op = to_wide_null(OsStr::new("open"));
    let target = to_wide_null(OsStr::new(url));
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
    }
}

// ---- Dynamic DLL invocation for Live Test & Folder Benchmark ----

type TestExtractFn = unsafe extern "system" fn(
    file_path: *const u16,
    max_dim: u32,
    out_width: *mut u32,
    out_height: *mut u32,
    out_tier_used: *mut i32,
    out_rgba_pixels: *mut *mut u8,
) -> i32;

type FreeBufferFn = unsafe extern "system" fn(ptr: *mut u8);

pub struct LoadedProvider {
    module: windows_sys::Win32::Foundation::HMODULE,
    extract_fn: TestExtractFn,
    free_fn: FreeBufferFn,
}

impl LoadedProvider {
    pub fn load() -> Result<Self, String> {
        // Ensure up-to-date embedded DLL is available on disk for testing
        let dll_path = installed_dll_path();
        let target = if dll_path.is_file() {
            dll_path
        } else {
            let temp = std::env::temp_dir().join("ThumbARMProvider_preview.dll");
            let _ = fs::write(&temp, EMBEDDED_DLL);
            temp
        };

        let wide = to_wide_null(target.as_os_str());
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            return Err("Failed to load ThumbARMProvider.dll".into());
        }

        let extract_sym = unsafe { GetProcAddress(module, b"ThumbARM_TestExtract\0".as_ptr()) };
        let free_sym = unsafe { GetProcAddress(module, b"ThumbARM_FreeBuffer\0".as_ptr()) };

        let (Some(extract_sym), Some(free_sym)) = (extract_sym, free_sym) else {
            unsafe { FreeLibrary(module) };
            return Err("Installed DLL is outdated. Click Save & Apply to update it.".into());
        };

        let extract_fn: TestExtractFn = unsafe { std::mem::transmute(extract_sym) };
        let free_fn: FreeBufferFn = unsafe { std::mem::transmute(free_sym) };

        Ok(Self {
            module,
            extract_fn,
            free_fn,
        })
    }

    pub fn extract(&self, video_path: &Path, max_dim: u32) -> Result<ExtractResult, String> {
        let wide_path = to_wide_null(video_path.as_os_str());
        let mut w: u32 = 0;
        let mut h: u32 = 0;
        let mut tier: i32 = 0;
        let mut ptr: *mut u8 = std::ptr::null_mut();

        let start = Instant::now();
        let rc = unsafe {
            (self.extract_fn)(
                wide_path.as_ptr(),
                max_dim,
                &mut w,
                &mut h,
                &mut tier,
                &mut ptr,
            )
        };
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

        if rc != 0 || ptr.is_null() || w == 0 || h == 0 {
            if !ptr.is_null() {
                unsafe { (self.free_fn)(ptr) };
            }
            return Err(format!("Extraction failed (code 0x{:08X})", rc as u32));
        }

        let byte_len = (w as usize) * (h as usize) * 4;
        let rgba = unsafe { std::slice::from_raw_parts(ptr, byte_len).to_vec() };
        unsafe { (self.free_fn)(ptr) };

        let file_name = video_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| video_path.to_string_lossy().into_owned());

        Ok(ExtractResult {
            file_name,
            width: w,
            height: h,
            tier,
            elapsed_ms,
            rgba,
        })
    }
}

impl Drop for LoadedProvider {
    fn drop(&mut self) {
        if !self.module.is_null() {
            unsafe { FreeLibrary(self.module) };
        }
    }
}
