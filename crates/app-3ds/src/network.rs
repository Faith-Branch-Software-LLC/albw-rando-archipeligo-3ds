//! The console's socket service, shared by the albw.local page and the update check. ctru-rs's
//! `Soc` can be started only once at a time, so each user holds a `Network` instead, and the
//! service stops when the last one is dropped.

use std::net::Ipv4Addr;
use std::sync::Mutex;

/// The socket service's buffer. libctru frees it in `socExit`.
const BUFFER_SIZE: usize = 0x10_0000;

/// How many `Network`s are alive.
static USERS: Mutex<usize> = Mutex::new(0);

pub struct Network(());

impl Network {
    pub fn start() -> Result<Self, String> {
        let mut users = USERS.lock().map_err(|_| "The network is stuck.".to_owned())?;
        if *users == 0 {
            // SAFETY: The buffer is page aligned as socInit requires, and libctru owns it from here.
            let result = unsafe {
                let buffer = libc::memalign(0x1000, BUFFER_SIZE) as *mut u32;
                if buffer.is_null() {
                    return Err("There is not enough memory for the network.".to_owned());
                }
                let result = ctru_sys::socInit(buffer, BUFFER_SIZE as u32);
                if result < 0 {
                    libc::free(buffer.cast());
                }
                result
            };
            if result < 0 {
                return Err(format!("The network could not start (error {result:#010X})."));
            }
        }
        *users += 1;
        Ok(Self(()))
    }

    /// The console's address on the local network, or 0.0.0.0 when it is not on Wi-Fi.
    pub fn host_address(&self) -> Ipv4Addr {
        // SAFETY: Reads the address from the running socket service.
        let raw = unsafe { libc::gethostid() };
        Ipv4Addr::from(raw.to_ne_bytes())
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        let Ok(mut users) = USERS.lock() else { return };
        *users -= 1;
        if *users == 0 {
            // SAFETY: Balances the socInit in `start`; no socket outlives its last user.
            let _ = unsafe { ctru_sys::socExit() };
        }
    }
}
