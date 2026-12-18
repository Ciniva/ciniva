//! Files that are still downloading. A plugin reports which byte ranges are on disk; library streams wait for the
//! rest instead of serving holes, and the scanner and background jobs leave these files alone until they finish.

use crate::{
    api::{ApiError, Shared},
    auth::Identity,
};
use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
    routing::post,
    Extension, Json, Router,
};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::RwLock,
};

/// How long a stream waits for missing data before giving up.
const STALL_LIMIT: Duration = Duration::from_secs(180);
/// A report older than this is stale: its plugin, or the download client behind it, can't be reached. The files stay
/// marked as downloading (a missing report never means finished), but streams also read what reached the disk since.
const FRESH_FOR: Duration = Duration::from_secs(60);
/// A plugin not heard from at all (no report, no heartbeat) for this long is gone, and so are its downloads.
const FORGET_AFTER: Duration = Duration::from_secs(6 * 3600);
const CHUNK: u64 = 512 * 1024;
/// Cache-Control of the library stream. Never `no-store` or `no-cache`: AVFoundation (Safari, Apple apps) then can't
/// keep what it buffered and stalls a few seconds into large MP4s whose index sits at the end of the file.
pub const STREAM_CACHE: &str = "private, max-age=0";
/// How long reported data may still read as zeros: a torrent client can mark a piece complete while it sits in its
/// write cache.
const ZERO_GRACE: Duration = Duration::from_secs(10);
/// How often a waiting stream asks the plugin again to fetch its file first.
const WANT_EVERY: Duration = Duration::from_secs(30);
/// What ffprobe needs on disk to read a downloading file's streams.
pub const PROBE_HEAD: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
struct Partial {
    plugin: String,
    size: u64,
    /// Half-open byte ranges that are complete, sorted and merged.
    ranges: Vec<(u64, u64)>,
    seen: Instant,
}

impl Partial {
    fn fresh(&self) -> bool {
        self.seen.elapsed() < FRESH_FOR
    }

    fn available_from(&self, pos: u64) -> u64 {
        self.ranges.iter().find(|(s, e)| *s <= pos && pos < *e).map_or(0, |(_, e)| e - pos)
    }
}

#[derive(Default)]
pub struct Store {
    items: RwLock<HashMap<PathBuf, Partial>>,
    wanted: std::sync::Mutex<HashMap<PathBuf, Instant>>,
    heard: std::sync::Mutex<HashMap<String, Instant>>,
    reported: std::sync::atomic::AtomicBool,
}

impl Store {
    /// Whether any plugin has sent a download report since the server started.
    pub fn has_report(&self) -> bool {
        self.reported.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The plugin reported or sent its heartbeat.
    pub fn heard(&self, plugin: &str) {
        self.heard.lock().unwrap().insert(plugin.to_string(), Instant::now());
    }

    fn alive(&self, p: &Partial) -> bool {
        p.fresh() || self.heard.lock().unwrap().get(&p.plugin).is_some_and(|t| t.elapsed() < FORGET_AFTER)
    }

    async fn get(&self, path: &Path) -> Option<Partial> {
        let items = self.items.read().await;
        items.get(path).filter(|p| self.alive(p)).cloned()
    }

    pub async fn contains(&self, path: &Path) -> bool {
        self.get(path).await.is_some()
    }

    /// Final size of a downloading file.
    pub async fn size(&self, path: &Path) -> Option<u64> {
        self.get(path).await.map(|p| p.size)
    }

    /// Whether the first `n` bytes (or the whole file, if smaller) of a downloading file are on disk.
    pub async fn head_ready(&self, path: &Path, n: u64) -> bool {
        self.get(path).await.is_some_and(|p| p.available_from(0) >= n.min(p.size))
    }

    pub async fn paths(&self) -> HashSet<PathBuf> {
        let items = self.items.read().await;
        items.iter().filter(|(_, p)| self.alive(p)).map(|(k, _)| k.clone()).collect()
    }
}

pub fn routes() -> Router<Shared> {
    Router::new().route("/downloads/report", post(report))
}

#[derive(Deserialize)]
struct ReportItem {
    path: String,
    size: u64,
    #[serde(default)]
    ranges: Vec<(u64, u64)>,
}

#[derive(Deserialize)]
struct ReportBody {
    plugin: String,
    items: Vec<ReportItem>,
}

const INCOMPLETE_SUFFIX: &str = ".!qB";

/// The name a download will have once complete (qBittorrent can append `.!qB` while downloading).
fn final_name(path: &str) -> PathBuf {
    PathBuf::from(path.strip_suffix(INCOMPLETE_SUFFIX).unwrap_or(path))
}

/// The library path of a file on disk: an incomplete download named `x.mkv.!qB` is listed as `x.mkv`.
pub fn library_path(path: &Path) -> PathBuf {
    path.to_str().map_or_else(|| path.to_path_buf(), final_name)
}

/// Where a library file's bytes are now: under its own name, or with the suffix while it is still downloading.
pub fn on_disk(path: &Path) -> PathBuf {
    if !path.exists() {
        let mut incomplete = path.as_os_str().to_os_string();
        incomplete.push(INCOMPLETE_SUFFIX);
        let incomplete = PathBuf::from(incomplete);
        if incomplete.exists() {
            return incomplete;
        }
    }
    path.to_path_buf()
}

fn merge(size: u64, ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = ranges.into_iter().map(|(s, e)| (s, e.min(size))).filter(|(s, e)| s < e).collect();
    ranges.sort();
    let mut merged: Vec<(u64, u64)> = vec![];
    for r in ranges {
        match merged.last_mut() {
            Some(last) if r.0 <= last.1 => last.1 = last.1.max(r.1),
            _ => merged.push(r),
        }
    }
    merged
}

/// Replaces everything this plugin reported before. Files the library doesn't know yet get their folder scanned, so
/// a new download shows up right away instead of at the next periodic scan.
async fn report(State(ctx): State<Shared>, Extension(id): Extension<Identity>, Json(b): Json<ReportBody>) -> Result<StatusCode, ApiError> {
    if !matches!(id, Identity::Service) {
        return Err(ApiError(StatusCode::FORBIDDEN, "only plugins report downloads".into()));
    }
    let mut accepted = vec![];
    for item in b.items {
        let path = final_name(&item.path);
        let inside = ctx.cfg.media_dirs.iter().any(|m| path.starts_with(m));
        let clean = !path.components().any(|c| matches!(c, std::path::Component::ParentDir));
        if inside && clean && item.size > 0 {
            accepted.push((path, Partial { plugin: b.plugin.clone(), size: item.size, ranges: merge(item.size, item.ranges), seen: Instant::now() }));
        }
    }
    ctx.partial.heard(&b.plugin);
    ctx.partial.reported.store(true, std::sync::atomic::Ordering::Relaxed);
    let (new, finished): (Vec<PathBuf>, Vec<PathBuf>) = {
        let mut items = ctx.partial.items.write().await;
        let before: Vec<PathBuf> = items.iter().filter(|(_, p)| p.plugin == b.plugin).map(|(k, _)| k.clone()).collect();
        items.retain(|_, p| p.plugin != b.plugin && ctx.partial.alive(p));
        let mut new = vec![];
        for (path, p) in accepted {
            if items.insert(path.clone(), p).is_none() {
                new.push(path);
            }
        }
        let finished = before.into_iter().filter(|p| !items.contains_key(p)).collect();
        (new, finished)
    };
    let mut rescan: Vec<PathBuf> = finished.into_iter().filter(|p| p.exists()).collect();
    if !new.is_empty() {
        let known: HashSet<String> = sqlx::query_scalar::<_, String>("SELECT path FROM files").fetch_all(&ctx.db).await?.into_iter().collect();
        rescan.extend(new.into_iter().filter(|p| !known.contains(p.to_string_lossy().as_ref())));
    }
    // A finished file is re-read at once, so what was probed or cached from the incomplete file doesn't linger.
    if !rescan.is_empty() {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::library::scan_paths(&ctx, rescan).await {
                tracing::warn!("scan of downloads failed: {e:#}");
            }
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Ask the plugin downloading `path` to fetch it first: a player is waiting for it.
fn want(ctx: &Shared, path: &Path, plugin: &str) {
    {
        let mut wanted = ctx.partial.wanted.lock().unwrap();
        if wanted.get(path).is_some_and(|t| t.elapsed() < WANT_EVERY) {
            return;
        }
        wanted.retain(|_, t| t.elapsed() < WANT_EVERY);
        wanted.insert(path.to_path_buf(), Instant::now());
    }
    let (ctx, path, plugin) = (ctx.clone(), path.to_path_buf(), plugin.to_string());
    tokio::spawn(async move {
        if let Err(e) = crate::plugins::call_plugin(&ctx, &plugin, "downloads/want", serde_json::json!({ "path": path })).await {
            tracing::debug!(plugin, path = %path.display(), "download priority request failed: {e:#}");
        }
    });
}

/// Reads up to `n` bytes at `pos`; fewer when the file on disk is shorter (not preallocated, or still being written).
async fn read_at(file: &mut tokio::fs::File, pos: u64, n: usize) -> std::io::Result<Vec<u8>> {
    file.seek(std::io::SeekFrom::Start(pos)).await?;
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        match file.read(&mut buf[got..]).await? {
            0 => break,
            k => got += k,
        }
    }
    buf.truncate(got);
    Ok(buf)
}

struct Reader {
    file: tokio::fs::File,
    pos: u64,
    last: Instant,
    zeros_since: Option<Instant>,
    patches: Option<Vec<crate::mp4tag::Patch>>,
}

/// Bytes `start..=end` of a file that is still downloading, waiting for data that hasn't arrived yet, so a player (or
/// ffmpeg) reading in order simply sees a slow source. Once the file is no longer reported it's read as is.
/// `mp4` rewrites the sample entry tags as the complete-file stream does, found again whenever new data arrived.
fn waiting_body(ctx: Shared, path: PathBuf, file: tokio::fs::File, start: u64, end: u64, mp4: bool) -> axum::body::Body {
    let state = Reader { file, pos: start, last: Instant::now(), zeros_since: None, patches: None };
    let body = futures::stream::unfold(state, move |mut r| {
        let (ctx, path) = (ctx.clone(), path.clone());
        async move {
            if r.pos > end {
                return None;
            }
            let mut waited = false;
            loop {
                let partial = ctx.partial.get(&path).await;
                let reported = partial.as_ref().map(|p| p.available_from(r.pos));
                // A stale report may be missing data that arrived since, so past it the disk decides: holes read as
                // zeros or past the end, and those are waited for like unreported data.
                let available = match (&partial, reported) {
                    (Some(p), Some(0)) if !p.fresh() => CHUNK,
                    (Some(_), Some(n)) => n,
                    _ => end + 1 - r.pos,
                };
                if available > 0 {
                    let n = available.min(end + 1 - r.pos).min(CHUNK) as usize;
                    let mut buf = match read_at(&mut r.file, r.pos, n).await {
                        Ok(b) => b,
                        Err(e) => return Some((Err(e), Reader { pos: end + 1, ..r })),
                    };
                    let zeros = buf.iter().all(|b| *b == 0);
                    let unwritten = buf.is_empty()
                        || (zeros && reported == Some(0))
                        || (zeros && r.zeros_since.get_or_insert_with(Instant::now).elapsed() < ZERO_GRACE);
                    if partial.is_none() && buf.len() < n {
                        return Some((Err(std::io::Error::other("file is shorter than expected")), Reader { pos: end + 1, ..r }));
                    }
                    if !unwritten || partial.is_none() {
                        r.zeros_since = None;
                        if mp4 {
                            if waited || r.patches.is_none() {
                                r.patches = Some(crate::mp4tag::patches(&on_disk(&path)).await);
                            }
                            crate::mp4tag::patch(&mut buf, r.pos, r.patches.as_deref().unwrap_or_default());
                        }
                        r.last = Instant::now();
                        r.pos += buf.len() as u64;
                        return Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(buf)), r));
                    }
                }
                if r.last.elapsed() > STALL_LIMIT {
                    return Some((Err(std::io::Error::other("download stalled")), Reader { pos: end + 1, ..r }));
                }
                if let Some(p) = partial.as_ref().filter(|p| p.fresh()) {
                    want(&ctx, &path, &p.plugin);
                }
                waited = true;
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
    });
    axum::body::Body::from_stream(body)
}

pub(crate) fn parse_range(headers: &HeaderMap, size: u64) -> Option<(u64, u64)> {
    let v = headers.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?;
    let (a, b) = v.split_once('-')?;
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        return Some((size.saturating_sub(n), size - 1));
    }
    let start: u64 = a.parse().ok()?;
    let end = if b.is_empty() { size - 1 } else { b.parse::<u64>().ok()?.min(size - 1) };
    (start <= end).then_some((start, end))
}

/// The library stream for a file that is still downloading, or `None` when it is complete.
pub async fn serve(ctx: &Shared, path: &Path, mime: &'static str, headers: &HeaderMap) -> Option<Result<Response, ApiError>> {
    let size = ctx.partial.get(path).await?.size;
    Some(
        async {
            let range = parse_range(headers, size);
            let (start, end) = range.unwrap_or((0, size - 1));
            if start >= size {
                return Err(ApiError(StatusCode::RANGE_NOT_SATISFIABLE, "range outside the file".into()));
            }
            let file = tokio::fs::File::open(on_disk(path)).await.map_err(|_| crate::api::not_found())?;
            let mp4 = matches!(mime, "video/mp4" | "video/quicktime");
            let mut resp = Response::new(waiting_body(ctx.clone(), path.to_path_buf(), file, start, end, mp4));
            let h = resp.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static(STREAM_CACHE));
            h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start + 1));
            if range.is_some() {
                h.insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")).unwrap());
                *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            }
            Ok(resp)
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_clamps_ranges() {
        assert_eq!(merge(100, vec![(50, 60), (0, 10), (10, 20), (55, 200), (90, 90)]), vec![(0, 20), (50, 100)]);
    }

    #[test]
    fn available_only_inside_a_range() {
        let p = Partial { plugin: "q".into(), size: 100, ranges: vec![(0, 20), (50, 100)], seen: Instant::now() };
        assert_eq!(p.available_from(5), 15);
        assert_eq!(p.available_from(20), 0);
        assert_eq!(p.available_from(60), 40);
    }

    #[test]
    fn stale_reports_last_until_the_plugin_is_gone() {
        let store = Store::default();
        let old = |secs: u64| Instant::now().checked_sub(Duration::from_secs(secs)).unwrap();
        let p = Partial { plugin: "q".into(), size: 100, ranges: vec![], seen: old(120) };
        assert!(!p.fresh());
        store.heard.lock().unwrap().insert("q".into(), old(120));
        assert!(store.alive(&p));
        store.heard.lock().unwrap().insert("q".into(), old(7 * 3600));
        assert!(!store.alive(&p));
    }

    #[test]
    fn parses_ranges() {
        let h = |v: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::RANGE, HeaderValue::from_str(v).unwrap());
            m
        };
        assert_eq!(parse_range(&h("bytes=10-"), 100), Some((10, 99)));
        assert_eq!(parse_range(&h("bytes=-10"), 100), Some((90, 99)));
        assert_eq!(parse_range(&h("bytes=0-500"), 100), Some((0, 99)));
        assert_eq!(parse_range(&HeaderMap::new(), 100), None);
    }

    #[test]
    fn finds_incomplete_downloads_under_their_final_name() {
        let dir = std::env::temp_dir().join(format!("ciniva-partial-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fin = dir.join("a.mkv");
        std::fs::write(dir.join("a.mkv.!qB"), b"x").unwrap();
        assert_eq!(library_path(&dir.join("a.mkv.!qB")), fin);
        assert_eq!(on_disk(&fin), dir.join("a.mkv.!qB"));
        std::fs::write(&fin, b"x").unwrap();
        assert_eq!(on_disk(&fin), fin);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn strips_qbittorrent_suffix() {
        assert_eq!(final_name("/media/Downloads/a.mkv.!qB"), PathBuf::from("/media/Downloads/a.mkv"));
        assert_eq!(final_name("/media/Downloads/a.mkv"), PathBuf::from("/media/Downloads/a.mkv"));
    }
}
