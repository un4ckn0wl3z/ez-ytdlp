//! ez-ytdlp: a small desktop GUI for yt-dlp. The whole app lives in this file.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    rc::Rc,
    sync::Arc,
};

use dioxus::desktop::{
    Config, LogicalSize, WindowBuilder,
    tao::{
        event::{Event, WindowEvent},
        event_loop::EventLoopWindowTarget,
        window::Window,
    },
    wry::{NewWindowResponse, WebView, WebViewBuilder, cookie::Cookie},
};
use dioxus::prelude::*;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Command,
    sync::{Notify, mpsc, oneshot},
};

const LOG_LINES: usize = 300;
const LOGIN_PAGE: &str = "https://accounts.google.com/ServiceLogin?service=youtube";
const BROWSERS: [&str; 8] = [
    "firefox", "chrome", "edge", "brave", "safari", "chromium", "opera", "vivaldi",
];

fn main() {
    let mut config = Config::new()
        .with_window(
            WindowBuilder::new()
                .with_title("ez-ytdlp")
                .with_inner_size(LogicalSize::new(860.0, 780.0)),
        )
        .with_background_color((20, 22, 28, 255))
        .with_custom_event_handler(login_event_handler);
    // macOS needs the default menu for Cmd+C / Cmd+V to work.
    if !cfg!(target_os = "macos") {
        config = config.with_menu(None);
    }
    LaunchBuilder::desktop().with_cfg(config).launch(App);
}

// ---------------------------------------------------------------- paths & tools

fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn data_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        Some(home().join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)
    };
    base.unwrap_or_else(|| home().join(".local/share")).join("ez-ytdlp")
}

fn login_cookies() -> PathBuf {
    data_dir().join("cookies.txt")
}

/// Our own directory first, then PATH, then places GUI apps on macOS don't get in PATH.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![data_dir()];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    dirs.push(home().join(".deno/bin"));
    if cfg!(unix) {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    dirs
}

fn find_tool(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    search_dirs().into_iter().map(|d| d.join(&file)).find(|p| p.is_file())
}

/// Write a file that only the current user can read (cookies are credentials).
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let _ = fs::remove_file(path);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    io::Write::write_all(&mut options.open(path)?, data)
}

fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Ok(path) = std::env::join_paths(search_dirs()) {
        cmd.env("PATH", path);
    }
    cmd.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// yt-dlp starts children (ffmpeg, its own unpacked self), so stop the whole tree.
async fn kill_tree(pid: u32) {
    let mut cmd = if cfg!(windows) {
        let mut c = command("taskkill");
        c.args(["/F", "/T", "/PID", &pid.to_string()]);
        c
    } else {
        let mut c = command("kill");
        c.args(["-TERM", "--", &format!("-{pid}")]);
        c
    };
    let _ = cmd.output().await;
}

fn pump(reader: impl AsyncRead + Unpin + Send + 'static, tx: mpsc::UnboundedSender<String>) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        while matches!(reader.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
            let _ = tx.send(String::from_utf8_lossy(&buf).trim_end().to_string());
            buf.clear();
        }
    });
}

enum Outcome {
    Ok,
    Failed,
    Cancelled,
}

/// Run a command, feeding every line of stdout and stderr to `on_line`.
async fn run(mut cmd: Command, cancel: &Notify, mut on_line: impl FnMut(String)) -> io::Result<Outcome> {
    let mut child = cmd.spawn()?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    pump(child.stdout.take().unwrap(), tx.clone());
    pump(child.stderr.take().unwrap(), tx);
    loop {
        tokio::select! {
            line = rx.recv() => match line {
                Some(line) => on_line(line),
                None => break,
            },
            _ = cancel.notified() => {
                if let Some(pid) = child.id() {
                    kill_tree(pid).await;
                }
                child.wait().await?;
                return Ok(Outcome::Cancelled);
            }
        }
    }
    Ok(if child.wait().await?.success() { Outcome::Ok } else { Outcome::Failed })
}

/// Download the official yt-dlp build into our data directory.
async fn install_ytdlp() -> Result<(), String> {
    let asset = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => "yt-dlp_arm64.exe",
        ("windows", _) => "yt-dlp.exe",
        ("macos", _) => "yt-dlp_macos",
        ("linux", "aarch64") => "yt-dlp_linux_aarch64",
        ("linux", "x86_64") => "yt-dlp_linux",
        _ => return Err("ไม่มี yt-dlp สำเร็จรูปสำหรับระบบนี้ กรุณาติดตั้งเอง".into()),
    };
    let dir = data_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let part = dir.join("yt-dlp.part");
    let mut cmd = command("curl");
    cmd.args(["-fsSL", "--retry", "2", "-o"]).arg(&part).arg(format!(
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/{asset}"
    ));
    let mut last = String::new();
    match run(cmd, &Notify::new(), |line| last = line).await {
        Ok(Outcome::Ok) => {}
        Ok(_) => return Err(format!("ดาวน์โหลด yt-dlp ไม่สำเร็จ: {last}")),
        Err(e) => return Err(format!("เรียก curl ไม่ได้: {e}")),
    }
    #[cfg(unix)]
    fs::set_permissions(&part, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    fs::rename(&part, dir.join(format!("yt-dlp{}", std::env::consts::EXE_SUFFIX)))
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- login window

type LoginResult = Result<usize, String>;

struct LoginWindow {
    // Field order matters: the webview must be dropped before its window.
    webview: WebView,
    window: Window,
    done: oneshot::Sender<LoginResult>,
}

thread_local! {
    static LOGIN_REQUEST: RefCell<Option<(String, oneshot::Sender<LoginResult>)>> = const { RefCell::new(None) };
    static LOGIN_WINDOW: RefCell<Option<LoginWindow>> = const { RefCell::new(None) };
}

/// Runs inside the native event loop, the one place where it is safe on every platform to create
/// a webview and read its cookies. The login page gets a plain, private webview of its own, so
/// remote pages never see the bridge that Dioxus injects in the main window.
fn login_event_handler<T: 'static>(event: &Event<T>, target: &EventLoopWindowTarget<T>) {
    if let Some((url, done)) = LOGIN_REQUEST.take() {
        match open_login(&url, target) {
            Ok((webview, window)) => LOGIN_WINDOW.set(Some(LoginWindow { webview, window, done })),
            Err(e) => drop(done.send(Err(format!("เปิดหน้าต่างล็อกอินไม่ได้: {e}")))),
        }
    }
    if let Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } = event {
        // Take it out first: reading cookies pumps events and may re-enter this handler.
        let login = LOGIN_WINDOW.with_borrow_mut(|w| w.take_if(|w| w.window.id() == *window_id));
        if let Some(LoginWindow { webview, window, done }) = login {
            let result = save_cookies(&webview);
            drop(webview);
            drop(window);
            let _ = done.send(result);
        }
    }
}

fn open_login<T: 'static>(
    url: &str,
    target: &EventLoopWindowTarget<T>,
) -> Result<(WebView, Window), Box<dyn std::error::Error>> {
    let window = WindowBuilder::new()
        .with_title("ล็อกอินให้เสร็จ แล้วปิดหน้าต่างนี้เพื่อบันทึกคุกกี้")
        .with_inner_size(LogicalSize::new(960.0, 760.0))
        .build(target)?;
    let builder = WebViewBuilder::new()
        .with_url(url)
        .with_incognito(true)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Allow);
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;
    #[cfg(target_os = "linux")]
    let webview = {
        use dioxus::desktop::{tao::platform::unix::WindowExtUnix, wry::WebViewBuilderExtUnix};
        builder.build_gtk(window.default_vbox().ok_or("no GTK container")?)?
    };
    Ok((webview, window))
}

fn save_cookies(webview: &WebView) -> LoginResult {
    let cookies = webview.cookies().map_err(|e| format!("อ่านคุกกี้ไม่ได้: {e}"))?;
    if cookies.is_empty() {
        return Err("ไม่พบคุกกี้ ยังไม่ได้ล็อกอิน".into());
    }
    write_private(&login_cookies(), netscape_cookies(&cookies).as_bytes())
        .map_err(|e| format!("บันทึกคุกกี้ไม่ได้: {e}"))?;
    Ok(cookies.len())
}

/// The cookies.txt format that yt-dlp reads.
fn netscape_cookies(cookies: &[Cookie]) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        let Some(domain) = c.domain() else { continue };
        let http_only = if c.http_only() == Some(true) { "#HttpOnly_" } else { "" };
        let secure = if c.secure() == Some(true) { "TRUE" } else { "FALSE" };
        let expires = c.expires_datetime().map_or(0, |t| t.unix_timestamp().max(0));
        let path = c.path().unwrap_or("/");
        let (name, value) = c.name_value();
        out += &format!("{http_only}.{domain}\tTRUE\t{path}\t{secure}\t{expires}\t{name}\t{value}\n");
    }
    out
}

// ---------------------------------------------------------------- settings & yt-dlp arguments

#[derive(Clone, PartialEq)]
struct Settings {
    folder: String,
    audio: bool,
    audio_format: String,
    height: String,
    /// "none", "login", "file", or a browser name.
    cookies: String,
    cookie_file: String,
    extra: String,
}

impl Settings {
    fn load() -> Self {
        let v: Value = fs::read(data_dir().join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let text = |key: &str, default: &str| v[key].as_str().unwrap_or(default).to_string();
        Self {
            folder: text("folder", &home().join("Downloads").to_string_lossy()),
            audio: v["audio"].as_bool().unwrap_or(false),
            audio_format: text("audio_format", "mp3"),
            height: text("height", "1080"),
            cookies: text("cookies", "none"),
            cookie_file: text("cookie_file", ""),
            extra: text("extra", ""),
        }
    }

    fn save(&self) {
        let v = json!({
            "folder": self.folder, "audio": self.audio, "audio_format": self.audio_format,
            "height": self.height, "cookies": self.cookies, "cookie_file": self.cookie_file,
            "extra": self.extra,
        });
        // Private because the extra arguments may hold a token.
        let _ = write_private(&data_dir().join("settings.json"), v.to_string().as_bytes());
    }

    /// Arguments shared by "check link" and "download". yt-dlp rewrites the cookie file it is
    /// given, so each kind of run gets its own scratch copy.
    fn common_args(&self, scratch: &Path, whole_playlist: bool) -> Result<Vec<String>, String> {
        let mut args: Vec<String> = vec!["--ignore-config".into()];
        args.push(if whole_playlist { "--yes-playlist" } else { "--no-playlist" }.into());
        if find_tool("deno").is_none() && find_tool("node").is_some() {
            args.extend(["--js-runtimes".into(), "node".into()]);
        }
        let file = match self.cookies.as_str() {
            "none" => None,
            "login" => Some(login_cookies()),
            "file" => Some(PathBuf::from(&self.cookie_file)),
            browser => {
                args.extend(["--cookies-from-browser".into(), browser.into()]);
                None
            }
        };
        if let Some(file) = file {
            let data = fs::read(&file).map_err(|_| "ยังไม่มีไฟล์คุกกี้ กรุณาล็อกอินหรือเลือกไฟล์ก่อน".to_string())?;
            write_private(scratch, &data).map_err(|e| format!("เตรียมไฟล์คุกกี้ไม่ได้: {e}"))?;
            args.extend(["--cookies".into(), scratch.to_string_lossy().into()]);
        }
        args.extend(split_args(&self.extra)?);
        Ok(args)
    }

    fn download_args(&self, items: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = [
            "--no-quiet", "--progress", "--newline", "--ignore-errors", "--embed-metadata",
            "--progress-template",
            "download:@P|%(info.playlist_autonumber|)s|%(info.n_entries|)s|%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s",
            "--print", "before_dl:@T|%(title)s",
            "--print", "after_move:@D|",
            "-o", "%(playlist_title|.)s/%(playlist_index&{:03d} - |)s%(title).150B.%(ext)s",
            "-P",
        ]
        .map(String::from)
        .into();
        args.push(self.folder.clone());
        if self.audio {
            args.extend(["-f", "ba/b", "-x", "--embed-thumbnail", "--audio-quality", "0"].map(String::from));
            args.extend(["--audio-format".into(), self.audio_format.clone()]);
        } else {
            let res = if self.height == "best" { "res".into() } else { format!("res:{}", self.height) };
            args.extend(["-f", "bv*+ba/b", "--merge-output-format", "mp4", "-S"].map(String::from));
            // Resolution first, then the codecs that play everywhere.
            args.push(format!("{res},fps,vcodec:h264,acodec:aac"));
        }
        if let Some(items) = items {
            args.extend(["--playlist-items".into(), items.into()]);
        }
        args
    }
}

/// Split on spaces, honouring quotes. Backslashes are literal so Windows paths work.
fn split_args(text: &str) -> Result<Vec<String>, String> {
    let (mut out, mut current, mut quote) = (Vec::new(), None::<String>, None);
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                current.get_or_insert_default();
            }
            None if c.is_whitespace() => out.extend(current.take()),
            _ => current.get_or_insert_default().push(c),
        }
    }
    out.extend(current);
    if quote.is_some() { Err("ตัวเลือกเพิ่มเติม: ปิดเครื่องหมายคำพูดไม่ครบ".into()) } else { Ok(out) }
}

/// {1,2,3,7} -> "1-3,7", so that huge playlists fit on a command line.
fn ranges(items: &BTreeSet<usize>) -> String {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for &i in items {
        match spans.last_mut() {
            Some((_, end)) if *end + 1 == i => *end = i,
            _ => spans.push((i, i)),
        }
    }
    let spans = spans.iter().map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") });
    spans.collect::<Vec<_>>().join(",")
}

// ---------------------------------------------------------------- link info & jobs

#[derive(Clone, PartialEq)]
struct Info {
    url: String,
    whole_playlist: bool,
    title: String,
    /// `None` for a single video, otherwise (title, duration) in playlist order.
    entries: Option<Vec<(String, String)>>,
}

fn duration(v: &Value) -> String {
    match v["duration"].as_f64().map(|s| s as u64) {
        Some(s) if s >= 3600 => format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60),
        Some(s) => format!("{}:{:02}", s / 60, s % 60),
        None => String::new(),
    }
}

async fn fetch_info(url: String, whole_playlist: bool, settings: Settings, cancel: Arc<Notify>) -> Result<Option<Info>, String> {
    let scratch = data_dir().join("cookies-check.tmp");
    let ytdlp = find_tool("yt-dlp").ok_or("ไม่พบ yt-dlp")?;
    let mut cmd = command(ytdlp);
    cmd.args(settings.common_args(&scratch, whole_playlist)?);
    cmd.args(["--flat-playlist", "-J", "--", &url]);
    let (mut data, mut error) = (None, String::new());
    let outcome = run(cmd, &cancel, |line| {
        if line.starts_with('{') {
            data = serde_json::from_str::<Value>(&line).ok();
        } else if line.starts_with("ERROR") {
            error = line;
        }
    })
    .await;
    let _ = fs::remove_file(&scratch);
    if matches!(outcome.map_err(|e| e.to_string())?, Outcome::Cancelled) {
        return Ok(None);
    }
    let v = data.ok_or(if error.is_empty() { "อ่านข้อมูลลิงก์ไม่ได้".into() } else { error })?;
    let title = |v: &Value| v["title"].as_str().or(v["id"].as_str()).unwrap_or("(ไม่มีชื่อ)").to_string();
    let entries = v["entries"].as_array().map(|list| list.iter().map(|e| (title(e), duration(e))).collect());
    Ok(Some(Info { url, whole_playlist, title: title(&v), entries }))
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Clone)]
struct Job {
    id: usize,
    url: String,
    whole_playlist: bool,
    items: Option<String>,
    settings: Settings,
    cancel: Arc<Notify>,
    status: Status,
    title: String,
    percent: f64,
    detail: String,
    position: String,
    finished: usize,
    errors: usize,
    message: String,
    log: Vec<String>,
}

impl Job {
    fn on_line(&mut self, line: String) {
        if let Some(rest) = line.strip_prefix("@P|") {
            let f: Vec<&str> = rest.split('|').map(str::trim).collect();
            if let [index, total, percent, speed, eta] = f[..] {
                self.percent = percent.trim_end_matches('%').parse().unwrap_or(self.percent);
                self.position = if index.is_empty() { String::new() } else { format!("{index}/{total}") };
                self.detail = format!("{speed} · เหลือ {eta}");
            }
        } else if let Some(title) = line.strip_prefix("@T|") {
            self.title = title.into();
            self.percent = 0.0;
        } else if line.starts_with("@D|") {
            self.finished += 1;
        } else if !line.is_empty() {
            if line.starts_with("ERROR") {
                self.errors += 1;
                self.message = line.clone();
            } else if line.starts_with("[ExtractAudio]") || line.starts_with("[Merger]") {
                self.detail = "กำลังแปลงไฟล์…".into();
            }
            if self.log.len() >= LOG_LINES {
                self.log.remove(0);
            }
            self.log.push(line);
        }
    }
}

async fn run_job(mut jobs: Signal<Vec<Job>>, id: usize) {
    let mut update = move |f: &mut dyn FnMut(&mut Job)| {
        if let Some(job) = jobs.write().iter_mut().find(|j| j.id == id) {
            f(job);
        }
    };
    let Some(job) = jobs.peek().iter().find(|j| j.id == id && j.status == Status::Queued).cloned() else {
        return; // cancelled or cleared while waiting
    };
    update(&mut |j| j.status = Status::Running);

    let scratch = data_dir().join("cookies-download.tmp");
    let result = async {
        let mut cmd = command(find_tool("yt-dlp").ok_or("ไม่พบ yt-dlp")?);
        cmd.args(job.settings.download_args(job.items.as_deref()));
        // The user's extra arguments come later, so they can override our defaults.
        cmd.args(job.settings.common_args(&scratch, job.whole_playlist)?);
        cmd.args(["--", &job.url]);
        run(cmd, &job.cancel, |line| update(&mut |j| j.on_line(line.clone())))
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    let _ = fs::remove_file(&scratch);

    update(&mut |j| {
        j.detail.clear();
        j.status = match &result {
            Ok(Outcome::Ok) => Status::Done,
            Ok(Outcome::Cancelled) => Status::Cancelled,
            Ok(Outcome::Failed) => Status::Failed,
            Err(e) => {
                j.message = e.clone();
                Status::Failed
            }
        };
        if j.status == Status::Done {
            j.percent = 100.0;
        }
    });
}

// ---------------------------------------------------------------- UI

#[component]
fn App() -> Element {
    let mut settings = use_signal(Settings::load);
    let mut url = use_signal(String::new);
    let mut whole_playlist = use_signal(|| true);
    let mut info = use_signal(|| None::<Info>);
    let mut selected = use_signal(BTreeSet::<usize>::new);
    let mut checking = use_signal(|| None::<Arc<Notify>>);
    let mut notice = use_signal(String::new);
    let mut login_url = use_signal(|| LOGIN_PAGE.to_string());
    let mut logging_in = use_signal(|| false);
    let mut has_login = use_signal(|| login_cookies().is_file());
    let mut installing = use_signal(|| false);
    let mut missing = use_signal(missing_tools);
    let mut jobs = use_signal(Vec::<Job>::new);
    let mut next_id = use_signal(|| 0usize);

    // Text inputs keep their own value: echoing it back from here would drop fast keystrokes.
    let initial_extra = use_hook(|| settings.peek().extra.clone());

    use_effect(move || settings.read().save());

    // Downloads run one at a time, in the order they were added.
    let queue = use_coroutine(move |mut rx: UnboundedReceiver<usize>| async move {
        use futures_util::StreamExt;
        while let Some(id) = rx.next().await {
            run_job(jobs, id).await;
        }
    });

    let valid_url = move || -> Option<String> {
        let u = url.peek().trim().to_string();
        if u.starts_with("http://") || u.starts_with("https://") {
            return Some(u);
        }
        notice.set("กรุณาใส่ลิงก์ที่ขึ้นต้นด้วย http:// หรือ https://".into());
        None
    };
    let valid_url = Rc::new(RefCell::new(valid_url));

    let check = {
        let valid_url = valid_url.clone();
        move |_| {
            let Some(u) = valid_url.borrow_mut()() else { return };
            let cancel = Arc::new(Notify::new());
            checking.set(Some(cancel.clone()));
            notice.set(String::new());
            info.set(None);
            spawn(async move {
                match fetch_info(u, whole_playlist(), settings(), cancel).await {
                    Ok(Some(found)) => {
                        let count = found.entries.as_ref().map_or(0, Vec::len);
                        selected.set((1..=count).collect());
                        info.set(Some(found));
                    }
                    Ok(None) => {}
                    Err(e) => notice.set(e),
                }
                checking.set(None);
            });
        }
    };

    let download = move |_| {
        let Some(u) = valid_url.borrow_mut()() else { return };
        let mut title = u.clone();
        let mut items = None;
        // Only use the checked info if it still describes what is in the form.
        if let Some(i) = info.peek().as_ref().filter(|i| i.url == u && i.whole_playlist == whole_playlist()) {
            title = i.title.clone();
            if let Some(entries) = &i.entries {
                let picked = selected.peek();
                if picked.is_empty() {
                    notice.set("ยังไม่ได้เลือกรายการใน playlist".into());
                    return;
                }
                items = (picked.len() < entries.len()).then(|| ranges(&picked));
            }
        }
        notice.set(String::new());
        let id = next_id();
        next_id += 1;
        jobs.write().push(Job {
            id,
            url: u,
            whole_playlist: whole_playlist(),
            items,
            settings: settings(),
            cancel: Arc::new(Notify::new()),
            status: Status::Queued,
            title,
            percent: 0.0,
            detail: String::new(),
            position: String::new(),
            finished: 0,
            errors: 0,
            message: String::new(),
            log: Vec::new(),
        });
        queue.send(id);
    };

    let login = move |_| {
        let target = login_url.peek().trim().to_string();
        if !target.starts_with("https://") && !target.starts_with("http://") {
            notice.set("ลิงก์หน้าล็อกอินต้องขึ้นต้นด้วย https://".into());
            return;
        }
        let (tx, rx) = oneshot::channel();
        LOGIN_REQUEST.set(Some((target, tx)));
        logging_in.set(true);
        spawn(async move {
            match rx.await {
                Ok(Ok(count)) => {
                    has_login.set(true);
                    notice.set(format!("บันทึกคุกกี้แล้ว {count} รายการ"));
                }
                Ok(Err(e)) => notice.set(e),
                Err(_) => {}
            }
            logging_in.set(false);
        });
    };

    let s = settings.read().clone();
    let tools = missing.read().clone();
    let no_ytdlp = tools.contains(&"yt-dlp");

    rsx! {
        style { {CSS} }
        header {
            h1 { "ez-ytdlp" }
            button {
                class: if no_ytdlp { "primary" } else { "ghost" },
                disabled: installing() || jobs.read().iter().any(|j| j.status == Status::Running),
                onclick: move |_| {
                    installing.set(true);
                    spawn(async move {
                        notice.set(match install_ytdlp().await {
                            Ok(()) => "ติดตั้ง yt-dlp เวอร์ชันล่าสุดแล้ว".into(),
                            Err(e) => e,
                        });
                        missing.set(missing_tools());
                        installing.set(false);
                    });
                },
                if installing() { "กำลังติดตั้ง…" } else if no_ytdlp { "ติดตั้ง yt-dlp" } else { "อัปเดต yt-dlp" }
            }
        }

        if no_ytdlp { p { class: "warn", "ยังไม่มี yt-dlp ในเครื่อง กดปุ่ม “ติดตั้ง yt-dlp” ด้านบนก่อนใช้งาน" } }
        if tools.contains(&"ffmpeg") {
            p { class: "warn",
                "ไม่พบ ffmpeg ซึ่งจำเป็นต่อการแปลงเสียงและรวมวิดีโอความละเอียดสูง ติดตั้งด้วย "
                code {
                    if cfg!(windows) { "winget install Gyan.FFmpeg" }
                    else if cfg!(target_os = "macos") { "brew install ffmpeg" }
                    else { "sudo apt install ffmpeg" }
                }
                " แล้วเปิดโปรแกรมใหม่"
            }
        }
        if tools.contains(&"deno") {
            p { class: "warn", "ไม่พบ Deno หรือ Node.js วิดีโอ YouTube บางรายการอาจโหลดไม่ได้ (ติดตั้งจาก deno.com)" }
        }

        section {
            div { class: "row",
                input {
                    class: "grow", placeholder: "วางลิงก์วิดีโอ เพลง หรือ playlist", autofocus: true,
                    oninput: move |e| url.set(e.value()),
                }
                if let Some(cancel) = checking() {
                    button { onclick: move |_| cancel.notify_one(), "หยุดตรวจสอบ" }
                } else {
                    button { disabled: no_ytdlp, onclick: check, "ตรวจสอบลิงก์" }
                }
            }
            label { class: "check",
                input { r#type: "checkbox", checked: whole_playlist(), onchange: move |e| whole_playlist.set(e.checked()) }
                "โหลดทั้ง playlist ถ้าลิงก์มี playlist อยู่ด้วย"
            }
            div { class: "row",
                div { class: "tabs",
                    button { class: if !s.audio { "on" }, onclick: move |_| settings.write().audio = false, "วิดีโอ" }
                    button { class: if s.audio { "on" }, onclick: move |_| settings.write().audio = true, "เสียง" }
                }
                if s.audio {
                    select { aria_label: "รูปแบบเสียง", onchange: move |e| settings.write().audio_format = e.value(),
                        for (value, label) in [("mp3", "MP3"), ("m4a", "M4A"), ("opus", "Opus"), ("flac", "FLAC"), ("best", "ต้นฉบับ (ไม่แปลง)")] {
                            option { value, selected: s.audio_format == value, {label} }
                        }
                    }
                } else {
                    select { aria_label: "ความละเอียด", onchange: move |e| settings.write().height = e.value(),
                        for (value, label) in [("best", "ชัดที่สุด"), ("2160", "4K"), ("1440", "1440p"), ("1080", "1080p"), ("720", "720p"), ("480", "480p"), ("360", "360p")] {
                            option { value, selected: s.height == value, {label} }
                        }
                    }
                }
                span { class: "path grow", title: "{s.folder}", "{s.folder}" }
                button {
                    onclick: move |_| async move {
                        let picker = rfd::AsyncFileDialog::new().set_directory(&settings.peek().folder);
                        if let Some(dir) = picker.pick_folder().await {
                            settings.write().folder = dir.path().to_string_lossy().into();
                        }
                    },
                    "เลือกโฟลเดอร์"
                }
            }
            button { class: "primary wide", disabled: no_ytdlp, onclick: download, "ดาวน์โหลด" }
            if !notice.read().is_empty() { p { class: "notice", "{notice}" } }
        }

        if let Some(i) = info.read().as_ref() {
            section {
                h2 { "{i.title}" }
                if let Some(entries) = &i.entries {
                    div { class: "row",
                        span { class: "grow muted", "เลือก {selected.read().len()} จาก {entries.len()} รายการ" }
                        button { class: "ghost", onclick: { let n = entries.len(); move |_| selected.set((1..=n).collect()) }, "เลือกทั้งหมด" }
                        button { class: "ghost", onclick: move |_| selected.write().clear(), "ไม่เลือกเลย" }
                    }
                    div { class: "entries",
                        for (n, (title, length)) in entries.iter().enumerate().map(|(n, e)| (n + 1, e)) {
                            label { key: "{n}", class: "check",
                                input {
                                    r#type: "checkbox", checked: selected.read().contains(&n),
                                    onchange: move |e| {
                                        if e.checked() { selected.write().insert(n); } else { selected.write().remove(&n); }
                                    },
                                }
                                span { class: "muted num", "{n}" }
                                span { class: "grow clip", "{title}" }
                                span { class: "muted", "{length}" }
                            }
                        }
                    }
                }
            }
        }

        details { class: "card", open: s.cookies != "none",
            summary { "ล็อกอิน / คุกกี้" }
            div { class: "row",
                select { class: "grow", aria_label: "แหล่งคุกกี้", onchange: move |e| settings.write().cookies = e.value(),
                    option { value: "none", selected: s.cookies == "none", "ไม่ใช้คุกกี้" }
                    option { value: "login", selected: s.cookies == "login", "ล็อกอินในโปรแกรม" }
                    option { value: "file", selected: s.cookies == "file", "ใช้ไฟล์ cookies.txt" }
                    for b in BROWSERS { option { value: b, selected: s.cookies == b, "ดึงจากเบราว์เซอร์: {b}" } }
                }
            }
            if s.cookies == "login" {
                div { class: "row",
                    input { class: "grow", aria_label: "ลิงก์หน้าล็อกอิน", initial_value: LOGIN_PAGE, oninput: move |e| login_url.set(e.value()) }
                    button { class: "primary", disabled: logging_in(), onclick: login,
                        if logging_in() { "รอปิดหน้าต่าง…" } else if has_login() { "ล็อกอินใหม่" } else { "เปิดหน้าล็อกอิน" }
                    }
                    if has_login() {
                        button {
                            onclick: move |_| {
                                match fs::remove_file(login_cookies()) {
                                    Ok(()) => notice.set("ลบคุกกี้ที่บันทึกไว้แล้ว".into()),
                                    Err(e) => notice.set(format!("ลบคุกกี้ไม่ได้: {e}")),
                                }
                                has_login.set(login_cookies().is_file());
                            },
                            "ลบคุกกี้"
                        }
                    }
                }
                p { class: "muted",
                    if has_login() { "มีคุกกี้บันทึกไว้แล้ว " }
                    "ล็อกอินให้เสร็จแล้วปิดหน้าต่าง โปรแกรมจะบันทึกคุกกี้ให้เอง ใช้กับเว็บอื่นได้โดยเปลี่ยนลิงก์ ถ้า Google ไม่ยอมให้ล็อกอิน ให้ดึงจาก Firefox หรือใช้ไฟล์ cookies.txt แทน"
                }
            } else if s.cookies == "file" {
                div { class: "row",
                    span { class: "path grow", if s.cookie_file.is_empty() { "ยังไม่ได้เลือกไฟล์" } else { "{s.cookie_file}" } }
                    button {
                        onclick: move |_| async move {
                            if let Some(file) = rfd::AsyncFileDialog::new().add_filter("cookies.txt", &["txt"]).pick_file().await {
                                settings.write().cookie_file = file.path().to_string_lossy().into();
                            }
                        },
                        "เลือกไฟล์"
                    }
                }
            } else if s.cookies != "none" {
                p { class: "muted", "ต้องล็อกอินเว็บนั้นในเบราว์เซอร์ไว้ก่อน บน Windows แนะนำ Firefox เพราะ Chrome และ Edge เข้ารหัสคุกกี้ไว้" }
            }
        }

        details { class: "card", open: !s.extra.is_empty(),
            summary { "ตัวเลือกเพิ่มเติมของ yt-dlp" }
            input {
                class: "full", placeholder: "เช่น --add-headers \"Authorization:Bearer TOKEN\"",
                initial_value: "{initial_extra}", oninput: move |e| settings.write().extra = e.value(),
            }
            p { class: "muted", "ค่าที่ใส่จะถูกบันทึกไว้ในเครื่องนี้" }
        }

        if !jobs.read().is_empty() {
            section {
                div { class: "row",
                    h2 { class: "grow", "รายการดาวน์โหลด" }
                    button { class: "ghost",
                        onclick: move |_| jobs.write().retain(|j| matches!(j.status, Status::Queued | Status::Running)),
                        "ล้างที่จบแล้ว"
                    }
                }
                for job in jobs.read().iter().rev() { JobRow { key: "{job.id}", job: job.clone(), jobs } }
            }
        }
    }
}

/// Every download line changes the job, so there is nothing to gain from comparing them.
impl PartialEq for Job {
    fn eq(&self, _: &Self) -> bool {
        false
    }
}

#[component]
fn JobRow(job: Job, mut jobs: Signal<Vec<Job>>) -> Element {
    let (class, status) = match job.status {
        Status::Queued => ("muted", "รอคิว".to_string()),
        Status::Running => ("muted", "กำลังโหลด".to_string()),
        Status::Done => ("ok", format!("เสร็จแล้ว {} ไฟล์", job.finished)),
        Status::Failed if job.finished > 0 => ("bad", format!("สำเร็จ {} ไฟล์ ผิดพลาด {}", job.finished, job.errors)),
        Status::Failed => ("bad", "ไม่สำเร็จ".to_string()),
        Status::Cancelled => ("muted", "ยกเลิกแล้ว".to_string()),
    };
    let id = job.id;
    let active = matches!(job.status, Status::Queued | Status::Running);
    rsx! {
        div { class: "job",
            div { class: "row",
                span { class: "grow clip", title: "{job.url}", "{job.title}" }
                span { class, "{status}" }
                if active {
                    button { class: "ghost",
                        onclick: move |_| {
                            if let Some(j) = jobs.write().iter_mut().find(|j| j.id == id) {
                                if j.status == Status::Queued { j.status = Status::Cancelled; } else { j.cancel.notify_one(); }
                            }
                        },
                        "ยกเลิก"
                    }
                }
            }
            progress { max: "100", value: "{job.percent}" }
            div { class: "row muted", span { "{job.position}" } span { "{job.detail}" } }
            if job.status == Status::Failed { p { class: "bad", "{job.message}" } }
            if !job.log.is_empty() { details { summary { "บันทึกการทำงาน" } pre { {job.log.join("\n")} } } }
        }
    }
}

fn missing_tools() -> Vec<&'static str> {
    let mut missing: Vec<_> = ["yt-dlp", "ffmpeg", "deno"].into_iter().filter(|t| find_tool(t).is_none()).collect();
    if find_tool("node").is_some() {
        missing.retain(|t| *t != "deno");
    }
    missing
}

const CSS: &str = r#"
* { box-sizing: border-box; }
html { color-scheme: dark; }
body { margin: 0; padding: 20px 24px 40px; background: #14161c; color: #e8eaf0; font: 15px/1.5 system-ui, "Leelawadee UI", "Thonburi", "Noto Sans Thai", sans-serif; }
#main { max-width: 860px; margin: auto; display: grid; grid-template-columns: minmax(0, 1fr); gap: 14px; }
header { display: flex; justify-content: space-between; align-items: center; }
h1 { font-size: 22px; margin: 0; } h2 { font-size: 16px; margin: 0; overflow-wrap: anywhere; } p { margin: 0; overflow-wrap: anywhere; }
section, .card { background: #1e212a; border-radius: 10px; padding: 16px; }
section { display: grid; grid-template-columns: minmax(0, 1fr); gap: 12px; }
.row { display: flex; gap: 10px; align-items: center; } .grow { flex: 1; min-width: 0; } .full, .wide { width: 100%; }
.card > :not(summary) { margin-top: 12px; } summary { cursor: pointer; }
input:not([type=checkbox]), select, button { font: inherit; color: inherit; background: #2a2e3a; border: 1px solid #3a3f4e; border-radius: 7px; padding: 8px 12px; }
button { cursor: pointer; white-space: nowrap; } button:hover:not(:disabled) { border-color: #6d7690; } button:disabled { opacity: .5; cursor: default; }
:focus-visible { outline: 2px solid #7aa2ff; outline-offset: 1px; }
.primary { background: #3563e9; border-color: #3563e9; color: #fff; } .ghost { background: none; padding: 4px 10px; }
.tabs { display: flex; } .tabs button { border-radius: 7px 0 0 7px; } .tabs button + button { border-radius: 0 7px 7px 0; border-left: 0; } .tabs .on { background: #3563e9; color: #fff; }
.check { display: flex; gap: 9px; align-items: center; cursor: pointer; } .check input { width: 16px; height: 16px; accent-color: #3563e9; flex: none; }
.clip, .path { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.path, .muted { color: #a2a9ba; } .muted { font-size: 13px; } .num { min-width: 28px; text-align: right; }
.entries { max-height: 300px; overflow-y: auto; display: grid; grid-template-columns: minmax(0, 1fr); gap: 5px; }
.warn { background: #3d3115; color: #ffdf94; padding: 10px 14px; border-radius: 8px; } .notice { color: #ffdf94; }
.ok { color: #7bdc9a; } .bad { color: #ff9a9a; } .ok, .bad { font-size: 13px; }
.job { border-top: 1px solid #323746; padding-top: 12px; display: grid; grid-template-columns: minmax(0, 1fr); gap: 6px; }
progress { width: 100%; height: 7px; accent-color: #3563e9; }
pre { max-height: 220px; overflow: auto; font-size: 12px; white-space: pre-wrap; overflow-wrap: anywhere; margin: 8px 0 0; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compresses_selection() {
        assert_eq!(ranges(&BTreeSet::from([1, 2, 3, 7, 9, 10])), "1-3,7,9-10");
        assert_eq!(ranges(&BTreeSet::new()), "");
    }

    #[test]
    fn splits_quoted_arguments() {
        let args = split_args(r#"--add-headers "Authorization:Bearer x y" -P C:\tmp ''"#).unwrap();
        assert_eq!(args, ["--add-headers", "Authorization:Bearer x y", "-P", r"C:\tmp", ""]);
        assert!(split_args("--x \"oops").is_err());
    }

    #[test]
    fn writes_netscape_cookies() {
        let c = Cookie::build(("SID", "a=b")).domain(".youtube.com").path("/").secure(true).http_only(true);
        let text = netscape_cookies(&[c.build()]);
        assert!(text.ends_with("#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tSID\ta=b\n"));
    }
}
