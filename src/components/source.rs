//! Finding songs with yt-dlp and opening their audio streams.

use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Client as HttpClient;
use serenity::async_trait;
use songbird::input::core::io::MediaSource;
use songbird::input::metadata::YoutubeDlOutput;
use songbird::input::{AudioStream, AudioStreamError, Compose, Input, YoutubeDl};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};
use url::Url;

/// Time for a yt-dlp run plus the wait until YouTube accepts the new URL
pub const REFRESH_LEAD: Duration = Duration::from_secs(30);
const YTDLP_TIMEOUT: Duration = Duration::from_secs(45);
const STREAM_TIMEOUT: Duration = Duration::from_secs(20);
/// Stream URLs expire
const LOOKUP_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_AVAILABILITY_WAIT: Duration = Duration::from_secs(30);
/// yt-dlp reports availability in whole seconds
const AVAILABILITY_MARGIN: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// Same format choice as songbird's `YoutubeDl`.
const FORMAT: &str = "ba[abr>0][vcodec=none]/best";

type Stream = AudioStream<Box<dyn MediaSource>>;

#[derive(Debug)]
pub enum SourceError {
    NotFound,
    LiveStream,
    TimedOut(&'static str),
    YtDlp(String),
    Stream(String),
}

impl SourceError {
    /// Safe to show in Discord
    pub fn user_message(&self) -> &'static str {
        match self {
            SourceError::NotFound => "No results found.",
            SourceError::LiveStream => "Live streams are not supported.",
            SourceError::TimedOut(_) => "It took too long to load.",
            SourceError::YtDlp(_) => "It is unavailable or could not be loaded.",
            SourceError::Stream(_) => "Its audio could not be opened.",
        }
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceError::NotFound => write!(f, "no results"),
            SourceError::LiveStream => write!(f, "live streams are not supported"),
            SourceError::TimedOut(step) => write!(f, "{step} timed out"),
            SourceError::YtDlp(reason) => write!(f, "yt-dlp failed: {reason}"),
            SourceError::Stream(reason) => write!(f, "could not open stream: {reason}"),
        }
    }
}

impl std::error::Error for SourceError {}

#[derive(Debug)]
pub struct Lookup {
    output: YoutubeDlOutput,
    /// Page URL if known, used to extract the same song again.
    target: String,
    fetched: Instant,
    /// YouTube answers 403 if the stream is opened before this
    available: Instant,
}

impl Lookup {
    pub fn title(&self) -> &str {
        self.output.title.as_deref().unwrap_or("Unknown")
    }

    pub fn page_url(&self) -> &str {
        self.output.webpage_url.as_deref().unwrap_or_default()
    }

    pub fn thumbnail(&self) -> &str {
        self.output.thumbnail.as_deref().unwrap_or_default()
    }

    pub fn duration(&self) -> Option<Duration> {
        Duration::try_from_secs_f64(self.output.duration?).ok()
    }
}

/// Locked during a refresh, so a song that starts meanwhile waits for the new URL
#[derive(Debug)]
pub struct SharedLookup(Mutex<Arc<Lookup>>);

impl SharedLookup {
    pub fn new(lookup: Lookup) -> Self {
        Self(Mutex::new(Arc::new(lookup)))
    }

    pub async fn refresh(&self, label: &str) {
        let mut current = self.0.lock().await;
        if !expires_soon(current.fetched.elapsed()) {
            return;
        }
        match extract(&current.target).await {
            Ok(lookup) => {
                *current = Arc::new(lookup);
                info!("{label} refreshed stream URL ahead of time");
            }
            // The song tries again by itself when it starts
            Err(err) => warn!("{label} could not refresh stream URL: {err}"),
        }
    }
}

fn expires_soon(lookup_age: Duration) -> bool {
    lookup_age + REFRESH_LEAD >= LOOKUP_MAX_AGE
}

/// Anything that is not a web URL is a search
fn target_for(query: &str) -> String {
    let query = query.trim();
    match Url::parse(query) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url.to_string(),
        _ => format!("ytsearch1:{query}"),
    }
}

pub async fn lookup(query: &str) -> Result<Lookup, SourceError> {
    extract(&target_for(query)).await
}

async fn extract(target: &str) -> Result<Lookup, SourceError> {
    let started = Instant::now();
    let result = run_ytdlp(target).await;
    let seconds = started.elapsed().as_secs_f32();
    match &result {
        Ok(_) => info!("yt-dlp finished in {seconds:.1}s target={target}"),
        Err(err) => warn!("yt-dlp failed in {seconds:.1}s target={target}: {err}"),
    }
    result
}

async fn run_ytdlp(target: &str) -> Result<Lookup, SourceError> {
    let output = Command::new("yt-dlp")
        .args(["-j", "--no-playlist", "--playlist-items", "1"])
        .args(["--socket-timeout", "10", "-f", FORMAT, "--", target])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(YTDLP_TIMEOUT, output)
        .await
        .map_err(|_| SourceError::TimedOut("yt-dlp"))?
        .map_err(|err| SourceError::YtDlp(err.to_string()))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(SourceError::YtDlp(format!(
            "{}: {}",
            output.status,
            stderr.trim()
        )));
    }
    if !stderr.trim().is_empty() {
        debug!("yt-dlp warnings target={target}: {}", stderr.trim());
    }

    parse_output(&output.stdout, target)
}

fn parse_output(stdout: &[u8], target: &str) -> Result<Lookup, SourceError> {
    let line = stdout
        .split(|&byte| byte == b'\n')
        .find(|line| !line.is_empty())
        .ok_or(SourceError::NotFound)?;
    let invalid = |err: serde_json::Error| SourceError::YtDlp(format!("unexpected output: {err}"));

    let json: serde_json::Value = serde_json::from_slice(line).map_err(invalid)?;
    if json["is_live"].as_bool() == Some(true) {
        return Err(SourceError::LiveStream);
    }
    let wait = availability_wait(json["available_at"].as_f64(), SystemTime::now());
    let output: YoutubeDlOutput = serde_json::from_value(json).map_err(invalid)?;
    let fetched = Instant::now();

    Ok(Lookup {
        target: output
            .webpage_url
            .clone()
            .unwrap_or_else(|| target.to_string()),
        output,
        fetched,
        available: fetched + wait,
    })
}

/// How long to wait until `available_at`, a Unix time reported by yt-dlp
fn availability_wait(available_at: Option<f64>, now: SystemTime) -> Duration {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    available_at
        .and_then(|at| Duration::try_from_secs_f64(at).ok())
        .and_then(|at| at.checked_sub(now))
        .map(|wait| (wait + AVAILABILITY_MARGIN).min(MAX_AVAILABILITY_WAIT))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    Reuse,
    Extract,
}

/// One try and one retry
fn attempts(lookup_age: Duration) -> [Attempt; 2] {
    if lookup_age < LOOKUP_MAX_AGE {
        [Attempt::Reuse, Attempt::Extract]
    } else {
        [Attempt::Extract, Attempt::Extract]
    }
}

/// Retries inside the loader, so a failed song keeps its place in the queue
pub struct SongSource {
    client: HttpClient,
    lookup: Arc<SharedLookup>,
    label: String,
}

impl SongSource {
    pub fn new(client: HttpClient, lookup: Arc<SharedLookup>, label: String) -> Self {
        Self {
            client,
            lookup,
            label,
        }
    }

    async fn attempt(&self, attempt: Attempt, lookup: &Lookup) -> Result<Stream, SourceError> {
        match attempt {
            Attempt::Reuse => self.open(lookup).await,
            Attempt::Extract => self.open(&extract(&lookup.target).await?).await,
        }
    }

    async fn open(&self, lookup: &Lookup) -> Result<Stream, SourceError> {
        sleep(lookup.available.saturating_duration_since(Instant::now())).await;
        let opener = YoutubeDl::new(self.client.clone(), lookup.target.clone());
        timeout(STREAM_TIMEOUT, opener.get_stream(&lookup.output))
            .await
            .map_err(|_| SourceError::TimedOut("opening the stream"))?
            .map_err(|err| SourceError::Stream(err.to_string()))
    }
}

impl From<SongSource> for Input {
    fn from(source: SongSource) -> Self {
        Input::Lazy(Box::new(source))
    }
}

#[async_trait]
impl Compose for SongSource {
    fn create(&mut self) -> Result<Stream, AudioStreamError> {
        Err(AudioStreamError::Unsupported)
    }

    async fn create_async(&mut self) -> Result<Stream, AudioStreamError> {
        let lookup = self.lookup.0.lock().await.clone();
        let [first, second] = attempts(lookup.fetched.elapsed());

        let err = match self.attempt(first, &lookup).await {
            Ok(stream) => return Ok(stream),
            Err(err) => err,
        };
        if matches!(err, SourceError::LiveStream) {
            return Err(AudioStreamError::Fail(Box::new(err)));
        }
        warn!("{} failed to load, retrying: {err}", self.label);
        sleep(RETRY_DELAY).await;

        match self.attempt(second, &lookup).await {
            Ok(stream) => {
                info!("{} loaded on retry", self.label);
                Ok(stream)
            }
            Err(err) => {
                warn!("{} failed to load after retry: {err}", self.label);
                Err(AudioStreamError::Fail(Box::new(err)))
            }
        }
    }

    fn should_create_async(&self) -> bool {
        true
    }
}
