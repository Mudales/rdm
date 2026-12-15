//! The download manager: owns the engine, the store and all download state.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rdm_core::{
    Destination, DownloadControl, DownloadHandle, DownloadSpec, Engine, EngineConfig, Event,
    Outcome, Progress, Request, State as CoreState,
};
use rdm_media::{
    Ffmpeg, FfmpegConfig, FfmpegSource, MediaControl, MediaEngine, MediaEvent, MediaHandle,
    MediaJob, MediaOutcome, MediaProgress, OutputFormat, SiteInfo, ToolSource, YtDlp,
};
use serde::Serialize;
use tokio::runtime::Handle as Runtime;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::antivirus;
use crate::capture::{self, MAX_SKIPPED, SkippedType};
use crate::checksum::{self, Algorithm, Checksum};
use crate::error::{Error, Result, error_chain};
use crate::model::{
    DownloadRecord, Id, LiveProgress, ManagerEvent, NewDownload, ProbeResult, QueueState,
    StartMode, Status, StreamChoice,
};
use crate::schedule;
use crate::settings::WhenDone;
use crate::settings::{MAIN_QUEUE, Settings};
use crate::store::Store;
use crate::transfer::{self, ExportFormat, ImportReport};

const DATABASE_FILE: &str = "rdm.sqlite3";
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
/// Running downloads' byte counts are written to the database this often
/// (in progress ticks), so the list is roughly right after a crash. The
/// authoritative resume state is the `.rdm` sidecar either way.
const PERSIST_EVERY_TICKS: u32 = 20;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const EVENT_CAPACITY: usize = 1024;

/// The download manager. Create with [`Manager::open`] inside a Tokio
/// runtime; after that every method may be called from any thread.
pub struct Manager {
    inner: Arc<Inner>,
    ticker: JoinHandle<()>,
}

impl std::fmt::Debug for Manager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Manager").finish_non_exhaustive()
    }
}

struct Inner {
    engine: Engine,
    media: MediaEngine,
    tools_dir: PathBuf,
    store: Store,
    runtime: Runtime,
    events: broadcast::Sender<ManagerEvent>,
    state: Mutex<State>,
    /// Pages yt-dlp read recently: the qualities offered in the browser
    /// are shown again in the Add dialog without reading the page twice.
    site_cache: Mutex<Vec<(Instant, String, SiteInfo)>>,
}

/// How long a page read by yt-dlp is reused.
const SITE_CACHE_FOR: Duration = Duration::from_secs(5 * 60);
const SITE_CACHE_ENTRIES: usize = 16;

struct State {
    settings: Settings,
    records: BTreeMap<Id, DownloadRecord>,
    active: HashMap<Id, Active>,
    /// Queues currently allowed to start downloads. Not persisted: queues
    /// start stopped when the app starts.
    running_queues: HashSet<u32>,
    /// Cookies are secrets, so they live in memory only.
    cookies: HashMap<Id, String>,
    next_position: i64,
    /// Running queues that have started work since they were started; when
    /// one runs dry its `when_done` action fires.
    busy_queues: HashSet<u32>,
    /// Wall-clock time of the last schedule check.
    last_schedule_check: jiff::Zoned,
    /// File types the browser downloaded without rdm, most recent first.
    skipped: Vec<SkippedType>,
    /// A download whose link expired, and until when (unix seconds) the
    /// next captured download of the same file replaces its link.
    awaiting_refresh: Option<(Id, i64)>,
}

/// How long rdm waits for the user to start the download again.
const REFRESH_WAIT_SECS: i64 = 10 * 60;

/// Settings-table key of the skipped file types.
const SKIPPED_KEY: &str = "capture_skipped";

/// Schedule checks happen this often (in progress ticks).
const SCHEDULE_EVERY_TICKS: u32 = 10;

struct Active {
    control: RunControl,
    progress: Option<LiveProgress>,
    then: AfterStop,
}

/// Control for either kind of running download.
enum RunControl {
    File(DownloadControl),
    Stream(MediaControl),
}

impl RunControl {
    fn stop(&self) {
        match self {
            RunControl::File(c) => c.stop(),
            RunControl::Stream(c) => c.stop(),
        }
    }

    fn cancel(&self) {
        match self {
            RunControl::File(c) => c.cancel(),
            RunControl::Stream(c) => c.cancel(),
        }
    }
}

/// How a running download ended, for either kind.
enum Finished {
    Completed { size: u64, path: Option<PathBuf> },
    Stopped { downloaded: Option<u64> },
    Cancelled,
    Failed(String),
}

/// Where ffmpeg stands, for the settings screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegStatus {
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    /// A static build rdm can download on this platform (after consent).
    pub download: Option<FfmpegSource>,
    /// How to install it otherwise.
    pub hint: String,
}

/// yt-dlp and Deno: where they are, and whether rdm can download them.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebVideoStatus {
    pub ytdlp: ToolState,
    pub deno: ToolState,
    /// What "Download" would fetch (after consent); empty when rdm cannot
    /// download them for this system.
    pub downloads: Vec<ToolSource>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolState {
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    /// rdm's own copy (rdm updates it); otherwise installed by the user.
    pub managed: bool,
}

/// Settings-table key of the last automatic yt-dlp update check.
const YTDLP_CHECKED_KEY: &str = "ytdlp_checked";
/// Automatic yt-dlp updates are checked this often.
const YTDLP_CHECK_EVERY: i64 = 7 * 24 * 60 * 60;

/// What to do once a running download's task ends because we stopped it.
#[derive(Debug, Clone, Copy)]
enum AfterStop {
    Stopped,
    /// Its queue was stopped: put it back in line.
    Queued,
    Remove {
        delete_file: bool,
    },
}

impl Manager {
    /// Opens (or creates) the database in `data_dir` and restores state.
    /// Downloads that were running when the app last exited become
    /// `Stopped`; nothing starts automatically.
    pub async fn open(data_dir: &Path, engine_config: EngineConfig) -> Result<Self> {
        Self::open_with(data_dir, engine_config, FfmpegConfig::Auto).await
    }

    /// Like [`open`](Self::open), choosing how ffmpeg is found (tests use
    /// [`FfmpegConfig::Disabled`]).
    pub async fn open_with(
        data_dir: &Path,
        engine_config: EngineConfig,
        ffmpeg: FfmpegConfig,
    ) -> Result<Self> {
        let ytdlp = YtDlp::new(Some(data_dir.join("tools")));
        Self::open_with_tools(data_dir, engine_config, ffmpeg, ytdlp).await
    }

    /// Like [`open_with`](Self::open_with), with an explicit yt-dlp (tests
    /// pass a fake one, or [`YtDlp::disabled`]).
    pub async fn open_with_tools(
        data_dir: &Path,
        engine_config: EngineConfig,
        ffmpeg: FfmpegConfig,
        ytdlp: YtDlp,
    ) -> Result<Self> {
        let runtime = Runtime::try_current().map_err(|_| rdm_core::Error::NoRuntime)?;
        std::fs::create_dir_all(data_dir).map_err(Error::io(data_dir))?;
        let store = Store::open(&data_dir.join(DATABASE_FILE))?;

        let settings = match store.load_settings()? {
            Some(s) => s.validated().unwrap_or_else(|e| {
                tracing::warn!("stored settings are invalid ({e}); using defaults");
                Settings::default()
            }),
            None => {
                let s = Settings::default();
                store.save_settings(&s)?;
                s
            }
        };

        let mut records = BTreeMap::new();
        let mut next_position = 0;
        for mut r in store.load_downloads()? {
            let before = r.clone();
            if r.status == Status::Downloading {
                r.status = Status::Stopped;
            }
            if !r.is_finished()
                && let Ok(Some(partial)) = rdm_core::inspect_partial(&r.path())
            {
                r.downloaded = partial.downloaded;
            }
            if r != before {
                store.update(&r)?;
            }
            next_position = next_position.max(r.position + 1);
            records.insert(r.id, r);
        }

        // Only a convenience list: start empty if it cannot be read.
        let skipped = store
            .load_value(SKIPPED_KEY)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();

        let engine = Engine::new(EngineConfig {
            global_speed_limit: settings.global_speed_limit.and_then(NonZeroU64::new),
            ..engine_config
        });
        let tools_dir = data_dir.join("tools");
        let media = MediaEngine::new(engine.clone(), Ffmpeg::new(ffmpeg, Some(tools_dir.clone())))
            .with_ytdlp(ytdlp);
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let inner = Arc::new(Inner {
            engine,
            media,
            tools_dir,
            store,
            runtime: runtime.clone(),
            events,
            state: Mutex::new(State {
                settings,
                records,
                active: HashMap::new(),
                running_queues: HashSet::new(),
                cookies: HashMap::new(),
                next_position,
                busy_queues: HashSet::new(),
                last_schedule_check: jiff::Zoned::now(),
                skipped,
                awaiting_refresh: None,
            }),
            site_cache: Mutex::new(Vec::new()),
        });
        let ticker = runtime.spawn(ticker(Arc::downgrade(&inner)));
        Ok(Self { inner, ticker })
    }

    /// Change notifications. Slow receivers skip events (`Lagged`) rather
    /// than slow downloads down; re-read with [`list`](Self::list) then.
    pub fn subscribe(&self) -> broadcast::Receiver<ManagerEvent> {
        self.inner.events.subscribe()
    }

    /// All downloads in list order.
    pub fn list(&self) -> Vec<DownloadRecord> {
        let st = self.inner.state();
        let mut v: Vec<_> = st.records.values().cloned().collect();
        v.sort_by_key(|r| r.position);
        v
    }

    pub fn get(&self, id: Id) -> Option<DownloadRecord> {
        self.inner.state().records.get(&id).cloned()
    }

    /// Latest progress of the running downloads.
    pub fn progress(&self) -> Vec<LiveProgress> {
        let st = self.inner.state();
        live_progress(&st)
    }

    pub fn settings(&self) -> Settings {
        self.inner.state().settings.clone()
    }

    /// Validates, saves and applies new settings. Downloads in a removed
    /// queue move to the main queue; downloads in a removed category lose
    /// their category (their folder does not change).
    pub fn update_settings(&self, settings: Settings) -> Result<Settings> {
        let settings = settings.validated().map_err(Error::InvalidSettings)?;
        let inner = &self.inner;
        inner.store.save_settings(&settings)?;
        inner
            .engine
            .set_global_speed_limit(settings.global_speed_limit.and_then(NonZeroU64::new));

        let mut guard = inner.state();
        let st = &mut *guard;
        st.settings = settings.clone();
        st.running_queues.retain(|q| settings.queue(*q).is_some());
        let mut changed = Vec::new();
        for r in st.records.values_mut() {
            let mut dirty = false;
            if settings.queue(r.queue_id).is_none() {
                r.queue_id = MAIN_QUEUE;
                dirty = true;
            }
            if r.category_id
                .is_some_and(|c| settings.category(c).is_none())
            {
                r.category_id = None;
                dirty = true;
            }
            if dirty {
                inner.save(r);
                changed.push(r.clone());
            }
        }
        inner.schedule(st);
        let queues = queue_states(st);
        drop(guard);

        for r in changed {
            inner.emit(ManagerEvent::Updated(r));
        }
        inner.emit(ManagerEvent::Settings(Box::new(settings.clone())));
        inner.emit(ManagerEvent::Queues(queues));
        Ok(settings)
    }

    /// File types the browser downloaded without rdm, most recent first,
    /// minus the ones the user dismissed or has since selected.
    pub fn skipped_types(&self) -> Vec<SkippedType> {
        let st = self.inner.state();
        st.skipped
            .iter()
            .filter(|s| !s.ignored && !captures_extension(&st.settings, &s.extension))
            .cloned()
            .collect()
    }

    /// Records that the browser downloaded a file of this type itself
    /// because it is not in the capture list.
    pub fn note_skipped(&self, extension: &str) -> Result<()> {
        let ext = extension
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        let plausible = (1..=12).contains(&ext.len())
            && ext
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !plausible {
            return Ok(());
        }
        let mut st = self.inner.state();
        if captures_extension(&st.settings, &ext) {
            return Ok(());
        }
        let mut entry = match st.skipped.iter().position(|s| s.extension == ext) {
            Some(i) => st.skipped.remove(i),
            None => SkippedType {
                extension: ext,
                count: 0,
                last_seen: 0,
                ignored: false,
            },
        };
        entry.count = entry.count.saturating_add(1);
        entry.last_seen = now();
        st.skipped.insert(0, entry);
        st.skipped.truncate(MAX_SKIPPED);
        self.save_skipped(&st.skipped)
    }

    /// Stops offering a skipped file type.
    pub fn ignore_skipped(&self, extension: &str) -> Result<()> {
        let mut st = self.inner.state();
        let ext = extension.to_ascii_lowercase();
        for s in st.skipped.iter_mut().filter(|s| s.extension == ext) {
            s.ignored = true;
        }
        self.save_skipped(&st.skipped)
    }

    fn save_skipped(&self, skipped: &[SkippedType]) -> Result<()> {
        let json = serde_json::to_string(skipped).map_err(|e| Error::Corrupt(e.to_string()))?;
        self.inner.store.save_value(SKIPPED_KEY, &json)
    }

    /// A value the front end keeps between runs (e.g. which browser
    /// extensions have connected). Stored with the settings, under `ui.`.
    pub fn ui_value(&self, key: &str) -> Option<String> {
        self.inner
            .store
            .load_value(&format!("ui.{key}"))
            .unwrap_or_else(|e| {
                tracing::warn!("cannot read {key}: {e}");
                None
            })
    }

    pub fn set_ui_value(&self, key: &str, value: &str) -> Result<()> {
        self.inner.store.save_value(&format!("ui.{key}"), value)
    }

    /// Takes over (or stops taking over) downloads from `host` and its
    /// subdomains.
    pub fn set_site_capture(&self, host: &str, capture: bool) -> Result<Settings> {
        let host = capture::site_host(host);
        if host.is_empty() {
            return Err(Error::InvalidSettings("no site given".into()));
        }
        let mut settings = self.settings();
        let captured = settings.capture.captures_site(&host);
        let sites = &mut settings.capture.excluded_sites;
        if capture {
            // Also lift an exclusion of a parent domain, or the site would
            // stay excluded.
            sites.retain(|s| !(host == *s || host.ends_with(&format!(".{s}"))));
        } else if captured {
            sites.push(host);
        }
        self.update_settings(settings)
    }

    pub fn queues(&self) -> Vec<QueueState> {
        queue_states(&self.inner.state())
    }

    /// Asks the server about a URL and suggests a file name (unique in its
    /// folder), category and folder, without adding anything.
    pub async fn probe(&self, new: &NewDownload) -> Result<ProbeResult> {
        let request = {
            let st = self.inner.state();
            build_request(
                &st.settings,
                &new.url,
                new.referer.as_deref(),
                new.user_agent.as_deref(),
                new.cookies.as_deref(),
            )?
        };
        if new.stream.as_ref().is_some_and(|s| s.site) {
            return self.probe_site(new, request).await;
        }
        if rdm_media::looks_like_stream(&new.url, None) {
            return self.probe_stream(new, request).await;
        }
        let info = match self.inner.engine.probe(&request).await {
            Ok(info) => info,
            // Some sites refuse anything but a browser; yt-dlp knows how
            // to read them.
            Err(e) if self.web_video_available() && looks_like_page(&new.url) => {
                return self.probe_site(new, request).await.map_err(|site_err| {
                    tracing::debug!("yt-dlp could not read the page either: {site_err}");
                    e.into()
                });
            }
            Err(e) => return Err(e.into()),
        };
        if rdm_media::looks_like_stream(info.final_url.as_str(), info.content_type.as_deref()) {
            return self.probe_stream(new, request).await;
        }
        let page = is_html(info.content_type.as_deref());
        if page && self.web_video_available() {
            return self.probe_site(new, request).await;
        }
        let st = self.inner.state();
        let name = new
            .file_name
            .as_deref()
            .map(rdm_core::sanitize_filename)
            .unwrap_or_else(|| info.filename.clone());
        let duplicate = find_duplicate(&st, &new.url, Some(&name), info.size).cloned();
        let (file_name, category_id, directory) = placement(&st, new, &name);
        Ok(ProbeResult {
            url: info.url.to_string(),
            final_url: info.final_url.to_string(),
            file_name,
            size: info.size,
            resumable: info.resumable,
            content_type: info.content_type,
            category_id,
            directory,
            stream: None,
            site: None,
            page,
            duplicate,
            server_checksum: info.digest.map(|d| format!("{}:{}", d.algorithm, d.hex)),
        })
    }

    /// Whether web pages are handed to yt-dlp (it is installed and turned on).
    fn web_video_available(&self) -> bool {
        self.settings().web_video.enabled && self.inner.media.ytdlp().locate().is_some()
    }

    /// Reads a web page with yt-dlp: its video's qualities, or a playlist.
    async fn probe_site(&self, new: &NewDownload, request: Request) -> Result<ProbeResult> {
        let info = self.inspect_site(&request).await?;
        let mut named = new.clone();
        named.title = Some(info.title.clone());
        let format = new.stream.as_ref().map(|c| c.format).unwrap_or_default();
        let audio_only = new
            .stream
            .as_ref()
            .and_then(|c| c.variant.as_deref())
            .and_then(|v| info.choices.iter().find(|c| c.id == v))
            .is_some_and(|c| c.audio_only);
        let name = site_file_name(&named, format, audio_only);
        let st = self.inner.state();
        let duplicate = find_duplicate(&st, &new.url, None, None).cloned();
        let (file_name, category_id, directory) = placement(&st, new, &name);
        Ok(ProbeResult {
            url: request.url.to_string(),
            final_url: info.page_url.clone(),
            file_name,
            size: info.best().and_then(|c| c.size),
            resumable: true,
            content_type: Some("text/html".into()),
            category_id,
            directory,
            stream: None,
            page: true,
            site: Some(info),
            duplicate,
            server_checksum: None,
        })
    }

    /// yt-dlp's reading of a page, reused for a few minutes.
    async fn inspect_site(&self, request: &Request) -> Result<SiteInfo> {
        let key = request.url.to_string();
        {
            let mut cache = self
                .inner
                .site_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.retain(|(at, _, _)| at.elapsed() < SITE_CACHE_FOR);
            if let Some((_, _, info)) = cache.iter().find(|(_, url, _)| *url == key) {
                return Ok(info.clone());
            }
        }
        let info = self.inner.media.inspect_site(request).await?;
        let mut cache = self
            .inner
            .site_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.retain(|(_, url, _)| *url != key);
        if cache.len() >= SITE_CACHE_ENTRIES {
            cache.remove(0);
        }
        cache.push((Instant::now(), key, info.clone()));
        Ok(info)
    }

    async fn probe_stream(&self, new: &NewDownload, request: Request) -> Result<ProbeResult> {
        let manifest = self.inner.media.inspect(&request).await?;
        if let Some(p) = &manifest.protection {
            return Err(rdm_media::Error::Protected(p.clone()).into());
        }
        if manifest.live {
            return Err(rdm_media::Error::Live.into());
        }
        let format = new.stream.as_ref().map(|c| c.format).unwrap_or_default();
        let name = stream_file_name(new, format);
        let st = self.inner.state();
        let duplicate = find_duplicate(&st, &new.url, None, None).cloned();
        let (file_name, category_id, directory) = placement(&st, new, &name);
        Ok(ProbeResult {
            url: request.url.to_string(),
            final_url: manifest.url.clone(),
            file_name,
            size: None,
            resumable: true,
            content_type: Some(match manifest.kind {
                rdm_media::StreamKind::Hls => "application/vnd.apple.mpegurl".into(),
                rdm_media::StreamKind::Dash => "application/dash+xml".into(),
            }),
            category_id,
            directory,
            stream: Some(manifest),
            site: None,
            page: false,
            duplicate,
            server_checksum: None,
        })
    }

    /// ffmpeg's location and version, and whether rdm can download it.
    pub async fn ffmpeg_status(&self) -> FfmpegStatus {
        let path = self.inner.media.ffmpeg().locate();
        let version = match &path {
            Some(p) => Ffmpeg::version(p).await.ok(),
            None => None,
        };
        FfmpegStatus {
            path,
            version,
            download: rdm_media::ffmpeg_source(),
            hint: rdm_media::install_hint().into(),
        }
    }

    /// Downloads a static ffmpeg build into rdm's tools folder. Only call
    /// this after the user agreed (the UI shows the source and license).
    pub async fn install_ffmpeg(&self) -> Result<FfmpegStatus> {
        rdm_media::install_ffmpeg(&self.inner.engine, &self.inner.tools_dir).await?;
        Ok(self.ffmpeg_status().await)
    }

    /// yt-dlp's and Deno's locations and versions.
    pub async fn web_video_status(&self) -> WebVideoStatus {
        let tools = self.inner.media.ytdlp();
        let state = |path: Option<PathBuf>| async {
            let version = match &path {
                Some(p) => YtDlp::version(p).await.ok(),
                None => None,
            };
            let managed = path.as_deref().is_some_and(|p| tools.is_managed(p));
            ToolState {
                path,
                version,
                managed,
            }
        };
        let ytdlp = state(tools.locate()).await;
        let deno = state(tools.locate_deno()).await;
        let downloads = [rdm_media::ytdlp_source(), rdm_media::deno_source()]
            .into_iter()
            .flatten()
            .collect();
        WebVideoStatus {
            ytdlp,
            deno,
            downloads,
        }
    }

    /// Downloads whichever of yt-dlp and Deno is missing into rdm's tools
    /// folder. Only call this after the user agreed (the UI shows the
    /// sources and licenses).
    pub async fn install_web_video(&self) -> Result<WebVideoStatus> {
        let tools_dir = &self.inner.tools_dir;
        if self.inner.media.ytdlp().locate().is_none() {
            let source = rdm_media::ytdlp_source().ok_or_else(|| {
                rdm_media::Error::Unsupported("rdm cannot download yt-dlp for this system".into())
            })?;
            rdm_media::install_tool(&self.inner.engine, tools_dir, &source, "yt-dlp").await?;
        }
        if self.inner.media.ytdlp().locate_deno().is_none()
            && let Some(deno) = rdm_media::deno_source()
        {
            rdm_media::install_tool(&self.inner.engine, tools_dir, &deno, "deno").await?;
        }
        self.inner
            .store
            .save_value(YTDLP_CHECKED_KEY, &now().to_string())?;
        Ok(self.web_video_status().await)
    }

    /// Replaces rdm's own yt-dlp with the newest release when it is older.
    /// Returns the new version, or `None` when it was already current (or
    /// yt-dlp is not rdm's own copy, which its installer updates).
    pub async fn update_web_video(&self) -> Result<Option<String>> {
        let tools = self.inner.media.ytdlp();
        let Some(path) = tools.managed_ytdlp() else {
            return Ok(None);
        };
        let installed = YtDlp::version(&path).await.ok();
        let latest = rdm_media::latest_release(&self.inner.engine, "yt-dlp/yt-dlp").await?;
        self.inner
            .store
            .save_value(YTDLP_CHECKED_KEY, &now().to_string())?;
        if installed.as_deref() == Some(latest.as_str()) {
            return Ok(None);
        }
        let source = rdm_media::ytdlp_source().ok_or_else(|| {
            rdm_media::Error::Unsupported("rdm cannot download yt-dlp for this system".into())
        })?;
        let tag =
            rdm_media::install_tool(&self.inner.engine, &self.inner.tools_dir, &source, "yt-dlp")
                .await?;
        Ok(Some(tag))
    }

    /// The weekly automatic update, when it is turned on and due.
    pub async fn update_web_video_if_due(&self) -> Result<Option<String>> {
        if !self.settings().web_video.auto_update {
            return Ok(None);
        }
        let last: i64 = self
            .inner
            .store
            .load_value(YTDLP_CHECKED_KEY)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if now() - last < YTDLP_CHECK_EVERY {
            return Ok(None);
        }
        self.update_web_video().await
    }

    /// Adds a download. Without a `file_name` the URL is probed first to get
    /// the server's name for it.
    pub async fn add(&self, mut new: NewDownload) -> Result<DownloadRecord> {
        if new.stream.is_none() && rdm_media::looks_like_stream(&new.url, None) {
            new.stream = Some(StreamChoice::default());
        }
        let checksum = new
            .checksum
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| Checksum::parse(c).ok_or_else(|| Error::InvalidChecksum(c.to_owned())))
            .transpose()?;
        if !new.allow_duplicate
            && let Some(dup) = find_duplicate(&self.inner.state(), &new.url, None, None)
        {
            return Err(Error::Duplicate(Box::new(dup.clone())));
        }
        let (name, size) = match (&new.file_name, &new.stream) {
            (Some(name), _) => (rdm_core::sanitize_filename(name), None),
            // Videos on web pages are named from the title; yt-dlp reads
            // the page again when the download starts.
            (None, Some(choice)) if choice.site => {
                (site_file_name(&new, choice.format, false), None)
            }
            // Streams are named from the page title; the playlist is read
            // when the download starts.
            (None, Some(choice)) => (stream_file_name(&new, choice.format), None),
            (None, None) => {
                let p = self.probe(&new).await?;
                if p.site.as_ref().is_some_and(|s| !s.entries.is_empty()) {
                    return Err(Error::Media(rdm_media::Error::Unsupported(
                        "this page is a playlist; add its videos instead".into(),
                    )));
                }
                // A web page is not the download: without yt-dlp there is
                // nothing to save but the page's HTML.
                if p.page && p.site.is_none() {
                    return Err(Error::Media(rdm_media::Error::YtDlpMissing));
                }
                if p.site.is_some() {
                    new.stream = Some(StreamChoice {
                        site: true,
                        ..StreamChoice::default()
                    });
                } else if p.stream.is_some() {
                    new.stream = Some(StreamChoice::default());
                }
                (p.file_name, p.size)
            }
        };
        Request::new(&new.url)?; // validate before storing

        let inner = &self.inner;
        let mut guard = inner.state();
        let st = &mut *guard;
        if !new.allow_duplicate
            && let Some(dup) = find_duplicate(st, &new.url, Some(&name), size)
        {
            return Err(Error::Duplicate(Box::new(dup.clone())));
        }
        let (file_name, category_id, directory) = placement(st, &new, &name);
        let queue_id = new
            .queue_id
            .filter(|q| st.settings.queue(*q).is_some())
            .unwrap_or(MAIN_QUEUE);
        let mut record = DownloadRecord {
            id: 0,
            url: new.url.clone(),
            file_name,
            directory,
            category_id,
            queue_id,
            status: match new.start {
                StartMode::Queue => Status::Queued,
                StartMode::Now | StartMode::Paused => Status::Stopped,
            },
            error: None,
            size,
            downloaded: 0,
            resumable: None,
            referer: new.referer.clone(),
            user_agent: new.user_agent.clone(),
            connections: new.connections,
            speed_limit: new.speed_limit.filter(|l| *l > 0),
            added_at: now(),
            completed_at: None,
            position: st.next_position,
            stream: new.stream.clone(),
            checksum: checksum.map(|c| c.to_string()),
            checksum_ok: None,
            scan: None,
        };
        record.id = inner.store.insert(&record)?;
        st.next_position += 1;
        if let Some(c) = new.cookies.filter(|c| !c.trim().is_empty()) {
            st.cookies.insert(record.id, c);
        }
        st.records.insert(record.id, record.clone());
        inner.emit(ManagerEvent::Added(record.clone()));

        match new.start {
            StartMode::Now => inner.start_or_fail(st, record.id),
            StartMode::Queue => inner.schedule(st),
            StartMode::Paused => {}
        }
        let queues = queue_states(st);
        let record = st.records.get(&record.id).cloned().unwrap_or(record);
        drop(guard);
        inner.emit(ManagerEvent::Queues(queues));
        Ok(record)
    }

    /// Waits for a fresh link to this download (its old one expired): the
    /// next download of a file with the same name that the browser hands to
    /// rdm replaces the link and resumes. Returns the page the download came
    /// from, for the caller to open.
    pub fn await_refresh(&self, id: Id) -> Result<Option<String>> {
        let mut st = self.inner.state();
        let r = st.records.get(&id).ok_or(Error::NotFound(id))?;
        if r.status == Status::Completed || r.stream.is_some() {
            return Err(Error::NotRefreshable);
        }
        let page = r.referer.clone();
        let name = r.file_name.clone();
        st.awaiting_refresh = Some((id, now() + REFRESH_WAIT_SECS));
        drop(st);
        self.notice(format!(
            "Waiting for a new link to “{name}”: start that download again in the browser."
        ));
        Ok(page)
    }

    /// If a download is waiting for a fresh link and `new` is the same file,
    /// gives it `new`'s link and resumes it. Returns its id.
    // shortcut: matches by file name only, so an unrelated file with the
    // same name captured within the wait is taken for it.
    pub fn apply_refresh(&self, new: &NewDownload) -> Result<Option<Id>> {
        let mut guard = self.inner.state();
        let st = &mut *guard;
        let Some((id, until)) = st.awaiting_refresh else {
            return Ok(None);
        };
        if until < now() || !st.records.contains_key(&id) {
            st.awaiting_refresh = None;
            return Ok(None);
        }
        let name = new
            .file_name
            .as_deref()
            .map(rdm_core::sanitize_filename)
            .or_else(|| transfer::name_from_url(&new.url));
        let r = st.records.get_mut(&id).ok_or(Error::NotFound(id))?;
        if name.is_none_or(|n| !n.eq_ignore_ascii_case(&r.file_name)) {
            return Ok(None);
        }
        Request::new(&new.url)?; // validate before storing
        r.url = new.url.clone();
        if new.referer.is_some() {
            r.referer = new.referer.clone();
        }
        if new.user_agent.is_some() {
            r.user_agent = new.user_agent.clone();
        }
        r.error = None;
        self.inner.save(r);
        let record = r.clone();
        match new.cookies.clone().filter(|c| !c.trim().is_empty()) {
            Some(c) => st.cookies.insert(id, c),
            None => st.cookies.remove(&id),
        };
        st.awaiting_refresh = None;
        self.inner.emit(ManagerEvent::Updated(record));
        self.inner.start_locked(st, id)?;
        Ok(Some(id))
    }

    /// Starts (or resumes, or retries) a download now, regardless of its
    /// queue's limit. Completed downloads are left alone.
    pub fn start(&self, id: Id) -> Result<()> {
        let mut guard = self.inner.state();
        let result = self.inner.start_locked(&mut guard, id);
        let queues = queue_states(&guard);
        drop(guard);
        self.inner.emit(ManagerEvent::Queues(queues));
        result
    }

    /// Stops a download, keeping its progress.
    pub fn stop(&self, id: Id) -> Result<()> {
        let inner = &self.inner;
        let mut guard = inner.state();
        let st = &mut *guard;
        if let Some(a) = st.active.get_mut(&id) {
            a.then = AfterStop::Stopped;
            a.control.stop();
            return Ok(());
        }
        let r = st.records.get_mut(&id).ok_or(Error::NotFound(id))?;
        if r.status == Status::Queued {
            r.status = Status::Stopped;
            inner.save(r);
            let r = r.clone();
            let queues = queue_states(st);
            drop(guard);
            inner.emit(ManagerEvent::Updated(r));
            inner.emit(ManagerEvent::Queues(queues));
        }
        Ok(())
    }

    /// Puts a download in line in its queue.
    pub fn enqueue(&self, id: Id) -> Result<()> {
        let inner = &self.inner;
        let mut guard = inner.state();
        let st = &mut *guard;
        if st.active.contains_key(&id) {
            return Ok(());
        }
        let r = st.records.get_mut(&id).ok_or(Error::NotFound(id))?;
        if r.status != Status::Completed && r.status != Status::Queued {
            r.status = Status::Queued;
            inner.save(r);
            inner.emit(ManagerEvent::Updated(r.clone()));
        }
        inner.schedule(st);
        let queues = queue_states(st);
        drop(guard);
        inner.emit(ManagerEvent::Queues(queues));
        Ok(())
    }

    /// Moves a download to another queue.
    pub fn move_to_queue(&self, id: Id, queue_id: u32) -> Result<()> {
        let inner = &self.inner;
        let mut guard = inner.state();
        let st = &mut *guard;
        if st.settings.queue(queue_id).is_none() {
            return Err(Error::QueueNotFound(queue_id));
        }
        let r = st.records.get_mut(&id).ok_or(Error::NotFound(id))?;
        r.queue_id = queue_id;
        inner.save(r);
        inner.emit(ManagerEvent::Updated(r.clone()));
        inner.schedule(st);
        let queues = queue_states(st);
        drop(guard);
        inner.emit(ManagerEvent::Queues(queues));
        Ok(())
    }

    /// Removes a download from the list. With `delete_file`, the file (or
    /// the partial file and its `.rdm` metadata) is deleted too.
    pub fn remove(&self, id: Id, delete_file: bool) -> Result<()> {
        let inner = &self.inner;
        let mut guard = inner.state();
        let st = &mut *guard;
        if let Some(a) = st.active.get_mut(&id) {
            a.then = AfterStop::Remove { delete_file };
            if delete_file {
                a.control.cancel();
            } else {
                a.control.stop();
            }
            return Ok(());
        }
        let r = st.records.remove(&id).ok_or(Error::NotFound(id))?;
        st.cookies.remove(&id);
        inner.store.delete(id)?;
        let queues = queue_states(st);
        drop(guard);
        if delete_file {
            remove_files(&r.path());
        }
        inner.emit(ManagerEvent::Removed(id));
        inner.emit(ManagerEvent::Queues(queues));
        Ok(())
    }

    /// Replaces the in-memory cookies for a download (e.g. fresh ones from
    /// the browser after a restart).
    pub fn set_cookies(&self, id: Id, cookies: Option<String>) -> Result<()> {
        let mut st = self.inner.state();
        if !st.records.contains_key(&id) {
            return Err(Error::NotFound(id));
        }
        match cookies.filter(|c| !c.trim().is_empty()) {
            Some(c) => st.cookies.insert(id, c),
            None => st.cookies.remove(&id),
        };
        Ok(())
    }

    /// Lets a queue start its waiting downloads, up to its limit.
    pub fn start_queue(&self, queue_id: u32) -> Result<()> {
        let inner = &self.inner;
        let mut guard = inner.state();
        let st = &mut *guard;
        if st.settings.queue(queue_id).is_none() {
            return Err(Error::QueueNotFound(queue_id));
        }
        st.running_queues.insert(queue_id);
        inner.schedule(st);
        let queues = queue_states(st);
        drop(guard);
        inner.emit(ManagerEvent::Queues(queues));
        Ok(())
    }

    /// Stops a queue; its running downloads stop and go back in line.
    pub fn stop_queue(&self, queue_id: u32) -> Result<()> {
        let inner = &self.inner;
        let mut guard = inner.state();
        let st = &mut *guard;
        if st.settings.queue(queue_id).is_none() {
            return Err(Error::QueueNotFound(queue_id));
        }
        st.running_queues.remove(&queue_id);
        for (id, a) in st.active.iter_mut() {
            if st.records.get(id).is_some_and(|r| r.queue_id == queue_id) {
                a.then = AfterStop::Queued;
                a.control.stop();
            }
        }
        let queues = queue_states(st);
        drop(guard);
        inner.emit(ManagerEvent::Queues(queues));
        Ok(())
    }

    /// The list (or the given downloads) as rdm JSON or a URL list.
    pub fn export(&self, format: ExportFormat, ids: Option<&[Id]>) -> String {
        let st = self.inner.state();
        let mut records: Vec<DownloadRecord> = st
            .records
            .values()
            .filter(|r| ids.is_none_or(|ids| ids.contains(&r.id)))
            .cloned()
            .collect();
        records.sort_by_key(|r| r.position);
        transfer::export(&records, &st.settings, format)
    }

    /// Imports an rdm JSON export or a URL list. Duplicates are skipped.
    pub async fn import(&self, text: &str, start: StartMode) -> ImportReport {
        let settings = self.settings();
        let (items, invalid) = transfer::parse_import(text, &settings, start);
        let mut report = ImportReport {
            invalid,
            ..ImportReport::default()
        };
        for item in items {
            let url = item.url.clone();
            match self.add(item).await {
                Ok(_) => report.added += 1,
                Err(Error::Duplicate(_)) => report.duplicates += 1,
                Err(e) => report.invalid.push(format!("{url}: {}", error_chain(&e))),
            }
        }
        report
    }

    /// Hashes a finished download, e.g. to compare with a published value.
    pub async fn compute_checksum(&self, id: Id, algorithm: Algorithm) -> Result<String> {
        let path = self.get(id).ok_or(Error::NotFound(id))?.path();
        let p = path.clone();
        tokio::task::spawn_blocking(move || checksum::hash_file(&p, algorithm))
            .await
            .map_err(|e| Error::Io {
                path: path.clone(),
                source: std::io::Error::other(e),
            })?
            .map_err(Error::io(&path))
    }

    /// Runs the schedule check as if the clock read `now` (tests).
    #[doc(hidden)]
    pub fn check_schedules_at(&self, now: jiff::Zoned) {
        self.inner.check_schedules(now);
    }

    /// Shows a message to the user (as a [`ManagerEvent::Notice`]).
    pub fn notice(&self, message: impl Into<String>) {
        self.inner.emit(ManagerEvent::Notice {
            id: None,
            message: message.into(),
        });
    }

    /// Stops every download (keeping progress) and waits for them to save
    /// their state, up to a few seconds. Call before the process exits.
    pub async fn shutdown(&self) {
        {
            let mut st = self.inner.state();
            st.running_queues.clear();
            for a in st.active.values_mut() {
                a.then = AfterStop::Stopped;
                a.control.stop();
            }
        }
        let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        while !self.inner.state().active.is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.ticker.abort();
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, event: ManagerEvent) {
        let _ = self.events.send(event);
    }

    /// Persists a record; failures are logged (used on background paths).
    fn save(&self, r: &DownloadRecord) {
        if let Err(e) = self.store.update(r) {
            tracing::error!(id = r.id, "saving download failed: {}", error_chain(&e));
        }
    }

    fn start_locked(self: &Arc<Self>, st: &mut State, id: Id) -> Result<()> {
        if st.active.contains_key(&id) {
            return Ok(());
        }
        let r = st.records.get(&id).ok_or(Error::NotFound(id))?;
        if r.status == Status::Completed {
            return Ok(());
        }
        let request = build_request(
            &st.settings,
            &r.url,
            r.referer.as_deref(),
            r.user_agent.as_deref(),
            st.cookies.get(&id).map(String::as_str),
        )?;
        let connections = r.connections.unwrap_or(st.settings.connections);
        let speed_limit = r.speed_limit.and_then(NonZeroU64::new);
        let _enter = self.runtime.enter();
        let control = if let Some(choice) = &r.stream {
            let mut job = MediaJob::new(request, r.path());
            job.site = choice.site;
            job.variant = choice.variant.clone();
            job.audio = choice.audio.clone();
            job.format = choice.format;
            job.concurrency = usize::from(connections).clamp(1, 16);
            job.speed_limit = speed_limit;
            let handle = self.media.start(job)?;
            let control = RunControl::Stream(handle.control());
            let this = self.clone();
            self.runtime
                .spawn(async move { this.watch_stream(id, handle).await });
            control
        } else {
            let mut spec = DownloadSpec::new(request, Destination::File(r.path()));
            spec.connections = NonZeroUsize::new(connections.into()).unwrap_or(NonZeroUsize::MIN);
            spec.min_split = st.settings.min_split;
            spec.speed_limit = speed_limit;
            let handle = self.engine.start(spec)?;
            let control = RunControl::File(handle.control());
            let this = self.clone();
            self.runtime
                .spawn(async move { this.watch(id, handle).await });
            control
        };
        st.active.insert(
            id,
            Active {
                control,
                progress: None,
                then: AfterStop::Stopped,
            },
        );
        if let Some(r) = st.records.get_mut(&id) {
            r.status = Status::Downloading;
            r.error = None;
            self.save(r);
            self.emit(ManagerEvent::Updated(r.clone()));
        }
        Ok(())
    }

    /// Starts a download; a failure to even start marks it failed.
    fn start_or_fail(self: &Arc<Self>, st: &mut State, id: Id) {
        if let Err(e) = self.start_locked(st, id)
            && let Some(r) = st.records.get_mut(&id)
        {
            r.status = Status::Failed;
            r.error = Some(error_chain(&e));
            self.save(r);
            self.emit(ManagerEvent::Updated(r.clone()));
        }
    }

    /// Starts waiting downloads in running queues while they have room.
    fn schedule(self: &Arc<Self>, st: &mut State) {
        let queues: Vec<(u32, usize)> = st
            .settings
            .queues
            .iter()
            .filter(|q| st.running_queues.contains(&q.id))
            .map(|q| (q.id, q.max_concurrent as usize))
            .collect();
        for (queue_id, limit) in queues {
            let running = st
                .active
                .keys()
                .filter(|id| st.records.get(id).is_some_and(|r| r.queue_id == queue_id))
                .count();
            let mut waiting: Vec<(i64, Id)> = st
                .records
                .values()
                .filter(|r| {
                    r.queue_id == queue_id
                        && r.status == Status::Queued
                        && !st.active.contains_key(&r.id)
                })
                .map(|r| (r.position, r.id))
                .collect();
            waiting.sort_unstable();
            for (_, id) in waiting.into_iter().take(limit.saturating_sub(running)) {
                self.start_or_fail(st, id);
                st.busy_queues.insert(queue_id);
            }
        }
    }

    async fn watch(self: Arc<Self>, id: Id, handle: DownloadHandle) {
        let mut rx = handle.subscribe();
        let this = self.clone();
        let pump = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(Event::Started {
                        info, segmented, ..
                    }) => this.on_started(
                        id,
                        info.size,
                        segmented,
                        info.digest.map(|d| format!("{}:{}", d.algorithm, d.hex)),
                    ),
                    Ok(Event::Progress(p)) => this.on_progress(id, p),
                    Ok(Event::Warning(message)) => this.emit(ManagerEvent::Notice {
                        id: Some(id),
                        message,
                    }),
                    Ok(Event::State(
                        CoreState::Completed
                        | CoreState::Stopped
                        | CoreState::Cancelled
                        | CoreState::Failed(_),
                    )) => break,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let result = handle.wait().await;
        // The final state event is sent before `wait` returns; give the pump
        // a moment to apply anything still queued before it.
        let _ = tokio::time::timeout(Duration::from_millis(500), pump).await;
        let finished = match result {
            Ok(Outcome::Completed { size, .. }) => Finished::Completed { size, path: None },
            Ok(Outcome::Stopped { downloaded, .. }) => Finished::Stopped {
                downloaded: Some(downloaded).filter(|d| *d > 0),
            },
            Ok(Outcome::Cancelled) => Finished::Cancelled,
            Err(e) => Finished::Failed(error_chain(&e)),
        };
        self.on_finished(id, finished);
    }

    async fn watch_stream(self: Arc<Self>, id: Id, handle: MediaHandle) {
        let mut rx = handle.subscribe();
        let this = self.clone();
        let pump = tokio::spawn(async move {
            while let Ok(event) = rx.recv().await {
                match event {
                    MediaEvent::Started { variant, audio, .. } => {
                        this.on_stream_started(id, variant, audio)
                    }
                    MediaEvent::Progress(p) => this.on_stream_progress(id, &p),
                    MediaEvent::Warning(message) => this.emit(ManagerEvent::Notice {
                        id: Some(id),
                        message,
                    }),
                    _ => {}
                }
            }
        });
        let result = handle.wait().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        pump.abort();
        let finished = match result {
            Ok(MediaOutcome::Completed { path, size }) => Finished::Completed {
                size,
                path: Some(path),
            },
            Ok(MediaOutcome::Stopped) => Finished::Stopped { downloaded: None },
            Ok(MediaOutcome::Cancelled) => Finished::Cancelled,
            Err(e @ rdm_media::Error::FfmpegMissing(_)) => Finished::Failed(format!(
                "{}. Install it from Settings → Media, then click Resume: the downloaded parts are kept.",
                error_chain(&e)
            )),
            Err(e) => Finished::Failed(error_chain(&e)),
        };
        self.on_finished(id, finished);
    }

    fn on_stream_started(&self, id: Id, variant: String, audio: Option<String>) {
        let mut st = self.state();
        if let Some(r) = st.records.get_mut(&id) {
            let label = match audio {
                Some(a) => format!("{variant} + {a}"),
                None => variant,
            };
            if let Some(choice) = r.stream.as_mut() {
                choice.label = Some(label);
            }
            r.resumable = Some(true);
            self.save(r);
            self.emit(ManagerEvent::Updated(r.clone()));
        }
    }

    fn on_stream_progress(&self, id: Id, p: &MediaProgress) {
        let mut guard = self.state();
        let st = &mut *guard;
        if let Some(r) = st.records.get_mut(&id) {
            r.downloaded = p.bytes;
        }
        if let Some(a) = st.active.get_mut(&id) {
            a.progress = Some(LiveProgress {
                id,
                downloaded: p.bytes,
                total: None,
                speed: p.speed,
                eta_secs: p.eta.map(|d| d.as_secs()),
                connections: 0,
                segments: Vec::new(),
                stream: Some([p.segments_done, p.segments_total]),
            });
        }
    }

    fn on_started(&self, id: Id, size: Option<u64>, segmented: bool, digest: Option<String>) {
        let mut st = self.state();
        if let Some(r) = st.records.get_mut(&id) {
            r.size = size;
            r.resumable = Some(segmented);
            // A checksum the server publishes is verified automatically.
            if r.checksum.is_none() {
                r.checksum = digest.filter(|d| Checksum::parse(d).is_some());
            }
            self.save(r);
            self.emit(ManagerEvent::Updated(r.clone()));
        }
    }

    fn on_progress(&self, id: Id, p: Progress) {
        let mut guard = self.state();
        let st = &mut *guard;
        if let Some(r) = st.records.get_mut(&id) {
            r.downloaded = p.downloaded;
            if p.total.is_some() {
                r.size = p.total;
            }
        }
        if let Some(a) = st.active.get_mut(&id) {
            a.progress = Some(file_progress(id, &p));
        }
    }

    fn on_finished(self: &Arc<Self>, id: Id, finished: Finished) {
        let mut guard = self.state();
        let st = &mut *guard;
        let then = st.active.remove(&id).map_or(AfterStop::Stopped, |a| a.then);

        let mut removed = None;
        let mut updated = None;
        if let AfterStop::Remove { delete_file } = then {
            if let Some(r) = st.records.remove(&id) {
                st.cookies.remove(&id);
                if let Err(e) = self.store.delete(id) {
                    tracing::error!(id, "deleting download failed: {}", error_chain(&e));
                }
                removed = Some((r, delete_file));
            }
        } else if let Some(r) = st.records.get_mut(&id) {
            match finished {
                Finished::Completed { size, path } => {
                    r.status = Status::Completed;
                    r.size = Some(size);
                    r.downloaded = size;
                    r.completed_at = Some(now());
                    r.error = None;
                    r.checksum_ok = None;
                    r.scan = None;
                    // Streams may end up with another extension (.ts, .mkv).
                    if let Some(name) = path.as_deref().and_then(Path::file_name) {
                        r.file_name = name.to_string_lossy().into_owned();
                    }
                }
                Finished::Stopped { downloaded } => {
                    r.status = match then {
                        AfterStop::Queued => Status::Queued,
                        _ => Status::Stopped,
                    };
                    if let Some(d) = downloaded {
                        r.downloaded = d;
                    }
                }
                Finished::Cancelled => {
                    r.status = Status::Stopped;
                    r.downloaded = 0;
                }
                Finished::Failed(message) => {
                    r.status = Status::Failed;
                    r.error = Some(message);
                    if let Ok(Some(p)) = rdm_core::inspect_partial(&r.path()) {
                        r.downloaded = p.downloaded;
                    }
                }
            }
            self.save(r);
            updated = Some(r.clone());
            if matches!(r.status, Status::Completed | Status::Failed) {
                self.emit(ManagerEvent::Finished(r.clone()));
            }
        }

        let verify = updated
            .as_ref()
            .filter(|r| r.status == Status::Completed)
            .and_then(|r| {
                (r.checksum.is_some() || st.settings.antivirus.is_some())
                    .then(|| (r.path(), r.checksum.clone(), st.settings.antivirus.clone()))
            });
        self.schedule(st);
        let finished_queues = take_finished_queues(st);
        let queues = queue_states(st);
        drop(guard);

        if let Some((path, checksum, antivirus)) = verify {
            let this = self.clone();
            self.runtime.spawn(async move {
                this.verify(id, path, checksum, antivirus).await;
            });
        }
        for (queue_id, name, when_done) in finished_queues {
            self.emit(ManagerEvent::QueueFinished {
                queue_id,
                name,
                when_done,
            });
        }

        if let Some((r, delete_file)) = removed {
            if delete_file {
                remove_files(&r.path());
            }
            self.emit(ManagerEvent::Removed(id));
        }
        if let Some(r) = updated {
            self.emit(ManagerEvent::Updated(r));
        }
        self.emit(ManagerEvent::Queues(queues));
    }

    /// Checksum verification and the antivirus scan for a finished file.
    async fn verify(
        self: Arc<Self>,
        id: Id,
        path: PathBuf,
        checksum: Option<String>,
        antivirus: Option<String>,
    ) {
        if let Some(expected) = checksum.as_deref().and_then(Checksum::parse) {
            let p = path.clone();
            let actual =
                tokio::task::spawn_blocking(move || checksum::hash_file(&p, expected.algorithm))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()));
            let mut st = self.state();
            let Some(r) = st
                .records
                .get_mut(&id)
                .filter(|r| r.status == Status::Completed)
            else {
                return;
            };
            match actual {
                Ok(hex) if hex == expected.hex => r.checksum_ok = Some(true),
                Ok(hex) => {
                    r.checksum_ok = Some(false);
                    r.status = Status::Failed;
                    r.error = Some(format!(
                        "checksum mismatch: expected {expected}, got {}:{hex}. The file was kept; it may be corrupt or tampered with.",
                        expected.algorithm.name()
                    ));
                }
                Err(e) => r.error = Some(format!("could not verify the checksum: {e}")),
            }
            self.save(r);
            let r = r.clone();
            drop(st);
            self.emit(ManagerEvent::Updated(r.clone()));
            if r.status != Status::Completed {
                return;
            }
        }
        if let Some(template) = antivirus {
            let result = antivirus::scan(&template, &path).await;
            let text = result.describe();
            let mut st = self.state();
            let Some(r) = st.records.get_mut(&id) else {
                return;
            };
            r.scan = Some(text.clone());
            self.save(r);
            let r = r.clone();
            drop(st);
            self.emit(ManagerEvent::Updated(r.clone()));
            if !matches!(result, antivirus::ScanResult::Clean) {
                self.emit(ManagerEvent::Notice {
                    id: Some(id),
                    message: format!("{}: {text}", r.file_name),
                });
            }
        }
    }

    /// Starts and stops scheduled queues whose time has come.
    fn check_schedules(self: &Arc<Self>, now: jiff::Zoned) {
        let mut guard = self.state();
        let st = &mut *guard;
        let from = std::mem::replace(&mut st.last_schedule_check, now.clone());
        let mut settings_changed = false;
        let mut queues_changed = false;
        for qi in 0..st.settings.queues.len() {
            let Some(q) = st.settings.queues.get(qi).cloned() else {
                continue;
            };
            let s = &q.schedule;
            if !s.enabled {
                continue;
            }
            let hit = |t: &Option<String>| {
                t.as_deref()
                    .and_then(schedule::parse_clock)
                    .is_some_and(|c| schedule::crossed(c, &s.days, &from, &now))
            };
            if hit(&s.start) && !st.running_queues.contains(&q.id) {
                tracing::info!(queue = q.name, "scheduled start");
                st.running_queues.insert(q.id);
                self.schedule(st);
                queues_changed = true;
                if s.once && s.stop.is_none() {
                    settings_changed |= disable_schedule(st, qi);
                }
            }
            if hit(&s.stop) && st.running_queues.contains(&q.id) {
                tracing::info!(queue = q.name, "scheduled stop");
                st.running_queues.remove(&q.id);
                st.busy_queues.remove(&q.id);
                for (id, a) in st.active.iter_mut() {
                    if st.records.get(id).is_some_and(|r| r.queue_id == q.id) {
                        a.then = AfterStop::Queued;
                        a.control.stop();
                    }
                }
                queues_changed = true;
                if s.once {
                    settings_changed |= disable_schedule(st, qi);
                }
            }
        }
        let settings = settings_changed.then(|| st.settings.clone());
        let queues = queues_changed.then(|| queue_states(st));
        drop(guard);
        if let Some(settings) = settings {
            if let Err(e) = self.store.save_settings(&settings) {
                tracing::error!("saving settings failed: {}", error_chain(&e));
            }
            self.emit(ManagerEvent::Settings(Box::new(settings)));
        }
        if let Some(q) = queues {
            self.emit(ManagerEvent::Queues(q));
        }
    }

    fn tick(self: &Arc<Self>, persist: bool, schedules: bool) {
        if schedules {
            self.check_schedules(jiff::Zoned::now());
        }
        let mut guard = self.state();
        let st = &mut *guard;
        if st.active.is_empty() {
            return;
        }
        let items = live_progress(st);
        if persist {
            for id in st.active.keys() {
                if let Some(r) = st.records.get(id) {
                    self.save(r);
                }
            }
        }
        drop(guard);
        if !items.is_empty() {
            self.emit(ManagerEvent::Progress(items));
        }
    }
}

async fn ticker(inner: Weak<Inner>) {
    let mut interval = tokio::time::interval(PROGRESS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut n = 0u32;
    loop {
        interval.tick().await;
        let Some(inner) = inner.upgrade() else { return };
        n = n.wrapping_add(1);
        inner.tick(
            n.is_multiple_of(PERSIST_EVERY_TICKS),
            n.is_multiple_of(SCHEDULE_EVERY_TICKS),
        );
    }
}

/// Running queues that had work and now have nothing running or waiting.
/// They stop, and their `when_done` action is reported.
fn take_finished_queues(st: &mut State) -> Vec<(u32, String, WhenDone)> {
    let mut done = Vec::new();
    for q in &st.settings.queues {
        if !st.busy_queues.contains(&q.id) || !st.running_queues.contains(&q.id) {
            continue;
        }
        let idle = !st.records.values().any(|r| {
            r.queue_id == q.id && (st.active.contains_key(&r.id) || r.status == Status::Queued)
        });
        if idle {
            done.push((q.id, q.name.clone(), q.when_done));
        }
    }
    for (id, ..) in &done {
        st.busy_queues.remove(id);
        st.running_queues.remove(id);
    }
    done
}

fn disable_schedule(st: &mut State, index: usize) -> bool {
    match st.settings.queues.get_mut(index) {
        Some(q) if q.schedule.enabled => {
            q.schedule.enabled = false;
            true
        }
        _ => false,
    }
}

/// An existing download of the same URL (ignoring `#fragment`), or a
/// finished one with the same file name and size.
fn find_duplicate<'a>(
    st: &'a State,
    url: &str,
    name: Option<&str>,
    size: Option<u64>,
) -> Option<&'a DownloadRecord> {
    let strip = |u: &str| u.split('#').next().unwrap_or_default().to_owned();
    let url = strip(url);
    st.records.values().find(|r| {
        strip(&r.url) == url
            || (r.status == Status::Completed
                && size.is_some()
                && r.size == size
                && name.is_some_and(|n| r.file_name == n))
    })
}

fn live_progress(st: &State) -> Vec<LiveProgress> {
    st.active
        .values()
        .filter_map(|a| a.progress.clone())
        .collect()
}

fn file_progress(id: Id, p: &Progress) -> LiveProgress {
    LiveProgress {
        id,
        downloaded: p.downloaded,
        total: p.total,
        speed: p.speed,
        eta_secs: p.eta.map(|d| d.as_secs()),
        connections: p.connections,
        segments: p
            .segments
            .iter()
            .map(|s| [s.start, s.position, s.end])
            .collect(),
        stream: None,
    }
}

/// Parts folder of a stream download.
fn parts_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".rdm-parts");
    PathBuf::from(s)
}

/// A file name for a stream: the page title if known, else the URL.
/// `text/html` and friends: a web page rather than a file.
fn is_html(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| {
        let ct = ct.to_ascii_lowercase();
        ct.starts_with("text/html") || ct.starts_with("application/xhtml")
    })
}

/// An address without a file extension (or with a page one) is probably a
/// web page.
fn looks_like_page(url: &str) -> bool {
    let ext = rdm_core::Url::parse(url)
        .ok()
        .and_then(|u| {
            let last = u.path_segments()?.next_back()?.to_owned();
            Some(
                last.rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase())
                    .unwrap_or_default(),
            )
        })
        .unwrap_or_default();
    ext.is_empty()
        || matches!(
            ext.as_str(),
            "html" | "htm" | "php" | "asp" | "aspx" | "jsp"
        )
}

/// A name for a video on a web page: its title, with the extension of the
/// chosen output (corrected when the download finishes).
fn site_file_name(new: &NewDownload, format: OutputFormat, audio_only: bool) -> String {
    let name = stream_file_name(new, format);
    if audio_only && format == OutputFormat::Auto {
        return Path::new(&name)
            .with_extension("m4a")
            .to_string_lossy()
            .into_owned();
    }
    name
}

fn stream_file_name(new: &NewDownload, format: OutputFormat) -> String {
    const GENERIC: [&str; 6] = [
        "master",
        "index",
        "playlist",
        "manifest",
        "stream",
        "chunklist",
    ];
    let ext = match format {
        OutputFormat::Auto | OutputFormat::Mp4 => "mp4",
        OutputFormat::Mkv => "mkv",
        OutputFormat::M4a => "m4a",
        OutputFormat::Mp3 => "mp3",
    };
    let from_url = || {
        let url = rdm_core::Url::parse(&new.url).ok()?;
        let stem = url
            .path_segments()?
            .next_back()?
            .rsplit_once('.')
            .map_or("", |(stem, _)| stem)
            .to_owned();
        if stem.is_empty() || GENERIC.contains(&stem.to_ascii_lowercase().as_str()) {
            url.host_str().map(|h| format!("{h} video"))
        } else {
            Some(stem)
        }
    };
    let base = new
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(from_url)
        .unwrap_or_else(|| "video".into());
    // Titles are not paths: keep text around slashes instead of treating
    // them as directories.
    let base = base.replace(['/', '\\'], "_");
    rdm_core::sanitize_filename(&format!("{base}.{ext}"))
}

fn queue_states(st: &State) -> Vec<QueueState> {
    st.settings
        .queues
        .iter()
        .map(|q| {
            let in_queue = |r: &&DownloadRecord| r.queue_id == q.id;
            QueueState {
                id: q.id,
                name: q.name.clone(),
                max_concurrent: q.max_concurrent,
                running: st.running_queues.contains(&q.id),
                active: st
                    .records
                    .values()
                    .filter(in_queue)
                    .filter(|r| st.active.contains_key(&r.id))
                    .count(),
                waiting: st
                    .records
                    .values()
                    .filter(in_queue)
                    .filter(|r| r.status == Status::Queued && !st.active.contains_key(&r.id))
                    .count(),
            }
        })
        .collect()
}

fn build_request(
    settings: &Settings,
    url: &str,
    referer: Option<&str>,
    user_agent: Option<&str>,
    cookies: Option<&str>,
) -> Result<Request> {
    let mut r = Request::new(url)?.proxy(settings.proxy_config());
    if let Some(v) = referer.filter(|v| !v.is_empty()) {
        r = r.referer(v);
    }
    if let Some(v) = user_agent.filter(|v| !v.is_empty()) {
        r = r.user_agent(v);
    }
    if let Some(v) = cookies.filter(|v| !v.is_empty()) {
        r = r.cookies(v);
    }
    Ok(r)
}

/// Final file name (unique in its folder), category and folder.
fn placement(st: &State, new: &NewDownload, name: &str) -> (String, Option<u32>, PathBuf) {
    let settings = &st.settings;
    let category_id = new
        .category_id
        .filter(|c| settings.category(*c).is_some())
        .or_else(|| settings.category_for(name).map(|c| c.id));
    let directory = new
        .directory
        .clone()
        .unwrap_or_else(|| settings.directory_for(category_id));
    let file_name = unique_name(&st.records, &directory, name);
    (file_name, category_id, directory)
}

/// `name`, or `stem (n).ext` if a file, a partial download or another
/// download in the list already uses that path.
fn unique_name(records: &BTreeMap<Id, DownloadRecord>, dir: &Path, name: &str) -> String {
    let taken = |candidate: &str| {
        let path = dir.join(candidate);
        path.exists()
            || rdm_core::sidecar_path(&path).exists()
            || parts_path(&path).exists()
            || records
                .values()
                .any(|r| r.directory == dir && r.file_name == candidate)
    };
    if !taken(name) {
        return name.to_owned();
    }
    let p = Path::new(name);
    let stem = p
        .file_stem()
        .map_or_else(|| name.into(), |s| s.to_string_lossy().into_owned());
    let ext = p.extension().map(|e| e.to_string_lossy().into_owned());
    (1..10_000)
        .map(|i| match &ext {
            Some(ext) => format!("{stem} ({i}).{ext}"),
            None => format!("{stem} ({i})"),
        })
        .find(|c| !taken(c))
        .unwrap_or_else(|| format!("{stem}-{}", now()))
}

/// Deletes a file and its resume metadata; missing files are fine.
fn remove_files(path: &Path) {
    let parts = parts_path(path);
    if parts.is_dir()
        && let Err(e) = std::fs::remove_dir_all(&parts)
    {
        tracing::warn!("could not delete {}: {e}", parts.display());
    }
    for p in [path.to_path_buf(), rdm_core::sidecar_path(path)] {
        if let Err(e) = std::fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("could not delete {}: {e}", p.display());
        }
    }
}

fn captures_extension(settings: &Settings, ext: &str) -> bool {
    settings.capture.selects_extension(ext)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}
