// Interactive pseudo-terminal (PTY) sessions for the Terminal tab. A real shell
// stays alive on the Mac, addressable by a stable id, so it survives a dropped
// WebSocket (phone sleep, Wi-Fi↔cellular, Tailscale reconnect): the client simply
// re-attaches to the same id and the recent output is replayed. Serves the desktop
// webview (Tauri Channel) and a paired phone (companion WebSocket) identically.
//
// A shell cannot outlive the process holding its PTY master. In the app that
// process is the terminal service (see `ptyd`), which keeps running when AI Box
// quits, so shells — and whatever runs in them — survive a quit. What still ends
// them is a reboot, or the service being unavailable and the app holding the
// shells itself. What we can carry across THAT is what
// you were LOOKING at and where you were: each session's screen and scrollback are
// rendered (see `render_screen`) and snapshotted to ~/.ai-box/terminals with its
// working directory, and a tab reopened after a restart replays that history before
// its fresh shell starts, in the same directory. Running processes are gone; the
// transcript and your place aren't.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::{emit_ev, EventSink};

/// How much recent output to keep per session for replay on re-attach.
const BUFFER_CAP: usize = 512 * 1024;

/// How often the ticker writes changed screens to disk. This is the primary
/// save path, not a backstop — short enough that quitting seconds after a
/// command still keeps its output, and free for idle terminals, which skip the
/// write entirely.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(3);

/// Saved screens older than this are dropped at shutdown, so tabs closed on
/// another device don't leave records behind forever.
const RECORD_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Put the emulator in a sane state before printing the divider — but move
/// nothing. An earlier version led with `\x1b[?1049l` to escape a raw stream
/// that ended inside a full-screen TUI; that also RESTORES THE SAVED CURSOR
/// POSITION, so the divider printed at row 1 and overwrote the second line of
/// the history it was announcing. Rendering already resolves alt-screen state
/// into plain rows, so nothing needs escaping — only attributes reset.
const RESTORE_RESET: &str = "\x1b[?25h\x1b[?7h\x1b[0m";

/// Marks BOTH ends of the restored block. A footer alone was not enough: what
/// you meet first is a screenful of a session that looks live — a half-finished
/// claude conversation, a build mid-flight — and you only learn it is a
/// photograph after scrolling past it. Anything above the header is a picture,
/// nothing in it is running, and the shell below the footer is brand new.
const RESTORE_HEADER: &str =
    "\x1b[90m─── restored from your last session · nothing below is still running ───\x1b[0m\r\n";
const RESTORE_BANNER: &str = "\r\n\x1b[90m─── end of restored session · this shell is new ───\x1b[0m\r\n";

/// Records written before rendering existed hold a raw output stream, which
/// replays as a self-erasing mess. Restore only formats we know are pictures.
const RECORD_FORMAT: u32 = 2;

/// Variables that describe the terminal or agent session AI Box was launched
/// from, and must not leak into the shells it starts: Claude Code's own session
/// markers, and the launching terminal's identity (these tabs are not Warp).
fn is_inherited_session_var(key: &str) -> bool {
    key == "CLAUDECODE"
        || key.starts_with("CLAUDE_CODE_")
        || key == "CLAUDE_PID"
        || key == "CLAUDE_EFFORT"
        || key.starts_with("TERM_PROGRAM")
        || key.starts_with("WARP_")
        || key == "TERM_SESSION_ID"
}

/// A UTF-8 `LANG` for a new shell, when the environment doesn't already give it
/// a UTF-8 locale; None to leave the environment alone.
///
/// An app opened from Finder or the Dock gets no LANG at all (Terminal.app and
/// iTerm set one for their shells; we have to as well). Without it the shell
/// runs in the "C" locale, and Japanese text copied out of it, through `pbcopy`
/// or Claude Code's copy, landed on the clipboard read as MacRoman:
/// "こんにちは" became "„Åì„Çì„Å´„Å°„ÅØ".
fn utf8_lang(
    var: impl Fn(&str) -> Option<String>,
    apple_locale: Option<&str>,
    installed: impl Fn(&str) -> bool,
) -> Option<String> {
    let is_utf8 = |v: &str| {
        let v = v.to_ascii_lowercase();
        v.contains("utf-8") || v.contains("utf8")
    };
    let set = |k: &str| var(k).filter(|v| !v.is_empty());
    if set("LC_ALL").is_some() {
        // LC_ALL overrides everything: a UTF-8 one is fine, any other was chosen.
        return None;
    }
    if set("LC_CTYPE").is_some_and(|v| is_utf8(&v)) || set("LANG").is_some_and(|v| is_utf8(&v)) {
        return None;
    }
    // The Mac's region, e.g. "en_US@rg=eszzzz" or "ja_JP", when such a locale exists.
    let region = apple_locale
        .map(|l| l.split('@').next().unwrap_or(l).trim())
        .filter(|l| !l.is_empty())
        .map(|l| format!("{l}.UTF-8"))
        .filter(|l| installed(l));
    Some(region.unwrap_or_else(|| "en_US.UTF-8".to_string()))
}

fn shell_utf8_lang() -> Option<String> {
    let apple = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLocale"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    utf8_lang(
        |k| std::env::var(k).ok(),
        apple.as_deref(),
        |l| Path::new("/usr/share/locale").join(l).is_dir(),
    )
}

/// What we keep on disk for one terminal tab between app runs.
#[derive(Serialize, Deserialize, Default)]
struct SavedTerm {
    /// Format of `screen`. Absent (0) means a legacy raw stream — do not replay.
    #[serde(default)]
    v: u32,
    /// The shell's working directory when we last looked.
    #[serde(default)]
    cwd: Option<String>,
    /// Unix ms, for TTL pruning.
    #[serde(default)]
    saved_at: u64,
    /// Recent raw terminal output, base64.
    #[serde(default)]
    screen: String,
    /// The Claude Code conversation running in the shell when we last looked,
    /// if any. A tab restored with one reopens it (`claude --resume`), so a
    /// reboot or a crashed login costs the program, not the conversation.
    #[serde(default)]
    resume: Option<String>,
}

/// A Claude Code session id: a UUID. It is typed into a shell, so nothing else
/// gets through.
fn is_session_id(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() }
        })
}

/// The conversation of a `claude` running directly in the shell `shell_pid`.
/// Claude Code keeps `~/.claude/sessions/<pid>.json` for each live process,
/// naming the session it is in; finding one for a child of the shell is both
/// "Claude is running here" and "this is the conversation".
#[cfg(target_os = "macos")]
fn claude_session_under(shell_pid: u32) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    claude_session_in(shell_pid, &Path::new(&home).join(".claude/sessions"))
}

/// `claude_session_under`, reading the session files from `dir`.
#[cfg(target_os = "macos")]
fn claude_session_in(shell_pid: u32, dir: &Path) -> Option<String> {
    extern "C" {
        fn proc_listchildpids(ppid: i32, buffer: *mut i32, buffersize: i32) -> i32;
    }
    let mut kids = [0i32; 256];
    // SAFETY: the buffer is ours and its size in bytes is passed alongside.
    let n = unsafe {
        proc_listchildpids(shell_pid as i32, kids.as_mut_ptr(), std::mem::size_of_val(&kids) as i32)
    };
    if n <= 0 {
        return None;
    }
    kids[..(n as usize).min(kids.len())].iter().filter(|&&p| p > 0).find_map(|&pid| {
        let text = std::fs::read_to_string(dir.join(format!("{pid}.json"))).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        // A file left behind by an earlier process with a recycled pid names
        // a different pid inside.
        if v["pid"].as_i64() != Some(pid as i64) {
            return None;
        }
        let id = v["sessionId"].as_str()?;
        is_session_id(id).then(|| id.to_string())
    })
}

/// What is typed into a restored shell to reopen its Claude conversation.
fn resume_line(program: &str, conv: &str) -> String {
    format!("{program} --resume {conv}\r")
}

/// The program `resume_line` starts. Tests type a no-op instead: they check
/// what reaches the shell, and must not start a real Claude session.
#[cfg(not(test))]
const RESUME_PROGRAM: &str = "claude";
#[cfg(test)]
const RESUME_PROGRAM: &str = ": claude";

#[cfg(not(target_os = "macos"))]
fn claude_session_under(_shell_pid: u32) -> Option<String> {
    None
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Session ids come from the client — including a paired phone — so they are
/// untrusted input on a path. Reduce to an unmistakably safe filename stem, and
/// refuse (`None`) rather than guess if nothing usable is left.
fn record_stem(id: &str) -> Option<String> {
    let stem: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if stem.is_empty() {
        None
    } else {
        Some(stem)
    }
}

fn record_path(id: &str) -> Option<String> {
    record_stem(id).map(|s| crate::app_path(&format!("terminals/{s}.json")))
}

fn load_record(id: &str) -> Option<SavedTerm> {
    let path = record_path(id)?;
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_record(id: &str, rec: &SavedTerm) {
    let Some(path) = record_path(id) else { return };
    if let Some(parent) = Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_string(rec) else { return };
    // Temp file + rename, so a quit mid-write can't leave a truncated record
    // that would replay as garbage on the next launch.
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn delete_record(id: &str) {
    if let Some(path) = record_path(id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Drop saved screens nobody has re-opened in a month.
fn prune_records() {
    let dir = crate::app_path("terminals");
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let cutoff = now_ms().saturating_sub(RECORD_TTL_MS);
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let stale = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SavedTerm>(&raw).ok())
            .map(|rec| rec.saved_at < cutoff)
            .unwrap_or(true); // unreadable → not worth keeping
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// How much history the parser keeps above the visible screen. This is what you
/// get back after a restart, so it should feel like scrolling up in a terminal
/// you never closed.
const SCROLLBACK_ROWS: usize = 1000;

/// Render a terminal's SCROLLBACK AND CURRENT SCREEN as inert bytes: text plus
/// colour, with no cursor movement and no erases.
///
/// This is the whole reason restore works. Saving the raw output stream and
/// replaying it looks obvious and is wrong — the stream is a set of *drawing
/// instructions*, not a picture. A prompt like powerlevel10k redraws itself with
/// erase-in-display and cursor-up, so replaying it re-runs those erases against
/// whatever is on screen at the time and wipes the very history being restored.
/// (Measured on a real session: 17 erase-in-display, 17 cursor-up, 27
/// erase-in-line — the restored screen destroyed itself, leaving only a stack of
/// dividers.) Feeding the stream through a VT parser and emitting the resulting
/// grid gives something that reproduces the same picture wherever it is written.
///
/// Trailing blank rows are dropped so the divider follows the last real line
/// instead of a screenful of padding.
fn render_screen(parser: &mut vt100::Parser) -> Vec<u8> {
    let (rows_high, cols) = parser.screen().size();
    let window = rows_high as usize;

    // The parser only ever exposes one screenful at a time, positioned by a
    // scrollback offset. Asking for more than exists clamps, so the clamped
    // value IS the amount of history — no separate length query needed.
    parser.screen_mut().set_scrollback(usize::MAX);
    let oldest = parser.screen().scrollback();

    // Walk the window from the top of history down, keeping only rows we have
    // not already taken, so the overlapping final step doesn't duplicate lines.
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut offset = oldest;
    loop {
        parser.screen_mut().set_scrollback(offset);
        let first_line = oldest - offset; // index of this window's top row
        for (i, row) in parser.screen().rows_formatted(0, cols).enumerate() {
            if first_line + i >= lines.len() {
                lines.push(row);
            }
        }
        if offset == 0 {
            break;
        }
        offset = offset.saturating_sub(window);
    }
    parser.screen_mut().set_scrollback(0); // leave the live view where it was

    while lines.last().is_some_and(|r| is_blank(r)) {
        lines.pop();
    }
    // Blank leading rows are just an unused screen, not history worth restoring.
    let first_used = lines.iter().position(|r| !is_blank(r)).unwrap_or(lines.len());
    lines.drain(..first_used);

    let mut out = Vec::new();
    for (i, row) in lines.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(row);
    }
    if !out.is_empty() {
        out.extend_from_slice(b"\x1b[0m");
    }
    // Very long histories get trimmed from the oldest end, like a terminal
    // dropping the top of its scrollback.
    if out.len() > BUFFER_CAP {
        let cut = out.len() - BUFFER_CAP;
        let start = out[cut..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|i| cut + i + 1)
            .unwrap_or(cut);
        out.drain(..start);
    }
    out
}

/// A row carrying no visible character — only spaces and escape sequences.
fn is_blank(row: &[u8]) -> bool {
    let mut in_escape = false;
    for &b in row {
        match b {
            0x1b => in_escape = true,
            b'@'..=b'~' if in_escape => in_escape = false,
            b' ' | b'\r' | b'\n' | 0 => {}
            _ if !in_escape => return false,
            _ => {}
        }
    }
    true
}

/// The working directory of a running process. Used to reopen a restored tab
/// where you left it instead of dumping you back in $HOME.
#[cfg(target_os = "macos")]
fn process_cwd(pid: u32) -> Option<String> {
    // `lsof -a -d cwd -Fn -p PID` prints machine-readable fields, one per line;
    // the cwd path is the line beginning with 'n'.
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-a", "-d", "cwd", "-Fn", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix('n').map(str::to_string))
        .filter(|p| !p.is_empty())
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_cwd(_pid: u32) -> Option<String> {
    None
}

/// One live shell + its PTY, its output fanned out to a replay buffer and a
/// broadcast so multiple/rotating clients can attach over the session's lifetime.
struct PtySession {
    /// The tab id this shell belongs to — also the name of its saved screen.
    id: String,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn portable_pty::Child + Send + Sync>>,
    tx: broadcast::Sender<Vec<u8>>,
    buffer: Mutex<VecDeque<u8>>,
    /// The same output, parsed into a screen. The raw buffer above still drives
    /// live re-attach (a client resets first, so the stream replays coherently);
    /// this drives restore across a restart, where a fresh shell would otherwise
    /// redraw over the replay. See `render_screen`.
    vt: Mutex<vt100::Parser>,
    dead: AtomicBool,
    /// The user closed this tab: stop saving. Killing the shell makes the reader
    /// hit EOF, and its exit snapshot would otherwise write the record back
    /// moments after the close deleted it.
    closed: AtomicBool,
    /// Last directory we saw the shell in, kept so a snapshot still has one if
    /// the lookup fails (e.g. the shell is exiting as we ask).
    last_cwd: Mutex<Option<String>>,
    /// Total bytes the shell has produced, and how many were on disk as of the
    /// last save. Unequal means there is something new worth writing.
    bytes_seen: AtomicU64,
    bytes_saved: AtomicU64,
    /// Whether anyone has typed into this shell. A session nobody touched has
    /// nothing worth remembering — see `snapshot`.
    saw_input: AtomicBool,
    /// The Claude conversation running in this shell as of the last save.
    resume: Mutex<Option<String>>,
}

impl PtySession {
    /// Write this session's screen + cwd to disk so the next launch can restore it.
    fn snapshot(&self) {
        self.save(true);
    }

    /// `snapshot`, with a choice about Claude. While the shell runs, look at
    /// what is running in it. Once it has exited, keep what was last seen: a
    /// shell killed out from under a running `claude` (a reboot, a login
    /// ending) should still come back to that conversation.
    fn save(&self, look_for_claude: bool) {
        if self.closed.load(Ordering::Relaxed) {
            return; // tab is gone; its record has been deleted on purpose
        }
        // Launching and quitting without typing must not overwrite the session
        // you actually worked in. Otherwise every such cycle replaces real
        // history with a bare prompt and stamps another "restored" divider,
        // until the tab is a wall of dividers with nothing between them.
        if !self.saw_input.load(Ordering::Relaxed) {
            return;
        }
        let seen = self.bytes_seen.load(Ordering::Relaxed);
        let screen = render_screen(&mut self.vt.lock().unwrap());
        let pid = self.child.lock().unwrap().process_id();
        let cwd = pid.and_then(process_cwd);
        let mut last = self.last_cwd.lock().unwrap();
        if cwd.is_some() {
            *last = cwd.clone();
        }
        let mut resume = self.resume.lock().unwrap();
        if look_for_claude {
            *resume = pid.and_then(claude_session_under);
        }
        write_record(
            &self.id,
            &SavedTerm {
                v: RECORD_FORMAT,
                cwd: cwd.or_else(|| last.clone()),
                saved_at: now_ms(),
                screen: b64(&screen),
                resume: resume.clone(),
            },
        );
        self.bytes_saved.store(seen, Ordering::Relaxed);
    }

    /// Save only if the shell has produced something since the last save, so an
    /// idle terminal costs nothing on every tick.
    fn snapshot_if_dirty(&self) {
        if self.bytes_seen.load(Ordering::Relaxed) != self.bytes_saved.load(Ordering::Relaxed) {
            self.snapshot();
        }
    }
}

/// App-global registry of open PTY sessions, keyed by a stable client id (the
/// terminal tab's id), so a re-attach finds the same shell.
pub struct PtyRegistry {
    sessions: Arc<Mutex<HashMap<String, Arc<PtySession>>>>,
    /// Guards the one-time start of the snapshot ticker.
    ticker: std::sync::Once,
    /// Hold shells in the terminal service rather than in this process.
    use_daemon: bool,
    /// The service connection, made on first use. `Some(None)` means it could
    /// not be reached, and this registry holds the shells itself instead.
    remote: std::sync::OnceLock<Option<Arc<crate::ptyd::DaemonClient>>>,
}

// Hand-written because `Once` has no Default. The default holds its shells
// itself: that is what the service runs, and what tests want.
impl Default for PtyRegistry {
    fn default() -> Self {
        Self {
            sessions: Arc::default(),
            ticker: std::sync::Once::new(),
            use_daemon: false,
            remote: std::sync::OnceLock::new(),
        }
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

impl PtyRegistry {
    /// The app's registry: shells live in the terminal service and survive a quit.
    pub fn with_daemon() -> Self {
        Self { use_daemon: true, ..Self::default() }
    }

    /// The terminal service, connecting (and starting it) on first call.
    pub fn remote(&self) -> Option<Arc<crate::ptyd::DaemonClient>> {
        if !self.use_daemon {
            return None;
        }
        self.remote
            .get_or_init(|| crate::ptyd::DaemonClient::connect_or_spawn().map(Arc::new))
            .clone()
    }

    /// Shells still running.
    pub fn live_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| !s.dead.load(Ordering::Relaxed))
            .count()
    }

    /// Ids of the shells still running.
    pub fn list(&self) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| !s.dead.load(Ordering::Relaxed))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn get(&self, id: &str) -> Option<Arc<PtySession>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }
    fn remove(&self, id: &str) -> Option<Arc<PtySession>> {
        self.sessions.lock().unwrap().remove(id)
    }

    /// Save on a timer, not on shell output.
    ///
    /// Snapshotting from the output reader looks equivalent and is not: after
    /// `ls` finishes, no further chunks arrive, so the reader never runs again
    /// and the final screen — the thing you actually want back — is never
    /// written. A timer sees the terminal as it rests. It also means an exit
    /// hook that fails to fire costs seconds of transcript, not all of it.
    fn start_ticker(&self) {
        let sessions = self.sessions.clone();
        self.ticker.call_once(move || {
            std::thread::spawn(move || loop {
                std::thread::sleep(SNAPSHOT_EVERY);
                let live: Vec<Arc<PtySession>> =
                    sessions.lock().unwrap().values().cloned().collect();
                for s in live {
                    s.snapshot_if_dirty();
                }
            });
        });
    }

    /// App shutdown: save each session's screen and cwd, then kill it so no shell
    /// is orphaned. The save has to happen first — once the child is gone we can
    /// no longer ask the OS what directory it was in.
    ///
    /// Safe to call more than once: macOS delivers quit as `Exit` and a window
    /// close as `ExitRequested`, and we listen for both rather than bet on which.
    pub fn shutdown(&self) {
        // Shells held by the terminal service are the whole point of it: they
        // keep running when the app quits. Only shells this process holds end.
        if matches!(self.remote.get(), Some(Some(_))) {
            return;
        }
        for (_, s) in self.sessions.lock().unwrap().drain() {
            s.snapshot();
            let _ = s.child.lock().unwrap().kill();
        }
        prune_records();
    }

    /// The terminal service is being replaced (it belongs to a login that has
    /// ended; see `ptyd`). Save every session — screen, directory, the Claude
    /// conversation in it — and stop saving, so nothing the dying shells print
    /// on the way out overwrites that. The caller then exits, which ends them.
    pub fn retire(&self) {
        for s in self.sessions.lock().unwrap().values() {
            if !s.dead.load(Ordering::Relaxed) {
                s.snapshot();
            }
            s.closed.store(true, Ordering::Relaxed);
        }
    }

    /// Attach to a live session (returning its replay buffer) or spawn a fresh
    /// shell. Resizes the PTY to the attaching client's viewport.
    fn attach(
        &self,
        id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(Arc<PtySession>, broadcast::Receiver<Vec<u8>>, Vec<u8>), String> {
        let size = PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        };
        self.start_ticker();
        let mut map = self.sessions.lock().unwrap();

        // Re-attach to an existing, still-running shell (multiple viewers allowed).
        if let Some(s) = map.get(id) {
            if !s.dead.load(Ordering::Relaxed) {
                let rx = s.tx.subscribe();
                let replay: Vec<u8> = s.buffer.lock().unwrap().iter().copied().collect();
                let _ = s.master.lock().unwrap().resize(size); // triggers a TUI redraw
                return Ok((s.clone(), rx, replay));
            }
            map.remove(id); // dead → recreate below
        }

        // No live shell for this tab: spawn one. If we saved a screen for this id
        // on a previous run, pick up where it left off — same directory, and the
        // old transcript seeded into the replay buffer below.
        let saved = load_record(id);
        let resume = saved
            .as_ref()
            .and_then(|r| r.resume.clone())
            .filter(|s| is_session_id(s));

        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| format!("openpty: {e}"))?;
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
        let mut cmd = CommandBuilder::new(shell);
        cmd.env("TERM", "xterm-256color");
        // Suppress zsh's reverse-video "%" end-of-line marker (shown for output
        // without a trailing newline) — it looks like stray junk in the UI.
        cmd.env("PROMPT_EOL_MARK", "");
        // A UTF-8 locale, or Japanese (any non-ASCII) text is mangled on copy.
        if let Some(lang) = shell_utf8_lang() {
            cmd.env("LANG", lang);
            if std::env::var("LC_CTYPE").is_ok_and(|v| !v.is_empty()) {
                cmd.env_remove("LC_CTYPE"); // a non-UTF-8 one would still win over LANG
            }
        }
        // A shell here is a new top-level terminal, not a child of whatever
        // started AI Box. Launched from inside a Claude Code session (or from
        // Warp), the app inherits that session's variables, and a `claude` run
        // in these tabs then believes it is a sub-session: it stops saving its
        // transcript, so the conversation can never be resumed.
        for (key, _) in std::env::vars_os() {
            if let Some(k) = key.to_str() {
                if is_inherited_session_var(k) {
                    cmd.env_remove(k);
                }
            }
        }
        // The saved directory may since have been renamed or deleted; fall back
        // to $HOME rather than failing to spawn.
        let start_dir = saved
            .as_ref()
            .and_then(|r| r.cwd.as_deref())
            .filter(|p| Path::new(p).is_dir())
            .map(str::to_string)
            .or_else(|| std::env::var("HOME").ok());
        if let Some(dir) = start_dir {
            cmd.cwd(dir);
        }
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn shell: {e}"))?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("pty reader: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("pty writer: {e}"))?;

        // Seed the replay buffer with the restored transcript, so both this client
        // and any later re-attach see the same continuous history. The divider
        // marks where the old session stopped and the new shell begins.
        let mut seed: Vec<u8> = Vec::new();
        if let Some(screen) = saved
            .as_ref()
            .filter(|r| r.v >= RECORD_FORMAT) // legacy raw streams would erase themselves
            .map(|r| r.screen.as_str())
            .filter(|s| !s.is_empty())
            .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
            .filter(|b| !b.is_empty())
        {
            seed.extend(RESTORE_HEADER.as_bytes());
            seed.extend_from_slice(&screen);
            seed.extend(RESTORE_RESET.as_bytes());
            seed.extend(RESTORE_BANNER.as_bytes());
        }

        let (tx, rx) = broadcast::channel::<Vec<u8>>(2048);
        let session = Arc::new(PtySession {
            id: id.to_string(),
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            child: Mutex::new(child),
            tx,
            buffer: Mutex::new(seed.iter().copied().collect()),
            vt: Mutex::new({
                // Seed the parser too, so the first save after a restore still
                // contains the restored history rather than only the new prompt.
                let mut p = vt100::Parser::new(size.rows, size.cols, SCROLLBACK_ROWS);
                p.process(&seed);
                p
            }),
            dead: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            last_cwd: Mutex::new(saved.and_then(|r| r.cwd)),
            // The restored seed is already on disk, so it is not "unsaved".
            bytes_seen: AtomicU64::new(seed.len() as u64),
            bytes_saved: AtomicU64::new(seed.len() as u64),
            // Reopening a conversation is real work, worth saving like typing.
            saw_input: AtomicBool::new(resume.is_some()),
            resume: Mutex::new(resume.clone()),
        });
        map.insert(id.to_string(), session.clone());

        // Claude was running here when the old shell went away: start it again
        // on the same conversation. Typed ahead, so the shell reads it once its
        // startup files have run, exactly as if you had typed it yourself.
        if let Some(conv) = &resume {
            let _ = session
                .writer
                .lock()
                .unwrap()
                .write_all(resume_line(RESUME_PROGRAM, conv).as_bytes());
        }

        // Reader thread (portable-pty is blocking): fan output into the replay
        // buffer + broadcast. On EOF the shell has exited.
        let s2 = session.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = buf[..n].to_vec();
                        {
                            let mut b = s2.buffer.lock().unwrap();
                            b.extend(chunk.iter().copied());
                            while b.len() > BUFFER_CAP {
                                b.pop_front();
                            }
                        }
                        s2.vt.lock().unwrap().process(&chunk);
                        s2.bytes_seen.fetch_add(n as u64, Ordering::Relaxed);
                        let _ = s2.tx.send(chunk); // Err when no subscribers — fine
                    }
                }
            }
            // The shell exited. Snapshot the final screen so "Restart shell" — and
            // the next app launch — still show what it left behind. A shell you
            // ended yourself (`exit`) leaves nothing to reopen; one that was
            // killed keeps the Claude conversation it was running.
            let ended_cleanly =
                matches!(s2.child.lock().unwrap().try_wait(), Ok(Some(st)) if st.success());
            if ended_cleanly {
                *s2.resume.lock().unwrap() = None;
            }
            s2.save(false);
            s2.dead.store(true, Ordering::Relaxed);
            let _ = s2.tx.send(Vec::new()); // wake any subscriber so it emits Exit
        });

        Ok((session, rx, seed))
    }
}

/// Streamed PTY output / lifecycle events.
#[derive(Serialize, Clone)]
#[serde(tag = "type", rename_all = "camelCase")]
enum PtyEvent {
    /// Raw terminal bytes, base64-encoded.
    Data { data: String },
    /// The shell process exited (not a mere disconnect).
    Exit,
}

/// Attach to (or open) a session and stream its output until the shell exits or the
/// client disconnects. On disconnect (`cancel` flips) the shell is LEFT RUNNING so a
/// reconnect can re-attach; only a real shell exit emits `Exit`.
pub async fn pty_open_core(
    id: String,
    rows: u16,
    cols: u16,
    reg: &PtyRegistry,
    sink: &dyn EventSink,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<serde_json::Value, String> {
    if let Some(d) = reg.remote() {
        return d.open(id, rows, cols, sink, cancel).await;
    }
    open_local(id, rows, cols, reg, sink, cancel).await
}

/// `pty_open_core` against shells held in this process.
pub(crate) async fn open_local(
    id: String,
    rows: u16,
    cols: u16,
    reg: &PtyRegistry,
    sink: &dyn EventSink,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<serde_json::Value, String> {
    let (session, mut rx, replay) = reg.attach(&id, rows, cols)?;

    // Replay recent output so a re-attached (or freshly reloaded) client sees the
    // current screen. The client resets its terminal before applying this.
    if !replay.is_empty() {
        emit_ev(sink, PtyEvent::Data { data: b64(&replay) });
    }

    let mut detached = false;
    loop {
        tokio::select! {
            r = rx.recv() => match r {
                Ok(bytes) => {
                    if !bytes.is_empty() {
                        emit_ev(sink, PtyEvent::Data { data: b64(&bytes) });
                    }
                    if session.dead.load(Ordering::Relaxed) {
                        break;
                    }
                }
                // Fell behind the broadcast; the periodic replay-on-reattach keeps
                // the gross screen state correct, so just resume.
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            // This client detached (navigated away / closed the view). The shell is
            // left running for re-attach; other viewers keep streaming.
            _ = tokio::time::sleep(std::time::Duration::from_millis(400)) => {
                if cancel.as_ref().map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                    detached = true;
                    break;
                }
            }
        }
    }

    if session.dead.load(Ordering::Relaxed) && !detached {
        reg.remove(&id);
        emit_ev(sink, PtyEvent::Exit);
    }
    // Detached (client gone): the shell keeps running for a later re-attach.
    Ok(serde_json::Value::Null)
}

/// Send keystrokes (base64 bytes) to a session's shell.
pub fn pty_write_core(id: &str, data_b64: &str, reg: &PtyRegistry) -> Result<(), String> {
    if let Some(d) = reg.remote() {
        return d.send(serde_json::json!({ "op": "write", "id": id, "data": data_b64 }));
    }
    write_local(id, data_b64, reg)
}

pub(crate) fn write_local(id: &str, data_b64: &str, reg: &PtyRegistry) -> Result<(), String> {
    let session = reg.get(id).ok_or("no such terminal session")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_b64.trim())
        .map_err(|e| format!("decode input: {e}"))?;
    // "Did a person do something here?" — not "did bytes arrive". The terminal
    // answers the shell's own queries (cursor position, device attributes)
    // through this very call, so treating any write as input marked every
    // untouched session as worth saving. Replies never carry Enter or Ctrl-C;
    // real work always ends in one.
    if bytes
        .iter()
        .any(|b| matches!(b, b'\r' | b'\n' | 0x03 | 0x04))
    {
        session.saw_input.store(true, Ordering::Relaxed);
    }
    let mut w = session.writer.lock().unwrap();
    w.write_all(&bytes).map_err(|e| format!("write: {e}"))?;
    let _ = w.flush();
    Ok(())
}

/// Resize a session's PTY (rows/cols) when the UI viewport changes.
pub fn pty_resize_core(id: &str, rows: u16, cols: u16, reg: &PtyRegistry) -> Result<(), String> {
    if let Some(d) = reg.remote() {
        return d.send(serde_json::json!({ "op": "resize", "id": id, "rows": rows, "cols": cols }));
    }
    resize_local(id, rows, cols, reg)
}

pub(crate) fn resize_local(id: &str, rows: u16, cols: u16, reg: &PtyRegistry) -> Result<(), String> {
    let session = reg.get(id).ok_or("no such terminal session")?;
    // Keep the parser the same shape as the real terminal, or the saved picture
    // comes back wrapped at the wrong width.
    session
        .vt
        .lock()
        .unwrap()
        .screen_mut()
        .set_size(rows.max(1), cols.max(1));
    let res = session.master.lock().unwrap().resize(PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    });
    res.map_err(|e| format!("resize: {e}"))
}

/// Kill a session's shell and forget it (user closed the tab). Closing a tab is
/// deliberate, so the saved screen goes too — otherwise a new tab that happened
/// to reuse the id would come back haunted.
pub fn pty_kill_core(id: &str, reg: &PtyRegistry) {
    if let Some(d) = reg.remote() {
        let _ = d.send(serde_json::json!({ "op": "kill", "id": id }));
        return;
    }
    kill_local(id, reg)
}

/// Ids of the shells still running, wherever they are held.
pub fn pty_list_core(reg: &PtyRegistry) -> Vec<String> {
    if let Some(d) = reg.remote() {
        return d
            .ask(serde_json::json!({ "op": "list" }))
            .and_then(|v| serde_json::from_value(v["sessions"].clone()).ok())
            .unwrap_or_default();
    }
    reg.list()
}

pub(crate) fn kill_local(id: &str, reg: &PtyRegistry) {
    if let Some(s) = reg.remove(id) {
        // Order matters: mark closed BEFORE killing. The kill lands as EOF in the
        // reader thread, whose exit snapshot would otherwise recreate the record
        // just after we delete it.
        s.closed.store(true, Ordering::Relaxed);
        let _ = s.child.lock().unwrap().kill();
    }
    delete_record(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session id is untrusted (it can come from a paired phone), so it must
    /// never be able to steer the write outside the terminals directory.
    #[test]
    fn a_launching_sessions_markers_do_not_reach_the_shell() {
        for k in ["CLAUDECODE", "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SESSION_ID", "CLAUDE_PID", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "WARP_IS_LOCAL_SHELL_SESSION"] {
            assert!(is_inherited_session_var(k), "{k} should be dropped");
        }
        // The user's own configuration is left alone.
        for k in ["PATH", "HOME", "ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR", "LANG"] {
            assert!(!is_inherited_session_var(k), "{k} should be kept");
        }
    }

    #[test]
    fn shells_get_a_utf8_locale() {
        let none = |_: &str| None::<String>;
        let all = |_: &str| true;
        // Launched from Finder: nothing set → the Mac's region, in UTF-8.
        assert_eq!(utf8_lang(none, Some("en_US@rg=eszzzz"), all).as_deref(), Some("en_US.UTF-8"));
        assert_eq!(utf8_lang(none, Some("ja_JP"), all).as_deref(), Some("ja_JP.UTF-8"));
        // A region with no installed locale, or none at all → en_US.UTF-8.
        assert_eq!(utf8_lang(none, Some("xx_YY"), |_| false).as_deref(), Some("en_US.UTF-8"));
        assert_eq!(utf8_lang(none, None, all).as_deref(), Some("en_US.UTF-8"));
        // Already UTF-8, or LC_ALL chosen by the user: leave it alone.
        let lang = |k: &str| (k == "LANG").then(|| "de_DE.UTF-8".to_string());
        assert_eq!(utf8_lang(lang, Some("en_US"), all), None);
        let lc_all = |k: &str| (k == "LC_ALL").then(|| "C".to_string());
        assert_eq!(utf8_lang(lc_all, Some("en_US"), all), None);
        // LANG=C is not UTF-8.
        let c = |k: &str| (k == "LANG").then(|| "C".to_string());
        assert_eq!(utf8_lang(c, Some("en_US"), all).as_deref(), Some("en_US.UTF-8"));
    }

    #[test]
    fn record_stem_strips_path_traversal() {
        assert_eq!(record_stem("../../etc/passwd").as_deref(), Some("etcpasswd"));
        assert_eq!(record_stem("a/b").as_deref(), Some("ab"));
        assert_eq!(record_stem("../.."), None);
        assert_eq!(record_stem(""), None);
        assert_eq!(record_stem("7846e931-8c63-4979").as_deref(), Some("7846e931-8c63-4979"));
        assert!(record_stem(&"x".repeat(500)).unwrap().len() <= 64);
    }

    /// The whole point of the feature: quit, relaunch, and the tab shows what it
    /// showed before, in the directory it was in.
    #[test]
    fn a_restarted_tab_replays_its_screen_and_keeps_its_directory() {
        let reg = PtyRegistry::default();
        let id = "test-restore-roundtrip";
        delete_record(id);

        let tmp = std::env::temp_dir().join("ai-box-pty-test");
        std::fs::create_dir_all(&tmp).unwrap();
        let dir = tmp.canonicalize().unwrap().to_string_lossy().into_owned();

        // A first run: the shell cds somewhere and prints something.
        let (session, _rx, replay) = reg.attach(id, 24, 80).unwrap();
        assert!(replay.is_empty(), "nothing saved yet, so nothing to replay");
        pty_write_core(
            id,
            &b64(format!("cd {dir} && echo MARKER_FROM_LAST_RUN\n").as_bytes()),
            &reg,
        )
        .unwrap();
        // Wait for the command to actually RUN, not merely be echoed back: the
        // marker appears twice (once in the echoed command line, once as output)
        // and the shell has really moved directory.
        let pid = session.child.lock().unwrap().process_id().unwrap();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            let screen = String::from_utf8_lossy(&drain(&session)).into_owned();
            if screen.matches("MARKER_FROM_LAST_RUN").count() >= 2 && same_dir(process_cwd(pid), &dir)
            {
                break;
            }
        }

        // Quitting the app.
        reg.shutdown();

        // Relaunching: same tab id attaches to a brand-new shell.
        let (session2, _rx2, replay2) = reg.attach(id, 24, 80).unwrap();
        let restored = String::from_utf8_lossy(&replay2).into_owned();
        assert!(
            restored.contains("MARKER_FROM_LAST_RUN"),
            "previous screen should be replayed, got: {restored:?}"
        );
        // Both ends must be marked, and in the right order — the header has to
        // arrive before the history it is warning you about.
        let header = restored.find("restored from your last session");
        let footer = restored.find("end of restored session");
        assert!(header.is_some(), "restored history needs a header marking it as a picture");
        assert!(footer.is_some(), "restored history needs a footer marking where it ends");
        assert!(header < footer, "the header must precede the restored screen");
        // The replay must be a picture, not instructions — otherwise the fresh
        // shell's own prompt redraw erases everything restored above it.
        assert!(
            destructive_sequences(&restored).is_empty(),
            "restored screen carries {:?}, which will erase it on replay",
            destructive_sequences(&restored)
        );

        // …and the new shell starts in the directory the old one was left in.
        let pid2 = session2.child.lock().unwrap().process_id().unwrap();
        assert!(
            same_dir(process_cwd(pid2), &dir),
            "should reopen where we left off, got {:?}",
            process_cwd(pid2)
        );

        pty_kill_core(id, &reg);
        assert!(load_record(id).is_none(), "closing a tab discards its saved screen");
    }

    /// Killing the shell makes the output reader hit EOF, and the EOF path
    /// snapshots. Nothing may write the record back after the close deleted it.
    #[test]
    fn closing_a_tab_leaves_no_saved_screen_behind() {
        let reg = PtyRegistry::default();
        let id = "test-close-no-resurrect";
        delete_record(id);

        let _open = reg.attach(id, 24, 80).unwrap();
        std::thread::sleep(Duration::from_millis(400)); // let the shell print a prompt

        pty_kill_core(id, &reg);
        std::thread::sleep(Duration::from_millis(600)); // room for the reader to misbehave

        assert!(
            load_record(id).is_none(),
            "a closed tab must not leave a saved screen behind"
        );
    }

    /// Escape sequences a restored screen must never contain, because a terminal
    /// would obey them against whatever is on screen when it is replayed.
    fn destructive_sequences(text: &str) -> Vec<&'static str> {
        [
            "\x1b[J", "\x1b[0J", "\x1b[2J", "\x1b[K", "\x1b[A", "\x1b[1A", "\x1b[2A", "\x1b[H",
            // Restoring the cursor is just as bad: it sent the divider back to
            // row 1, where it overwrote the second line of restored history.
            "\x1b[?1049l", "\x1b[u", "\x1b8",
        ]
        .into_iter()
        .filter(|seq| text.contains(seq))
        .collect()
    }

    /// The bug behind "it just says restored": the saved stream was a set of
    /// drawing instructions, so replaying a self-redrawing prompt erased the
    /// history above it. Rendering keeps the picture and drops the instructions.
    #[test]
    fn rendering_keeps_the_output_and_drops_the_drawing_instructions() {
        let mut p = vt100::Parser::new(24, 80, 0);
        p.process("❯ ls\r\nApplications  Documents  Downloads\r\n".as_bytes());
        // A powerlevel10k-style redraw of its own prompt line: return to column
        // one, erase the line, erase to end of screen, reprint. Harmless when
        // executed live; catastrophic when replayed over restored history.
        p.process(b"\r\x1b[K\x1b[J");
        p.process("❯ \x1b[0m".as_bytes());

        let rendered = String::from_utf8_lossy(&render_screen(&mut p)).into_owned();
        assert!(
            rendered.contains("Applications"),
            "command output must survive rendering, got: {rendered:?}"
        );
        assert!(
            destructive_sequences(&rendered).is_empty(),
            "restored screen still carries {:?}",
            destructive_sequences(&rendered)
        );
    }

    /// History that has scrolled off the visible screen must come back too —
    /// otherwise a long build leaves you only its last few lines.
    #[test]
    fn scrollback_above_the_visible_screen_is_restored() {
        let mut p = vt100::Parser::new(10, 80, SCROLLBACK_ROWS);
        for i in 0..200 {
            p.process(format!("line{i}\r\n").as_bytes());
        }
        let rendered = String::from_utf8_lossy(&render_screen(&mut p)).into_owned();

        assert!(rendered.contains("line0"), "oldest scrollback line was dropped");
        assert!(rendered.contains("line150"), "middle of scrollback was dropped");
        assert!(rendered.contains("line199"), "the visible screen was dropped");
        // Every line exactly once — the windowing walk must not duplicate rows.
        assert_eq!(rendered.matches("line42\r\n").count(), 1, "duplicated scrollback rows");
        assert_eq!(rendered.matches("line199").count(), 1, "duplicated visible rows");
    }

    /// A parser with no scrollback configured must still render its screen.
    #[test]
    fn rendering_works_without_any_scrollback() {
        let mut p = vt100::Parser::new(10, 80, 0);
        for i in 0..50 {
            p.process(format!("line{i}\r\n").as_bytes());
        }
        let rendered = String::from_utf8_lossy(&render_screen(&mut p)).into_owned();
        assert!(rendered.contains("line49"), "visible screen lost");
    }

    #[test]
    fn blank_trailing_rows_are_not_padded_into_the_restore() {
        let mut p = vt100::Parser::new(24, 80, 0);
        p.process(b"one line\r\n");
        let rendered = render_screen(&mut p);
        // 24 rows exist; only the used one should be emitted.
        assert!(
            rendered.windows(2).filter(|w| *w == b"\r\n").count() <= 1,
            "trailing blank rows leaked into the restore"
        );
    }

    /// Launching and quitting without typing must leave the record alone —
    /// otherwise real history is replaced by a bare prompt and each cycle adds
    /// another divider, which is what made the feature look broken.
    #[test]
    fn an_untouched_session_does_not_overwrite_real_history() {
        let reg = PtyRegistry::default();
        let id = "test-untouched-keeps-history";
        delete_record(id);

        // A session with actual work in it.
        let _first = reg.attach(id, 24, 80).unwrap();
        pty_write_core(id, &b64(b"echo REAL_WORK\n"), &reg).unwrap();
        let worked = (0..40).find_map(|_| {
            std::thread::sleep(Duration::from_millis(250));
            let rec = load_record(id)?;
            let text = String::from_utf8_lossy(
                &base64::engine::general_purpose::STANDARD.decode(&rec.screen).ok()?,
            )
            .into_owned();
            (text.matches("REAL_WORK").count() >= 2).then_some(text)
        });
        assert!(worked.is_some(), "the working session should have been saved");
        reg.shutdown();

        // Now a launch nobody touches, then quit.
        let reg2 = PtyRegistry::default();
        let _second = reg2.attach(id, 24, 80).unwrap();
        std::thread::sleep(Duration::from_millis(4000)); // past a ticker cycle
        reg2.shutdown();

        let after = load_record(id).expect("record must survive an untouched session");
        let text = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD.decode(&after.screen).unwrap(),
        )
        .into_owned();
        assert!(text.contains("REAL_WORK"), "untouched session clobbered real history");
        assert_eq!(
            text.matches("previous session (restored)").count(),
            0,
            "an untouched session must not stamp a divider into the record"
        );

        delete_record(id);
    }

    /// The reported bug: run `ls`, quit, and the output was gone. Snapshotting
    /// from the output reader missed it — once a command finishes no more chunks
    /// arrive, so nothing ever saved the resting screen — and Cmd+Q never
    /// reached the exit hook. The ticker must save a settled terminal on its own,
    /// with no shutdown() and no kill anywhere in this test.
    #[test]
    fn the_ticker_saves_a_resting_terminal_with_no_quit_hook() {
        let reg = PtyRegistry::default();
        let id = "test-ticker-saves-at-rest";
        delete_record(id);

        let _open = reg.attach(id, 24, 80).unwrap();
        pty_write_core(id, &b64(b"echo TICKER_MARKER\n"), &reg).unwrap();

        let saved = (0..40).find_map(|_| {
            std::thread::sleep(Duration::from_millis(250));
            let rec = load_record(id)?;
            let screen = base64::engine::general_purpose::STANDARD
                .decode(&rec.screen)
                .ok()?;
            let text = String::from_utf8_lossy(&screen).into_owned();
            // Twice: the echoed command line, and the line the shell printed.
            (text.matches("TICKER_MARKER").count() >= 2).then_some(text)
        });

        pty_kill_core(id, &reg);
        assert!(
            saved.is_some(),
            "the ticker must persist a resting terminal without any quit hook"
        );
    }

    const CONV: &str = "3bd2b663-23da-4935-b738-596772de8e04";

    /// The session id is typed into a shell, so only a UUID may pass.
    #[test]
    fn only_a_uuid_counts_as_a_claude_session_id() {
        assert!(is_session_id(CONV));
        for bad in [
            "",
            "3bd2b663-23da-4935-b738-596772de8e0",
            "3bd2b663-23da-4935-b738-596772de8e04; rm -rf ~",
            "3bd2b663x23da-4935-b738-596772de8e04",
            "$(touch /tmp/x)-4935-b738-596772de8e04",
            "3bd2b663-23da-4935-b738-596772de8e0\r",
        ] {
            assert!(!is_session_id(bad), "{bad:?} must not pass");
        }
        assert_eq!(resume_line("claude", CONV), format!("claude --resume {CONV}\r"));
    }

    /// Records written before `resume` existed still load.
    #[test]
    fn an_old_record_without_a_conversation_still_loads() {
        let rec: SavedTerm = serde_json::from_str(r#"{"v":2,"cwd":"/tmp","saved_at":1,"screen":""}"#).unwrap();
        assert_eq!(rec.resume, None);
        assert_eq!(rec.cwd.as_deref(), Some("/tmp"));
    }

    /// Claude is found through its session file, for a child of the shell only,
    /// and a file whose pid does not match (a recycled pid) is ignored.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_claude_running_in_the_shell_is_found_by_its_session_file() {
        let dir = std::env::temp_dir().join(format!("ai-box-claude-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        // This test process stands in for the shell; a child of it for claude.
        let mut kid = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = kid.id();
        let me = std::process::id();

        assert_eq!(claude_session_in(me, &dir), None, "no session file: nothing found");

        std::fs::write(dir.join(format!("{pid}.json")), format!(r#"{{"pid":{},"sessionId":"{CONV}"}}"#, pid + 1)).unwrap();
        assert_eq!(claude_session_in(me, &dir), None, "a file naming another pid is stale");

        std::fs::write(dir.join(format!("{pid}.json")), format!(r#"{{"pid":{pid},"sessionId":"not-a-uuid"}}"#)).unwrap();
        assert_eq!(claude_session_in(me, &dir), None, "a malformed id is ignored");

        std::fs::write(dir.join(format!("{pid}.json")), format!(r#"{{"pid":{pid},"sessionId":"{CONV}"}}"#)).unwrap();
        assert_eq!(claude_session_in(me, &dir).as_deref(), Some(CONV));
        assert_eq!(claude_session_in(pid, &dir), None, "only children of the given shell count");

        let _ = kid.kill();
        let _ = kid.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tab saved with a Claude conversation reopens it in its new shell.
    #[test]
    fn a_restored_tab_reopens_its_claude_conversation() {
        let reg = PtyRegistry::default();
        let id = "test-restore-resumes-claude";
        delete_record(id);
        write_record(
            id,
            &SavedTerm {
                v: RECORD_FORMAT,
                cwd: None,
                saved_at: now_ms(),
                screen: b64(b"claude was here"),
                resume: Some(CONV.to_string()),
            },
        );

        let (session, _rx, _replay) = reg.attach(id, 24, 120).unwrap();
        let mut seen = String::new();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            seen = String::from_utf8_lossy(&drain(&session)).into_owned();
            if seen.contains(&format!("--resume {CONV}")) {
                break;
            }
        }
        assert!(seen.contains(&format!("claude --resume {CONV}")), "resume was not typed: {seen:?}");
        assert!(session.saw_input.load(Ordering::Relaxed), "a reopened conversation is worth saving");
        pty_kill_core(id, &reg);
    }

    /// Retiring saves every tab, then stops: what the shells print while the
    /// service goes down must not overwrite the saved screen.
    #[test]
    fn retiring_saves_each_tab_and_then_stops_saving() {
        let reg = PtyRegistry::default();
        let id = "test-retire-freezes";
        delete_record(id);
        let (session, _rx, _) = reg.attach(id, 24, 80).unwrap();
        pty_write_core(id, &b64(b"echo BEFORE_$((1+1))\n"), &reg).unwrap();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            if String::from_utf8_lossy(&drain(&session)).contains("BEFORE_2") {
                break;
            }
        }

        reg.retire();
        let saved = |rec: Option<SavedTerm>| {
            let rec = rec.expect("retire saved the tab");
            let bytes = base64::engine::general_purpose::STANDARD.decode(rec.screen).unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        assert!(saved(load_record(id)).contains("BEFORE_2"));

        pty_write_core(id, &b64(b"echo AFTER_$((2+2))\n"), &reg).unwrap();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            if String::from_utf8_lossy(&drain(&session)).contains("AFTER_4") {
                break;
            }
        }
        session.snapshot();
        assert!(!saved(load_record(id)).contains("AFTER_4"), "a retired tab must not be saved again");

        pty_kill_core(id, &reg);
    }

    fn drain(session: &Arc<PtySession>) -> Vec<u8> {
        session.buffer.lock().unwrap().iter().copied().collect()
    }

    /// Compare paths through the filesystem, since /var and /private/var are the
    /// same directory on macOS.
    fn same_dir(got: Option<String>, want: &str) -> bool {
        let real = |p: &str| std::path::Path::new(p).canonicalize().ok();
        got.and_then(|p| real(&p)) == real(want)
    }
}
