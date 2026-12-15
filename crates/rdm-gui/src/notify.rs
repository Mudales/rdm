//! System notifications for downloads that finish or fail. Downloads that
//! end within a couple of seconds of each other (a queue draining) share one
//! notification.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rdm_manager::{DownloadRecord, Manager, Status};
use tauri::{AppHandle, Manager as _};
use tauri_plugin_notification::NotificationExt;

const COMBINE_WINDOW: Duration = Duration::from_secs(2);

/// A download that ended, as far as its notification is concerned.
struct Ended {
    name: String,
    failed: bool,
    error: Option<String>,
}

#[derive(Default)]
pub struct Pending(Mutex<Vec<Ended>>);

/// Queues a finished download for notification.
pub fn push(app: &AppHandle, record: DownloadRecord) {
    let Some(pending) = app.try_state::<Pending>() else {
        return;
    };
    let first = {
        let mut list = pending.0.lock().unwrap_or_else(|e| e.into_inner());
        list.push(Ended {
            name: record.file_name,
            failed: record.status == Status::Failed,
            error: record.error,
        });
        list.len() == 1
    };
    if first {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(COMBINE_WINDOW).await;
            let done = match app.try_state::<Pending>() {
                Some(p) => std::mem::take(&mut *p.0.lock().unwrap_or_else(|e| e.into_inner())),
                None => return,
            };
            show(&app, &done);
        });
    }
}

fn show(app: &AppHandle, done: &[Ended]) {
    let enabled = app
        .try_state::<Arc<Manager>>()
        .is_some_and(|m| m.settings().notifications);
    // Someone looking at the window already sees the list change.
    let watching = app
        .get_webview_window("main")
        .is_some_and(|w| w.is_focused().unwrap_or(false));
    let Some((title, body)) = summary(done) else {
        return;
    };
    if enabled && !watching {
        let _ = app.notification().builder().title(title).body(body).show();
    }
}

/// The notification's title and text for downloads that just ended.
fn summary(done: &[Ended]) -> Option<(String, String)> {
    let failed = done.iter().filter(|r| r.failed).count();
    match done {
        [] => None,
        [r] if failed == 1 => Some((
            "Download failed".into(),
            match &r.error {
                Some(e) => format!("{}: {e}", r.name),
                None => r.name.clone(),
            },
        )),
        [r] => Some(("Download complete".into(), r.name.clone())),
        _ => {
            let title = if failed == 0 {
                format!("{} downloads complete", done.len())
            } else {
                format!("{} downloads finished, {failed} failed", done.len())
            };
            let mut names: Vec<&str> = done.iter().take(3).map(|r| r.name.as_str()).collect();
            if done.len() > 3 {
                names.push("…");
            }
            Some((title, names.join(", ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(name: &str, error: Option<&str>, failed: bool) -> Ended {
        Ended {
            name: name.into(),
            failed,
            error: error.map(Into::into),
        }
    }

    #[test]
    fn summaries() {
        assert_eq!(summary(&[]), None);
        let ok = || ended("a.zip", None, false);
        let bad = || ended("b.zip", Some("server returned HTTP 403"), true);
        assert_eq!(summary(&[ok()]).unwrap().1, "a.zip");
        assert_eq!(
            summary(&[bad()]).unwrap().1,
            "b.zip: server returned HTTP 403"
        );
        let many = [ok(), bad(), ok(), ok()];
        let (title, body) = summary(&many).unwrap();
        assert_eq!(title, "4 downloads finished, 1 failed");
        assert_eq!(body, "a.zip, b.zip, a.zip, …");
    }
}
