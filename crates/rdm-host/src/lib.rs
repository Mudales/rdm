//! `rdm-host` library: identifiers shared with the extension and the
//! per-browser native messaging manifest installer. The `rdm-host` binary
//! (the host itself) and the app's Settings both use it.

pub mod install;

/// Native messaging host name, as referenced by the extension.
pub const HOST_NAME: &str = "dev.rdm.host";

/// Chrome-family extension IDs allowed to talk to the host. The first is
/// the development ID fixed by the `key` in `extension/manifest.json`; a
/// store listing gets its own ID, which is added here.
pub const CHROME_EXTENSION_IDS: &[&str] = &["dacdblamhhaedfahmbcllbpgjejdaddi"];

/// Firefox add-on ID (`browser_specific_settings.gecko.id`).
pub const FIREFOX_EXTENSION_ID: &str = "rdm@rdm.dev";

/// Overrides the app executable the host launches (tests, development).
pub const APP_ENV: &str = "RDM_APP";

/// The macOS `.app` bundle that holds `exe` (`X.app/Contents/MacOS/exe`).
pub fn app_bundle(exe: &std::path::Path) -> Option<&std::path::Path> {
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension()? == "app" && exe.starts_with(bundle.join("Contents/MacOS")))
        .then_some(bundle)
}

#[cfg(test)]
mod tests {
    use super::app_bundle;
    use std::path::Path;

    #[test]
    fn finds_the_bundle_only_for_a_bundled_program() {
        let exe = Path::new("/Applications/rdm.app/Contents/MacOS/rdm-gui");
        assert_eq!(app_bundle(exe), Some(Path::new("/Applications/rdm.app")));
        assert_eq!(app_bundle(Path::new("/src/target/debug/rdm-gui")), None);
        assert_eq!(app_bundle(Path::new("/x.app/rdm-gui")), None);
    }
}
