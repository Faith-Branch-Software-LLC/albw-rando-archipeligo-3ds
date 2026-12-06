//! Checks GitHub for a newer release of the app, and installs it when the player asks.
//!
//! Both run on a background thread with lower priority than the menus, which sleep between
//! frames, so the menus stay smooth. The check starts a little after the app opens.
//!
//! A CIA build installs the release's CIA through the AM service. A `.3dsx` build replaces its own
//! file. When the apworld on the SD card is older than the release's, it is replaced too.

use std::ffi::{c_char, c_int, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use ui_core::menu::{UpdateRow, UpdateStep};

use crate::curl::{self, Sink};
use crate::network::Network;
use crate::{job, share};

const LOG: &str = "sdmc:/3ds/albw-rando/update.log";
/// Where the Homebrew Launcher finds the app, when it does not say where it started it from.
const DEFAULT_3DSX: &str = "sdmc:/3ds/albw-rando.3dsx";
const STACK_SIZE: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq)]
struct Asset {
    url: String,
    size: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct Release {
    tag: String,
    cia: Option<Asset>,
    homebrew: Option<Asset>,
    apworld: Option<Asset>,
    apworld_version: Option<Asset>,
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    /// No check has run yet.
    Idle,
    Checking,
    UpToDate,
    Found(Release),
    CheckFailed(String),
    /// Downloading and installing: what, and how many bytes of how many.
    Installing { part: &'static str, done: u64, total: u64 },
    Installed(String),
    InstallFailed(String, Release),
}

static STATE: Mutex<State> = Mutex::new(State::Idle);

fn state() -> State {
    STATE.lock().map(|state| state.clone()).unwrap_or(State::Idle)
}

fn set_state(new: State) {
    if let Ok(mut state) = STATE.lock() {
        *state = new;
    }
}

fn log(line: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(LOG) {
        let _ = writeln!(file, "{line}");
    }
}

/// True once an install has finished.
pub fn installed() -> bool {
    matches!(state(), State::Installed(_))
}

/// True while an install runs.
pub fn installing() -> bool {
    matches!(state(), State::Installing { .. })
}

/// The version numbers in a tag such as "v0.4.1".
fn version_of(tag: &str) -> Option<(u32, u32, u32)> {
    let mut numbers = tag.trim().trim_start_matches('v').split('.').map(|part| {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    });
    Some((numbers.next()??, numbers.next().flatten().unwrap_or(0), numbers.next().flatten().unwrap_or(0)))
}

/// Reads the latest release's tag and the files this app needs from GitHub's answer.
fn parse_release(text: &str) -> Result<Release, String> {
    let json: serde_json::Value = serde_json::from_str(text).map_err(|err| format!("GitHub's answer could not be read: {err}"))?;
    let tag = json["tag_name"].as_str().ok_or("GitHub's answer has no version.")?.to_owned();
    let asset = |name: &str| {
        json["assets"].as_array()?.iter().find(|asset| asset["name"] == name).and_then(|asset| {
            Some(Asset { url: asset["browser_download_url"].as_str()?.to_owned(), size: asset["size"].as_u64().unwrap_or(0) })
        })
    };
    Ok(Release {
        tag,
        cia: asset("albw-rando.cia"),
        homebrew: asset("albw-rando.3dsx"),
        apworld: asset("albw_3ds.apworld"),
        apworld_version: asset("apworld-version.txt"),
    })
}

/// True when the app started as a `.3dsx` from the Homebrew Launcher, not as an installed CIA.
fn is_homebrew() -> bool {
    // SAFETY: Reads libctru's start-up state only.
    unsafe { ctru_sys::envIsHomebrew() }
}

/// Starts `job` on a thread below the menus' priority. On a New 3DS it gets the extra core.
fn spawn(job: fn()) -> bool {
    extern "C" fn entry(job: *mut c_void) {
        // SAFETY: `spawn` passes a plain function pointer.
        let job: fn() = unsafe { std::mem::transmute(job) };
        if std::panic::catch_unwind(job).is_err() {
            log("The update thread stopped unexpectedly.");
            set_state(State::CheckFailed("The update check stopped unexpectedly.".to_owned()));
        }
    }
    let mut priority = 0x30;
    let mut is_new = false;
    // SAFETY: Both pointers are valid, and the pseudo-handle refers to this thread. The thread
    // detaches, so nothing waits on it.
    unsafe {
        let _ = ctru_sys::svcGetThreadPriority(&mut priority, ctru_sys::CUR_THREAD_HANDLE);
        let _ = ctru_sys::APT_CheckNew3DS(&mut is_new);
        let thread = ctru_sys::threadCreate(Some(entry), job as *mut c_void, STACK_SIZE, (priority + 2).min(0x3F), if is_new { 2 } else { -2 }, true);
        !thread.is_null()
    }
}

/// Starts the update check in the background, unless one already runs or an install is ready.
pub fn start_check() {
    if matches!(state(), State::Checking | State::Installing { .. } | State::Installed(_)) {
        return;
    }
    set_state(State::Checking);
    if !spawn(check) {
        set_state(State::CheckFailed("The update check could not start.".to_owned()));
    }
}

/// Starts installing the release the check found.
pub fn start_install() {
    let release = match state() {
        State::Found(release) | State::InstallFailed(_, release) => release,
        _ => return,
    };
    set_state(State::Installing { part: "Starting", done: 0, total: 0 });
    *PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(release);
    if !spawn(install) {
        set_state(State::CheckFailed("The update could not start.".to_owned()));
    }
}

/// The release `start_install` hands to the install thread.
static PENDING: Mutex<Option<Release>> = Mutex::new(None);

/// Starts the network, waiting a little for Wi-Fi, since the console may still be connecting
/// when the app opens.
fn connect() -> Result<Network, String> {
    // devkitPro's mbedtls gets its random numbers from the ssl:C service. libctru counts the
    // starts, and it stays up for later checks.
    static SSL: std::sync::Once = std::sync::Once::new();
    // SAFETY: Starts the service once; 0 means no root certificate chain is set up.
    SSL.call_once(|| unsafe {
        let result = ctru_sys::sslcInit(0);
        if result < 0 {
            log(&format!("ssl:C could not start (error {result:#010X})"));
        }
    });
    let network = Network::start()?;
    for _ in 0..10 {
        if !network.host_address().is_unspecified() {
            return Ok(network);
        }
        // SAFETY: Only sleeps this thread.
        unsafe { ctru_sys::svcSleepThread(2_000_000_000) };
    }
    Err("The 3DS is not on Wi-Fi.".to_owned())
}

fn check() {
    let _ = fs::remove_file(LOG);
    log(&format!("Checking for updates to {}", env!("CARGO_PKG_VERSION")));
    let outcome = (|| {
        let _network = connect()?;
        let mut answer = Vec::new();
        curl::get(&format!("https://api.github.com/repos/{}/releases/latest", share::REPOSITORY), &mut answer)?;
        parse_release(&String::from_utf8_lossy(&answer))
    })();
    match outcome {
        Ok(release) => {
            log(&format!("Latest release: {}", release.tag));
            let newer = matches!((version_of(&release.tag), version_of(env!("CARGO_PKG_VERSION"))), (Some(latest), Some(this)) if latest > this);
            set_state(if newer { State::Found(release) } else { State::UpToDate });
        }
        Err(err) => {
            log(&format!("Check failed: {err}"));
            set_state(State::CheckFailed(err));
        }
    }
}

/// Counts what arrives, for the progress shown in the menu.
fn progress(part: &'static str, done: u64, total: u64) {
    set_state(State::Installing { part, done, total });
}

/// Writes a download to a file next to its target, then moves it into place.
struct FileSink {
    file: File,
    part: &'static str,
    done: u64,
    total: u64,
}

impl Sink for FileSink {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.file.write_all(bytes).map_err(|err| format!("The SD card could not be written: {err}"))?;
        self.done += bytes.len() as u64;
        progress(self.part, self.done, self.total);
        Ok(())
    }
}

fn download_file(asset: &Asset, target: &str, part: &'static str) -> Result<(), String> {
    let temporary = format!("{target}.part");
    let file = File::create(&temporary).map_err(|err| format!("{temporary} could not be made: {err}"))?;
    let mut sink = FileSink { file, part, done: 0, total: asset.size };
    let result = curl::get(&asset.url, &mut sink).and_then(|()| sink.file.sync_all().map_err(|err| err.to_string()));
    drop(sink);
    if let Err(err) = result {
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }
    let _ = fs::remove_file(target);
    fs::rename(&temporary, target).map_err(|err| format!("{target} could not be replaced: {err}"))
}

/// How much of the CIA goes to the AM service in each write. curl hands over pieces of any size,
/// but the service fails with a "misaligned size" error (0xE0E083F2) when a write does not end on
/// a block boundary, so the pieces are gathered into chunks of this size first. Only the last write
/// is shorter. FBI writes in chunks of the same size.
const CIA_CHUNK: usize = 128 * 1024;

/// Streams a CIA into the AM service, which installs it as it arrives.
struct CiaSink {
    handle: ctru_sys::Handle,
    buffer: Vec<u8>,
    written: u64,
    done: u64,
    total: u64,
}

impl CiaSink {
    /// Sends the first `length` buffered bytes to the AM service.
    fn send(&mut self, length: usize) -> Result<(), String> {
        let mut written = 0;
        // SAFETY: The handle is an open CIA install, and the buffer holds at least `length` bytes.
        let result = unsafe { ctru_sys::FSFILE_Write(self.handle, &mut written, self.written, self.buffer.as_ptr().cast(), length as u32, 0) };
        if result < 0 || written as usize != length {
            log(&format!("CIA write of {length} bytes at {} failed: {result:#010X}", self.written));
            return Err(format!("The system would not take the update (error {result:#010X})."));
        }
        self.written += length as u64;
        self.buffer.drain(..length);
        Ok(())
    }

    /// Sends whatever is still buffered once the download has ended.
    fn flush(&mut self) -> Result<(), String> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.send(self.buffer.len())
    }
}

impl Sink for CiaSink {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.buffer.extend_from_slice(bytes);
        while self.buffer.len() >= CIA_CHUNK {
            self.send(CIA_CHUNK)?;
        }
        self.done += bytes.len() as u64;
        progress("App", self.done, self.total);
        Ok(())
    }
}

fn install_cia(asset: &Asset) -> Result<(), String> {
    // SAFETY: amInit and amExit are paired, and the handle is only used between start and finish
    // or cancel.
    unsafe {
        let result = ctru_sys::amInit();
        if result < 0 {
            return Err(format!("The install service could not start (error {result:#010X})."));
        }
        let mut handle = 0;
        let result = ctru_sys::AM_StartCiaInstall(ctru_sys::MEDIATYPE_SD, &mut handle);
        if result < 0 {
            ctru_sys::amExit();
            return Err(format!("The install could not start (error {result:#010X})."));
        }
        let mut sink = CiaSink { handle, buffer: Vec::with_capacity(2 * CIA_CHUNK), written: 0, done: 0, total: asset.size };
        let outcome = curl::get(&asset.url, &mut sink).and_then(|()| sink.flush());
        let outcome = match outcome {
            Ok(()) => {
                let result = ctru_sys::AM_FinishCiaInstall(handle);
                if result < 0 {
                    Err(format!("The install could not finish (error {result:#010X})."))
                } else {
                    Ok(())
                }
            }
            Err(err) => {
                let _ = ctru_sys::AM_CancelCIAInstall(handle);
                Err(err)
            }
        };
        ctru_sys::amExit();
        outcome
    }
}

extern "C" {
    static __system_argc: c_int;
    static __system_argv: *mut *mut c_char;
}

/// The `.3dsx` this app started from.
fn own_3dsx() -> String {
    // SAFETY: libctru fills these before main and never changes them.
    let first = unsafe {
        if __system_argc > 0 && !__system_argv.is_null() && !(*__system_argv).is_null() {
            Some(std::ffi::CStr::from_ptr(*__system_argv).to_string_lossy().into_owned())
        } else {
            None
        }
    };
    first.filter(|path| path.starts_with("sdmc:/") && path.ends_with(".3dsx")).unwrap_or_else(|| DEFAULT_3DSX.to_owned())
}

fn install() {
    let Some(release) = PENDING.lock().ok().and_then(|mut pending| pending.take()) else { return };
    log(&format!("Installing {}", release.tag));
    let outcome = (|| {
        let _network = connect()?;
        if is_homebrew() {
            let asset = release.homebrew.as_ref().ok_or("The release has no .3dsx file.")?;
            let target = own_3dsx();
            log(&format!("Replacing {target}"));
            download_file(asset, &target, "App")?;
        } else {
            install_cia(release.cia.as_ref().ok_or("The release has no CIA file.")?)?;
        }
        log("App installed");
        // The apworld is replaced only when the SD card has one and it is older.
        if let (Some(current), Some(version_asset), Some(apworld)) = (share::apworld_version(), &release.apworld_version, &release.apworld) {
            let mut text = Vec::new();
            curl::get(&version_asset.url, &mut text)?;
            let latest = String::from_utf8_lossy(&text).trim().to_owned();
            if !latest.is_empty() && latest != current {
                log(&format!("Replacing apworld {current} with {latest}"));
                download_file(apworld, share::APWORLD, "apworld")?;
                fs::write(share::APWORLD_VERSION, format!("{latest}\n")).map_err(|err| err.to_string())?;
            }
        }
        Ok::<(), String>(())
    })();
    match outcome {
        Ok(()) => set_state(State::Installed(release.tag)),
        Err(err) => {
            log(&format!("Install failed: {err}"));
            set_state(State::InstallFailed(err, release));
        }
    }
}

/// The App Update row for the current state.
pub fn row() -> UpdateRow {
    let this = env!("CARGO_PKG_VERSION");
    let (value, help, step, available) = match state() {
        State::Idle => (String::new(), "Press A to check GitHub for a newer version.".to_owned(), UpdateStep::Check, false),
        State::Checking => ("Checking...".to_owned(), "Asking GitHub for the newest version.".to_owned(), UpdateStep::Wait, false),
        State::UpToDate => (
            "Up to Date".to_owned(),
            format!("v{this} is the newest version. Press A to check again."),
            UpdateStep::Check,
            false,
        ),
        State::CheckFailed(err) => (
            "Not Checked".to_owned(),
            format!("Couldn't reach GitHub: {err} Connect to the internet, then press A to try again."),
            UpdateStep::Check,
            false,
        ),
        State::Found(release) => (
            format!("{} Ready", release.tag),
            format!(
                "{} is out (this is v{this}). Press A to download and install it. It takes a minute or two on Wi-Fi, and the menus still work meanwhile. Close and reopen the app afterward.",
                release.tag
            ),
            UpdateStep::Install,
            true,
        ),
        State::Installing { part, done, total } => {
            let value = if total > 0 { format!("{part} {}%", done * 100 / total) } else { format!("{part}...") };
            (value, "Downloading and installing. Keep the app open until it's done.".to_owned(), UpdateStep::Wait, false)
        }
        State::Installed(tag) => (
            "Installed".to_owned(),
            format!("{tag} is installed. Close the app from the HOME Menu and open it again to use it."),
            UpdateStep::Wait,
            false,
        ),
        State::InstallFailed(err, release) => (
            "Failed".to_owned(),
            format!("{} could not be installed: {err} Press A to try again. The app you have still works.", release.tag),
            UpdateStep::Install,
            true,
        ),
    };
    UpdateRow { value, help, step, available }
}

/// The note in the top screen's corner, where the version shows when the app opens.
pub fn corner_note() -> Option<String> {
    match state() {
        State::Found(release) | State::InstallFailed(_, release) => Some(format!("Update {} in App Settings", release.tag)),
        State::Installing { done, total, .. } if total > 0 => Some(format!("Updating {}%", done * 100 / total)),
        State::Installing { .. } => Some("Updating...".to_owned()),
        State::Installed(_) => Some("Update installed: restart the app".to_owned()),
        _ => None,
    }
}

/// Removes download leftovers from an update that was cut off.
pub fn clean_up() {
    for target in [own_3dsx(), share::APWORLD.to_owned()] {
        let temporary = format!("{target}.part");
        if Path::new(&temporary).exists() {
            let _ = fs::remove_file(&temporary);
            job::log(&format!("Removed {temporary} from an unfinished update."));
        }
    }
}
