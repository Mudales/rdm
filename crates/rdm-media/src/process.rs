//! Starting helper programs (ffmpeg, yt-dlp, Deno, a virus scanner) out of
//! sight.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// `CREATE_NO_WINDOW`: Windows gives a console program started by a GUI app
/// a console window of its own, which flashes on screen for every run; this
/// flag runs it without one. Its own child processes (yt-dlp starting ffmpeg
/// or Deno) inherit that and stay hidden too.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Variables the AppImage launcher points into its own mount (a private
/// Python home, libraries). A program rdm starts would inherit them: the
/// system's Python then fails with "Failed to import encodings module".
const APPIMAGE_VARS: [&str; 4] = ["LD_LIBRARY_PATH", "PATH", "PYTHONHOME", "PYTHONPATH"];

/// The changes that remove the AppImage's own folders from those variables:
/// the new value, or `None` to unset it. Empty unless running from an AppImage.
fn appimage_env_fixes(
    appdir: Option<&Path>,
    get: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, Option<OsString>)> {
    let Some(appdir) = appdir else {
        return Vec::new();
    };
    APPIMAGE_VARS
        .into_iter()
        .filter_map(|name| {
            let value = get(name)?;
            let kept: Vec<PathBuf> = std::env::split_paths(&value)
                .filter(|p| !p.starts_with(appdir))
                .collect();
            let fixed = if kept.is_empty() {
                None
            } else {
                std::env::join_paths(kept).ok()
            };
            (fixed.as_ref() != Some(&value)).then_some((name, fixed))
        })
        .collect()
}

fn appimage_env() -> Vec<(&'static str, Option<OsString>)> {
    let appdir = std::env::var_os("APPDIR").filter(|_| cfg!(target_os = "linux"));
    appimage_env_fixes(appdir.as_deref().map(Path::new), |n| std::env::var_os(n))
}

/// A command for a helper program that runs in the background, without a
/// console window on Windows. Use it for every program rdm starts on its
/// own.
pub fn background_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    #[allow(unused_mut)] // only changed on Windows
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    for (name, value) in appimage_env() {
        match value {
            Some(v) => cmd.env(name, v),
            None => cmd.env_remove(name),
        };
    }
    cmd
}

/// [`background_command`] for a synchronous [`std::process::Command`].
pub fn background_std_command(program: impl AsRef<OsStr>) -> std::process::Command {
    #[allow(unused_mut)] // only changed on Windows
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    for (name, value) in appimage_env() {
        match value {
            Some(v) => cmd.env(name, v),
            None => cmd.env_remove(name),
        };
    }
    cmd
}

/// Removes macOS's quarantine flag from `path` and everything in it; a no-op
/// elsewhere. rdm inherits the flag from whatever started it (a browser), and
/// Gatekeeper refuses to run unsigned programs that carry it. Only call this
/// on files whose checksum or signature rdm has just verified.
pub fn clear_quarantine(path: &Path) {
    if cfg!(target_os = "macos") {
        // Best effort: it also fails harmlessly when there is no flag.
        let _ = background_std_command("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(path)
            .output();
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn appimage_folders_are_removed_from_the_environment() {
        let appdir = Path::new("/tmp/.mount_rdm.X");
        // The list separator differs by platform, so build the lists with it.
        let list = |parts: &[&str]| std::env::join_paths(parts).unwrap();
        let env = |name: &str| -> Option<OsString> {
            Some(match name {
                "PYTHONHOME" => "/tmp/.mount_rdm.X/usr/".into(),
                "PYTHONPATH" => "/tmp/.mount_rdm.X/usr/share/pyshared/".into(),
                "LD_LIBRARY_PATH" => list(&["/tmp/.mount_rdm.X/usr/lib/", "/opt/lib"]),
                "PATH" => list(&["/usr/bin", "/bin"]),
                _ => return None,
            })
        };
        let fixes = appimage_env_fixes(Some(appdir), env);
        assert_eq!(
            fixes,
            vec![
                ("LD_LIBRARY_PATH", Some(list(&["/opt/lib"]))),
                ("PYTHONHOME", None),
                ("PYTHONPATH", None),
            ],
            "PATH had nothing of the AppImage's, so it is left alone"
        );
        assert!(appimage_env_fixes(None, env).is_empty());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn quarantine_is_cleared_in_subfolders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub/tool");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"x").unwrap();
        let xattr = |args: &[&str]| {
            background_std_command("/usr/bin/xattr")
                .args(args)
                .arg(&file)
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(xattr(&["-w", "com.apple.quarantine", "0081;0;test;"]));
        clear_quarantine(dir.path());
        assert!(!xattr(&["-p", "com.apple.quarantine"]));
    }
}
