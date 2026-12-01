//! A small binding to libcurl from devkitPro's 3ds-curl, which uses mbedtls for HTTPS.
//!
//! The console's own HTTPS service is too old for GitHub's certificates, so the update check uses
//! curl instead. Certificates are checked against the roots in `update_roots.pem`.

use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};

type Easy = c_void;

#[repr(C)]
struct Blob {
    data: *mut c_void,
    len: usize,
    flags: c_uint,
}

extern "C" {
    fn curl_global_init(flags: c_long) -> c_int;
    fn curl_easy_init() -> *mut Easy;
    fn curl_easy_setopt(easy: *mut Easy, option: c_int, ...) -> c_int;
    fn curl_easy_perform(easy: *mut Easy) -> c_int;
    fn curl_easy_getinfo(easy: *mut Easy, info: c_int, ...) -> c_int;
    fn curl_easy_cleanup(easy: *mut Easy);
    fn curl_easy_strerror(code: c_int) -> *const c_char;
}

const CURL_GLOBAL_DEFAULT: c_long = 3;
const CURLOPT_WRITEDATA: c_int = 10001;
const CURLOPT_URL: c_int = 10002;
const CURLOPT_ERRORBUFFER: c_int = 10010;
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_USERAGENT: c_int = 10018;
const CURLOPT_LOW_SPEED_LIMIT: c_int = 19;
const CURLOPT_LOW_SPEED_TIME: c_int = 20;
const CURLOPT_FAILONERROR: c_int = 45;
const CURLOPT_FOLLOWLOCATION: c_int = 52;
const CURLOPT_MAXREDIRS: c_int = 68;
const CURLOPT_CONNECTTIMEOUT: c_int = 78;
const CURLOPT_BUFFERSIZE: c_int = 98;
const CURLOPT_NOSIGNAL: c_int = 99;
const CURLOPT_CAINFO_BLOB: c_int = 40309;
const CURLINFO_RESPONSE_CODE: c_int = 0x20_0002;
const CURL_BLOB_NOCOPY: c_uint = 0;
const CURL_ERROR_SIZE: usize = 256;

/// The root certificates trusted for GitHub and its download servers. `tools/make-update-roots.sh`
/// writes the file.
static ROOTS: &[u8] = include_bytes!("update_roots.pem");

/// Where downloaded bytes go. Returning an error stops the download.
pub trait Sink {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String>;
}

impl Sink for Vec<u8> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.extend_from_slice(bytes);
        Ok(())
    }
}

struct Target<'a> {
    sink: &'a mut dyn Sink,
    error: Option<String>,
}

extern "C" fn on_data(data: *mut c_char, size: usize, count: usize, target: *mut c_void) -> usize {
    let length = size * count;
    // SAFETY: curl passes back the `Target` given as CURLOPT_WRITEDATA, which outlives the
    // transfer, and `data` holds `length` bytes.
    let (target, bytes) = unsafe { (&mut *(target as *mut Target), std::slice::from_raw_parts(data as *const u8, length)) };
    match target.sink.write(bytes) {
        Ok(()) => length,
        Err(err) => {
            target.error = Some(err);
            0
        }
    }
}

/// Fetches a URL over HTTPS into `sink`, following redirects. The socket service must be running.
pub fn get(url: &str, sink: &mut dyn Sink) -> Result<(), String> {
    static STARTED: std::sync::Once = std::sync::Once::new();
    // SAFETY: Runs once, before any other curl call.
    STARTED.call_once(|| unsafe {
        curl_global_init(CURL_GLOBAL_DEFAULT);
    });
    let url = CString::new(url).map_err(|_| "The address has a zero byte.".to_owned())?;
    let agent = CString::new(format!("albw-rando-3ds/{}", env!("CARGO_PKG_VERSION"))).expect("no zero byte");
    let mut target = Target { sink, error: None };
    let mut error_text = [0 as c_char; CURL_ERROR_SIZE];
    let mut roots = Blob { data: ROOTS.as_ptr() as *mut c_void, len: ROOTS.len(), flags: CURL_BLOB_NOCOPY };
    // SAFETY: Every pointer given to curl outlives the transfer, which ends before this returns,
    // and each option gets the type curl documents for it.
    unsafe {
        let easy = curl_easy_init();
        if easy.is_null() {
            return Err("The download could not start.".to_owned());
        }
        curl_easy_setopt(easy, CURLOPT_URL, url.as_ptr());
        curl_easy_setopt(easy, CURLOPT_USERAGENT, agent.as_ptr());
        curl_easy_setopt(easy, CURLOPT_CAINFO_BLOB, &mut roots as *mut Blob);
        curl_easy_setopt(easy, CURLOPT_FOLLOWLOCATION, 1 as c_long);
        curl_easy_setopt(easy, CURLOPT_MAXREDIRS, 5 as c_long);
        curl_easy_setopt(easy, CURLOPT_FAILONERROR, 1 as c_long);
        curl_easy_setopt(easy, CURLOPT_NOSIGNAL, 1 as c_long);
        curl_easy_setopt(easy, CURLOPT_CONNECTTIMEOUT, 20 as c_long);
        // Gives up when less than 1 KB arrives each second for 30 seconds.
        curl_easy_setopt(easy, CURLOPT_LOW_SPEED_LIMIT, 1024 as c_long);
        curl_easy_setopt(easy, CURLOPT_LOW_SPEED_TIME, 30 as c_long);
        curl_easy_setopt(easy, CURLOPT_BUFFERSIZE, 64 * 1024 as c_long);
        curl_easy_setopt(easy, CURLOPT_ERRORBUFFER, error_text.as_mut_ptr());
        curl_easy_setopt(easy, CURLOPT_WRITEFUNCTION, on_data as extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize);
        curl_easy_setopt(easy, CURLOPT_WRITEDATA, &mut target as *mut Target as *mut c_void);
        let code = curl_easy_perform(easy);
        let mut status: c_long = 0;
        curl_easy_getinfo(easy, CURLINFO_RESPONSE_CODE, &mut status as *mut c_long);
        curl_easy_cleanup(easy);
        if let Some(err) = target.error {
            return Err(err);
        }
        if code != 0 {
            let detail = CStr::from_ptr(error_text.as_ptr()).to_string_lossy().into_owned();
            let summary = CStr::from_ptr(curl_easy_strerror(code)).to_string_lossy().into_owned();
            return Err(if detail.is_empty() { summary } else { detail });
        }
        if status != 200 {
            return Err(format!("The server answered {status}."));
        }
    }
    Ok(())
}
