//! V06C-EARLY: calibration profile store.
//!
//! Only location in production: `%LOCALAPPDATA%\NORVAK\Vortek\calibration\`.
//! Nothing else is ever written. No audio data, no biometrics. Writes are
//! validated, fsync'ed and atomically replaced; the previous valid profile is
//! kept as `last-good` and used as fallback when the main file is corrupt.
//! In debug builds only, `FERRUM_CALIBRATION_DIR` can redirect the root for
//! automated tests.

use super::contract::CalibrationProfile;
use crate::error::{VoiceError, VoiceResult};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const PROFILE_FILE: &str = "calibration.v1.json";
pub const LAST_GOOD_FILE: &str = "calibration.v1.last-good.json";
pub const FIXTURES_DIR: &str = "fixtures";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadSource {
    /// No profile file present: defaults apply.
    None,
    /// Main profile loaded and valid.
    Profile,
    /// Main profile invalid or missing, last-good loaded instead.
    LastGood,
    /// Main profile invalid and no valid last-good: defaults apply, warning set.
    DefaultAfterInvalid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadOutcome {
    pub profile: Option<CalibrationProfile>,
    pub source: LoadSource,
    /// Error code without file paths (e.g. `calib_invalid_schema`).
    pub warning_code: Option<String>,
    pub warning: Option<String>,
}

impl LoadOutcome {
    fn none() -> Self {
        Self { profile: None, source: LoadSource::None, warning_code: None, warning: None }
    }
}

#[derive(Debug, Clone)]
pub struct CalibrationStore {
    root: PathBuf,
}

fn local_app_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Production root: `%LOCALAPPDATA%\NORVAK\Vortek\calibration`.
pub fn default_calibration_root() -> VoiceResult<PathBuf> {
    let isolated = crate::config::test_profile_root();
    // The redirect stays unavailable to production release builds.
    if cfg!(debug_assertions) || isolated.is_some() {
        if let Ok(dir) = std::env::var("FERRUM_CALIBRATION_DIR") {
            if !dir.trim().is_empty() {
                return Ok(PathBuf::from(dir.trim()));
            }
        }
    }
    if let Some(root) = isolated {
        return Ok(root.join("calibration"));
    }
    let base = local_app_data().or_else(|| {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join("AppData").join("Local"))
    });
    match base {
        Some(local) => Ok(local.join("NORVAK").join("Vortek").join("calibration")),
        None => Err(VoiceError::new(
            "calib_store_unavailable",
            "Kalibrierordner nicht verfuegbar (LOCALAPPDATA fehlt)",
        )),
    }
}

impl CalibrationStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn default_store() -> VoiceResult<Self> {
        Ok(Self { root: default_calibration_root()? })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn profile_path(&self) -> PathBuf {
        self.root.join(PROFILE_FILE)
    }

    pub fn last_good_path(&self) -> PathBuf {
        self.root.join(LAST_GOOD_FILE)
    }

    pub fn fixtures_dir(&self) -> PathBuf {
        self.root.join(FIXTURES_DIR)
    }

    pub fn has_profile(&self) -> bool {
        self.profile_path().is_file()
    }

    pub fn has_any_file(&self) -> bool {
        self.profile_path().is_file() || self.last_good_path().is_file()
    }

    fn read_profile(path: &Path) -> VoiceResult<CalibrationProfile> {
        let text = fs::read_to_string(path).map_err(|_| {
            VoiceError::new("calib_store_read_failed", "Kalibrierprofil konnte nicht gelesen werden")
        })?;
        if text.len() > 64 * 1024 {
            return Err(VoiceError::new("calib_invalid_schema", "Kalibrierprofil ist zu gross"));
        }
        CalibrationProfile::from_json_str(&text)
    }

    /// Load main profile, falling back to last-good, then to defaults.
    /// The caller decides what to do; this function never writes.
    pub fn load(&self) -> LoadOutcome {
        let main = self.profile_path();
        if !main.exists() {
            // Main missing: a leftover last-good is not a valid active profile.
            return LoadOutcome::none();
        }
        match Self::read_profile(&main) {
            Ok(profile) => LoadOutcome {
                profile: Some(profile),
                source: LoadSource::Profile,
                warning_code: None,
                warning: None,
            },
            Err(err) => {
                let warning = format!("{}: {}", err.code, err.message);
                let good = self.last_good_path();
                if good.is_file() {
                    if let Ok(profile) = Self::read_profile(&good) {
                        return LoadOutcome {
                            profile: Some(profile),
                            source: LoadSource::LastGood,
                            warning_code: Some(err.code),
                            warning: Some(warning),
                        };
                    }
                }
                LoadOutcome {
                    profile: None,
                    source: LoadSource::DefaultAfterInvalid,
                    warning_code: Some(err.code),
                    warning: Some(warning),
                }
            }
        }
    }

    /// Validate and atomically persist a profile. Re-validates everything,
    /// refuses failed gates and forbidden fields (via contract validation).
    pub fn save(&self, profile: &CalibrationProfile) -> VoiceResult<()> {
        profile.validate()?;
        let text = profile.to_json_string()?;
        fs::create_dir_all(&self.root).map_err(|_| {
            VoiceError::new("calib_persist_failed", "Kalibrierordner konnte nicht angelegt werden")
        })?;
        restrict_to_current_user(&self.root)?;
        write_atomic(&self.profile_path(), text.as_bytes())?;
        // Keep the latest valid profile as last-good. Failure here must not
        // invalidate the just-written main profile; it only means no fallback.
        let _ = write_atomic(&self.last_good_path(), text.as_bytes());
        Ok(())
    }

    /// Delete stored profile and last-good. Returns true if anything existed.
    pub fn delete_profile(&self) -> VoiceResult<bool> {
        let mut existed = false;
        for path in [self.profile_path(), self.last_good_path()] {
            if path.exists() {
                fs::remove_file(&path).map_err(|_| {
                    VoiceError::new("calib_delete_failed", "Kalibrierprofil konnte nicht geloescht werden")
                })?;
                existed = true;
            }
        }
        Ok(existed)
    }

    /// Read-only check that no raw-audio files exist in the calibration root.
    pub fn list_audio_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let lower = name.to_lowercase();
                if lower.ends_with(".wav") || lower.ends_with(".pcm") || lower.ends_with(".raw") {
                    out.push(name);
                }
            }
        }
        out
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> VoiceResult<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "profile".to_string());
    let tmp = path.with_file_name(format!("{file_name}.tmp-{}-{seq}", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(VoiceError::new(
            "calib_persist_failed",
            "Kalibrierprofil konnte nicht gespeichert werden; alte Einstellungen bleiben aktiv",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn restrict_to_current_user(dir: &Path) -> VoiceResult<()> {
    use std::os::windows::process::CommandExt;
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(domain), Ok(name)) if !name.is_empty() && !domain.is_empty() => format!("{domain}\\{name}"),
        (_, Ok(name)) if !name.is_empty() => name,
        _ => {
            return Err(VoiceError::new(
                "calib_acl_failed",
                "Benutzer fuer Kalibrierordner nicht ermittelbar",
            ))
        }
    };
    let status = std::process::Command::new("icacls")
        .arg(dir)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{user}:(OI)(CI)F"))
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| VoiceError::new("calib_acl_failed", "Kalibrierordner-ACL konnte nicht gesetzt werden"))?;
    if !status.success() {
        return Err(VoiceError::new(
            "calib_acl_failed",
            "Kalibrierordner-ACL konnte nicht gesetzt werden (nur aktueller Benutzer erlaubt)",
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn restrict_to_current_user(dir: &Path) -> VoiceResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|_| {
        VoiceError::new("calib_acl_failed", "Kalibrierordner-Rechte konnten nicht gesetzt werden")
    })
}

#[cfg(test)]
pub(crate) fn temp_root(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "vortek-cal-test-{}-{}-{}",
        std::process::id(),
        tag,
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::contract::tests::sample_profile;

    #[test]
    fn t_cal_17_save_load_roundtrip_and_only_expected_files() {
        let root = temp_root("roundtrip");
        let store = CalibrationStore::new(root.clone());
        assert_eq!(store.load().source, LoadSource::None);
        let profile = sample_profile();
        store.save(&profile).unwrap();
        let outcome = store.load();
        assert_eq!(outcome.source, LoadSource::Profile);
        assert_eq!(outcome.profile, Some(profile.clone()));
        assert!(outcome.warning.is_none());
        let names: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        for name in &names {
            assert!(
                name == PROFILE_FILE || name == LAST_GOOD_FILE,
                "unerwartete Datei im Kalibrierordner: {name}"
            );
        }
        assert!(store.list_audio_files().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn t_cal_17_corrupt_main_falls_back_to_last_good() {
        let root = temp_root("lastgood");
        let store = CalibrationStore::new(root.clone());
        let profile = sample_profile();
        store.save(&profile).unwrap();
        fs::write(store.profile_path(), b"{ not json").unwrap();
        let outcome = store.load();
        assert_eq!(outcome.source, LoadSource::LastGood);
        assert_eq!(outcome.profile, Some(profile));
        assert_eq!(outcome.warning_code.as_deref(), Some("calib_invalid_json"));
        // no path leaks in the warning
        assert!(!outcome.warning.as_deref().unwrap_or("").contains(&root.to_string_lossy().to_string()));
        // last-good is invalid too -> defaults + warning, never silently "stored"
        fs::write(store.last_good_path(), b"{}").unwrap();
        let outcome = store.load();
        assert_eq!(outcome.source, LoadSource::DefaultAfterInvalid);
        assert!(outcome.profile.is_none());
        assert!(outcome.warning.is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn t_cal_04_failed_gate_is_never_written() {
        let root = temp_root("gate");
        let store = CalibrationStore::new(root.clone());
        let mut profile = sample_profile();
        profile.quality_gate.passed = false;
        let err = store.save(&profile).unwrap_err();
        assert_eq!(err.code, "calib_gate_not_passed");
        assert!(!store.profile_path().exists());
        assert!(!root.exists(), "store must not even create the directory");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_overwrites_atomically_and_delete_removes_files() {
        let root = temp_root("delete");
        let store = CalibrationStore::new(root.clone());
        let mut profile = sample_profile();
        store.save(&profile).unwrap();
        profile.updated_utc_ms += 1000;
        profile.vad.pause_ms = 300;
        store.save(&profile).unwrap();
        assert_eq!(store.load().profile.unwrap().vad.pause_ms, 300);
        assert!(store.delete_profile().unwrap());
        assert!(!store.profile_path().exists());
        assert!(!store.last_good_path().exists());
        assert!(!store.delete_profile().unwrap());
        // no temp files remain
        let leftovers: Vec<String> = fs::read_dir(&root)
            .map(|it| it.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn forbidden_field_on_disk_is_rejected_and_not_loaded() {
        let root = temp_root("forbidden");
        let store = CalibrationStore::new(root.clone());
        fs::create_dir_all(&root).unwrap();
        let mut value = serde_json::to_value(sample_profile()).unwrap();
        value["echo_mode"] = serde_json::json!("off");
        fs::write(store.profile_path(), value.to_string()).unwrap();
        let outcome = store.load();
        assert_eq!(outcome.source, LoadSource::DefaultAfterInvalid);
        assert_eq!(outcome.warning_code.as_deref(), Some("calib_forbidden_field"));
        assert!(outcome.profile.is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
