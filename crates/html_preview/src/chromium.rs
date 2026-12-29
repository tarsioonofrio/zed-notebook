//! Drives a headless Chromium over its debugging pipe. GPUI cannot host a native web view on
//! Wayland, so the page runs in a separate browser and its screencast frames are painted by us.

use std::{
    io::{BufRead as _, BufReader, PipeReader, PipeWriter, Write as _},
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::RenderImage;
use image::{Frame, ImageFormat};
use parking_lot::Mutex;
use serde_json::{Value, json};
use smallvec::smallvec;
use tempfile::TempDir;
use util::ResultExt as _;

/// Replies to a selection query are told apart by this id; other requests count up from one.
const SELECTION_REQUEST_ID: u64 = 0;

const PROGRAMS: &[&str] = &[
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "brave",
    "brave-browser",
    "microsoft-edge",
    "microsoft-edge-stable",
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

impl Viewport {
    fn metrics(&self) -> Value {
        json!({
            "width": self.width,
            "height": self.height,
            // Zero keeps the scale factor the browser was launched with.
            "deviceScaleFactor": 0,
            "mobile": false,
        })
    }

    fn screencast(&self) -> Value {
        json!({
            "format": "jpeg",
            "quality": 95,
            "maxWidth": (self.width as f32 * self.scale).ceil() as u32,
            "maxHeight": (self.height as f32 * self.scale).ceil() as u32,
        })
    }
}

pub enum BrowserEvent {
    Frame(Arc<RenderImage>),
    Selection(String),
}

#[derive(Clone)]
struct Connection {
    outgoing: mpsc::Sender<Vec<u8>>,
    next_id: Arc<AtomicU64>,
    session_id: Option<String>,
    viewport: Arc<Mutex<Viewport>>,
}

impl Connection {
    fn send(&self, method: &str, parameters: Value) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send_with_id(id, method, parameters);
        id
    }

    fn send_with_id(&self, id: u64, method: &str, parameters: Value) {
        let mut message = json!({ "id": id, "method": method, "params": parameters });
        if let Some(session_id) = &self.session_id {
            message["sessionId"] = json!(session_id);
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        // The writer only stops once the browser is gone, which the reader reports.
        self.outgoing.send(bytes).log_err();
    }
}

pub struct Browser {
    connection: Connection,
    process: Option<(Child, TempDir)>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        if let Some((mut child, profile)) = self.process.take() {
            child.kill().log_err();
            std::thread::spawn(move || {
                child.wait().log_err();
                drop(profile);
            });
        }
    }
}

impl Browser {
    pub fn resize(&self, viewport: Viewport) {
        *self.connection.viewport.lock() = viewport;
        self.connection
            .send("Emulation.setDeviceMetricsOverride", viewport.metrics());
        self.connection.send("Page.stopScreencast", json!({}));
        self.connection
            .send("Page.startScreencast", viewport.screencast());
    }

    pub fn reload(&self) {
        self.connection
            .send("Page.reload", json!({ "ignoreCache": true }));
    }

    pub fn go_back(&self) {
        self.evaluate("history.back()");
    }

    pub fn go_forward(&self) {
        self.evaluate("history.forward()");
    }

    fn evaluate(&self, expression: &str) {
        self.connection
            .send("Runtime.evaluate", json!({ "expression": expression }));
    }

    pub fn request_selection(&self) {
        self.connection.send_with_id(
            SELECTION_REQUEST_ID,
            "Runtime.evaluate",
            json!({ "expression": "String(window.getSelection())", "returnByValue": true }),
        );
    }

    pub fn dispatch_mouse(&self, parameters: Value) {
        self.connection.send("Input.dispatchMouseEvent", parameters);
    }

    pub fn dispatch_key(&self, parameters: Value) {
        self.connection.send("Input.dispatchKeyEvent", parameters);
    }

    pub fn insert_text(&self, text: &str) {
        self.connection
            .send("Input.insertText", json!({ "text": text }));
    }
}

fn find_program() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("ZED_CHROMIUM_PATH") {
        return Ok(path.into());
    }
    PROGRAMS
        .iter()
        .find_map(|program| which::which(program).ok())
        .context(
            "HTML preview needs Chromium or Google Chrome. Install one, or set ZED_CHROMIUM_PATH.",
        )
}

#[cfg(unix)]
#[allow(
    clippy::disallowed_methods,
    reason = "this runs on a background thread, and the debugging pipe needs `pre_exec`"
)]
fn spawn(
    program: &Path,
    profile: &Path,
    scale: f32,
    input: &PipeReader,
    output: &PipeWriter,
) -> Result<Child> {
    use std::os::{fd::AsRawFd as _, unix::process::CommandExt as _};
    use std::process::Stdio;

    let input = input.as_raw_fd();
    let output = output.as_raw_fd();
    let mut command = util::command::new_std_command(program);
    command
        .arg("--headless=new")
        .arg("--remote-debugging-pipe")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--force-device-scale-factor={scale}"))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--mute-audio",
        ])
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `fcntl` and `dup2` are plain system calls, so they are safe between fork and exec.
    unsafe {
        command.pre_exec(move || {
            // Chromium reads commands from descriptor 3 and writes to 4. Copy both out of the
            // way first so that neither `dup2` can overwrite the other's source.
            let input = libc::fcntl(input, libc::F_DUPFD_CLOEXEC, 10);
            let output = libc::fcntl(output, libc::F_DUPFD_CLOEXEC, 10);
            if input == -1
                || output == -1
                || libc::dup2(input, 3) == -1
                || libc::dup2(output, 4) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .with_context(|| format!("failed to start {}", program.display()))
}

#[cfg(not(unix))]
fn spawn(_: &Path, _: &Path, _: f32, _: &PipeReader, _: &PipeWriter) -> Result<Child> {
    bail!("HTML preview is not supported on this platform yet")
}

fn read_message(reader: &mut BufReader<PipeReader>) -> Result<Value> {
    let mut bytes = Vec::new();
    reader.read_until(0, &mut bytes)?;
    if bytes.pop() != Some(0) {
        bail!("Chromium closed the connection");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn wait_for_reply(reader: &mut BufReader<PipeReader>, id: u64) -> Result<Value> {
    loop {
        let mut message = read_message(reader)?;
        if message["id"].as_u64() == Some(id) {
            if let Some(error) = message.get("error") {
                return Err(anyhow!("Chromium refused a request: {error}"));
            }
            return Ok(message["result"].take());
        }
    }
}

/// Starts a browser showing `url`. Blocks until the page's tab exists, so call it off the main
/// thread.
pub fn launch(
    url: String,
    viewport: Viewport,
) -> Result<(Browser, UnboundedReceiver<BrowserEvent>)> {
    let program = find_program()?;
    let profile = tempfile::Builder::new()
        .prefix("zed-html-preview-")
        .tempdir()?;
    let (browser_input, mut writer) = std::io::pipe()?;
    let (reader, browser_output) = std::io::pipe()?;
    let child = spawn(
        &program,
        profile.path(),
        viewport.scale,
        &browser_input,
        &browser_output,
    )?;
    // Our copies of the browser's ends would keep the pipes open after it exits.
    drop(browser_input);
    drop(browser_output);

    let (outgoing, messages) = mpsc::channel::<Vec<u8>>();
    let mut browser = Browser {
        connection: Connection {
            outgoing,
            next_id: Arc::new(AtomicU64::new(SELECTION_REQUEST_ID + 1)),
            session_id: None,
            viewport: Arc::new(Mutex::new(viewport)),
        },
        process: Some((child, profile)),
    };
    std::thread::Builder::new()
        .name("html-preview-writer".into())
        .spawn(move || {
            for message in messages {
                if writer.write_all(&message).log_err().is_none() {
                    break;
                }
            }
        })?;

    let mut reader = BufReader::new(reader);
    let request = browser
        .connection
        .send("Target.createTarget", json!({ "url": "about:blank" }));
    let target_id = wait_for_reply(&mut reader, request)?["targetId"]
        .as_str()
        .context("Chromium did not return a tab")?
        .to_string();
    let request = browser.connection.send(
        "Target.attachToTarget",
        json!({ "targetId": target_id, "flatten": true }),
    );
    let session_id = wait_for_reply(&mut reader, request)?["sessionId"]
        .as_str()
        .context("Chromium did not return a session")?
        .to_string();
    // The screencast only runs for the active tab.
    browser
        .connection
        .send("Target.activateTarget", json!({ "targetId": target_id }));
    browser.connection.session_id = Some(session_id);
    browser.connection.send("Page.enable", json!({}));
    browser.connection.send("Page.bringToFront", json!({}));
    browser
        .connection
        .send("Emulation.setDeviceMetricsOverride", viewport.metrics());
    browser
        .connection
        .send("Page.navigate", json!({ "url": url }));

    let (events, receiver) = unbounded();
    let connection = browser.connection.clone();
    std::thread::Builder::new()
        .name("html-preview-reader".into())
        .spawn(move || read_events(reader, connection, events))?;

    Ok((browser, receiver))
}

fn read_events(
    mut reader: BufReader<PipeReader>,
    connection: Connection,
    events: UnboundedSender<BrowserEvent>,
) {
    // Reading fails once the browser exits; dropping `events` then tells the view.
    while let Some(message) = read_message(&mut reader).log_err() {
        let parameters = &message["params"];
        let event = match message["method"].as_str() {
            Some("Page.loadEventFired") => {
                // A navigation can end the screencast, so start it again after every load.
                let viewport = *connection.viewport.lock();
                connection.send("Page.startScreencast", viewport.screencast());
                None
            }
            Some("Page.screencastFrame") => {
                connection.send(
                    "Page.screencastFrameAck",
                    json!({ "sessionId": parameters["sessionId"] }),
                );
                parameters["data"]
                    .as_str()
                    .and_then(|data| decode_frame(data).log_err())
                    .map(BrowserEvent::Frame)
            }
            // An open dialog blocks the page, and there is nowhere to show it.
            Some("Page.javascriptDialogOpening") => {
                connection.send("Page.handleJavaScriptDialog", json!({ "accept": false }));
                None
            }
            _ if message["id"].as_u64() == Some(SELECTION_REQUEST_ID) => {
                message["result"]["result"]["value"]
                    .as_str()
                    .map(|text| BrowserEvent::Selection(text.to_string()))
            }
            _ => None,
        };
        if let Some(event) = event
            && events.unbounded_send(event).is_err()
        {
            break;
        }
    }
}

fn decode_frame(data: &str) -> Result<Arc<RenderImage>> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
    let mut pixels = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg)?.into_rgba8();
    // gpui expects BGRA pixels, so the red and blue channels are swapped.
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(smallvec![Frame::new(pixels)])))
}
