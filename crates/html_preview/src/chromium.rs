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
    time::Duration,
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

const SELECTION_SCRIPT: &str = r#"(() => {
    const selection = getSelection();
    const active = document.activeElement;
    let before = "";
    if (selection.rangeCount && document.body) {
        const range = document.createRange();
        range.setStart(document.body, 0);
        const selected = selection.getRangeAt(0);
        range.setEnd(selected.startContainer, selected.startOffset);
        before = range.toString().slice(-400);
    }
    return JSON.stringify({
        text: String(selection),
        before,
        url: location.href,
        editable: Boolean(active && (active.isContentEditable || active.matches("input, textarea"))),
    });
})()"#;

const PAGE_SCRIPT: &str = include_str!("page_script.js");
const SCRIPT_WORLD: &str = "zed-preview";
const SCRIPT_BINDING: &str = "__zedPreview";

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
    Selection(Selection),
    /// How tall the page's content is, in CSS pixels.
    Height(f32),
    /// The CSS name of the cursor the page wants under the pointer.
    Cursor(String),
    /// The user right-clicked and the page did not handle it itself.
    ContextMenu {
        context: i64,
        editable: bool,
        selected: bool,
    },
    /// The user pressed on a drop-down.
    Select {
        context: i64,
        options: Vec<SelectOption>,
    },
}

pub struct Selection {
    pub text: String,
    /// What the page shows just before the selection.
    pub before: String,
    pub url: String,
    /// Whether the selection is in something the user types into.
    pub editable: bool,
}

pub struct SelectOption {
    pub label: String,
    pub group: Option<String>,
    pub disabled: bool,
    pub selected: bool,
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
        self.write(message);
    }

    /// Sends a request about the browser as a whole, rather than about the page.
    fn send_to_browser(&self, method: &str, parameters: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.write(json!({ "id": id, "method": method, "params": parameters }));
    }

    fn write(&self, message: Value) {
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
            kill_tree(&mut child);
            std::thread::spawn(move || {
                child.wait().log_err();
                remove_profile(profile);
            });
        }
    }
}

/// Chromium is a tree of processes that all write to the profile, so killing only the one we
/// started leaves the others to recreate files while the profile is being removed.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    // SAFETY: `killpg` is a plain system call. `spawn` made the child lead its own group, and
    // the id cannot have been reused because the child has not been waited for.
    unsafe {
        if libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) == 0 {
            return;
        }
    }
    child.kill().log_err();
}

/// The rest of the tree is not ours to wait for, and may take a moment to die.
fn remove_profile(profile: TempDir) {
    let path = profile.keep();
    for _ in 0..50 {
        match std::fs::remove_dir_all(&path) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    std::fs::remove_dir_all(&path).log_err();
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

    /// Runs `expression` in the script's world of the frame that reported `context`.
    pub fn evaluate_in(&self, context: i64, expression: &str) {
        self.connection.send(
            "Runtime.evaluate",
            json!({ "expression": expression, "contextId": context }),
        );
    }

    pub fn request_selection(&self, context: Option<i64>) {
        let mut parameters = json!({ "expression": SELECTION_SCRIPT, "returnByValue": true });
        if let Some(context) = context {
            parameters["contextId"] = json!(context);
        }
        self.connection
            .send_with_id(SELECTION_REQUEST_ID, "Runtime.evaluate", parameters);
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
    util::set_pre_exec_to_start_new_session(&mut command);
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
    browser
        .connection
        .send("Target.setDiscoverTargets", json!({ "discover": true }));
    browser.connection.session_id = Some(session_id);
    browser.connection.send("Page.enable", json!({}));
    browser.connection.send("Runtime.enable", json!({}));
    browser.connection.send(
        "Runtime.addBinding",
        json!({ "name": SCRIPT_BINDING, "executionContextName": SCRIPT_WORLD }),
    );
    browser.connection.send(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": PAGE_SCRIPT, "worldName": SCRIPT_WORLD }),
    );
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
        .spawn(move || read_events(reader, connection, target_id, events))?;

    Ok((browser, receiver))
}

fn read_events(
    mut reader: BufReader<PipeReader>,
    connection: Connection,
    target_id: String,
    events: UnboundedSender<BrowserEvent>,
) {
    let mut page_url = String::new();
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
            Some("Runtime.bindingCalled") => parse_report(parameters).log_err(),
            Some("Page.frameNavigated") if parameters["frame"]["parentId"].is_null() => {
                page_url = parameters["frame"]["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                // The previous page's cursor no longer applies.
                Some(BrowserEvent::Cursor("default".to_string()))
            }
            // There is only one view, so a link meant for a new tab opens in this one.
            Some("Page.windowOpen") => {
                if let Some(url) = parameters["url"].as_str()
                    && may_follow(&page_url, url)
                {
                    connection.send("Page.navigate", json!({ "url": url }));
                }
                None
            }
            Some("Target.targetCreated") => {
                let target = &parameters["targetInfo"];
                if target["type"] == "page" && target["openerId"] == target_id.as_str() {
                    connection.send_to_browser(
                        "Target.closeTarget",
                        json!({ "targetId": target["targetId"] }),
                    );
                    connection
                        .send_to_browser("Target.activateTarget", json!({ "targetId": target_id }));
                }
                None
            }
            // An open dialog blocks the page, and there is nowhere to show it.
            Some("Page.javascriptDialogOpening") => {
                connection.send("Page.handleJavaScriptDialog", json!({ "accept": false }));
                None
            }
            _ if message["id"].as_u64() == Some(SELECTION_REQUEST_ID) => {
                message["result"]["result"]["value"]
                    .as_str()
                    .and_then(|value| parse_selection(value).log_err())
                    .map(BrowserEvent::Selection)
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

/// `Page.navigate` is not bound by the rules that stop a web page from opening local files, so
/// they are applied here.
fn may_follow(from: &str, to: &str) -> bool {
    to.starts_with("http://")
        || to.starts_with("https://")
        || (to.starts_with("file:") && from.starts_with("file:"))
}

fn parse_selection(value: &str) -> Result<Selection> {
    let selection: Value = serde_json::from_str(value)?;
    let string = |name: &str| selection[name].as_str().unwrap_or_default().to_string();
    Ok(Selection {
        text: string("text"),
        before: string("before"),
        url: string("url"),
        editable: selection["editable"].as_bool().unwrap_or_default(),
    })
}

fn parse_report(parameters: &Value) -> Result<BrowserEvent> {
    let context = parameters["executionContextId"]
        .as_i64()
        .context("a page report without a context")?;
    let payload = parameters["payload"]
        .as_str()
        .context("a page report without a payload")?;
    let report: Value = serde_json::from_str(payload)?;
    let flag = |value: &Value| value.as_bool().unwrap_or_default();
    Ok(match report["kind"].as_str() {
        Some("cursor") => BrowserEvent::Cursor(
            report["cursor"]
                .as_str()
                .context("a cursor report without a cursor")?
                .to_string(),
        ),
        Some("height") => BrowserEvent::Height(
            report["height"]
                .as_f64()
                .context("a height report without a height")? as f32,
        ),
        Some("menu") => BrowserEvent::ContextMenu {
            context,
            editable: flag(&report["editable"]),
            selected: flag(&report["selected"]),
        },
        Some("select") => BrowserEvent::Select {
            context,
            options: report["options"]
                .as_array()
                .context("a drop-down report without options")?
                .iter()
                .map(|option| SelectOption {
                    label: option["label"].as_str().unwrap_or_default().to_string(),
                    group: option["group"].as_str().map(str::to_string),
                    disabled: flag(&option["disabled"]),
                    selected: flag(&option["selected"]),
                })
                .collect(),
        },
        _ => bail!("unknown page report: {payload}"),
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods, reason = "a test may block")]
    fn dropping_the_browser_removes_a_profile_its_children_are_writing() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let path = profile.path().to_path_buf();
        // `true`, because a shell exits when a redirection on the builtin `:` fails.
        let mut command = std::process::Command::new("sh");
        command
            .arg("-c")
            .arg(
                r#"(i=0; while :; do mkdir -p "$0/cache" && true > "$0/cache/$i"; i=$((i+1)); done) & wait"#,
            )
            .arg(&path);
        util::set_pre_exec_to_start_new_session(&mut command);
        let child = command.spawn()?;
        while !path.join("cache/10").exists() {
            std::thread::sleep(Duration::from_millis(5));
        }

        let (outgoing, _messages) = mpsc::channel();
        drop(Browser {
            connection: Connection {
                outgoing,
                next_id: Arc::default(),
                session_id: None,
                viewport: Arc::new(Mutex::new(Viewport {
                    width: 1,
                    height: 1,
                    scale: 1.,
                })),
            },
            process: Some((child, profile)),
        });

        for _ in 0..200 {
            if !path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // A writer that survived would put the directory back.
        std::thread::sleep(Duration::from_millis(100));
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn web_pages_cannot_be_followed_into_local_files() {
        assert!(may_follow("file:///a.html", "file:///b.html"));
        assert!(may_follow("file:///a.html", "https://example.com/"));
        assert!(!may_follow("https://example.com/", "file:///etc/passwd"));
        assert!(!may_follow("file:///a.html", "about:blank"));
        assert!(!may_follow("file:///a.html", "javascript:alert(1)"));
    }

    #[test]
    fn parses_page_reports() -> Result<()> {
        let report =
            |payload: &str| parse_report(&json!({ "executionContextId": 3, "payload": payload }));
        assert!(matches!(
            report(r#"{"kind":"menu","editable":true,"selected":false}"#)?,
            BrowserEvent::ContextMenu {
                context: 3,
                editable: true,
                selected: false
            }
        ));
        let BrowserEvent::Select { options, .. } = report(
            r#"{"kind":"select","options":[{"label":"a","group":"g","disabled":false,"selected":true}]}"#,
        )?
        else {
            bail!("not a drop-down report");
        };
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].group.as_deref(), Some("g"));
        assert!(report(r#"{"kind":"other"}"#).is_err());
        Ok(())
    }
}
