//! Record a run to a video: a tab's screencast frames, resampled to a steady rate by ffmpeg.
//!
//! The screencast sends a frame only when the page repaints, so a ticker repeats the latest frame at `FPS`; the
//! video's timing is then the run's real timing. The recording
//! follows tab switches, captions each step from when its action began, and ends on a card showing the run's outcome,
//! so one file shows both what the agent did and what it answered. Two more ffmpeg passes over a lossless first one
//! write it twice, one encoder at a time: with the step captions burned in, and plain beside it as `<name>.plain.mp4`.
//!
//! A recording shows whatever the page shows. Typed passwords are masked by the page, but an email address, an order
//! history or an echoed key is not, so check a recording before sharing it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use data_encoding::BASE64;
use fastbrowse_core::models::{Decider, Operation, StepResult};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::adapters::local_chrome::which;
use crate::cdp::secs;
use crate::error::BrowserError;
use crate::session::{BrowserSession, py_json};
use crate::urlsplit::urlsplit;
use crate::warn;

const FPS: u32 = 25;
/// A cast with no frame this long is restarted. A start sent while the tab swaps renderer on a cross-site navigation
/// can go unanswered, and GitHub runs then recorded nothing; restarting a live cast only costs a frame.
const RECAST_SECONDS: f64 = 1.0;
const COMMAND_SECONDS: f64 = 0.5;
/// How long a run that ended without a frame waits for one screenshot of its tab, so a stalled capture cannot hold up
/// the run's result.
const STILL_SECONDS: f64 = 1.0;
/// Long enough to read a one-line answer in a shared clip.
const RESULT_SECONDS: f64 = 4.0;
/// How long the result card waits for the blank document its navigation starts to commit.
const CARD_NAVIGATE_SECONDS: f64 = 2.0;

/// ffmpeg is missing, or the run is scoped. Later failures are logged instead: a video is never worth a run's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingError(pub String);

impl std::fmt::Display for RecordingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RecordingError {}

/// A cited fact the result card lists: `Citation`'s id, url and quote.
#[derive(Debug, Clone)]
pub struct CardCitation {
    pub id: u32,
    pub url: String,
    pub quote: String,
}

/// What the closing card shows of a `RunResult`.
#[derive(Debug, Clone)]
pub struct ResultCard {
    pub status: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub citations: Vec<CardCitation>,
    pub steps: usize,
    pub known_dollars: f64,
}

#[derive(Default)]
struct Frames {
    frame: Option<Vec<u8>>,
    frame_at: Option<Instant>,
    /// The video starts at its first frame, which the browser sends some time after entry.
    first_frame_at: Option<Instant>,
    casting: Option<String>,
}

/// The lossless ffmpeg pass every frame is written to.
struct Pass {
    ffmpeg_path: PathBuf,
    output: PathBuf,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
}

impl Pass {
    /// Start ffmpeg.
    fn launch(&mut self) -> std::io::Result<()> {
        let mut command = Command::new(&self.ffmpeg_path);
        command.args(["-loglevel", "error", "-y", "-f", "image2pipe", "-framerate", &FPS.to_string(), "-i", "-"]);
        let mut child = command
            // Lossless, so the captioning pass is the only lossy encode; 4:4:4 also takes the odd sizes a tab has.
            .args(["-c:v", "libx264", "-qp", "0", "-preset", "ultrafast", "-pix_fmt", "yuv444p"])
            .arg(&self.output)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        self.stdin = child.stdin.take();
        self.child = Some(child);
        Ok(())
    }

    /// Write one frame; false once ffmpeg cannot take it.
    async fn write(&mut self, frame: &[u8]) -> bool {
        let Some(stdin) = self.stdin.as_mut() else { return false };
        stdin.write_all(frame).await.is_ok() && stdin.flush().await.is_ok()
    }
}

/// Writes the session's active tab to `path` (an .mp4) from `start` until `stop`, which hands back the `Footage` to
/// encode.
pub struct Recording {
    /// The session whose active tab is cast.
    session: BrowserSession,
    path: PathBuf,
    ffmpeg_path: PathBuf,
    scratch: PathBuf,
    pass: Arc<tokio::sync::Mutex<Pass>>,
    frames: Arc<Mutex<Frames>>,
    ticker: Option<JoinHandle<()>>,
    started: Instant,
    captions: Vec<(Instant, String)>,
    card_at: Option<Instant>,
}

impl Recording {
    /// Start ffmpeg and the cast, and begin writing frames.
    pub async fn start(session: BrowserSession, path: &Path) -> Result<Self, RecordingError> {
        if session.grant().is_some() {
            return Err(RecordingError(
                "a recording shows whatever the tab shows, so it cannot be used with allowed_origins".into(),
            ));
        }
        let recording = Self::spawn(session.clone(), path)?;
        let frames = recording.frames.clone();
        let tapped = (session.clone(), frames);
        session.set_frame_tap(Some(Arc::new(move |event| {
            let (session, frames) = &tapped;
            // A background run keeps each tab painting with a 16-pixel cast on a session of its own, which is no
            // picture of the tab.
            if event.session.as_deref() != session.active_session_id().ok().as_deref() {
                return;
            }
            let mut frames = frames.lock().unwrap();
            frames.frame_at = Some(Instant::now());
            // The video holds its last clean frame rather than showing a secret.
            if !session.frames_withheld()
                && let Ok(frame) = BASE64.decode(event.params["data"].as_str().unwrap_or_default().as_bytes())
            {
                frames.frame = Some(frame);
            }
        })));
        Ok(recording)
    }

    /// Start the lossless ffmpeg pass and the ticker that writes the latest frame to it.
    fn spawn(session: BrowserSession, path: &Path) -> Result<Self, RecordingError> {
        let ffmpeg_path = which("ffmpeg")
            .map(PathBuf::from)
            .ok_or_else(|| RecordingError("recording needs ffmpeg on PATH".into()))?;
        let scratch = std::env::temp_dir().join(format!(
            "fastbrowse-recording-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&scratch)
            .map_err(|e| RecordingError(format!("could not make a scratch directory: {e}")))?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut pass = Pass {
            ffmpeg_path: ffmpeg_path.clone(),
            output: scratch.join("uncaptioned.mkv"),
            child: None,
            stdin: None,
        };
        pass.launch().map_err(|e| {
            let _ = std::fs::remove_dir_all(&scratch);
            RecordingError(format!("could not start ffmpeg: {}", e.kind()))
        })?;
        let pass = Arc::new(tokio::sync::Mutex::new(pass));
        let frames = Arc::new(Mutex::new(Frames::default()));
        let started = Instant::now();
        let ticker = tokio::spawn(tick(session.clone(), frames.clone(), pass.clone()));
        Ok(Self {
            session,
            path: path.to_owned(),
            ffmpeg_path,
            scratch,
            pass,
            frames,
            ticker: Some(ticker),
            started,
            captions: vec![],
            card_at: None,
        })
    }

    /// Caption `step` from when its action began; it arrives once the step is over.
    pub fn caption(&mut self, step: &StepResult) {
        let began = Instant::now()
            .checked_sub(std::time::Duration::from_millis(step.duration_ms.max(0) as u64))
            .unwrap_or(self.started);
        self.captions.push((began, format!("{} \u{b7} {}", step.index + 1, describe(step))));
    }

    /// End the video on the task and its outcome, in the tab being recorded.
    pub async fn show_result(&mut self, task: &str, result: &ResultCard) -> Result<(), BrowserError> {
        let session = self.session.clone();
        let card_at = Instant::now();
        self.card_at = Some(card_at);
        let card = card_html(task, result, (card_at - self.started).as_secs_f64());
        let session_id = session.active_session_id()?;
        // Chrome refuses top-frame navigation to a data: URL (Page.navigate answers net::ERR_ABORTED), so
        // replace the page with about:blank and write the card into that fresh document through Runtime.evaluate.
        // Both methods are already relayed by extension 0.1.2, and the new document has no old page scripts,
        // styles or content policy to race or restyle the card.
        let mark = session.document_mark(&session_id);
        let navigation = match session.send("Page.navigate", json!({"url": "about:blank"}), Some(&session_id)).await {
            Ok(navigation) => navigation,
            Err(error) => {
                warn(&format!(
                    "the recording result card for {} could not open a blank page ({})",
                    self.path.display(),
                    error.kind()
                ));
                return Err(error);
            }
        };
        if let Some(reason) = navigation_failure(&navigation) {
            warn(&format!(
                "the recording result card for {} could not open a blank page (Page.navigate/{reason})",
                self.path.display()
            ));
            return Err(BrowserError::failed("Page.navigate/failed", format!("Page.navigate failed ({reason})")));
        }
        // Page.navigate can answer before the new document commits, so wait for the tab's document mark before
        // evaluating; otherwise the write could land in the old page.
        let deadline = Instant::now() + secs(CARD_NAVIGATE_SECONDS);
        while session.document_mark(&session_id) == mark {
            if Instant::now() >= deadline {
                warn(&format!(
                    "the recording result card for {} timed out opening a blank page (Page.navigate/TimeoutError)",
                    self.path.display()
                ));
                return Err(BrowserError::failed("Page.navigate/TimeoutError", "Page.navigate failed (TimeoutError)"));
            }
            sleep(secs(0.01)).await;
        }
        let reply = match session
            .send("Runtime.evaluate", json!({"expression": card_script(&card)}), Some(&session_id))
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                warn(&format!(
                    "the recording result card for {} could not be rendered (Runtime.evaluate/{})",
                    self.path.display(),
                    error.kind()
                ));
                return Err(error);
            }
        };
        if let Some(error) = card_exception(&reply) {
            warn(&format!("the recording result card for {} could not be rendered ({error})", self.path.display()));
            return Err(error);
        }
        sleep(secs(RESULT_SECONDS)).await;
        Ok(())
    }

    /// Stop the cast and take everything the video needs from the browser, so the browser can be stopped before
    /// the slow encode: a cloud browser bills its time and proxy traffic until it stops, and encoding a long run took
    /// minutes while it stayed up (#1804). What comes back holds no session, so encoding cannot reach the browser.
    pub async fn stop(mut self) -> Footage {
        if let Some(ticker) = self.ticker.take() {
            ticker.abort();
            let _ = ticker.await;
        }
        self.session.set_frame_tap(None);
        // Chrome can acknowledge a cast and then send nothing, and a short run, an attached one with no result card,
        // ends before the cast is restarted: the video is then one still of the tab rather than nothing at all.
        let (mut first, held) = {
            let frames = self.frames.lock().unwrap();
            (frames.first_frame_at, frames.frame.clone())
        };
        if first.is_none() {
            let frame = match held {
                Some(frame) => Some(frame),
                None => self.still().await,
            };
            if let Some(frame) = frame
                && self.pass.lock().await.write(&frame).await
            {
                first = Some(Instant::now());
            }
        }
        Footage {
            path: self.path,
            ffmpeg_path: self.ffmpeg_path,
            scratch: self.scratch,
            pass: self.pass,
            captions: self.captions,
            card_at: self.card_at,
            first,
        }
    }

    /// One screenshot of the active tab, or None while frames are withheld or when the capture fails.
    async fn still(&self) -> Option<Vec<u8>> {
        let session = &self.session;
        if session.frames_withheld() {
            return None;
        }
        let shot = timeout(secs(STILL_SECONDS), async {
            // A caller who revoked access after the last step gets no screenshot taken at teardown either.
            session.assert_clear().await?;
            let session_id = session.active_session_id()?;
            session.send("Page.captureScreenshot", json!({"format": "jpeg", "quality": 95}), Some(&session_id)).await
        })
        .await;
        let frame = match shot {
            Ok(Ok(shot)) => BASE64.decode(shot["data"].as_str().unwrap_or_default().as_bytes()).ok()?,
            // Transport errors may contain credentials or page text.
            Ok(Err(error)) => {
                warn(&format!("Page.captureScreenshot for the recording failed ({})", error.kind()));
                return None;
            }
            Err(_) => {
                warn("Page.captureScreenshot for the recording failed (TimeoutError)");
                return None;
            }
        };
        // Checked again for the page as it is once the image exists, as a live frame is when it arrives: the page can
        // come to show a secret while the capture is in flight.
        (!session.frames_withheld()).then_some(frame)
    }
}

/// A stopped recording: the lossless pass and what the final videos are drawn from, with no browser left to read.
pub struct Footage {
    path: PathBuf,
    ffmpeg_path: PathBuf,
    scratch: PathBuf,
    pass: Arc<tokio::sync::Mutex<Pass>>,
    captions: Vec<(Instant, String)>,
    card_at: Option<Instant>,
    /// When the video's first frame was written, or None when it holds none.
    first: Option<Instant>,
}

impl Footage {
    /// Close the lossless pass and encode both videos; the videos written, empty when either could not be: a failed
    /// run must not report a file it did not write.
    pub async fn encode(self) -> Vec<PathBuf> {
        let written = self.close().await;
        let _ = std::fs::remove_dir_all(&self.scratch);
        written
    }

    async fn close(&self) -> Vec<PathBuf> {
        let (child, stdin) = {
            let mut pass = self.pass.lock().await;
            (pass.child.take(), pass.stdin.take())
        };
        let Some(first) = self.first else {
            if let Some(mut ffmpeg) = child {
                let _ = ffmpeg.start_kill();
                let _ = ffmpeg.wait().await;
            }
            warn(&format!("the browser sent no frames, so nothing was recorded to {}", self.path.display()));
            return vec![];
        };
        let Some(ffmpeg) = child else { return vec![] };
        drop(stdin);
        match ffmpeg.wait_with_output().await {
            Ok(done) if done.status.success() => {}
            Ok(done) => {
                let error = String::from_utf8_lossy(&done.stderr);
                warn(&format!("ffmpeg could not write {}: {}", self.path.display(), cut(error.trim(), 400)));
                return vec![];
            }
            Err(error) => {
                warn(&format!("ffmpeg could not write {}: {}", self.path.display(), error.kind()));
                return vec![];
            }
        }
        self.encode_all(first).await
    }

    fn plain_path(&self) -> PathBuf {
        let stem = self.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let suffix = self.path.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
        self.path.with_file_name(format!("{stem}.plain{suffix}"))
    }

    /// Encode the final video twice from the lossless pass, one pass after the other: with step captions, and plain.
    async fn encode_all(&self, origin: Instant) -> Vec<PathBuf> {
        let subtitles = self.scratch.join("steps.srt");
        // A run that opens straight onto its answer takes no steps, and has no captions to end.
        let mut timed = self.captions.clone();
        timed.push((self.card_at.unwrap_or_else(Instant::now), String::new()));
        let since = |at: Instant| at.saturating_duration_since(origin).as_secs_f64();
        let cues: Vec<String> = timed
            .windows(2)
            // A step can end before the browser sends its first frame; its caption starts with the video.
            .filter(|pair| pair[1].0 > pair[0].0.max(origin))
            .map(|pair| {
                // libass reads `{...}` as a style override, so a page's braces are escaped to stay text.
                format!(
                    "{} --> {}\n{}\n",
                    srt_time(since(pair[0].0)),
                    srt_time(since(pair[1].0)),
                    pair[0].1.replace('{', "\\{")
                )
            })
            .collect();
        let srt: Vec<String> = cues.iter().enumerate().map(|(n, cue)| format!("{}\n{cue}", n + 1)).collect();
        let _ = tokio::fs::write(&subtitles, srt.join("\n")).await;
        // BorderStyle 3 draws a box behind the text, coloured by OutlineColour (alpha first, 00 opaque).
        let style = "Fontsize=10,BorderStyle=3,Outline=6,Shadow=0,OutlineColour=&H50000000,MarginV=16,Alignment=2";
        // libass cannot open an empty subtitle file. The filter names it relative to ffmpeg's working directory: an
        // absolute path's drive colon and backslashes are filter syntax, and a Windows run failed on them.
        let captions = (!cues.is_empty()).then(|| format!("subtitles=steps.srt:force_style='{style}'"));
        let mut error = self.encode_videos(captions.as_deref()).await;
        if let Some(failure) = &error
            && captions.is_some()
        {
            // An ffmpeg built without libass has no subtitles filter; the plain video is still worth keeping.
            warn(&format!(
                "ffmpeg could not caption {}, so it is written without captions: {failure}",
                self.path.display()
            ));
            error = self.encode_videos(None).await;
        }
        if let Some(failure) = error {
            warn(&format!("ffmpeg could not write {}: {failure}", self.path.display()));
            return vec![];
        }
        // Encoded in scratch, then copied beside each path and renamed over it: a failed encode or copy leaves whatever
        // was already there untouched, and scratch cleanup takes the partial files with it.
        let mut written = vec![];
        for (name, path) in [("captioned.mp4", self.path.clone()), ("plain.mp4", self.plain_path())] {
            match replace(&self.scratch.join(name), &path) {
                Ok(()) => written.push(path),
                Err(error) => warn(&format!("could not write {}: {error}", path.display())),
            }
        }
        written
    }

    /// Write both videos into scratch, the captioned one with `captions`; return ffmpeg's error, if any.
    ///
    /// Each video is its own ffmpeg pass over the lossless one, so a recording holds one x264 encoder's memory at a
    /// time; the plain pass does not start when the captioned one failed.
    async fn encode_videos(&self, captions: Option<&str>) -> Option<String> {
        for (output, filter) in encode_passes(captions) {
            let done = Command::new(&self.ffmpeg_path)
                .args(encode_args(&filter, output))
                .current_dir(&self.scratch)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output()
                .await;
            match done {
                Ok(done) if done.status.success() => {}
                Ok(done) => {
                    let error = String::from_utf8_lossy(&done.stderr).trim().to_owned();
                    return Some(if error.is_empty() {
                        format!("exit status {}", done.status.code().unwrap_or(-1))
                    } else {
                        cut(&error, 400)
                    });
                }
                Err(error) => return Some(error.kind().to_string()),
            }
        }
        None
    }
}

/// The two final videos and the filter each is encoded through: the captioned one burns `captions` in.
fn encode_passes(captions: Option<&str>) -> [(&'static str, String); 2] {
    // H.264 needs even dimensions, and yuv420p is what phones and social sites play.
    let base = "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p";
    let chain = |captions: Option<&str>| std::iter::once(base).chain(captions).collect::<Vec<_>>().join(",");
    [("captioned.mp4", chain(captions)), ("plain.mp4", chain(None))]
}

/// One ffmpeg pass from the lossless video in scratch to `output` through `filter`, with one encoder.
fn encode_args(filter: &str, output: &str) -> Vec<String> {
    // Page text is the subject of a shared clip; x264's default quality blurs small type.
    [
        "-loglevel",
        "error",
        "-y",
        "-i",
        "uncaptioned.mkv",
        "-vf",
        filter,
        "-c:v",
        "libx264",
        "-crf",
        "18",
        "-preset",
        "slow",
        "-movflags",
        "+faststart",
        output,
    ]
    .map(str::to_owned)
    .to_vec()
}

async fn tick(session: BrowserSession, frames: Arc<Mutex<Frames>>, pass: Arc<tokio::sync::Mutex<Pass>>) {
    let mut written: u32 = 0;
    loop {
        let Ok(active) = session.active_session_id() else { return };
        let recast = {
            let frames = frames.lock().unwrap();
            !session.has_frame_handler()
                && (frames.casting.as_deref() != Some(active.as_str())
                    || frames.frame_at.is_none_or(|at| at.elapsed() > secs(RECAST_SECONDS)))
        };
        if recast {
            cast(&session, &frames, &active).await;
        }
        let frame = frames.lock().unwrap().frame.clone();
        if let Some(frame) = frame {
            if !pass.lock().await.write(&frame).await {
                return;
            }
            let mut frames = frames.lock().unwrap();
            if frames.first_frame_at.is_none() {
                frames.first_frame_at = Some(Instant::now());
            }
            written += 1;
        }
        // The schedule starts at the first frame, like the captions: one started earlier wrote a burst of catch-up
        // frames after a slow first cast, and the video ran ahead of its captions.
        let first = frames.lock().unwrap().first_frame_at;
        let due = match first {
            None => Instant::now() + secs(1.0 / f64::from(FPS)),
            Some(first) => first + secs(f64::from(written) / f64::from(FPS)),
        };
        sleep(due.saturating_duration_since(Instant::now())).await;
    }
}

async fn cast(session: &BrowserSession, frames: &Mutex<Frames>, session_id: &str) {
    // The previous tab may already be closed, taking its screencast with it; an unanswered start is retried.
    let casting = frames.lock().unwrap().casting.clone();
    if let Some(casting) = casting {
        let _ = timeout(secs(COMMAND_SECONDS), session.send("Page.stopScreencast", json!({}), Some(&casting))).await;
    }
    let start = session.send("Page.startScreencast", json!({"format": "jpeg", "quality": 95}), Some(session_id));
    let _ = timeout(secs(COMMAND_SECONDS), start).await;
    let mut frames = frames.lock().unwrap();
    frames.casting = Some(session_id.to_owned());
    frames.frame_at = Some(Instant::now());
}

/// The failure detail of a Runtime.evaluate reply that threw. The exception's text is page text and can carry a
/// secret, so only its position is kept; BrowserError::Script already names where the script threw.
fn card_exception(reply: &Value) -> Option<BrowserError> {
    let details = reply.get("exceptionDetails")?;
    let position = match (details["lineNumber"].as_u64(), details["columnNumber"].as_u64()) {
        (Some(line), Some(column)) => format!("thrown at line {line}, column {column}"),
        _ => "thrown at an unknown position".to_owned(),
    };
    Some(BrowserError::Script(position))
}

/// Chrome's own net error name from a Page.navigate reply, or a generic name for text that may quote a page.
fn navigation_failure(reply: &Value) -> Option<String> {
    let error = reply["errorText"].as_str().filter(|error| !error.is_empty())?;
    let safe = error
        .strip_prefix("net::ERR_")
        .is_some_and(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_'));
    Some(if safe { error.to_owned() } else { "NavigationError".to_owned() })
}

/// The closing card's HTML: the task, the answer with numbered citations, the cited sources and the outcome line.
fn card_html(task: &str, result: &ResultCard, seconds: f64) -> String {
    let text = result.answer.clone().or_else(|| result.error.clone()).unwrap_or_default();
    let parts = split_citation_links(&text);
    let cited: Vec<u32> = parts.iter().skip(1).step_by(2).filter_map(|n| n.parse().ok()).collect();
    let answer: String = parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            if i % 2 == 1 {
                format!("<sup style='margin-left:4px;font-size:18px;color:#58a6ff'>{part}</sup>")
            } else {
                html_escape(part)
            }
        })
        .collect();
    let sources: String = result
        .citations
        .iter()
        .filter(|c| cited.contains(&c.id))
        .map(|c| {
            format!(
                "<div style='white-space:nowrap;overflow:hidden;text-overflow:ellipsis'>\
                 <span style='color:#58a6ff'>{}</span> {} <span style='color:#e6edf3'>\u{201c}{}\u{201d}</span></div>",
                c.id,
                html_escape(&urlsplit(&c.url).1),
                html_escape(&c.quote)
            )
        })
        .collect();
    let mut card = format!(
        "<meta charset=utf-8><body style='margin:0;height:100vh;display:grid;place-content:center;overflow:hidden;\
         grid-template-columns:minmax(0,1fr);padding:0 8vw;background:#0d1117;color:#e6edf3;\
         font:24px system-ui,sans-serif'><main style='display:grid;gap:28px;overflow-wrap:anywhere'>\
         <div style='color:#8b949e'>{}</div>\
         <div style='font-size:40px;font-weight:600'>{answer}</div>",
        html_escape(task)
    );
    if !sources.is_empty() {
        card.push_str(&format!("<div style='display:grid;gap:6px;color:#8b949e;font-size:20px'>{sources}</div>"));
    }
    card.push_str(&format!(
        "<div style='color:{}'>{}</div></main></body>",
        outcome_colour(result),
        html_escape(&outcome_line(result, seconds))
    ));
    card
}

/// The evaluation that writes `card` into the freshly navigated blank document through native Document methods,
/// so no page definition can intercept the open, write or close.
fn card_script(card: &str) -> String {
    // A centered card taller than the frame lost both the task and the outcome. Scale the whole grid about its
    // center after layout so wrapping and the source rows stay together, leaving shorter cards at full size.
    format!(
        "(() => {{ const open = Document.prototype.open, write = Document.prototype.write, close = Document.prototype.close; \
         open.call(document); write.call(document, {}); close.call(document); \
         const card = document.querySelector('main'); const height = card.getBoundingClientRect().height; \
         if (height > innerHeight) card.style.transform = 'scale(' + innerHeight / height + ')'; }})()",
        py_json(&json!(card))
    )
}

fn describe(step: &StepResult) -> String {
    let target = step.target.as_ref().map(|t| format!(" {t}")).unwrap_or_default();
    let by = match step.decided_by {
        Decider::Llm => "picked by the model",
        Decider::Jev => "picked by Jev",
        Decider::Code => "picked by code",
    };
    match step.operation {
        Operation::Read => format!("read the page \u{b7} {by}"),
        Operation::Done => "check the answer".into(),
        operation => format!("{}{target} \u{b7} {by}", operation.as_str().replace('_', " ")),
    }
}

fn srt_time(seconds: f64) -> String {
    // Python's round() is half to even.
    let millis = (seconds * 1000.0).round_ties_even() as u64;
    format!("{:02}:{:02}:{:02},{:03}", millis / 3_600_000, millis / 60_000 % 60, millis / 1000 % 60, millis % 1000)
}

/// The card's closing line: how the run ended, how long it took, its steps and what is known of its spend. It is
/// filmed in the browser, so what that browser and its proxy cost is only known after it.
fn outcome_line(result: &ResultCard, seconds: f64) -> String {
    format!(
        "{} in {seconds:.1}s, {} steps, ${:.4} before browser charges",
        result.status, result.steps, result.known_dollars
    )
}

/// The outcome line's colour: green only for a completed run, red for every other status, so a card never shows an
/// error or a stopped run in the colour of success.
fn outcome_colour(result: &ResultCard) -> &'static str {
    if result.status == "complete" { "#3fb950" } else { "#f85149" }
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// `_CITATION_LINK.split`: a numbered answer link, `[3](<url>)`, matched as `\s*\[(\d+)\]\(<[^>]*>\)`, leaves the text
/// and the number in turn; the card shows the number and lists the quote, not the deep link.
fn split_citation_links(text: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut rest = text;
    let mut kept = String::new();
    while !rest.is_empty() {
        let blank = rest.len() - rest.trim_start().len();
        let after = &rest[blank..];
        if let Some(inner) = after.strip_prefix('[') {
            let digits: String = inner.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty()
                && let Some(link) = inner[digits.len()..].strip_prefix("](<")
                && let Some(end) = link.find('>')
                && link[end + 1..].starts_with(')')
            {
                parts.push(std::mem::take(&mut kept));
                parts.push(digits);
                rest = &link[end + 2..];
                continue;
            }
        }
        let mut chars = rest.chars();
        kept.extend(chars.next());
        rest = chars.as_str();
    }
    parts.push(kept);
    parts
}

fn replace(source: &Path, path: &Path) -> std::io::Result<()> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let staged = path.with_file_name(format!(".{name}.{}", std::process::id()));
    // With the encoded file's mode, not the private one of a temporary file.
    let copied = std::fs::copy(source, &staged).and_then(|_| std::fs::rename(&staged, path));
    let _ = std::fs::remove_file(&staged);
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citation_links_split_into_text_and_numbers() {
        assert_eq!(split_citation_links("Paris [1](<https://a/#x>) and [2](<b>)."), ["Paris", "1", " and", "2", "."]);
        assert_eq!(split_citation_links("no links"), ["no links"]);
    }

    #[test]
    fn srt_times_round_half_to_even() {
        assert_eq!(srt_time(3723.012), "01:02:03,012");
        assert_eq!(srt_time(0.0), "00:00:00,000");
    }

    #[test]
    fn encode_passes_run_one_encoder_each() {
        let base = "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p";
        let steps = "subtitles=steps.srt:force_style='Fontsize=10'";
        let [captioned, plain] = encode_passes(Some(steps));
        assert_eq!(captioned, ("captioned.mp4", format!("{base},{steps}")));
        assert_eq!(plain, ("plain.mp4", base.to_owned()));

        let passes = encode_passes(None);
        assert!(passes.iter().all(|(_, filter)| filter == base));

        for (output, filter) in passes {
            let args = encode_args(&filter, output);
            assert_eq!(args.iter().filter(|arg| *arg == "-c:v").count(), 1);
            assert_eq!(args.iter().filter(|arg| arg.ends_with(".mp4")).collect::<Vec<_>>(), [output]);
            assert_eq!(args.last().map(String::as_str), Some(output));
            assert!(!args.iter().any(|arg| arg == "-filter_complex" || arg == "-map" || arg.contains("split")));
        }
    }

    #[test]
    fn card_html_escapes_text_and_lists_only_cited_sources() {
        let result = ResultCard {
            status: "complete".into(),
            answer: Some("Paris [1](<https://example.test/a>), & <b>".into()),
            error: None,
            citations: vec![
                CardCitation {
                    id: 1,
                    url: "https://example.test/a?x=1&y=2".into(),
                    quote: "Price <$10> & \"ok\"".into(),
                },
                CardCitation { id: 2, url: "https://uncited.test/b".into(), quote: "other".into() },
            ],
            steps: 2,
            known_dollars: 0.25,
        };
        let html = card_html("Find <this> & that", &result, 12.5);
        assert!(html.contains("<div style='color:#8b949e'>Find &lt;this&gt; &amp; that</div>"), "{html}");
        assert!(
            html.contains(
                "<div style='font-size:40px;font-weight:600'>Paris<sup style='margin-left:4px;font-size:18px;color:#58a6ff'>1</sup>, &amp; &lt;b&gt;</div>"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "<span style='color:#58a6ff'>1</span> example.test <span style='color:#e6edf3'>\u{201c}Price &lt;$10&gt; &amp; &quot;ok&quot;\u{201d}</span>"
            ),
            "{html}"
        );
        assert!(!html.contains("uncited.test"), "{html}");
        assert!(
            html.contains(
                "<div style='color:#3fb950'>complete in 12.5s, 2 steps, $0.2500 before browser charges</div>"
            ),
            "{html}"
        );
    }

    #[test]
    fn card_script_embeds_the_card_as_json_without_a_data_url() {
        let script = card_script("<body>a 'b' & \"c\"</body>");
        assert!(script.contains("Document.prototype.open"), "{script}");
        assert!(script.contains("Document.prototype.write"), "{script}");
        assert!(script.contains("<body>a 'b' &"), "{script}");
        assert!(!script.contains("data:text/html"));
    }

    #[test]
    fn card_exception_keeps_only_the_throw_position() {
        let reply = json!({"exceptionDetails": {
            "lineNumber": 3, "columnNumber": 7, "text": "private card text",
            "exception": {"type": "object", "subtype": "error", "description": "TypeError: private card text"}
        }});
        let error = card_exception(&reply).expect("exception details fail the card");
        assert_eq!(error.to_string(), "Runtime.evaluate failed (JavaScriptError): thrown at line 3, column 7");
        assert!(!error.to_string().contains("private"));
        assert_eq!(card_exception(&json!({"result": {"value": null}})), None);
    }

    #[test]
    fn navigation_failure_keeps_only_net_error_names() {
        assert_eq!(navigation_failure(&json!({"errorText": "net::ERR_ABORTED"})).as_deref(), Some("net::ERR_ABORTED"));
        assert_eq!(
            navigation_failure(&json!({"errorText": "secret https://example.test/"})).as_deref(),
            Some("NavigationError")
        );
        assert_eq!(navigation_failure(&json!({"frameId": "f"})), None);
    }

    #[test]
    fn steps_are_described_as_python_does() {
        use fastbrowse_core::models::StepOutcome;
        let step = StepResult {
            index: 0,
            operation: Operation::SwitchTab,
            decided_by: Decider::Jev,
            outcome: StepOutcome::Executed,
            failure: None,
            url: "https://example.test/".into(),
            target: Some("Docs".into()),
            confidence: None,
            note: None,
            facts: vec![],
            page_changed: None,
            duration_ms: 10,
            choices: Vec::new(),
            refused_by: None,
            steer_ids: Vec::new(),
        };
        assert_eq!(describe(&step), "switch tab Docs \u{b7} picked by Jev");
    }
}
