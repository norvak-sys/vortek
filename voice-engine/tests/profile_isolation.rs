//! Automated runs must never read or write the real user profile. On 2026-12-23 a
//! release test run stored a synthetic calibration in the owner's profile.

use ferrum_voice::calibration::store::{default_calibration_root, CalibrationStore};
use ferrum_voice::config::{default_runtime_dir, test_profile_root};
use std::path::{Path, PathBuf};

fn productive_dirs() -> Vec<PathBuf> {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let mut dirs = Vec::new();
    if let Some(home) = var("USERPROFILE").or_else(|| var("HOME")) {
        dirs.push(home.join(".ferrum"));
        dirs.push(home.join("AppData").join("Local").join("NORVAK"));
    }
    if let Some(local) = var("LOCALAPPDATA") {
        dirs.push(local.join("NORVAK"));
    }
    dirs
}

fn assert_isolated(path: &Path) {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase().replace('/', "\\");
    for productive in productive_dirs() {
        assert!(!lower(path).starts_with(&lower(&productive)), "{path:?} is inside {productive:?}");
    }
}

#[test]
fn test_binaries_get_an_isolated_profile_without_any_environment() {
    std::env::remove_var("FERRUM_TEST_PROFILE_ROOT");
    std::env::remove_var("FERRUM_CALIBRATION_DIR");
    std::env::remove_var("FERRUM_RUNTIME_DIR");
    let root = test_profile_root().expect("a cargo test binary must be recognised");
    let calibration = default_calibration_root().unwrap();
    assert!(calibration.starts_with(&root), "{calibration:?}");
    assert_isolated(&calibration);
    assert_isolated(&default_runtime_dir());
    CalibrationStore::default_store().expect("default store stays usable in tests");
}
