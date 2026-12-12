//! Fork feature 11: ship this app's own log files to the owner's server automatically.
//!
//! Only log *files* are sent (`hopp.log`, which also carries everything `hopp_core` prints,
//! the previous run's log and a crash note) plus a short status block (versions, the Hopp
//! processes, recent Windows crash events naming Hopp). Never screen content, never audio.
//! Tokens and passwords are masked before sending. Every upload is gzip, at most
//! `MAX_CHUNK` raw bytes, and one app run sends at most `MAX_SESSION` bytes.
//!
//! When: the previous run's log right after start (that is the run that crashed or hung),
//! 20 s and 2 min after start, every 15 minutes, when `hopp_core` exits, on a panic, and
//! on demand ("Send logs" in the tray menu).
//!
//! The endpoint is baked in at build time (`HOPP_LOG_UPLOAD_URL`, a GitHub Actions secret);
//! a build without it never sends anything.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tauri::{AppHandle, Wry};

const UPLOAD_URL: Option<&str> = option_env!("HOPP_LOG_UPLOAD_URL");
/// Label of the fork build (e.g. "chagai.6"); set by the build workflow.
pub const BUILD_LABEL: &str = match option_env!("HOPP_FORK_BUILD") {
    Some(s) => s,
    None => "dev",
};

const MAX_CHUNK: u64 = 4 * 1024 * 1024;
const MAX_SESSION: u64 = 40 * 1024 * 1024;
const PERIOD: Duration = Duration::from_secs(15 * 60);
const EARLY: [Duration; 2] = [Duration::from_secs(20), Duration::from_secs(120)];

struct Trigger {
    reason: String,
    notify: bool,
}

struct State {
    log_dir: PathBuf,
    device: String,
    offsets: HashMap<String, u64>,
    sent_total: u64,
    app: Option<AppHandle<Wry>>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static TRIGGER: OnceLock<Mutex<Sender<Trigger>>> = OnceLock::new();

fn upload_url() -> Option<&'static str> {
    UPLOAD_URL
        .map(str::trim)
        .filter(|u| u.starts_with("https://"))
}

/// True when this build was made with an upload endpoint.
pub fn enabled() -> bool {
    upload_url().is_some()
}

/// Start the uploader. Call first thing in `setup`, before `hopp.log` is emptied and before
/// anything that could block, so a hang or crash later in start-up is still reported.
pub fn init(log_dir: PathBuf) {
    if !enabled() {
        log::info!("log_upload: off in this build (no endpoint)");
        return;
    }
    if STATE.get().is_some() {
        return;
    }
    let _ = fs::create_dir_all(&log_dir);

    /* Keep the previous run's log: setup empties hopp.log a moment later. */
    let current = log_dir.join("hopp.log");
    let previous = log_dir.join("hopp-previous.log");
    if current.exists() {
        if let Err(e) = fs::copy(&current, &previous) {
            log::warn!("log_upload: could not keep the previous log: {e}");
        }
    }

    let _ = STATE.set(Mutex::new(State {
        log_dir,
        device: device_id(),
        offsets: HashMap::new(),
        sent_total: 0,
        app: None,
    }));
    install_panic_hook();

    let (tx, rx) = channel::<Trigger>();
    let _ = TRIGGER.set(Mutex::new(tx));
    let spawned = std::thread::Builder::new()
        .name("hopp-log-upload".into())
        .spawn(move || {
            upload_previous_run();
            let started = Instant::now();
            let mut early = EARLY.iter();
            let mut next_early = early.next();
            loop {
                let wait = match next_early {
                    Some(at) => at.saturating_sub(started.elapsed()),
                    None => PERIOD,
                };
                match rx.recv_timeout(wait) {
                    Ok(t) => {
                        let result = upload_current(&t.reason, true);
                        if t.notify {
                            notify_result(&result);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        let reason = if next_early.is_some() {
                            "start"
                        } else {
                            "periodic"
                        };
                        let _ = upload_current(reason, reason == "start");
                        if next_early.is_some() {
                            next_early = early.next();
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("log_upload: could not start the upload thread: {e}");
    } else {
        log::info!(
            "log_upload: on (build {BUILD_LABEL}), device {}",
            device_id()
        );
    }
}

/// Lets the uploader show a notification after "Send logs".
pub fn set_app_handle(app: AppHandle<Wry>) {
    if let Some(state) = STATE.get() {
        if let Ok(mut s) = state.lock() {
            s.app = Some(app);
        }
    }
}

/// Upload right now on the calling thread (for a fatal start error, just before quitting).
pub fn upload_now_blocking(reason: &str) {
    if enabled() {
        if let Err(e) = upload_current(reason, true) {
            log::warn!("log_upload: {reason} upload failed: {e}");
        }
    }
}

/// Ask for an upload now (non-blocking). `notify` shows the outcome as a system notification.
pub fn send_now(reason: &str, notify: bool) -> bool {
    match TRIGGER.get().and_then(|t| t.lock().ok()) {
        Some(tx) => tx
            .send(Trigger {
                reason: reason.to_string(),
                notify,
            })
            .is_ok(),
        None => false,
    }
}

fn notify_result(result: &Result<u64, String>) {
    use tauri_plugin_notification::NotificationExt;
    let app = STATE
        .get()
        .and_then(|s| s.lock().ok())
        .and_then(|s| s.app.clone());
    let Some(app) = app else { return };
    let body = match result {
        Ok(n) => format!("Logs sent ({} KB).", (n + 1023) / 1024),
        Err(e) => format!("Could not send the logs: {e}"),
    };
    let _ = app.notification().builder().title("Hopp").body(body).show();
}

fn upload_previous_run() {
    let Some((dir, _)) = dir_and_device() else {
        return;
    };
    let previous = dir.join("hopp-previous.log");
    if let Ok(meta) = fs::metadata(&previous) {
        if meta.len() > 0 {
            let name = format!("hopp-previous.{}.log", utc_day(SystemTime::now()));
            if let Err(e) = upload_file_tail(&previous, &name, "previous-run", true) {
                log::warn!("log_upload: previous run not sent: {e}");
            }
        }
    }
    let crash = dir.join("hopp-crash.log");
    if fs::metadata(&crash).map(|m| m.len() > 0).unwrap_or(false) {
        let name = format!("hopp-crash.{}.log", utc_day(SystemTime::now()));
        match upload_file_tail(&crash, &name, "previous-crash", false) {
            Ok(_) => {
                let _ = fs::rename(&crash, dir.join("hopp-crash-sent.log"));
            }
            Err(e) => log::warn!("log_upload: crash note not sent: {e}"),
        }
    }
    let _ = post_text(
        &format!("hopp-status.{}.log", utc_day(SystemTime::now())),
        "status",
        &status_report("previous-run"),
    );
}

/// Sends whatever `hopp.log` gained since the last upload in this run.
fn upload_current(reason: &str, with_status: bool) -> Result<u64, String> {
    let (dir, _) = dir_and_device().ok_or("uploader not started")?;
    let path = dir.join("hopp.log");
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let key = "hopp.log".to_string();
    let mut from = get_offset(&key);
    if size < from {
        from = 0; /* the file was emptied */
    }
    let mut sent = 0;
    if size > from {
        let start = from.max(size.saturating_sub(MAX_CHUNK));
        let bytes = read_range(&path, start, size)?;
        /* Periodic chunks end at a full line; the rest is sent with the next one. */
        let cut = if reason == "periodic" {
            bytes
                .iter()
                .rposition(|b| *b == b'\n')
                .map(|i| i + 1)
                .unwrap_or(0)
        } else {
            bytes.len()
        };
        if cut > 0 {
            let mut text = String::from_utf8_lossy(&bytes[..cut]).into_owned();
            if start > from {
                text = format!(
                    "[... {} bytes skipped: too much at once ...]\n{text}",
                    start - from
                );
            }
            let name = format!("hopp.{}.log", utc_day(SystemTime::now()));
            post_text(&name, reason, &text)?;
            set_offset(&key, start + cut as u64);
            sent += cut as u64;
        }
    }
    if with_status {
        let name = format!("hopp-status.{}.log", utc_day(SystemTime::now()));
        let status = status_report(reason);
        post_text(&name, "status", &status)?;
        sent += status.len() as u64;
    }
    Ok(sent)
}

fn upload_file_tail(path: &Path, name: &str, reason: &str, cut_head: bool) -> Result<u64, String> {
    let size = fs::metadata(path).map_err(|e| e.to_string())?.len();
    let start = size.saturating_sub(MAX_CHUNK);
    let bytes = read_range(path, start, size)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if start > 0 && cut_head {
        text = format!("[... first {start} bytes left out ...]\n{text}");
    }
    post_text(name, reason, &text)?;
    Ok(text.len() as u64)
}

fn read_range(path: &Path, start: u64, end: u64) -> Result<Vec<u8>, String> {
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity((end - start) as usize);
    f.take(end - start)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

fn post_text(name: &str, reason: &str, text: &str) -> Result<(), String> {
    let url = upload_url().ok_or("no endpoint")?;
    let (_, device) = dir_and_device().ok_or("uploader not started")?;
    let masked = mask_secrets(text);
    {
        let state = STATE.get().ok_or("uploader not started")?;
        let s = state.lock().map_err(|_| "busy")?;
        if s.sent_total + masked.len() as u64 > MAX_SESSION {
            return Err("size limit for this run reached".into());
        }
    }
    let gz = gzip(masked.as_bytes())?;
    let resp = ureq::post(url)
        .timeout(Duration::from_secs(30))
        .set("Content-Type", "application/gzip")
        .set("X-Device-Id", &device)
        .set("X-App-Id", "hopp-desktop")
        .set(
            "X-App-Version",
            &format!("{BUILD_LABEL} ({})", env!("CARGO_PKG_VERSION")),
        )
        .set("X-Device-Model", &header_safe(&os_info::get().to_string()))
        .set("X-Reason", reason)
        .set("X-Log-Name", name)
        .send_bytes(&gz);
    match resp {
        Ok(_) => {
            if let Some(state) = STATE.get() {
                if let Ok(mut s) = state.lock() {
                    s.sent_total += masked.len() as u64;
                }
            }
            log::info!("log_upload: sent {name} ({} bytes, {reason})", masked.len());
            Ok(())
        }
        Err(ureq::Error::Status(code, _)) => {
            log::warn!("log_upload: server answered {code} for {name}");
            Err(format!("server answered {code}"))
        }
        Err(e) => {
            log::warn!("log_upload: not sent ({name}): {}", e.kind());
            Err("no connection to the server".into())
        }
    }
}

fn gzip(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())
}

fn dir_and_device() -> Option<(PathBuf, String)> {
    let s = STATE.get()?.lock().ok()?;
    Some((s.log_dir.clone(), s.device.clone()))
}

fn get_offset(key: &str) -> u64 {
    STATE
        .get()
        .and_then(|s| s.lock().ok())
        .and_then(|s| s.offsets.get(key).copied())
        .unwrap_or(0)
}

fn set_offset(key: &str, value: u64) {
    if let Some(state) = STATE.get() {
        if let Ok(mut s) = state.lock() {
            s.offsets.insert(key.to_string(), value);
        }
    }
}

fn device_id() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".into());
    format!("hopp-{}", sanitize(&host, 40))
}

fn sanitize(s: &str, max: usize) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(max)
        .collect();
    if out.is_empty() {
        "unknown".into()
    } else {
        out
    }
}

fn header_safe(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .take(200)
        .collect()
}

/// "YYYY-MM-DD" in UTC (the server files uploads by this day).
pub fn utc_day(t: SystemTime) -> String {
    let days = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    /* Howard Hinnant's civil_from_days. */
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Masks the value after anything that looks like a token, password or key.
pub fn mask_secrets(text: &str) -> String {
    const MARKERS: [&str; 11] = [
        "token=",
        "token\":\"",
        "token\": \"",
        "token: ",
        "bearer ",
        "password=",
        "password\":\"",
        "password\": \"",
        "jwt=",
        "api_key=",
        "secret=",
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let hit = MARKERS.iter().find(|m| lower[i..].starts_with(*m));
        if let Some(m) = hit {
            let end = i + m.len();
            out.push_str(&text[i..end]);
            let mut j = end;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || b"._-~+/=%".contains(&bytes[j]))
            {
                j += 1;
            }
            if j > end {
                out.push_str("***");
            }
            i = j;
        } else {
            let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&text[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

fn status_report(reason: &str) -> String {
    use sysinfo::{ProcessesToUpdate, System};
    let mut s = String::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    s.push_str(&format!(
        "HOPPSTATUS unix={now} reason={reason} build={BUILD_LABEL} app={} os=\"{}\" webview2={} pid={}\n",
        env!("CARGO_PKG_VERSION"),
        os_info::get(),
        tauri::webview_version().unwrap_or_else(|e| format!("MISSING ({e})")),
        std::process::id(),
    ));
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    for (pid, p) in sys.processes() {
        let name = p.name().to_string_lossy().to_lowercase();
        if name.starts_with("hopp")
            || (name.starts_with("msedgewebview2") && is_child_of_hopp(&sys, p))
        {
            s.push_str(&format!(
                "  process {name} pid={pid} mem={} MB started_unix={}\n",
                p.memory() / 1_048_576,
                p.start_time()
            ));
        }
    }
    s.push_str(&windows_mic_privacy());
    s.push_str(&windows_crash_events());
    s
}

/// Windows microphone privacy switches ("Microphone access", "Let desktop apps access your
/// microphone", group policy) and whether Windows has recorded Hopp using the microphone.
#[cfg(target_os = "windows")]
fn windows_mic_privacy() -> String {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const BASE: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
    let query = |args: &[&str]| -> String {
        match std::process::Command::new("reg")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
            Err(e) => format!("reg failed: {e}"),
        }
    };
    let value = |key: String, name: &str| -> String {
        let out = query(&["query", &key, "/v", name]);
        out.lines()
            .find(|l| l.contains("REG_"))
            .map(|l| l.split_whitespace().last().unwrap_or("?").to_string())
            .unwrap_or_else(|| "(not set)".into())
    };
    let mut s = String::from("microphone privacy:\n");
    s.push_str(&format!(
        "  machine 'Microphone access' (HKLM) = {}\n",
        value(format!(r"HKLM\SOFTWARE\{}", &BASE[9..]), "Value")
    ));
    s.push_str(&format!(
        "  user 'Microphone access' (HKCU) = {}\n",
        value(format!(r"HKCU\{BASE}"), "Value")
    ));
    s.push_str(&format!(
        "  'Let desktop apps access your microphone' (HKCU NonPackaged) = {}\n",
        value(format!(r"HKCU\{BASE}\NonPackaged"), "Value")
    ));
    s.push_str(&format!(
        "  group policy LetAppsAccessMicrophone = {}\n",
        value(
            r"HKLM\SOFTWARE\Policies\Microsoft\Windows\AppPrivacy".to_string(),
            "LetAppsAccessMicrophone"
        )
    ));
    let listing = query(&["query", &format!(r"HKCU\{BASE}\NonPackaged")]);
    for key in listing
        .lines()
        .filter(|l| l.to_lowercase().contains("hopp"))
    {
        let key = key.trim();
        s.push_str(&format!(
            "  used by {}: last start {} last stop {}\n",
            key.rsplit('\\').next().unwrap_or(key),
            value(key.to_string(), "LastUsedTimeStart"),
            value(key.to_string(), "LastUsedTimeStop")
        ));
    }
    s
}

#[cfg(not(target_os = "windows"))]
fn windows_mic_privacy() -> String {
    String::new()
}

fn is_child_of_hopp(sys: &sysinfo::System, p: &sysinfo::Process) -> bool {
    let mut cur = p.parent();
    for _ in 0..4 {
        let Some(pid) = cur else { return false };
        let Some(parent) = sys.process(pid) else {
            return false;
        };
        if parent
            .name()
            .to_string_lossy()
            .to_lowercase()
            .starts_with("hopp")
        {
            return true;
        }
        cur = parent.parent();
    }
    false
}

/// Recent (7 days) "Application Error" / "Application Hang" / WER events that name Hopp.
#[cfg(target_os = "windows")]
fn windows_crash_events() -> String {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let query = "*[System[(Provider[@Name='Application Error'] or Provider[@Name='Application Hang'] \
                 or Provider[@Name='Windows Error Reporting']) and TimeCreated[timediff(@SystemTime) <= 604800000]]]";
    let out = std::process::Command::new("wevtutil")
        .args([
            "qe",
            "Application",
            &format!("/q:{query}"),
            "/c:40",
            "/rd:true",
            "/f:text",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let text = match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(e) => return format!("crash events: wevtutil failed: {e}\n"),
    };
    let mut res = String::from("crash events naming hopp (last 7 days):\n");
    let mut found = 0;
    for ev in text.split("Event[").skip(1) {
        let l = ev.to_lowercase();
        if l.contains("hopp") || l.contains("msedgewebview2") {
            res.push_str("Event[");
            res.push_str(&ev.chars().take(3000).collect::<String>());
            found += 1;
            if found >= 8 {
                break;
            }
        }
    }
    if found == 0 {
        res.push_str("  none\n");
    }
    res
}

#[cfg(not(target_os = "windows"))]
fn windows_crash_events() -> String {
    String::new()
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        let note = format!(
            "PANIC unix={} thread={thread} build={BUILD_LABEL}: {info}\n{}\n",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            std::backtrace::Backtrace::force_capture()
        );
        log::error!("{note}");
        /* try_lock: the panic may have happened while the state was locked. */
        let dir = STATE
            .get()
            .and_then(|s| s.try_lock().ok())
            .map(|s| s.log_dir.clone());
        if let Some(dir) = dir {
            if let Ok(mut f) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("hopp-crash.log"))
            {
                let _ = f.write_all(note.as_bytes());
            }
            /* Best effort, bounded by the request timeout; the file is sent at next start anyway. */
            let name = format!("hopp-crash.{}.log", utc_day(SystemTime::now()));
            if post_text(&name, "panic", &note).is_ok() {
                let _ = fs::rename(dir.join("hopp-crash.log"), dir.join("hopp-crash-sent.log"));
            }
            let _ = upload_current("panic", false);
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_tokens() {
        let s = "open hopp:///authenticate?token=eyJhbGci.x-y_z rest";
        assert_eq!(mask_secrets(s), "open hopp:///authenticate?token=*** rest");
        assert_eq!(
            mask_secrets("Authorization: Bearer abc.def"),
            "Authorization: Bearer ***"
        );
        assert_eq!(mask_secrets("{\"token\":\"abc\"}"), "{\"token\":\"***\"}");
        assert_eq!(mask_secrets("nothing here äö"), "nothing here äö");
    }

    #[test]
    fn day() {
        assert_eq!(utc_day(UNIX_EPOCH), "1970-01-01");
        assert_eq!(
            utc_day(UNIX_EPOCH + Duration::from_secs(1_797_066_000)),
            "2026-12-12"
        );
        assert_eq!(
            utc_day(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29"
        );
    }
}
