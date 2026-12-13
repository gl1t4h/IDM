//! Download engine: ask the server about the file, split it into byte ranges
//! and fetch every range on its own connection.

use crate::progress::Progress;
use crate::state::{SegmentState, State, STATE_VERSION};
use crate::util::{disposition_filename, sanitize_filename, url_filename};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
    LAST_MODIFIED, RANGE,
};
use reqwest::{Client, StatusCode, Url};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::time::MissedTickBehavior;

/// Bytes kept in memory for each connection before they go to disk. Small on
/// purpose: with 16 connections the whole program holds 1 MiB of buffers, not
/// 16 MiB, and 64 KiB writes are still few system calls.
const WRITE_BUFFER: usize = 64 * 1024;
/// Parts for each connection. With two parts, a fast connection takes a second
/// part when it is done, so one slow part does not hold up the end of the file.
const PARTS_PER_CONNECTION: usize = 2;
/// Do not make parts smaller than this: small parts are slower than one stream.
const MIN_SEGMENT: u64 = 256 * 1024;
/// How often saved progress goes to disk.
const STATE_SAVE_INTERVAL: Duration = Duration::from_secs(2);
/// Seconds to wait for the server to start an answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Stack for each runtime thread. A download task needs much less than this.
const THREAD_STACK: usize = 512 * 1024;

#[derive(Clone)]
pub struct Options {
    pub connections: usize,
    pub retries: u32,
    pub connect_timeout: Duration,
    pub headers: Vec<(String, String)>,
    pub no_resume: bool,
    /// Where progress goes: the terminal bar or the window.
    pub progress: Arc<dyn Progress>,
}

/// More connections than CPU cores gives speed here, because the work is
/// waiting for the network, not computing. Cap it so servers do not refuse us.
pub fn default_connections() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cpus * 4).clamp(4, 16)
}

/// Threads for the async runtime. The work waits for the network, so a few
/// threads do the job of many, and each thread costs memory.
fn io_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 4)
}

/// The async runtime used by the command line and by the window. Small stacks
/// and few threads keep the memory use of the program low.
pub fn build_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(io_threads())
        .thread_stack_size(THREAD_STACK)
        .enable_all()
        .build()
        .context("cannot start the async runtime")
}

/// The HTTP client used by the command line and by the window.
pub fn build_client(connections: usize, connect_timeout: Duration) -> Result<Client> {
    Client::builder()
        .user_agent(concat!("idm/", env!("CARGO_PKG_VERSION")))
        // Send small packets at once: less delay on range requests.
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(connections + 2)
        .connect_timeout(connect_timeout)
        .build()
        .context("cannot start the HTTP client")
}

impl Options {
    /// Options with the usual defaults. Used by the window.
    pub fn with_progress(progress: Arc<dyn Progress>) -> Self {
        Self {
            connections: default_connections(),
            retries: 8,
            connect_timeout: CONNECT_TIMEOUT,
            headers: Vec::new(),
            no_resume: false,
            progress,
        }
    }
}

/// Where the file must go.
#[derive(Debug, Clone)]
pub enum Destination {
    /// Use this path as it is.
    Exact(PathBuf),
    /// Use the server file name inside this folder.
    InDir(PathBuf),
}

#[derive(Debug, Clone)]
struct Meta {
    url: Url,
    len: Option<u64>,
    ranges: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    filename: Option<String>,
}

/// Download one URL. Returns the path of the finished file.
pub async fn download(
    client: &Client,
    raw_url: &str,
    dest: Destination,
    opts: &Arc<Options>,
    cancel: Arc<AtomicBool>,
) -> Result<PathBuf> {
    let meta = probe(client, raw_url, opts).await?;
    let path = resolve_path(&dest, &meta);
    // One shared header map for every connection: no copy for each worker.
    let headers = Arc::new(header_map(opts)?);
    let sink = opts.progress.clone();
    let name = file_name(&path);

    let path = match (meta.len, meta.ranges) {
        (Some(0), _) => {
            std::fs::File::create(&path)
                .with_context(|| format!("cannot create {}", path.display()))?;
            sink.start(&name, Some(0), 0);
            sink.finish();
            return Ok(path);
        }
        (Some(total), true) => {
            download_ranges(client, &meta, total, &path, headers, opts, &sink, cancel).await?
        }
        _ => download_stream(client, &meta, &path, &headers, opts, &sink, cancel).await?,
    };
    Ok(path)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn header_map(opts: &Options) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (name, value) in &opts.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("bad header name: {name}"))?;
        let value = HeaderValue::from_str(value)
            .with_context(|| format!("bad header value for {name}"))?;
        map.insert(name, value);
    }
    Ok(map)
}

fn resolve_path(dest: &Destination, meta: &Meta) -> PathBuf {
    match dest {
        Destination::Exact(path) => path.clone(),
        Destination::InDir(dir) => {
            let name = meta
                .filename
                .clone()
                .or_else(|| url_filename(&meta.url))
                .unwrap_or_else(|| "download".to_string());
            let _ = std::fs::create_dir_all(dir);
            dir.join(sanitize_filename(&name))
        }
    }
}

/// Ask the server for the first byte of the file. This tells us the size,
/// whether ranges work, and the real file name.
async fn probe(client: &Client, raw_url: &str, opts: &Options) -> Result<Meta> {
    let url = Url::parse(raw_url).with_context(|| format!("invalid URL: {raw_url}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("only http and https URLs are supported");
    }

    let headers = header_map(opts)?;
    let mut attempt = 0u32;
    let response = loop {
        let send = client
            .get(url.clone())
            .headers(headers.clone())
            .header(RANGE, "bytes=0-0")
            .send()
            .await;
        match send {
            Ok(response)
                if response.status().is_server_error()
                    || response.status() == StatusCode::TOO_MANY_REQUESTS =>
            {
                let wait = retry_after(&response);
                let code = response.status().as_u16();
                attempt += 1;
                if attempt > opts.retries {
                    bail!("server answered HTTP {code} {attempt} times for {url}");
                }
                backoff_for(attempt, wait).await;
            }
            Ok(response) => break response,
            Err(err) => {
                attempt += 1;
                if attempt > opts.retries {
                    return Err(err).with_context(|| format!("cannot connect to {url}"));
                }
                backoff(attempt).await;
            }
        }
    };

    let status = response.status();
    let headers = response.headers().clone();
    let final_url = response.url().clone();
    if !status.is_success() {
        bail!("server answered HTTP {} for {}", status.as_u16(), final_url);
    }

    let mut len = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let mut ranges = status == StatusCode::PARTIAL_CONTENT;

    if let Some(range) = headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
        // bytes 0-0/12345
        let total = range
            .rsplit('/')
            .next()
            .map(|v| v.trim())
            .and_then(|v| v.parse::<u64>().ok());
        match total {
            Some(total) => len = Some(total),
            // A 206 without a total size cannot be split.
            None => {
                len = None;
                ranges = false;
            }
        }
    }

    let filename = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(disposition_filename)
        .or_else(|| url_filename(&final_url));

    Ok(Meta {
        url: final_url,
        len,
        ranges,
        etag: headers.get(ETAG).and_then(|v| v.to_str().ok()).map(str::to_string),
        last_modified: headers
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        filename,
    })
}

fn plan_segments(total: u64, connections: usize) -> Vec<SegmentState> {
    // Keep parts big enough to be worth a separate connection.
    let max_parts = (total / MIN_SEGMENT).max(1) as usize;
    let wanted = connections.max(1).saturating_mul(PARTS_PER_CONNECTION);
    let parts = wanted.min(max_parts).max(1);
    let chunk = (total / parts as u64).max(1);

    let mut segments = Vec::with_capacity(parts);
    let mut start = 0u64;
    for i in 0..parts {
        let end = if i + 1 == parts {
            total - 1
        } else {
            (start + chunk - 1).min(total - 1)
        };
        segments.push(SegmentState {
            start,
            end,
            done: 0,
        });
        start = end + 1;
        if start >= total {
            break;
        }
    }
    segments
}

fn state_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".idm.json");
    PathBuf::from(name)
}

fn snapshot(segments: &[SegmentState], counters: &[AtomicU64]) -> Vec<SegmentState> {
    segments
        .iter()
        .zip(counters)
        .map(|(segment, counter)| SegmentState {
            start: segment.start,
            end: segment.end,
            done: counter.load(Ordering::Relaxed).min(segment.len()),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn download_ranges(
    client: &Client,
    meta: &Meta,
    total: u64,
    path: &Path,
    headers: Arc<HeaderMap>,
    opts: &Arc<Options>,
    sink: &Arc<dyn Progress>,
    cancel: Arc<AtomicBool>,
) -> Result<PathBuf> {
    let state_path = state_path_for(path);

    let saved = if opts.no_resume {
        None
    } else {
        State::load(&state_path)
    };
    let resumable = saved.and_then(|state| {
        let good = state.matches(meta.url.as_str(), total, &meta.etag, &meta.last_modified)
            && !state.segments.is_empty()
            && state.segments.iter().all(SegmentState::is_valid);
        good.then_some(state.segments)
    });

    let segments: Vec<SegmentState> = resumable
        .clone()
        .unwrap_or_else(|| plan_segments(total, opts.connections));

    // A saved state file is only useful when the file on disk really holds that data.
    let existing = tokio::fs::metadata(path).await.map(|m| m.len()).unwrap_or(0);
    let resume_bytes: u64 = segments.iter().map(|s| s.done).sum();
    let resuming = resumable.is_some() && existing >= resume_bytes && existing > 0;

    let segments = if resuming {
        segments
    } else {
        plan_segments(total, opts.connections)
    };

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(!resuming)
        .open(path)
        .await
        .with_context(|| format!("cannot open {}", path.display()))?;
    // Reserve the space up front: less file fragmentation while writing.
    file.set_len(total).await?;
    drop(file);

    let already_done: u64 = segments.iter().map(|s| s.done).sum();
    sink.start(&file_name(path), Some(total), already_done);

    // One shared list of parts and one shared counter of finished parts. A
    // worker takes the next free part, so the parts are spread over the
    // connections without a lock and without a copy for each worker.
    let segments: Arc<Vec<SegmentState>> = Arc::new(segments);
    let counters: Arc<Vec<AtomicU64>> = Arc::new(
        segments
            .iter()
            .map(|s| AtomicU64::new(s.done))
            .collect(),
    );
    let next = Arc::new(AtomicUsize::new(0));

    let stop = Arc::new(AtomicBool::new(false));

    // Save progress on a timer, so a crash or a power cut loses at most 2 seconds.
    let saver = {
        let counters = counters.clone();
        let segments = segments.clone();
        let state_path = state_path.clone();
        let stop = stop.clone();
        let url = meta.url.to_string();
        let etag = meta.etag.clone();
        let last_modified = meta.last_modified.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(STATE_SAVE_INTERVAL);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let state = State {
                    version: STATE_VERSION,
                    url: url.clone(),
                    total,
                    etag: etag.clone(),
                    last_modified: last_modified.clone(),
                    segments: snapshot(&segments, &counters),
                };
                let _ = state.save(&state_path);
            }
        })
    };

    let worker_count = opts.connections.max(1).min(segments.len()).max(1);
    let mut workers = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let client = client.clone();
        let url = meta.url.clone();
        let headers = headers.clone();
        let path = path.to_path_buf();
        let segments = segments.clone();
        let next = next.clone();
        let counters = counters.clone();
        let sink = sink.clone();
        let cancel = cancel.clone();
        let retries = opts.retries;
        workers.push(tokio::spawn(async move {
            segment_worker(
                client, url, headers, path, segments, next, counters, retries, sink, cancel,
            )
            .await
        }));
    }

    let mut first_error: Option<anyhow::Error> = None;
    for worker in workers {
        match worker.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                cancel.store(true, Ordering::SeqCst);
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
            Err(err) => {
                cancel.store(true, Ordering::SeqCst);
                if first_error.is_none() {
                    first_error = Some(anyhow!("download worker stopped: {err}"));
                }
            }
        }
    }

    stop.store(true, Ordering::SeqCst);
    let _ = saver.await;

    let finished = segments
        .iter()
        .zip(counters.iter())
        .all(|(segment, counter)| counter.load(Ordering::Relaxed) >= segment.len());

    if finished {
        let _ = std::fs::remove_file(&state_path);
        sink.finish();
        return Ok(path.to_path_buf());
    }

    // Keep the state file: the next run continues from here.
    let state = State {
        version: STATE_VERSION,
        url: meta.url.to_string(),
        total,
        etag: meta.etag.clone(),
        last_modified: meta.last_modified.clone(),
        segments: snapshot(&segments, &counters),
    };
    let _ = state.save(&state_path);
    sink.stop();

    if let Some(err) = first_error {
        return Err(err);
    }
    if cancel.load(Ordering::SeqCst) {
        bail!("stopped; progress saved, run the same command again to continue");
    }
    bail!("download did not finish; run the same command again to continue")
}

#[allow(clippy::too_many_arguments)]
async fn segment_worker(
    client: Client,
    url: Url,
    headers: Arc<HeaderMap>,
    path: PathBuf,
    segments: Arc<Vec<SegmentState>>,
    next: Arc<AtomicUsize>,
    counters: Arc<Vec<AtomicU64>>,
    retries: u32,
    sink: Arc<dyn Progress>,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    // One file handle and one small buffer for the whole worker. The parts do
    // not overlap, so no lock is needed and all writes can run at the same time.
    let mut file = OpenOptions::new()
        .write(true)
        .open(&path)
        .await
        .with_context(|| format!("cannot open {}", path.display()))?;
    let mut buffer: Vec<u8> = Vec::with_capacity(WRITE_BUFFER);

    // Take the next free part until no part is left.
    while !cancel.load(Ordering::Relaxed) {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(segment) = segments.get(index) else {
            break;
        };
        let end = segment.end;
        let mut pos = segment.start + segment.done;
        if pos > end {
            continue;
        }
        let counter = &counters[index];
        file.seek(SeekFrom::Start(pos)).await?;
        let mut attempt = 0u32;

        while pos <= end {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let range = format!("bytes={}-{}", pos, end);
            let response = match client
                .get(url.clone())
                .headers(headers.as_ref().clone())
                .header(RANGE, range)
                .send()
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    attempt += 1;
                    if attempt > retries {
                        bail!("connection failed {} times: {err}", retries);
                    }
                    backoff(attempt).await;
                    continue;
                }
            };

            let status = response.status();
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                break;
            }
            if !status.is_success() {
                if status.is_client_error()
                    && status != StatusCode::REQUEST_TIMEOUT
                    && status != StatusCode::TOO_MANY_REQUESTS
                {
                    bail!("server answered HTTP {}", status.as_u16());
                }
                // A busy server tells us how long to wait.
                let wait = retry_after(&response);
                attempt += 1;
                if attempt > retries {
                    bail!("server answered HTTP {} {} times", status.as_u16(), retries);
                }
                backoff_for(attempt, wait).await;
                continue;
            }
            if status == StatusCode::OK && pos > segment.start {
                bail!("server stopped accepting range requests; try again with --connections 1");
            }

            let before = pos;
            let mut stream = response.bytes_stream();
            while let Some(item) = stream.next().await {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(_) => break,
                };
                if chunk.is_empty() {
                    continue;
                }
                let room = (end - pos + 1) as usize;
                let take = chunk.len().min(room);
                buffer.extend_from_slice(&chunk[..take]);
                pos += take as u64;
                sink.add(take as u64);

                if buffer.len() >= WRITE_BUFFER {
                    file.write_all(&buffer).await?;
                    counter.fetch_add(buffer.len() as u64, Ordering::Relaxed);
                    buffer.clear();
                }
                if pos > end {
                    break;
                }
            }

            if !buffer.is_empty() {
                file.write_all(&buffer).await?;
                counter.fetch_add(buffer.len() as u64, Ordering::Relaxed);
                buffer.clear();
            }

            if pos == before {
                attempt += 1;
                if attempt > retries {
                    bail!("server sent no data {} times", retries);
                }
                backoff(attempt).await;
            } else {
                attempt = 0;
            }
        }
    }

    file.flush().await?;
    Ok(())
}

/// Seconds the server asked us to wait, from a `Retry-After` header.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    let secs: u64 = value.trim().parse().ok()?;
    Some(Duration::from_secs(secs.min(120)))
}

async fn backoff(attempt: u32) {
    backoff_for(attempt, None).await;
}

/// Wait before the next try. Jitter keeps all connections from retrying at the
/// same moment, which would hit a busy server with a new burst.
async fn backoff_for(attempt: u32, server_wait: Option<Duration>) {
    if let Some(wait) = server_wait {
        tokio::time::sleep(wait).await;
        return;
    }
    let base = 250u64.saturating_mul(1u64 << attempt.min(6));
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_millis()))
        .unwrap_or(0);
    tokio::time::sleep(Duration::from_millis((base + jitter).min(20_000))).await;
}

/// Servers without range support: one plain GET, no resume.
async fn download_stream(
    client: &Client,
    meta: &Meta,
    path: &Path,
    headers: &HeaderMap,
    opts: &Options,
    sink: &Arc<dyn Progress>,
    cancel: Arc<AtomicBool>,
) -> Result<PathBuf> {
    sink.start(&file_name(path), meta.len, 0);

    let mut attempt = 0u32;
    loop {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .await
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut writer = tokio::io::BufWriter::with_capacity(WRITE_BUFFER, file);

        let request = client
            .get(meta.url.clone())
            .headers(headers.clone())
            .send()
            .await;

        let response = match request {
            Ok(response) => response,
            Err(err) => {
                attempt += 1;
                if attempt > opts.retries {
                    bail!("connection failed {} times: {err}", opts.retries);
                }
                backoff(attempt).await;
                continue;
            }
        };

        let status = response.status();
        if !status.is_success() {
            if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
                bail!("server answered HTTP {}", status.as_u16());
            }
            let wait = retry_after(&response);
            attempt += 1;
            if attempt > opts.retries {
                bail!("server answered HTTP {} {} times", status.as_u16(), opts.retries);
            }
            backoff_for(attempt, wait).await;
            continue;
        }

        if let Some(len) = response.content_length() {
            if len > 0 {
                sink.set_total(len);
            }
        }

        sink.reset();
        let mut failed = false;
        let mut stream = response.bytes_stream();
        while let Some(item) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                failed = true;
                break;
            }
            match item {
                Ok(chunk) => {
                    writer.write_all(&chunk).await?;
                    sink.add(chunk.len() as u64);
                }
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        writer.flush().await?;
        drop(writer);

        if cancel.load(Ordering::Relaxed) {
            sink.stop();
            bail!("stopped; this server cannot resume, so the next run starts again");
        }
        if failed {
            attempt += 1;
            if attempt > opts.retries {
                sink.stop();
                bail!("download broke off {} times", opts.retries);
            }
            backoff(attempt).await;
            continue;
        }
        break;
    }

    sink.finish();
    Ok(path.to_path_buf())
}
