//! ez-ytdlp: a small desktop GUI for yt-dlp. The whole app lives in this file.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use dioxus::desktop::{
    Config, LogicalSize, WindowBuilder,
    tao::{
        event::{Event, WindowEvent},
        event_loop::EventLoopWindowTarget,
        window::{ResizeDirection, Window},
    },
    wry::{NewWindowResponse, WebContext, WebView, WebViewBuilder, cookie::Cookie},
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

/// The interface language. Kept outside the signals so that `tr!` also works in native callbacks.
static ENGLISH: AtomicBool = AtomicBool::new(false);

/// `tr!("Thai", "English", args...)` formats whichever language is active.
macro_rules! tr {
    ($th:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if ENGLISH.load(Ordering::Relaxed) { format!($en $(, $arg)*) } else { format!($th $(, $arg)*) }
    };
}

fn main() {
    let window = WindowBuilder::new()
        .with_title("ez-ytdlp")
        .with_inner_size(LogicalSize::new(860.0, 780.0))
        .with_min_inner_size(LogicalSize::new(620.0, 420.0));
    // The app draws its own title bar. macOS keeps its three round buttons on top of ours.
    #[cfg(target_os = "macos")]
    let window = {
        use dioxus::desktop::tao::platform::macos::WindowBuilderExtMacOS;
        window.with_titlebar_transparent(true).with_title_hidden(true).with_fullsize_content_view(true)
    };
    #[cfg(not(target_os = "macos"))]
    let window = window.with_decorations(false);
    #[cfg(windows)]
    let window = dioxus::desktop::tao::platform::windows::WindowBuilderExtWindows::with_undecorated_shadow(window, true);

    let mut config = Config::new()
        .with_window(window)
        .with_data_directory(data_dir().join("webview"))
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

/// Everything the app stores (tools, settings, cookies) lives in this one folder. It sits next to
/// the program, so the pair can be moved or carried around together. A macOS bundle must not be
/// written to, and the program may be in a read-only place; then the user's data folder is used.
fn data_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            let exe = std::env::current_exe().ok();
            if let Some(dir) = exe.as_deref().and_then(Path::parent).map(|d| d.join("ez-ytdlp-data")) {
                let probe = dir.join(".write-test");
                if fs::create_dir_all(&dir).and_then(|_| fs::write(&probe, "")).is_ok() {
                    let _ = fs::remove_file(probe);
                    return dir;
                }
            }
        }
        let base = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else if cfg!(target_os = "macos") {
            Some(home().join("Library/Application Support"))
        } else {
            std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)
        };
        base.unwrap_or_else(|| home().join(".local/share")).join("ez-ytdlp")
    })
}

fn login_cookies() -> PathBuf {
    data_dir().join("cookies.txt")
}

/// Our own directory first, then PATH, then places GUI apps on macOS don't get in PATH.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![data_dir().to_path_buf()];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    dirs.push(home().join(".deno/bin"));
    if cfg!(unix) {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    dirs
}

fn exe_name(tool: &str) -> String {
    format!("{tool}{}", std::env::consts::EXE_SUFFIX)
}

fn find_tool(name: &str) -> Option<PathBuf> {
    search_dirs().into_iter().map(|d| d.join(exe_name(name))).find(|p| p.is_file())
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

/// Where to get each tool for this computer.
fn tool_sources() -> Vec<(&'static str, String)> {
    let (ytdlp, ffmpeg, deno) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => ("yt-dlp.exe", "win32-x64", "x86_64-pc-windows-msvc"),
        // There is no ARM build of ffmpeg here, but Windows on ARM runs x64 programs.
        ("windows", "aarch64") => ("yt-dlp_arm64.exe", "win32-x64", "aarch64-pc-windows-msvc"),
        ("macos", "x86_64") => ("yt-dlp_macos", "darwin-x64", "x86_64-apple-darwin"),
        ("macos", "aarch64") => ("yt-dlp_macos", "darwin-arm64", "aarch64-apple-darwin"),
        ("linux", "x86_64") => ("yt-dlp_linux", "linux-x64", "x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => ("yt-dlp_linux_aarch64", "linux-arm64", "aarch64-unknown-linux-gnu"),
        _ => return Vec::new(),
    };
    let url = |repo: &str, file: String| format!("https://github.com/{repo}/releases/latest/download/{file}");
    vec![
        ("yt-dlp", url("yt-dlp/yt-dlp", ytdlp.into())),
        ("ffmpeg", url("eugeneware/ffmpeg-static", format!("ffmpeg-{ffmpeg}.gz"))),
        ("ffprobe", url("eugeneware/ffmpeg-static", format!("ffprobe-{ffmpeg}.gz"))),
        ("deno", url("denoland/deno", format!("deno-{deno}.zip"))),
    ]
}

/// Counts bytes on their way through and reports each megabyte.
struct Progress<R> {
    inner: R,
    bytes: u64,
    tx: mpsc::UnboundedSender<u64>,
}

impl<R: io::Read> io::Read for Progress<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let before = self.bytes >> 20;
        self.bytes += n as u64;
        if self.bytes >> 20 != before {
            let _ = self.tx.send(self.bytes >> 20);
        }
        Ok(n)
    }
}

type AnyError = Box<dyn std::error::Error + Send + Sync>;

fn http_agent(redirects: u32) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig};
    ureq::Agent::config_builder()
        .max_redirects(redirects)
        .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_body(Some(Duration::from_secs(30 * 60)))
        .build()
        .new_agent()
}

fn download(url: &str, tx: mpsc::UnboundedSender<u64>) -> Result<impl io::Read, AnyError> {
    let inner = http_agent(10).get(url).call()?.into_body().into_reader();
    Ok(Progress { inner, bytes: 0, tx })
}

/// Download one tool, unpack it if needed, and only then put it in place.
fn fetch_tool(name: &str, url: &str, tx: mpsc::UnboundedSender<u64>) -> Result<(), AnyError> {
    let mut body = download(url, tx)?;

    let part = data_dir().join(format!("{name}.part"));
    let mut out = fs::File::create(&part)?;
    if url.ends_with(".gz") {
        io::copy(&mut flate2::read::GzDecoder::new(body), &mut out)?;
    } else if url.ends_with(".zip") {
        let mut data = Vec::new();
        io::Read::read_to_end(&mut body, &mut data)?;
        let mut archive = zip::ZipArchive::new(io::Cursor::new(data))?;
        io::copy(&mut archive.by_name(&exe_name(name))?, &mut out)?;
    } else {
        io::copy(&mut body, &mut out)?;
    }
    drop(out);
    #[cfg(unix)]
    fs::set_permissions(&part, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    fs::rename(&part, data_dir().join(exe_name(name)))?;
    Ok(())
}

/// Tools that are not in our own folder yet.
fn missing_tools() -> Vec<&'static str> {
    let names = tool_sources().into_iter().map(|(name, _)| name);
    names.filter(|name| !data_dir().join(exe_name(name)).is_file()).collect()
}

/// Fetch every missing tool, plus the newest yt-dlp when `update` is set.
async fn install_tools(update: bool, mut on_progress: impl FnMut(String)) -> Result<(), String> {
    let missing = missing_tools();
    let wanted: Vec<_> = tool_sources()
        .into_iter()
        .filter(|(name, _)| missing.contains(name) || (update && *name == "yt-dlp"))
        .collect();
    let count = wanted.len();
    let mut errors = Vec::new();
    for (n, (name, url)) in wanted.into_iter().enumerate() {
        let n = n + 1;
        on_progress(format!("{name} ({n}/{count})"));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::task::spawn_blocking(move || fetch_tool(name, &url, tx));
        while let Some(mb) = rx.recv().await {
            on_progress(format!("{name} ({n}/{count}) · {mb} MB"));
        }
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => errors.push(format!("{name}: {e}")),
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join(" · ")) }
}

// ---------------------------------------------------------------- updating this app

/// Set at build time only, so that nothing on the user's computer can redirect updates.
const RELEASES: &str = match option_env!("EZ_YTDLP_RELEASES") {
    Some(url) => url,
    None => "https://github.com/un4ckn0wl3z/ez-ytdlp/releases",
};
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// What to show: development builds also name their commit. See build.rs.
const VERSION_LABEL: &str = env!("EZ_YTDLP_VERSION_LABEL");

/// The release file for this computer, as named in .github/workflows/ci.yml.
fn update_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("ez-ytdlp-windows-x86_64.exe"),
        ("linux", "x86_64") => Some("ez-ytdlp-linux-x86_64.tar.gz"),
        ("macos", _) => Some("ez-ytdlp-macos-universal.zip"),
        _ => None,
    }
}

fn parse_version(text: &str) -> Option<[u64; 3]> {
    let parts: Option<Vec<u64>> = text.split('.').map(|n| n.parse().ok()).collect();
    parts?.try_into().ok()
}

/// What an update replaces: the program itself, or the whole bundle on macOS.
fn installed_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if cfg!(target_os = "macos") {
        exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf)
    } else {
        Some(exe)
    }
}

/// The newest released version, if it is newer than this one. GitHub answers `/releases/latest`
/// with a redirect to its tag, which needs no API call.
fn newer_version() -> Result<Option<String>, AnyError> {
    let response = http_agent(0).get(format!("{RELEASES}/latest")).call()?;
    let location = response.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or_default();
    let version = location.rsplit_once("/tag/v").map(|(_, v)| v.to_string());
    Ok(version.filter(|v| parse_version(v) > parse_version(VERSION)))
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn remove_any(path: &Path) {
    let _ = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
}

/// Swap `program` for the one inside the downloaded release file. The old one is moved aside
/// rather than overwritten, since Windows locks a running program but does let it be renamed.
fn apply_update(data: &[u8], program: &Path) -> Result<(), AnyError> {
    let (new, old) = (beside(program, ".new"), beside(program, ".old"));
    remove_any(&new);
    remove_any(&old);
    unpack_update(data, &new)?;
    fs::rename(program, &old)?;
    if let Err(e) = fs::rename(&new, program) {
        fs::rename(&old, program)?;
        return Err(e.into());
    }
    // Still locked on Windows; the next start removes it.
    remove_any(&old);
    Ok(())
}

#[cfg(windows)]
fn unpack_update(data: &[u8], new: &Path) -> Result<(), AnyError> {
    if !data.starts_with(b"MZ") {
        return Err("not a Windows program".into());
    }
    Ok(fs::write(new, data)?)
}

#[cfg(target_os = "macos")]
fn unpack_update(data: &[u8], new: &Path) -> Result<(), AnyError> {
    // ditto keeps the bundle's permissions and signature intact.
    let (zip, dir) = (beside(new, ".zip"), beside(new, ".dir"));
    remove_any(&dir);
    let result = (|| {
        fs::write(&zip, data)?;
        let status = std::process::Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(&zip).arg(&dir).status()?;
        if !status.success() {
            return Err("could not unpack the update".into());
        }
        Ok(fs::rename(dir.join("ez-ytdlp.app"), new)?)
    })();
    remove_any(&zip);
    remove_any(&dir);
    result
}

#[cfg(not(any(windows, target_os = "macos")))]
fn unpack_update(data: &[u8], new: &Path) -> Result<(), AnyError> {
    for entry in tar::Archive::new(flate2::read::GzDecoder::new(data)).entries()? {
        let mut entry = entry?;
        if entry.path()?.file_name().is_some_and(|n| n == "ez-ytdlp") {
            io::copy(&mut entry, &mut fs::File::create(new)?)?;
            return Ok(fs::set_permissions(new, std::os::unix::fs::PermissionsExt::from_mode(0o755))?);
        }
    }
    Err("the program is not in the update".into())
}

/// Download and install `version`, then return the program to start again.
fn update_app(version: &str, tx: mpsc::UnboundedSender<u64>) -> Result<PathBuf, AnyError> {
    let asset = update_asset().ok_or("no build for this system")?;
    let program = installed_program().ok_or("the app is not installed as a bundle")?;
    let mut data = Vec::new();
    io::Read::read_to_end(&mut download(&format!("{RELEASES}/download/v{version}/{asset}"), tx)?, &mut data)?;
    apply_update(&data, &program)?;
    Ok(program)
}

fn restart(program: &Path) -> io::Result<()> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("/usr/bin/open");
        c.arg("-n");
        c.arg(program);
        c
    } else {
        std::process::Command::new(program)
    };
    cmd.spawn()?;
    std::process::exit(0)
}

// ---------------------------------------------------------------- login window

type LoginResult = Result<usize, String>;

struct LoginWindow {
    // Field order matters: the webview must be dropped before its window.
    webview: WebView,
    window: Window,
    _context: WebContext,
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
            Ok((webview, window, _context)) => LOGIN_WINDOW.set(Some(LoginWindow { webview, window, _context, done })),
            Err(e) => drop(done.send(Err(tr!("เปิดหน้าต่างล็อกอินไม่ได้: {e}", "Could not open the login window: {e}")))),
        }
    }
    if let Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } = event {
        // Take it out first: reading cookies pumps events and may re-enter this handler.
        let login = LOGIN_WINDOW.with_borrow_mut(|w| w.take_if(|w| w.window.id() == *window_id));
        if let Some(LoginWindow { webview, window, _context, done }) = login {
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
) -> Result<(WebView, Window, WebContext), Box<dyn std::error::Error>> {
    let window = WindowBuilder::new()
        .with_title(tr!("ล็อกอินให้เสร็จ แล้วปิดหน้าต่างนี้เพื่อบันทึกคุกกี้", "Log in, then close this window to save the cookies"))
        .with_inner_size(LogicalSize::new(960.0, 760.0))
        .build(target)?;
    // Windows needs a folder of its own for this, as it is set up differently from the main window.
    let mut context = WebContext::new(Some(data_dir().join("login")));
    let builder = WebViewBuilder::new_with_web_context(&mut context)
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
    Ok((webview, window, context))
}

fn save_cookies(webview: &WebView) -> LoginResult {
    let cookies = webview.cookies().map_err(|e| tr!("อ่านคุกกี้ไม่ได้: {e}", "Could not read the cookies: {e}"))?;
    if cookies.is_empty() {
        return Err(tr!("ไม่พบคุกกี้ ยังไม่ได้ล็อกอิน", "No cookies found: not logged in"));
    }
    write_private(&login_cookies(), netscape_cookies(&cookies).as_bytes())
        .map_err(|e| tr!("บันทึกคุกกี้ไม่ได้: {e}", "Could not save the cookies: {e}"))?;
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
    english: bool,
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
            english: v["english"].as_bool().unwrap_or(false),
        }
    }

    fn save(&self) {
        let v = json!({
            "folder": self.folder, "audio": self.audio, "audio_format": self.audio_format,
            "height": self.height, "cookies": self.cookies, "cookie_file": self.cookie_file,
            "extra": self.extra, "english": self.english,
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
            let data = fs::read(&file).map_err(|_| tr!("ยังไม่มีไฟล์คุกกี้ กรุณาล็อกอินหรือเลือกไฟล์ก่อน", "There is no cookie file yet. Log in or choose a file first."))?;
            write_private(scratch, &data).map_err(|e| tr!("เตรียมไฟล์คุกกี้ไม่ได้: {e}", "Could not prepare the cookie file: {e}"))?;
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
    if quote.is_some() { Err(tr!("ตัวเลือกเพิ่มเติม: ปิดเครื่องหมายคำพูดไม่ครบ", "Extra options: a quote is not closed")) } else { Ok(out) }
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
    let ytdlp = find_tool("yt-dlp").ok_or_else(|| tr!("ไม่พบ yt-dlp", "yt-dlp was not found"))?;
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
    let v = data.ok_or_else(|| if error.is_empty() { tr!("อ่านข้อมูลลิงก์ไม่ได้", "Could not read this link") } else { error })?;
    let title = |v: &Value| v["title"].as_str().or(v["id"].as_str()).map_or_else(|| tr!("(ไม่มีชื่อ)", "(untitled)"), str::to_string);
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
                self.detail = tr!("{speed} · เหลือ {eta}", "{speed} · {eta} left");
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
                self.detail = tr!("กำลังแปลงไฟล์…", "Converting…");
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
        let mut cmd = command(find_tool("yt-dlp").ok_or_else(|| tr!("ไม่พบ yt-dlp", "yt-dlp was not found"))?);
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
    let mut installing = use_signal(|| None::<String>);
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

    let mut install = move |update: bool| {
        installing.set(Some(String::new()));
        spawn(async move {
            match install_tools(update, |text| installing.set(Some(text))).await {
                Ok(()) if update => notice.set(tr!("yt-dlp เป็นเวอร์ชันล่าสุดแล้ว", "yt-dlp is now the latest version")),
                Ok(()) => {}
                Err(e) => notice.set(tr!("ดาวน์โหลดเครื่องมือไม่สำเร็จ: {e}", "Could not download the tools: {e}")),
            }
            missing.set(missing_tools());
            installing.set(None);
        });
    };
    // Look for a newer release of this app on every start. Being offline is not worth a message.
    let mut newer = use_signal(|| None::<String>);
    use_hook(|| {
        if let Some(program) = installed_program().filter(|_| update_asset().is_some()) {
            spawn(async move {
                let found = tokio::task::spawn_blocking(move || {
                    remove_any(&beside(&program, ".old"));
                    newer_version()
                });
                if let Ok(Ok(version)) = found.await {
                    newer.set(version);
                }
            });
        }
    });
    let mut update = move |version: String| {
        installing.set(Some(format!("ez-ytdlp {version}")));
        spawn(async move {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let wanted = version.clone();
            let task = tokio::task::spawn_blocking(move || update_app(&wanted, tx));
            while let Some(mb) = rx.recv().await {
                installing.set(Some(format!("ez-ytdlp {version} · {mb} MB")));
            }
            let result = match task.await {
                Ok(Ok(program)) => restart(&program).map_err(|e| e.to_string()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = result {
                notice.set(tr!("อัปเดตไม่สำเร็จ: {e} ดาวน์โหลดเองได้ที่ {RELEASES}", "Update failed: {e}. You can download it from {RELEASES}"));
            }
            installing.set(None);
        });
    };

    // First start: bring in everything that is not there yet.
    use_hook(|| {
        if !missing.peek().is_empty() {
            install(false);
        }
    });

    let valid_url = move || -> Option<String> {
        let u = url.peek().trim().to_string();
        if u.starts_with("http://") || u.starts_with("https://") {
            return Some(u);
        }
        notice.set(tr!("กรุณาใส่ลิงก์ที่ขึ้นต้นด้วย http:// หรือ https://", "Enter a link that starts with http:// or https://"));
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
                    notice.set(tr!("ยังไม่ได้เลือกรายการใน playlist", "No playlist items are selected"));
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
            notice.set(tr!("ลิงก์หน้าล็อกอินต้องขึ้นต้นด้วย https://", "The login page link must start with https://"));
            return;
        }
        let (tx, rx) = oneshot::channel();
        LOGIN_REQUEST.set(Some((target, tx)));
        logging_in.set(true);
        spawn(async move {
            match rx.await {
                Ok(Ok(count)) => {
                    has_login.set(true);
                    notice.set(tr!("บันทึกคุกกี้แล้ว {count} รายการ", "Saved {count} cookies"));
                }
                Ok(Err(e)) => notice.set(e),
                Err(_) => {}
            }
            logging_in.set(false);
        });
    };

    let s = settings.read().clone();
    ENGLISH.store(s.english, Ordering::Relaxed);
    let tools = missing.read().join(", ");
    let busy = installing.read().is_some()
        || checking.read().is_some()
        || jobs.read().iter().any(|j| matches!(j.status, Status::Queued | Status::Running));
    let not_ready = installing.read().is_some() || find_tool("yt-dlp").is_none();

    rsx! {
        style { {CSS} }
        TitleBar {
            button { class: "ghost", onclick: move |_| { let en = settings.peek().english; settings.write().english = !en; },
                if s.english { "ไทย" } else { "English" }
            }
            button {
                class: "ghost",
                disabled: busy,
                onclick: move |_| install(true),
                {tr!("อัปเดต yt-dlp", "Update yt-dlp")}
            }
        }

        main {
            if let Some(progress) = installing.read().as_ref() {
                p { class: "warn", {tr!("กำลังดาวน์โหลด: {progress}", "Downloading: {progress}")} }
            } else if !tools.is_empty() {
                div { class: "warn row",
                    span { class: "grow", {tr!("ยังไม่มีเครื่องมือ: {tools}", "Missing tools: {tools}")} }
                    button { onclick: move |_| install(false), {tr!("ลองดาวน์โหลดอีกครั้ง", "Try downloading again")} }
                }
            }

            if let Some(version) = newer.read().clone().filter(|_| installing.read().is_none()) {
                div { class: "update row",
                    span { class: "grow", {tr!("มี ez-ytdlp {version} ให้อัปเดตแล้ว", "ez-ytdlp {version} is available")} }
                    button { class: "primary", disabled: busy, onclick: move |_| update(version.clone()),
                        {tr!("อัปเดตและเปิดใหม่", "Update and restart")}
                    }
                }
            }

            section {
                div { class: "row",
                    input {
                        class: "grow", placeholder: tr!("วางลิงก์วิดีโอ เพลง หรือ playlist", "Paste a video, song or playlist link"), autofocus: true,
                        oninput: move |e| url.set(e.value()),
                    }
                    if let Some(cancel) = checking() {
                        button { onclick: move |_| cancel.notify_one(), {tr!("หยุดตรวจสอบ", "Stop checking")} }
                    } else {
                        button { disabled: not_ready, onclick: check, {tr!("ตรวจสอบลิงก์", "Check link")} }
                    }
                }
                label { class: "check",
                    input { r#type: "checkbox", checked: whole_playlist(), onchange: move |e| whole_playlist.set(e.checked()) }
                    {tr!("โหลดทั้ง playlist ถ้าลิงก์มี playlist อยู่ด้วย", "Download the whole playlist if the link has one")}
                }
                div { class: "row",
                    div { class: "tabs",
                        button { class: if !s.audio { "on" }, onclick: move |_| settings.write().audio = false, {tr!("วิดีโอ", "Video")} }
                        button { class: if s.audio { "on" }, onclick: move |_| settings.write().audio = true, {tr!("เสียง", "Audio")} }
                    }
                    if s.audio {
                        select { aria_label: tr!("รูปแบบเสียง", "Audio format"), onchange: move |e| settings.write().audio_format = e.value(),
                            for (value, label) in [("mp3", "MP3".to_string()), ("m4a", "M4A".into()), ("opus", "Opus".into()), ("flac", "FLAC".into()), ("best", tr!("ต้นฉบับ (ไม่แปลง)", "Original (not converted)"))] {
                                option { value, selected: s.audio_format == value, {label} }
                            }
                        }
                    } else {
                        select { aria_label: tr!("ความละเอียด", "Resolution"), onchange: move |e| settings.write().height = e.value(),
                            for (value, label) in [("best", tr!("ชัดที่สุด", "Best")), ("2160", "4K".into()), ("1440", "1440p".into()), ("1080", "1080p".into()), ("720", "720p".into()), ("480", "480p".into()), ("360", "360p".into())] {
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
                        {tr!("เลือกโฟลเดอร์", "Choose folder")}
                    }
                }
                button { class: "primary wide", disabled: not_ready, onclick: download, {tr!("ดาวน์โหลด", "Download")} }
                if !notice.read().is_empty() { p { class: "notice", "{notice}" } }
            }

            if let Some(i) = info.read().as_ref() {
                section {
                    h2 { "{i.title}" }
                    if let Some(entries) = &i.entries {
                        div { class: "row",
                            span { class: "grow muted", {tr!("เลือก {} จาก {} รายการ", "{} of {} selected", selected.read().len(), entries.len())} }
                            button { class: "ghost", onclick: { let n = entries.len(); move |_| selected.set((1..=n).collect()) }, {tr!("เลือกทั้งหมด", "Select all")} }
                            button { class: "ghost", onclick: move |_| selected.write().clear(), {tr!("ไม่เลือกเลย", "Select none")} }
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
                summary { {tr!("ล็อกอิน / คุกกี้", "Login / cookies")} }
                div { class: "row",
                    select { class: "grow", aria_label: tr!("แหล่งคุกกี้", "Cookie source"), onchange: move |e| settings.write().cookies = e.value(),
                        option { value: "none", selected: s.cookies == "none", {tr!("ไม่ใช้คุกกี้", "No cookies")} }
                        option { value: "login", selected: s.cookies == "login", {tr!("ล็อกอินในโปรแกรม", "Log in inside this app")} }
                        option { value: "file", selected: s.cookies == "file", {tr!("ใช้ไฟล์ cookies.txt", "Use a cookies.txt file")} }
                        for b in BROWSERS { option { value: b, selected: s.cookies == b, {tr!("ดึงจากเบราว์เซอร์: {b}", "From browser: {b}")} } }
                    }
                }
                if s.cookies == "login" {
                    div { class: "row",
                        input { class: "grow", aria_label: tr!("ลิงก์หน้าล็อกอิน", "Login page link"), initial_value: LOGIN_PAGE, oninput: move |e| login_url.set(e.value()) }
                        button { class: "primary", disabled: logging_in(), onclick: login,
                            if logging_in() { {tr!("รอปิดหน้าต่าง…", "Waiting for the window…")} } else if has_login() { {tr!("ล็อกอินใหม่", "Log in again")} } else { {tr!("เปิดหน้าล็อกอิน", "Open login page")} }
                        }
                        if has_login() {
                            button {
                                onclick: move |_| {
                                    match fs::remove_file(login_cookies()) {
                                        Ok(()) => notice.set(tr!("ลบคุกกี้ที่บันทึกไว้แล้ว", "Deleted the saved cookies")),
                                        Err(e) => notice.set(tr!("ลบคุกกี้ไม่ได้: {e}", "Could not delete the cookies: {e}")),
                                    }
                                    has_login.set(login_cookies().is_file());
                                },
                                {tr!("ลบคุกกี้", "Delete cookies")}
                            }
                        }
                    }
                    p { class: "muted",
                        if has_login() { {tr!("มีคุกกี้บันทึกไว้แล้ว ", "Cookies are saved. ")} }
                        {tr!("ล็อกอินให้เสร็จแล้วปิดหน้าต่าง โปรแกรมจะบันทึกคุกกี้ให้เอง ใช้กับเว็บอื่นได้โดยเปลี่ยนลิงก์ ถ้า Google ไม่ยอมให้ล็อกอิน ให้ดึงจาก Firefox หรือใช้ไฟล์ cookies.txt แทน", "Log in, then close the window and the cookies are saved for you. Change the link to log in to another site. If Google refuses the login, take the cookies from Firefox or use a cookies.txt file.")}
                    }
                } else if s.cookies == "file" {
                    div { class: "row",
                        span { class: "path grow", if s.cookie_file.is_empty() { {tr!("ยังไม่ได้เลือกไฟล์", "No file chosen")} } else { "{s.cookie_file}" } }
                        button {
                            onclick: move |_| async move {
                                if let Some(file) = rfd::AsyncFileDialog::new().add_filter("cookies.txt", &["txt"]).pick_file().await {
                                    settings.write().cookie_file = file.path().to_string_lossy().into();
                                }
                            },
                            {tr!("เลือกไฟล์", "Choose file")}
                        }
                    }
                } else if s.cookies != "none" {
                    p { class: "muted", {tr!("ต้องล็อกอินเว็บนั้นในเบราว์เซอร์ไว้ก่อน บน Windows แนะนำ Firefox เพราะ Chrome และ Edge เข้ารหัสคุกกี้ไว้", "Log in to the site in that browser first. On Windows use Firefox, because Chrome and Edge encrypt their cookies.")} }
                }
            }

            details { class: "card", open: !s.extra.is_empty(),
                summary { {tr!("ตัวเลือกเพิ่มเติมของ yt-dlp", "Extra yt-dlp options")} }
                input {
                    class: "full", placeholder: tr!("เช่น --add-headers \"Authorization:Bearer TOKEN\"", "e.g. --add-headers \"Authorization:Bearer TOKEN\""),
                    initial_value: "{initial_extra}", oninput: move |e| settings.write().extra = e.value(),
                }
                p { class: "muted", {tr!("ค่าที่ใส่จะถูกบันทึกไว้ในเครื่องนี้", "What you enter is saved on this computer")} }
            }

            if !jobs.read().is_empty() {
                section {
                    div { class: "row",
                        h2 { class: "grow", {tr!("รายการดาวน์โหลด", "Downloads")} }
                        button { class: "ghost",
                            onclick: move |_| jobs.write().retain(|j| matches!(j.status, Status::Queued | Status::Running)),
                            {tr!("ล้างที่จบแล้ว", "Clear finished")}
                        }
                    }
                    for job in jobs.read().iter().rev() { JobRow { key: "{job.id}", job: job.clone(), jobs } }
                }
            }
        }
    }
}

/// Our own title bar: drag to move, double-click to maximize, and the window buttons. `children`
/// are extra buttons shown next to them.
#[component]
fn TitleBar(children: Element) -> Element {
    use dioxus::desktop::{use_wry_event_handler, window};
    use dioxus::html::input_data::MouseButton;

    let native_buttons = cfg!(target_os = "macos");
    let mut maximized = use_signal(|| false);
    // The system can change this too, for example with a keyboard shortcut.
    use_wry_event_handler(move |event, _| {
        if let Event::WindowEvent { event: WindowEvent::Resized(_), .. } = event {
            let now = window().is_maximized();
            if now != *maximized.peek() {
                maximized.set(now);
            }
        }
    });
    let mut pressed_at = use_signal(|| None);
    let label = if maximized() { tr!("คืนขนาด", "Restore") } else { tr!("ขยายเต็มจอ", "Maximize") };

    rsx! {
        header {
            class: if native_buttons { "mac" },
            // Start moving the window only once the mouse has moved: the system takes over the mouse
            // from then on, which would swallow the second press of a double-click.
            onmousedown: move |e| {
                let primary = e.trigger_button() == Some(MouseButton::Primary);
                pressed_at.set(primary.then(|| e.screen_coordinates()));
            },
            onmousemove: move |e| {
                let Some(start) = *pressed_at.peek() else { return };
                if !e.held_buttons().contains(MouseButton::Primary) {
                    pressed_at.set(None);
                } else if (e.screen_coordinates() - start).length() > 3.0 {
                    pressed_at.set(None);
                    window().drag();
                }
            },
            ondoubleclick: move |_| window().toggle_maximized(),
            h1 { "ez-ytdlp " small { class: "muted", "v{VERSION_LABEL}" } }
            // Buttons are not part of the drag area.
            div { class: "row", onmousedown: |e| e.stop_propagation(), ondoubleclick: |e| e.stop_propagation(), {children} }
            if !native_buttons {
                div { class: "window-buttons", onmousedown: |e| e.stop_propagation(), ondoubleclick: |e| e.stop_propagation(),
                    button { title: tr!("ย่อ", "Minimize"), aria_label: tr!("ย่อ", "Minimize"), onclick: |_| window().set_minimized(true),
                        svg { view_box: "0 0 10 10", path { d: "M0 5.5H10" } }
                    }
                    button { title: "{label}", aria_label: "{label}", onclick: |_| window().toggle_maximized(),
                        svg { view_box: "0 0 10 10",
                            path { d: if maximized() { "M.5 2.5H7.5V9.5H.5ZM2.5 2.5V.5H9.5V7.5H7.5" } else { "M.5 .5H9.5V9.5H.5Z" } }
                        }
                    }
                    button { class: "close", title: tr!("ปิด", "Close"), aria_label: tr!("ปิด", "Close"), onclick: |_| window().close(),
                        svg { view_box: "0 0 10 10", path { d: "M.5 .5L9.5 9.5M9.5 .5L.5 9.5" } }
                    }
                }
            }
        }
        // Without a system frame the page has to offer the edges for resizing.
        if !native_buttons && !maximized() {
            for (class, direction) in [
                ("n", ResizeDirection::North), ("s", ResizeDirection::South),
                ("e", ResizeDirection::East), ("w", ResizeDirection::West),
                ("ne", ResizeDirection::NorthEast), ("nw", ResizeDirection::NorthWest),
                ("se", ResizeDirection::SouthEast), ("sw", ResizeDirection::SouthWest),
            ] {
                div { key: "{class}", class: "edge {class}",
                    onmousedown: move |e| {
                        if e.trigger_button() == Some(MouseButton::Primary) {
                            let _ = window().drag_resize_window(direction);
                        }
                    },
                }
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
        Status::Queued => ("muted", tr!("รอคิว", "Queued")),
        Status::Running => ("muted", tr!("กำลังโหลด", "Downloading")),
        Status::Done => ("ok", tr!("เสร็จแล้ว {} ไฟล์", "Done, {} file(s)", job.finished)),
        Status::Failed if job.finished > 0 => ("bad", tr!("สำเร็จ {} ไฟล์ ผิดพลาด {}", "{} file(s) done, {} failed", job.finished, job.errors)),
        Status::Failed => ("bad", tr!("ไม่สำเร็จ", "Failed")),
        Status::Cancelled => ("muted", tr!("ยกเลิกแล้ว", "Cancelled")),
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
                        {tr!("ยกเลิก", "Cancel")}
                    }
                }
            }
            progress { max: "100", value: "{job.percent}" }
            div { class: "row muted", span { "{job.position}" } span { "{job.detail}" } }
            if job.status == Status::Failed { p { class: "bad", "{job.message}" } }
            if !job.log.is_empty() { details { summary { {tr!("บันทึกการทำงาน", "Log")} } pre { {job.log.join("\n")} } } }
        }
    }
}

const CSS: &str = r#"
* { box-sizing: border-box; }
html { color-scheme: dark; }
body { margin: 0; overflow: hidden; background: #14161c; color: #e8eaf0; font: 15px/1.5 system-ui, "Leelawadee UI", "Thonburi", "Noto Sans Thai", sans-serif; }
#main { height: 100vh; display: flex; flex-direction: column; border: 1px solid #323746; }
main { flex: 1; min-height: 0; overflow-y: auto; padding: 16px max(24px, calc(50% - 430px)) 32px; display: grid; grid-template-columns: minmax(0, 1fr); align-content: start; gap: 14px; }
header { display: flex; align-items: center; gap: 12px; height: 44px; flex: none; padding-left: 16px; background: #1a1d25; border-bottom: 1px solid #282c38; user-select: none; -webkit-user-select: none; cursor: default; }
header.mac { padding: 0 12px 0 84px; } header .ghost { font-size: 13px; padding: 2px 9px; }
.window-buttons { display: flex; align-self: stretch; } .window-buttons button { width: 46px; padding: 0; border: 0; border-radius: 0; background: none; cursor: default; }
.window-buttons button:hover { background: #323746; } .window-buttons .close:hover { background: #c42b1c; color: #fff; } .window-buttons :focus-visible { outline-offset: -3px; }
.window-buttons svg { width: 10px; height: 10px; fill: none; stroke: currentColor; }
.edge { position: fixed; z-index: 9; } .n, .s { left: 0; right: 0; height: 5px; cursor: ns-resize; } .e, .w { top: 0; bottom: 0; width: 5px; cursor: ew-resize; }
.n, .ne, .nw { top: 0; } .s, .se, .sw { bottom: 0; } .e, .ne, .se { right: 0; } .w, .nw, .sw { left: 0; }
.ne, .nw, .se, .sw { width: 10px; height: 10px; z-index: 10; } .ne, .sw { cursor: nesw-resize; } .nw, .se { cursor: nwse-resize; }
h1 { font-size: 16px; margin: 0; flex: 1; min-width: 0; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; } h2 { font-size: 16px; margin: 0; overflow-wrap: anywhere; } p { margin: 0; overflow-wrap: anywhere; }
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
.warn { background: #3d3115; color: #ffdf94; padding: 10px 14px; border-radius: 8px; } .update { background: #1c2c55; padding: 10px 14px; border-radius: 8px; } .notice { color: #ffdf94; }
.ok { color: #7bdc9a; } .bad { color: #ff9a9a; } .ok, .bad { font-size: 13px; }
.job { border-top: 1px solid #323746; padding-top: 12px; display: grid; grid-template-columns: minmax(0, 1fr); gap: 6px; }
progress { width: 100%; height: 7px; accent-color: #3563e9; }
pre { max-height: 220px; overflow: auto; font-size: 12px; white-space: pre-wrap; overflow-wrap: anywhere; margin: 8px 0 0; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(parse_version("0.10.0") > parse_version("0.9.9"));
        assert!(parse_version("1.0") < parse_version("0.0.1"), "malformed versions never win");
        assert!(parse_version(VERSION).is_some());
    }

    /// Not a real test: the update test runs it as a program that is in use.
    #[test]
    #[ignore]
    fn stay_alive() {
        std::thread::sleep(Duration::from_secs(30));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn replaces_a_running_program() {
        let dir = std::env::temp_dir().join(format!("ez-ytdlp-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let program = dir.join(exe_name("app"));
        fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        let mut running = std::process::Command::new(&program)
            .args(["--ignored", "--exact", "tests::stay_alive"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let content = b"MZ new version";
        #[cfg(windows)]
        let archive = content.to_vec();
        #[cfg(not(windows))]
        let archive = {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), Default::default()));
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            tar.append_data(&mut header, "ez-ytdlp", &content[..]).unwrap();
            tar.into_inner().unwrap().finish().unwrap()
        };
        let result = apply_update(&archive, &program);
        let bad = apply_update(b"<html>not a release</html>", &program);
        let after = fs::read(&program);
        running.kill().unwrap();
        running.wait().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        result.unwrap();
        assert!(bad.is_err());
        assert_eq!(after.unwrap(), content);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replaces_a_bundle() {
        let dir = std::env::temp_dir().join(format!("ez-ytdlp-test-{}", std::process::id()));
        let (source, program) = (dir.join("new/ez-ytdlp.app"), dir.join("My App.app"));
        for (app, content) in [(&source, "new"), (&program, "old")] {
            fs::create_dir_all(app.join("Contents")).unwrap();
            fs::write(app.join("Contents/file"), content).unwrap();
        }
        let zip = dir.join("update.zip");
        let mut ditto = std::process::Command::new("/usr/bin/ditto");
        assert!(ditto.args(["-c", "-k", "--keepParent"]).arg(&source).arg(&zip).status().unwrap().success());
        let result = apply_update(&fs::read(&zip).unwrap(), &program);
        let bad = apply_update(b"<html>not a release</html>", &program);
        let after = fs::read_to_string(program.join("Contents/file"));
        fs::remove_dir_all(&dir).unwrap();
        result.unwrap();
        assert!(bad.is_err());
        assert_eq!(after.unwrap(), "new");
    }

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
