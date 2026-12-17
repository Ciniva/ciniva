use crate::{
    config::Config,
    hwaccel::Hardware,
    transcode::{trickplay, Transcoder},
    parser::{self, Guess},
    probe,
    tmdb::{self, MovieHit, Scored, TvDetails, TvHit, Tmdb},
};
use anyhow::Result;
use futures::StreamExt;
use serde::Serialize;
use sqlx::{types::Json, SqlitePool};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use tokio::sync::{Mutex, RwLock};

pub struct Ctx {
    pub db: SqlitePool,
    tmdb: RwLock<Option<Arc<Tmdb>>>,
    pub cfg: Config,
    pub hw: Arc<Hardware>,
    pub transcoder: Arc<Transcoder>,
    pub live: Arc<crate::live::Live>,
    pub keyframes: Arc<crate::transcode::Keyframes>,
    scan_lock: Mutex<()>,
    trickplay_lock: Mutex<()>,
    credits_lock: Mutex<()>,
    pub setup_lock: Mutex<()>,
    pub partial: crate::partial::Store,
    /// Lets the server read its own endpoints (ffmpeg pulling a download stream); never leaves the process.
    pub internal_token: String,
    pub events: tokio::sync::broadcast::Sender<(String, serde_json::Value)>,
    pub plugins: RwLock<HashMap<String, crate::plugins::Live>>,
    pub status: RwLock<ScanStatus>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanStatus {
    pub running: bool,
    pub phase: String,
    pub done: usize,
    pub total: usize,
    pub last_finished: Option<chrono::DateTime<chrono::Utc>>,
    pub last_report: Option<ScanReport>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanReport {
    pub files: usize,
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    pub probed: usize,
    pub matched: usize,
    pub unmatched: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Resolution {
    Movie(i64),
    Episodes { tv: i64, episodes: Vec<(i64, i64)> },
    Unmatched(String),
}

const MOVIE_MIN: f64 = 0.88;
const MOVIE_RUNTIME_MARGIN: f64 = 0.15;
const TV_MIN: f64 = 0.85;
const SEQUEL_MIN: f64 = 0.92;

impl Ctx {
    pub fn new(db: SqlitePool, cfg: Config, hw: Arc<Hardware>) -> Arc<Self> {
        let tmdb = RwLock::new(cfg.tmdb_key.clone().map(|k| Arc::new(Tmdb::new(k, cfg.language.clone()))));
        let keyframes = crate::transcode::Keyframes::new(cfg.ffprobe.clone(), cfg.data_dir.join("keyframes"));
        let transcoder = Transcoder::new(hw.clone(), cfg.data_dir.join("transcode"), keyframes.clone());
        let live = crate::live::Live::new(hw.clone(), cfg.data_dir.join("live"), cfg.ffprobe.clone());
        Arc::new(Self {
            db,
            tmdb,
            cfg,
            hw,
            transcoder,
            live,
            keyframes,
            scan_lock: Mutex::new(()),
            trickplay_lock: Mutex::new(()),
            credits_lock: Mutex::new(()),
            setup_lock: Mutex::new(()),
            partial: Default::default(),
            internal_token: crate::auth::random_token(),
            events: tokio::sync::broadcast::channel(64).0,
            plugins: Default::default(),
            status: Default::default(),
        })
    }

    /// The library stream of a file as the server reads it itself; it waits for data still downloading.
    pub fn stream_url(&self, file_id: i64) -> String {
        format!("http://127.0.0.1:{}/api/files/{file_id}/stream?token={}", self.cfg.port, self.internal_token)
    }

    /// Send an event to every connected client (`/api/events`); nobody listening is fine.
    pub fn emit(&self, kind: &str, data: serde_json::Value) {
        let _ = self.events.send((kind.to_string(), data));
    }

    pub async fn tmdb(&self) -> Option<Arc<Tmdb>> {
        self.tmdb.read().await.clone()
    }

    pub async fn set_tmdb_key(&self, key: Option<String>) {
        *self.tmdb.write().await = key.map(|k| Arc::new(Tmdb::new(k, self.cfg.language.clone())));
    }

    async fn set_phase(&self, phase: &str, done: usize, total: usize) {
        let mut s = self.status.write().await;
        s.phase = phase.into();
        s.done = done;
        s.total = total;
    }
}

fn walk(dirs: &[PathBuf]) -> Vec<(PathBuf, i64, i64)> {
    let mut out = vec![];
    for dir in dirs {
        for entry in walkdir::WalkDir::new(dir).follow_links(true).into_iter().filter_map(|e| e.ok()) {
            let path = entry.path();
            let hidden = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.'));
            let listed = crate::partial::library_path(path);
            if !entry.file_type().is_file() || hidden || !parser::is_video(&listed) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
            out.push((listed, meta.len() as i64, mtime));
        }
    }
    out
}

pub async fn scan(ctx: &Arc<Ctx>) -> Result<Option<ScanReport>> {
    let Ok(_guard) = ctx.scan_lock.try_lock() else { return Ok(None) };
    finish_scan(ctx, None).await
}

/// Rescan only the folders holding `paths` (whole folders, so sibling-based episode numbering stays the same as in a
/// full scan). Waits for a running scan instead of skipping.
pub async fn scan_paths(ctx: &Arc<Ctx>, paths: Vec<PathBuf>) -> Result<Option<ScanReport>> {
    let mut dirs: Vec<PathBuf> = paths
        .into_iter()
        .filter(|p| ctx.cfg.media_dirs.iter().any(|m| p.starts_with(m)))
        .map(|p| if p.is_dir() { p } else { p.parent().map(|d| d.to_path_buf()).unwrap_or(p) })
        .collect();
    dirs.sort();
    dirs.dedup();
    if dirs.is_empty() {
        anyhow::bail!("no path inside the media folders");
    }
    let _guard = ctx.scan_lock.lock().await;
    finish_scan(ctx, Some(dirs)).await
}

async fn finish_scan(ctx: &Arc<Ctx>, scope: Option<Vec<PathBuf>>) -> Result<Option<ScanReport>> {
    ctx.status.write().await.running = true;
    let result = scan_inner(ctx, scope).await;
    let mut s = ctx.status.write().await;
    s.running = false;
    s.phase = match &result {
        Ok(_) => "idle".into(),
        Err(e) => format!("failed: {e:#}"),
    };
    s.last_finished = Some(chrono::Utc::now());
    if let Ok(r) = &result {
        s.last_report = Some(r.clone());
    }
    drop(s);
    if let Ok(r) = &result {
        ctx.emit("library", serde_json::json!({ "kind": "scan.finished", "added": r.added, "removed": r.removed, "matched": r.matched }));
    }
    let bg = ctx.clone();
    tokio::spawn(async move {
        credits_pass(&bg).await;
        if bg.cfg.trickplay {
            trickplay_pass(&bg).await;
        }
    });
    result.map(Some)
}

/// Find where the end credits start in every matched file that has not been checked by the current detector.
pub async fn credits_pass(ctx: &Arc<Ctx>) {
    let Ok(_guard) = ctx.credits_lock.try_lock() else { return };
    let started = std::time::Instant::now();
    let cache = crate::credits::cache_dir(&ctx.cfg.data_dir);
    let (ffmpeg, ffprobe) = (ctx.cfg.ffmpeg.as_str(), ctx.cfg.ffprobe.as_str());
    let mut found = 0;
    let mut checked = 0;

    // Episodes: compare each one's ending with other episodes of the same season.
    let episodes: Vec<(i64, String, f64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT f.id, f.path, f.duration, e.show_id, e.season_number, MIN(e.episode_number), f.credits_version
         FROM files f JOIN file_episodes fe ON fe.file_id = f.id JOIN episodes e ON e.id = fe.episode_id
         WHERE f.kind = 'episode' AND f.duration > 0
         GROUP BY f.id ORDER BY e.show_id, e.season_number, MIN(e.episode_number), f.id",
    )
    .fetch_all(&ctx.db)
    .await
    .unwrap_or_default();
    let mut seasons: std::collections::BTreeMap<(i64, i64), Vec<(i64, String, f64, i64, i64)>> = Default::default();
    for (id, path, duration, show, season, episode, version) in episodes {
        seasons.entry((show, season)).or_default().push((id, path, duration, episode, version));
    }
    let downloading = ctx.partial.paths().await;
    for eps in seasons.values_mut() {
        eps.retain(|e| !downloading.contains(std::path::Path::new(&e.1)));
    }
    for eps in seasons.values() {
        if eps.iter().all(|e| e.4 >= crate::credits::VERSION) {
            continue;
        }
        let mut prints: HashMap<i64, crate::credits::Fingerprint> = HashMap::new();
        for (i, (id, path, duration, episode, version)) in eps.iter().enumerate() {
            if *version >= crate::credits::VERSION {
                continue;
            }
            let path_ref = std::path::Path::new(path);
            let mut marker = crate::credits::from_chapters(ffprobe, path_ref, *duration).await;
            if marker.is_none() {
                // Nearest other episodes on each side; another release of the same episode would match far more than
                // the credits.
                let before = eps[..i].iter().rev().filter(|o| o.3 != *episode).take(3);
                let after = eps[i + 1..].iter().filter(|o| o.3 != *episode).take(3);
                let neighbours: Vec<_> = before.chain(after).collect();
                let mut others = vec![];
                for (oid, opath, odur, ..) in std::iter::once(&eps[i]).chain(neighbours.iter().copied()) {
                    if !prints.contains_key(oid) {
                        match crate::credits::fingerprint(ffmpeg, std::path::Path::new(opath), *odur, &cache, *oid).await {
                            Ok(fp) => {
                                prints.insert(*oid, fp);
                            }
                            Err(e) => tracing::warn!(file_id = oid, "fingerprint failed: {e:#}"),
                        }
                    }
                    if oid != id {
                        if let Some(fp) = prints.get(oid) {
                            others.push(fp.clone());
                        }
                    }
                }
                if let Some(own) = prints.get(id) {
                    marker = crate::credits::from_shared_audio(own, &others, *duration);
                }
            }
            if marker.is_none() {
                marker = picture_credits(ctx, *id, path_ref, *duration, 30).await;
            }
            found += marker.is_some() as usize;
            checked += 1;
            store_credits(ctx, *id, marker).await;
        }
    }
    let movies: Vec<(i64, String, f64)> = sqlx::query_as(
        "SELECT id, path, duration FROM files WHERE kind = 'movie' AND duration > 0 AND credits_version < ?",
    )
    .bind(crate::credits::VERSION)
    .fetch_all(&ctx.db)
    .await
    .unwrap_or_default();
    for (id, path, duration) in movies {
        let path = std::path::Path::new(&path);
        if downloading.contains(path) {
            continue;
        }
        let marker = match crate::credits::from_chapters(ffprobe, path, duration).await {
            Some(m) => Some(m),
            None => picture_credits(ctx, id, path, duration, 60).await,
        };
        found += marker.is_some() as usize;
        checked += 1;
        store_credits(ctx, id, marker).await;
    }

    if checked > 0 {
        tracing::info!(checked, found, secs = started.elapsed().as_secs(), "credits detection finished");
    }
}

async fn picture_credits(ctx: &Arc<Ctx>, id: i64, path: &std::path::Path, duration: f64, min_secs: usize) -> Option<crate::credits::Marker> {
    let probe: Option<(Option<Json<probe::MediaInfo>>,)> =
        sqlx::query_as("SELECT probe FROM files WHERE id = ?").bind(id).fetch_optional(&ctx.db).await.ok().flatten();
    let video = probe.and_then(|p| p.0).and_then(|p| p.0.video).unwrap_or_default();
    let lease = ctx.hw.acquire_decoder(crate::hwaccel::DecodeCodec::from_probe(&video.codec, video.bit_depth), crate::hwaccel::Purpose::Background);
    let decode = if lease.hw_decode { crate::hwaccel::decode_args(&lease.device, false) } else { vec![] };
    crate::credits::from_picture(&ctx.cfg.ffmpeg, &decode, path, duration, min_secs).await.unwrap_or_else(|e| {
        tracing::warn!(file_id = id, "credits detection failed: {e:#}");
        None
    })
}

async fn store_credits(ctx: &Arc<Ctx>, id: i64, marker: Option<crate::credits::Marker>) {
    let _ = sqlx::query("UPDATE files SET credits_start = ?, credits_source = ?, credits_version = ? WHERE id = ? AND credits_version < ?")
        .bind(marker.map(|m| m.start))
        .bind(marker.map(|m| m.source))
        .bind(crate::credits::VERSION)
        .bind(id)
        .bind(crate::credits::MANUAL)
        .execute(&ctx.db)
        .await;
}

/// Generate seek thumbnails for every matched file that lacks them, one at a time in the background.
pub async fn trickplay_pass(ctx: &Arc<Ctx>) {
    let Ok(_guard) = ctx.trickplay_lock.try_lock() else { return };
    let files: Vec<(i64, String, Json<probe::MediaInfo>)> = match sqlx::query_as(
        "SELECT id, path, probe FROM files WHERE kind IN ('movie', 'episode') AND probe IS NOT NULL ORDER BY added_at DESC",
    )
    .fetch_all(&ctx.db)
    .await
    {
        Ok(f) => f,
        Err(e) => return tracing::warn!("trickplay query failed: {e:#}"),
    };
    let downloading = ctx.partial.paths().await;
    for (id, path, media) in files {
        if downloading.contains(std::path::Path::new(&path)) {
            continue;
        }
        let video = media.video.as_ref();
        if video.is_some_and(|v| crate::transcode::REMUX_CODECS.contains(&v.codec.as_str()) && v.dolby_vision_profile != Some(5)) {
            if let Err(e) = ctx.keyframes.extract(id, std::path::Path::new(&path), media.duration.unwrap_or(0.0)).await {
                tracing::warn!(path, "keyframe index failed: {e:#}");
            }
        }
        if trickplay::dir(&ctx.cfg.data_dir, id).join("manifest.json").exists() {
            continue;
        }
        if let Err(e) = trickplay::generate(&ctx.hw, &ctx.cfg.data_dir, id, std::path::Path::new(&path), &media).await {
            tracing::warn!(path, "trickplay failed: {e:#}");
        }
    }
}

async fn scan_inner(ctx: &Arc<Ctx>, scope: Option<Vec<PathBuf>>) -> Result<ScanReport> {
    let mut report = ScanReport::default();
    ctx.set_phase("walking", 0, 0).await;
    let dirs = scope.clone().unwrap_or_else(|| ctx.cfg.media_dirs.clone());
    let found = tokio::task::spawn_blocking(move || walk(&dirs)).await?;
    report.files = found.len();

    let existing: HashMap<String, (i64, i64, i64, String)> =
        sqlx::query_as::<_, (i64, String, i64, i64, String)>("SELECT id, path, size, mtime, guess FROM files")
            .fetch_all(&ctx.db)
            .await?
            .into_iter()
            .map(|(id, path, size, mtime, guess)| (path, (id, size, mtime, guess)))
            .collect();

    let present: HashSet<String> = found.iter().map(|(p, ..)| p.to_string_lossy().into_owned()).collect();
    let in_scope = |p: &str| scope.as_ref().is_none_or(|dirs| dirs.iter().any(|d| std::path::Path::new(p).starts_with(d)));
    for (path, (id, ..)) in &existing {
        if !present.contains(path) && in_scope(path) {
            sqlx::query("DELETE FROM files WHERE id = ?").bind(id).execute(&ctx.db).await?;
            purge_file_caches(&ctx.cfg.data_dir, *id).await;
            report.removed += 1;
        }
    }

    let paths: Vec<PathBuf> = found.iter().map(|(p, ..)| p.clone()).collect();
    let guesses = parser::parse_batch(&paths);
    let mut disc_main: HashMap<&std::path::Path, (&PathBuf, i64)> = HashMap::new();
    for (path, size, _) in &found {
        if let Some(root) = parser::disc_root(path) {
            let e = disc_main.entry(root).or_insert((path, *size));
            if *size > e.1 {
                *e = (path, *size);
            }
        }
    }
    let is_disc_extra = |path: &PathBuf| parser::disc_root(path).is_some_and(|root| disc_main.get(root).is_some_and(|(main, _)| *main != path));
    let downloading = ctx.partial.paths().await;
    let mut tx = ctx.db.begin().await?;
    let mut stale = Vec::new();
    for ((path, size, mtime), guess) in found.iter().zip(&guesses) {
        let key = path.to_string_lossy().into_owned();
        // A downloading file changes on every scan; it is re-read once, when it is complete.
        if downloading.contains(path) && existing.contains_key(&key) {
            continue;
        }
        let guess_json = serde_json::to_string(guess)?;
        let kind = if parser::is_extra(path) || is_disc_extra(path) { "extra" } else { "pending" };
        match existing.get(&key) {
            None => {
                let size = match ctx.partial.size(path).await {
                    Some(final_size) => final_size as i64,
                    None => *size,
                };
                let id = sqlx::query("INSERT INTO files (path, size, mtime, guess, kind) VALUES (?, ?, ?, ?, ?)")
                    .bind(&key).bind(size).bind(mtime).bind(&guess_json).bind(kind)
                    .execute(&mut *tx).await?
                    .last_insert_rowid();
                stale.push(id);
                report.added += 1;
            }
            Some((id, s, m, _)) if s != size || m != mtime => {
                sqlx::query("UPDATE files SET size = ?, mtime = ?, guess = ?, kind = ?, probe = NULL, duration = NULL, movie_id = NULL,
                     credits_start = NULL, credits_source = NULL, credits_version = 0 WHERE id = ?")
                    .bind(size).bind(mtime).bind(&guess_json).bind(kind).bind(id)
                    .execute(&mut *tx).await?;
                sqlx::query("DELETE FROM file_episodes WHERE file_id = ?").bind(id).execute(&mut *tx).await?;
                stale.push(*id);
                report.changed += 1;
            }
            Some((id, _, _, g)) if *g != guess_json => {
                sqlx::query("UPDATE files SET guess = ?, kind = ?, movie_id = NULL WHERE id = ?")
                    .bind(&guess_json).bind(kind).bind(id)
                    .execute(&mut *tx).await?;
                sqlx::query("DELETE FROM file_episodes WHERE file_id = ?").bind(id).execute(&mut *tx).await?;
                report.changed += 1;
            }
            _ => {}
        }
    }
    tx.commit().await?;
    for id in stale {
        purge_file_caches(&ctx.cfg.data_dir, id).await;
    }

    let to_probe: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, path FROM files WHERE probe IS NULL AND kind != 'extra'").fetch_all(&ctx.db).await?;
    let total = to_probe.len();
    let probed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    futures::stream::iter(to_probe)
        .for_each_concurrent(4, |(id, path)| {
            let probed = probed.clone();
            async move {
                if let Err(e) = probe_file(ctx, id, std::path::Path::new(&path)).await {
                    tracing::warn!(path, "probe failed: {e:#}");
                }
                let n = probed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n % 10 == 0 || n == total {
                    ctx.set_phase("probing", n, total).await;
                }
            }
        })
        .await;
    report.probed = total;

    if ctx.tmdb().await.is_some() {
        let pending: Vec<(i64, String, String, Option<f64>)> =
            sqlx::query_as("SELECT id, path, guess, duration FROM files WHERE kind = 'pending'").fetch_all(&ctx.db).await?;
        let total = pending.len();
        let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let results: Vec<bool> = futures::stream::iter(pending)
            .map(|(id, path, guess, duration)| {
                let done = done.clone();
                async move {
                    let ok = match match_file(ctx, id, &path, &guess, duration).await {
                        Ok(matched) => matched,
                        Err(e) => {
                            tracing::warn!(path, "match failed: {e:#}");
                            false
                        }
                    };
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n % 10 == 0 || n == total {
                        ctx.set_phase("matching", n, total).await;
                    }
                    ok
                }
            })
            .buffer_unordered(6)
            .collect()
            .await;
        report.matched = results.iter().filter(|r| **r).count();
        report.unmatched = results.len() - report.matched;
    }

    sqlx::query("DELETE FROM movies WHERE id NOT IN (SELECT movie_id FROM files WHERE movie_id IS NOT NULL)").execute(&ctx.db).await?;
    sqlx::query(
        "DELETE FROM shows WHERE id NOT IN (SELECT e.show_id FROM episodes e JOIN file_episodes fe ON fe.episode_id = e.id)",
    )
    .execute(&ctx.db)
    .await?;
    tracing::info!(?report, "scan finished");
    Ok(report)
}

/// Probe a file and store what was found. A downloading file is read through its library stream, so ffprobe waits for
/// missing data instead of reading holes; it is only tried once its start is on disk, and re-probed when it finishes.
pub async fn probe_file(ctx: &Arc<Ctx>, id: i64, path: &std::path::Path) -> Result<Option<probe::MediaInfo>> {
    let info = if ctx.partial.contains(path).await {
        if !ctx.partial.head_ready(path, crate::partial::PROBE_HEAD).await {
            return Ok(None);
        }
        let extra = ["-rw_timeout".to_string(), "10000000".to_string()];
        let url = ctx.stream_url(id);
        match tokio::time::timeout(Duration::from_secs(30), probe::probe_input(&ctx.cfg.ffprobe, &extra, url.as_ref())).await {
            Ok(r) => r?,
            Err(_) => anyhow::bail!("timed out reading the downloaded part"),
        }
    } else {
        probe::probe(&ctx.cfg.ffprobe, path).await?
    };
    sqlx::query("UPDATE files SET probe = ?, duration = ? WHERE id = ?").bind(Json(&info)).bind(info.duration).bind(id).execute(&ctx.db).await?;
    Ok(Some(info))
}

async fn match_file(ctx: &Ctx, id: i64, path: &str, guess: &str, duration: Option<f64>) -> Result<bool> {
    let Some(tmdb) = ctx.tmdb().await else { anyhow::bail!("TMDB is not configured") };
    let tmdb = tmdb.as_ref();
    let manual: Option<(String, i64, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT kind, tmdb_id, season, episode FROM manual_matches WHERE path = ?")
            .bind(path)
            .fetch_optional(&ctx.db)
            .await?;
    let resolution = match manual {
        Some((kind, tmdb_id, _, _)) if kind == "movie" => Resolution::Movie(tmdb_id),
        Some((_, tmdb_id, Some(season), Some(episode))) => Resolution::Episodes { tv: tmdb_id, episodes: vec![(season, episode)] },
        _ => {
            let guess: Guess = serde_json::from_str(guess)?;
            resolve(tmdb, &guess, duration, std::path::Path::new(path)).await?
        }
    };
    apply(ctx, id, resolution).await
}

/// The best-scoring hits for the first title variant that matches at all, close enough to the best that the runtime
/// may decide between them.
async fn movie_candidates(tmdb: &Tmdb, variants: &[String], year: Option<i32>) -> Result<Vec<Scored<MovieHit>>> {
    for v in variants {
        let hits = tmdb.search_movie(v, year).await?;
        let Some(top) = hits.first().map(|h| h.score).filter(|s| *s >= MOVIE_MIN) else { continue };
        return Ok(hits.into_iter().filter(|h| h.score >= MOVIE_MIN && h.score >= top - MOVIE_RUNTIME_MARGIN).take(4).collect());
    }
    Ok(Vec::new())
}

#[derive(Debug, PartialEq)]
enum RuntimeFit {
    Fits,
    TooShort,
    TooLong,
}

fn runtime_fit(duration: Option<f64>, runtime_mins: Option<i64>) -> RuntimeFit {
    match (duration, runtime_mins) {
        (Some(d), Some(rt)) if rt > 0 && d < rt as f64 * 60.0 * 0.5 => RuntimeFit::TooShort,
        (Some(d), Some(rt)) if rt > 0 && d > rt as f64 * 60.0 * 1.5 + 600.0 => RuntimeFit::TooLong,
        _ => RuntimeFit::Fits,
    }
}

async fn best_tv(tmdb: &Tmdb, variants: &[String], year: Option<i32>) -> Result<Option<Scored<TvHit>>> {
    let mut misses = Vec::new();
    for v in variants {
        let hits = tmdb.search_tv(v, year).await?;
        if let Some(best) = hits.first().filter(|s| s.score >= TV_MIN) {
            return Ok(Some(best.clone()));
        }
        misses.push((v, year, hits));
        if year.is_some() {
            let hits = tmdb.search_tv(v, None).await?;
            if let Some(best) = hits.first().filter(|s| s.score >= TV_MIN) {
                return Ok(Some(best.clone()));
            }
            misses.push((v, None, hits));
        }
    }
    // Romaji and other names TMDB found through a show's alternative titles but doesn't return in the hit.
    let mut best: Option<Scored<TvHit>> = None;
    for (v, year, hits) in misses {
        for h in hits.into_iter().take(3) {
            let alts = tmdb.tv_alternative_titles(h.hit.id).await?;
            let titles: Vec<&str> = alts.iter().map(String::as_str).collect();
            let s = tmdb::score(v, year, &titles, tmdb::year_of(&h.hit.first_air_date), h.hit.popularity);
            if s >= TV_MIN && best.as_ref().is_none_or(|b| s > b.score) {
                best = Some(Scored { hit: h.hit, score: s });
            }
        }
        if best.is_some() {
            break;
        }
    }
    Ok(best)
}

/// `Shrek 3` style names: the nth released film of the base title's TMDB collection, else an exact `Title N` film.
async fn numbered_movie(tmdb: &Tmdb, base: &str, year: Option<i32>, n: u32) -> Result<Option<(i64, f64)>> {
    if let Some(b) = tmdb.search_movie(base, None).await?.into_iter().next().filter(|m| m.score >= MOVIE_MIN) {
        if let Some(c) = tmdb.movie(b.hit.id).await?.belongs_to_collection {
            let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
            let mut parts: Vec<_> = tmdb
                .collection(c.id)
                .await?
                .parts
                .into_iter()
                .filter(|p| p.release_date.as_deref().is_some_and(|d| !d.is_empty() && d <= today.as_str()))
                .collect();
            parts.sort_by(|a, b| a.release_date.cmp(&b.release_date));
            if let Some(p) = n.checked_sub(1).and_then(|i| parts.get(i as usize)) {
                return Ok(Some((p.id, b.score)));
            }
        }
    }
    Ok(tmdb
        .search_movie(&format!("{base} {n}"), year)
        .await?
        .into_iter()
        .next()
        .filter(|m| m.score >= SEQUEL_MIN)
        .map(|m| (m.hit.id, m.score)))
}

pub async fn resolve(tmdb: &Tmdb, guess: &Guess, duration: Option<f64>, path: &std::path::Path) -> Result<Resolution> {
    let variants = parser::title_variants(guess.title(), path);
    match guess {
        Guess::Movie { title, year } => {
            let candidates = movie_candidates(tmdb, &variants, *year).await?;
            if let Some(best) = candidates.first() {
                let mut details = Vec::new();
                for c in &candidates {
                    details.push(tmdb.movie(c.hit.id).await?);
                }
                let known = |d: &&crate::tmdb::MovieDetails| d.runtime.is_some_and(|r| r > 0);
                let fits = |d: &&crate::tmdb::MovieDetails| runtime_fit(duration, d.runtime) == RuntimeFit::Fits;
                if let Some(d) = details.iter().find(|d| known(d) && fits(d)).or_else(|| details.iter().find(fits)) {
                    return Ok(Resolution::Movie(d.id));
                }
                let details = &details[0];
                if runtime_fit(duration, details.runtime) != RuntimeFit::TooShort {
                    return Ok(Resolution::Movie(best.hit.id));
                }
                return Ok(Resolution::Unmatched(format!(
                    "Runtime {}m is too short for the movie \"{}\" ({}m); probably an episode",
                    duration.unwrap_or(0.0) as i64 / 60,
                    details.title,
                    details.runtime.unwrap_or(0)
                )));
            }
            if let Some(s) = best_tv(tmdb, &variants, *year).await?.filter(|s| s.score >= 0.9) {
                return Ok(Resolution::Unmatched(format!(
                    "Looks like the show \"{}\" but the file name has no episode number",
                    s.hit.name
                )));
            }
            Ok(Resolution::Unmatched(format!("No TMDB match for \"{title}\"")))
        }
        Guess::Episode { show, year, season, episodes } => {
            let tv = best_tv(tmdb, &variants, *year).await?;
            if season.is_none() && episodes.len() == 1 {
                if let Some((id, score)) = numbered_movie(tmdb, show, *year, episodes[0]).await? {
                    if tv.as_ref().is_none_or(|t| score > t.score + 0.02) {
                        return Ok(Resolution::Movie(id));
                    }
                }
            }
            let Some(tv) = tv else {
                return Ok(Resolution::Unmatched(format!("No TMDB show matches \"{show}\"")));
            };
            let details = tmdb.tv(tv.hit.id).await?;
            let mapped = map_episodes(&details, *season, episodes);
            if matches!(mapped, Resolution::Unmatched(_)) {
                if let Some(found) = episode_by_title(tmdb, &details, path).await? {
                    return Ok(found);
                }
                if let Some(found) = episode_by_cour(tmdb, &details, *season, episodes).await? {
                    return Ok(found);
                }
            }
            Ok(mapped)
        }
        Guess::DatedEpisode { show, date } => {
            let Some(tv) = best_tv(tmdb, &variants, None).await? else {
                return Ok(Resolution::Unmatched(format!("No TMDB show matches \"{show}\"")));
            };
            let details = tmdb.tv(tv.hit.id).await?;
            let year = &date[..4];
            let mut seasons: Vec<_> = details
                .seasons
                .iter()
                .filter(|s| s.season_number > 0 && s.air_date.as_deref().is_none_or(|d| d[..4.min(d.len())] <= *year))
                .collect();
            seasons.sort_by_key(|s| std::cmp::Reverse(s.season_number));
            for s in seasons.into_iter().take(4) {
                let season = tmdb.season(details.id, s.season_number).await?;
                if let Some(e) = season.episodes.iter().find(|e| e.air_date.as_deref() == Some(date)) {
                    return Ok(Resolution::Episodes { tv: details.id, episodes: vec![(e.season_number, e.episode_number)] });
                }
            }
            Ok(Resolution::Unmatched(format!("\"{}\" has no episode that aired on {date}", details.name)))
        }
    }
}

/// Fallback when numbering disagrees with TMDB: find the episode by the title in the file name, specials included.
async fn episode_by_title(tmdb: &Tmdb, details: &TvDetails, path: &std::path::Path) -> Result<Option<Resolution>> {
    let Some(title) = parser::episode_title(path) else { return Ok(None) };
    let wanted = parser::normalize(&title);
    let mut best: Option<(f64, i64, i64)> = None;
    for s in &details.seasons {
        let season = tmdb.season(details.id, s.season_number).await?;
        for e in &season.episodes {
            let Some(name) = &e.name else { continue };
            let score = strsim::jaro_winkler(&wanted, &parser::normalize(name));
            if score >= 0.93 && best.is_none_or(|b| score > b.0) {
                best = Some((score, e.season_number, e.episode_number));
            }
        }
    }
    Ok(best.map(|(_, s, e)| Resolution::Episodes { tv: details.id, episodes: vec![(s, e)] }))
}

/// Anime seasons TMDB merged into one long season (`Show TV-2` while TMDB only has Season 1):
/// the nth season is the nth run of episodes split by a long gap between air dates.
async fn episode_by_cour(tmdb: &Tmdb, details: &TvDetails, season: Option<u32>, episodes: &[u32]) -> Result<Option<Resolution>> {
    let Some(season) = season.filter(|&s| s >= 2) else { return Ok(None) };
    if details.seasons.iter().any(|s| s.season_number == season as i64) {
        return Ok(None);
    }
    let mut regular: Vec<_> = details.seasons.iter().filter(|s| s.season_number > 0).map(|s| s.season_number).collect();
    regular.sort();
    let mut aired = Vec::new();
    for n in regular {
        for e in tmdb.season(details.id, n).await?.episodes {
            aired.push((e.season_number, e.episode_number, e.air_date));
        }
    }
    let cours = split_cours(&aired);
    let Some(cour) = cours.get(season as usize - 1) else { return Ok(None) };
    let mapped: Option<Vec<_>> = episodes.iter().map(|&e| e.checked_sub(1).and_then(|i| cour.get(i as usize)).copied()).collect();
    Ok(mapped.filter(|m| !m.is_empty()).map(|eps| Resolution::Episodes { tv: details.id, episodes: eps }))
}

fn split_cours(aired: &[(i64, i64, Option<String>)]) -> Vec<Vec<(i64, i64)>> {
    let day = |d: &Option<String>| d.as_deref().and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
    let mut cours: Vec<Vec<(i64, i64)>> = Vec::new();
    let mut last: Option<chrono::NaiveDate> = None;
    for (s, e, date) in aired {
        let date = day(date);
        let gap = matches!((last, date), (Some(a), Some(b)) if (b - a).num_days() > 60);
        if cours.is_empty() || gap {
            cours.push(Vec::new());
        }
        cours.last_mut().unwrap().push((*s, *e));
        last = date.or(last);
    }
    cours
}

pub fn map_episodes(details: &TvDetails, season: Option<u32>, episodes: &[u32]) -> Resolution {
    let tv = details.id;
    let mut regular: Vec<_> = details.seasons.iter().filter(|s| s.season_number > 0).collect();
    regular.sort_by_key(|s| s.season_number);
    let count = |n: i64| details.seasons.iter().find(|s| s.season_number == n).and_then(|s| s.episode_count);

    // Explicit season: overflow into following seasons when TMDB splits a season differently.
    let in_season = |s: i64, e: i64| -> Option<(i64, i64)> {
        let mut season = s;
        let mut left = e;
        loop {
            let c = count(season)?;
            if left <= c {
                return Some((season, left));
            }
            left -= c;
            season += 1;
        }
    };
    let absolute = |n: i64| -> Option<(i64, i64)> {
        let mut left = n;
        for s in &regular {
            let c = s.episode_count?;
            if left <= c {
                return Some((s.season_number, left));
            }
            left -= c;
        }
        None
    };

    let mapped: Option<Vec<(i64, i64)>> = episodes
        .iter()
        .map(|&e| {
            let e = e as i64;
            if e < 1 {
                return None;
            }
            match season {
                Some(1) => in_season(1, e).or_else(|| absolute(e)),
                Some(s) => in_season(s as i64, e),
                None => absolute(e),
            }
        })
        .collect();
    match mapped {
        Some(eps) if !eps.is_empty() => Resolution::Episodes { tv, episodes: eps },
        _ => Resolution::Unmatched(format!(
            "\"{}\" has no {}episode {}",
            details.name,
            season.map(|s| format!("season {s} ")).unwrap_or_default(),
            episodes.iter().map(|e| e.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

async fn apply(ctx: &Ctx, file_id: i64, resolution: Resolution) -> Result<bool> {
    match resolution {
        Resolution::Movie(tmdb_id) => {
            let movie_id = store_movie(ctx, tmdb_id).await?;
            sqlx::query("DELETE FROM file_episodes WHERE file_id = ?").bind(file_id).execute(&ctx.db).await?;
            sqlx::query("UPDATE files SET kind = 'movie', movie_id = ?, match_note = NULL WHERE id = ?")
                .bind(movie_id).bind(file_id)
                .execute(&ctx.db).await?;
            Ok(true)
        }
        Resolution::Episodes { tv, episodes } => {
            let ids = store_episodes(ctx, tv, &episodes).await?;
            let mut tx = ctx.db.begin().await?;
            sqlx::query("DELETE FROM file_episodes WHERE file_id = ?").bind(file_id).execute(&mut *tx).await?;
            for eid in ids {
                sqlx::query("INSERT OR IGNORE INTO file_episodes (file_id, episode_id) VALUES (?, ?)")
                    .bind(file_id).bind(eid)
                    .execute(&mut *tx).await?;
            }
            sqlx::query("UPDATE files SET kind = 'episode', movie_id = NULL, match_note = NULL WHERE id = ?")
                .bind(file_id)
                .execute(&mut *tx).await?;
            tx.commit().await?;
            Ok(true)
        }
        Resolution::Unmatched(note) => {
            sqlx::query("DELETE FROM file_episodes WHERE file_id = ?").bind(file_id).execute(&ctx.db).await?;
            sqlx::query("UPDATE files SET kind = 'unmatched', movie_id = NULL, match_note = ? WHERE id = ?")
                .bind(note).bind(file_id)
                .execute(&ctx.db).await?;
            Ok(false)
        }
    }
}

fn genre_names(g: &[crate::tmdb::Genre]) -> Vec<String> {
    g.iter().map(|g| g.name.clone()).collect()
}

async fn store_movie(ctx: &Ctx, tmdb_id: i64) -> Result<i64> {
    if let Some((id,)) = sqlx::query_as::<_, (i64,)>("SELECT id FROM movies WHERE tmdb_id = ?").bind(tmdb_id).fetch_optional(&ctx.db).await? {
        return Ok(id);
    }
    let Some(tmdb) = ctx.tmdb().await else { anyhow::bail!("TMDB is not configured") };
    let m = tmdb.movie(tmdb_id).await?;
    sqlx::query(
        "INSERT INTO movies (tmdb_id, title, original_title, year, overview, tagline, poster_path, backdrop_path, runtime, rating, genres, release_date, cast_json)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (tmdb_id) DO NOTHING",
    )
    .bind(m.id).bind(&m.title).bind(&m.original_title).bind(crate::tmdb::year_of(&m.release_date))
    .bind(&m.overview).bind(m.tagline.as_deref().filter(|t| !t.is_empty())).bind(&m.poster_path).bind(&m.backdrop_path)
    .bind(m.runtime).bind(m.vote_average).bind(Json(genre_names(&m.genres))).bind(&m.release_date)
    .bind(Json(m.credits.cast.iter().take(20).collect::<Vec<_>>()))
    .execute(&ctx.db)
    .await?;
    let (id,): (i64,) = sqlx::query_as("SELECT id FROM movies WHERE tmdb_id = ?").bind(tmdb_id).fetch_one(&ctx.db).await?;
    Ok(id)
}

async fn store_episodes(ctx: &Ctx, tv_id: i64, episodes: &[(i64, i64)]) -> Result<Vec<i64>> {
    let Some(tmdb) = ctx.tmdb().await else { anyhow::bail!("TMDB is not configured") };
    let tmdb = tmdb.as_ref();
    let show_id = match sqlx::query_as::<_, (i64,)>("SELECT id FROM shows WHERE tmdb_id = ?").bind(tv_id).fetch_optional(&ctx.db).await? {
        Some((id,)) => id,
        None => {
            let t = tmdb.tv(tv_id).await?;
            sqlx::query(
                "INSERT INTO shows (tmdb_id, title, original_title, year, overview, poster_path, backdrop_path, rating, genres, first_air_date, status, cast_json)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (tmdb_id) DO NOTHING",
            )
            .bind(t.id).bind(&t.name).bind(&t.original_name).bind(crate::tmdb::year_of(&t.first_air_date))
            .bind(&t.overview).bind(&t.poster_path).bind(&t.backdrop_path).bind(t.vote_average)
            .bind(Json(genre_names(&t.genres))).bind(&t.first_air_date).bind(&t.status)
            .bind(Json(t.credits.cast.iter().take(20).collect::<Vec<_>>()))
            .execute(&ctx.db)
            .await?;
            sqlx::query_as::<_, (i64,)>("SELECT id FROM shows WHERE tmdb_id = ?").bind(tv_id).fetch_one(&ctx.db).await?.0
        }
    };

    let seasons: HashSet<i64> = episodes.iter().map(|(s, _)| *s).collect();
    for season in seasons {
        let known: Option<(i64,)> = sqlx::query_as("SELECT id FROM seasons WHERE show_id = ? AND season_number = ?")
            .bind(show_id).bind(season)
            .fetch_optional(&ctx.db).await?;
        if known.is_some() {
            continue;
        }
        let s = tmdb.season(tv_id, season).await?;
        let mut tx = ctx.db.begin().await?;
        sqlx::query(
            "INSERT INTO seasons (show_id, season_number, name, overview, poster_path, air_date, episode_count)
             VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT (show_id, season_number) DO NOTHING",
        )
        .bind(show_id).bind(s.season_number).bind(&s.name).bind(&s.overview).bind(&s.poster_path).bind(&s.air_date)
        .bind(s.episodes.len() as i64)
        .execute(&mut *tx).await?;
        for e in &s.episodes {
            sqlx::query(
                "INSERT INTO episodes (show_id, season_number, episode_number, title, overview, still_path, air_date, runtime, rating)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (show_id, season_number, episode_number) DO UPDATE SET
                   title = excluded.title, overview = excluded.overview, still_path = excluded.still_path,
                   air_date = excluded.air_date, runtime = excluded.runtime, rating = excluded.rating",
            )
            .bind(show_id).bind(e.season_number).bind(e.episode_number).bind(&e.name).bind(&e.overview)
            .bind(&e.still_path).bind(&e.air_date).bind(e.runtime).bind(e.vote_average)
            .execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }

    let mut ids = vec![];
    for (season, episode) in episodes {
        let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM episodes WHERE show_id = ? AND season_number = ? AND episode_number = ?")
            .bind(show_id).bind(season).bind(episode)
            .fetch_optional(&ctx.db).await?;
        let id = match row {
            Some((id,)) => id,
            None => {
                sqlx::query("INSERT INTO episodes (show_id, season_number, episode_number) VALUES (?, ?, ?) ON CONFLICT DO NOTHING")
                    .bind(show_id).bind(season).bind(episode)
                    .execute(&ctx.db).await?;
                sqlx::query_as::<_, (i64,)>("SELECT id FROM episodes WHERE show_id = ? AND season_number = ? AND episode_number = ?")
                    .bind(show_id).bind(season).bind(episode)
                    .fetch_one(&ctx.db).await?.0
            }
        };
        ids.push(id);
    }
    Ok(ids)
}

pub async fn manual_match(ctx: &Arc<Ctx>, file_id: i64, kind: &str, tmdb_id: i64, season: Option<i64>, episode: Option<i64>) -> Result<bool> {
    let (path,): (String,) = sqlx::query_as("SELECT path FROM files WHERE id = ?").bind(file_id).fetch_one(&ctx.db).await?;
    sqlx::query(
        "INSERT INTO manual_matches (path, kind, tmdb_id, season, episode) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (path) DO UPDATE SET kind = excluded.kind, tmdb_id = excluded.tmdb_id, season = excluded.season, episode = excluded.episode",
    )
    .bind(&path).bind(kind).bind(tmdb_id).bind(season).bind(episode)
    .execute(&ctx.db)
    .await?;
    let resolution = if kind == "movie" {
        Resolution::Movie(tmdb_id)
    } else {
        Resolution::Episodes { tv: tmdb_id, episodes: vec![(season.unwrap_or(1), episode.unwrap_or(1))] }
    };
    apply(ctx, file_id, resolution).await
}

/// Caches named only by file id. SQLite reuses the id of a deleted row, so they must go whenever an id is freed,
/// handed to a new file, or its file changes.
pub async fn purge_file_caches(data: &std::path::Path, id: i64) {
    let _ = tokio::fs::remove_dir_all(trickplay::dir(data, id)).await;
    let _ = tokio::fs::remove_file(crate::credits::cache_dir(data).join(format!("{id}.fp"))).await;
    if let Ok(mut dir) = tokio::fs::read_dir(data.join("subtitles")).await {
        let prefix = format!("{id}-");
        while let Ok(Some(e)) = dir.next_entry().await {
            if e.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = tokio::fs::remove_file(e.path()).await;
            }
        }
    }
}

/// Removes id-keyed caches left behind before purging existed: ids that no longer exist, or caches older than the
/// file that now owns the id.
pub async fn sweep_stale_caches(ctx: &Ctx) -> Result<usize> {
    let added: HashMap<i64, i64> =
        sqlx::query_as::<_, (i64, i64)>("SELECT id, CAST(strftime('%s', added_at) AS INTEGER) FROM files")
            .fetch_all(&ctx.db)
            .await?
            .into_iter()
            .collect();
    let data = &ctx.cfg.data_dir;
    let id_of = |name: &str, dir: &str| -> Option<i64> {
        match dir {
            "trickplay" => name.parse().ok(),
            "fingerprints" => name.strip_suffix(".fp")?.parse().ok(),
            _ => name.split('-').next()?.parse().ok(),
        }
    };
    let mut doomed = HashSet::new();
    for dir in ["trickplay", "fingerprints", "subtitles"] {
        let Ok(mut entries) = tokio::fs::read_dir(data.join(dir)).await else { continue };
        while let Ok(Some(e)) = entries.next_entry().await {
            let Some(id) = id_of(&e.file_name().to_string_lossy(), dir) else { continue };
            let created = e.metadata().await.ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            let stale = match (added.get(&id), created) {
                (None, _) => true,
                (Some(&added_at), Some(t)) => (t.as_secs() as i64) < added_at,
                _ => false,
            };
            if stale {
                doomed.insert(id);
            }
        }
    }
    for id in &doomed {
        purge_file_caches(data, *id).await;
    }
    Ok(doomed.len())
}

#[cfg(test)]
mod tests {
    use super::{purge_file_caches, runtime_fit, split_cours, RuntimeFit};

    #[test]
    fn merged_season_splits_into_cours() {
        let d = |s: &str| Some(s.to_string());
        let aired = [
            (1, 1, d("2023-10-22")), (1, 2, d("2023-10-29")), (1, 3, d("2025-01-10")),
            (1, 4, None), (1, 5, d("2025-01-24")), (1, 6, d("2026-10-02")),
        ];
        assert_eq!(split_cours(&aired), vec![vec![(1, 1), (1, 2)], vec![(1, 3), (1, 4), (1, 5)], vec![(1, 6)]]);
    }

    #[test]
    fn runtime_fit_rejects_shorts_and_episodes() {
        assert_eq!(runtime_fit(Some(6543.0), Some(18)), RuntimeFit::TooLong);
        assert_eq!(runtime_fit(Some(6543.0), Some(108)), RuntimeFit::Fits);
        assert_eq!(runtime_fit(Some(8100.0), Some(108)), RuntimeFit::Fits);
        assert_eq!(runtime_fit(Some(2700.0), Some(120)), RuntimeFit::TooShort);
        assert_eq!(runtime_fit(None, Some(18)), RuntimeFit::Fits);
        assert_eq!(runtime_fit(Some(6543.0), None), RuntimeFit::Fits);
    }

    #[tokio::test]
    async fn purge_removes_only_that_ids_caches() {
        let data = std::env::temp_dir().join(format!("ciniva-purge-{}", std::process::id()));
        for d in ["trickplay/825", "trickplay/82", "fingerprints", "subtitles"] {
            std::fs::create_dir_all(data.join(d)).unwrap();
        }
        for f in ["trickplay/825/1.jpg", "trickplay/82/1.jpg", "fingerprints/825.fp", "fingerprints/82.fp", "subtitles/825-2.vtt", "subtitles/82-5.vtt"] {
            std::fs::write(data.join(f), b"x").unwrap();
        }
        purge_file_caches(&data, 825).await;
        assert!(!data.join("trickplay/825").exists());
        assert!(!data.join("fingerprints/825.fp").exists());
        assert!(!data.join("subtitles/825-2.vtt").exists());
        assert!(data.join("trickplay/82/1.jpg").exists());
        assert!(data.join("fingerprints/82.fp").exists());
        assert!(data.join("subtitles/82-5.vtt").exists());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
