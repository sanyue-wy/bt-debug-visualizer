//! Single-instance guard: a Windows named mutex (AGENT_PROMPT §1.1).
//!
//! The guard is held for the lifetime of the backend process; the handle is closed on drop,
//! after which a new instance may start.

use errors::{ALREADY_RUNNING, ErrorDef, lookup};

pub const MUTEX_NAME: &str = "Local\\bt-debug-visualizer-single-instance";

#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    #[error("5007 another bt-debugd instance is already running")]
    AlreadyRunning,
    #[error("failed to create instance mutex: {0}")]
    Os(String),
}

impl InstanceError {
    pub fn code(&self) -> u16 {
        match self {
            InstanceError::AlreadyRunning => ALREADY_RUNNING,
            InstanceError::Os(_) => errors::BIND_FAILED,
        }
    }

    pub fn info(&self) -> &'static ErrorDef {
        lookup(self.code()).expect("instance codes are in ERROR_TABLE")
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    pub struct SingleInstance {
        handle: HANDLE,
    }

    impl SingleInstance {
        pub fn acquire(name: &str) -> Result<Self, InstanceError> {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                return Err(InstanceError::Os(std::io::Error::last_os_error().to_string()));
            }
            let last = std::io::Error::last_os_error();
            if last.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
                unsafe { CloseHandle(handle) };
                return Err(InstanceError::AlreadyRunning);
            }
            Ok(Self { handle })
        }
    }

    impl Drop for SingleInstance {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }

    // The handle is only closed from the owning thread (process teardown).
    unsafe impl Send for SingleInstance {}
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    use std::sync::Mutex;
    static LOCK: Mutex<bool> = Mutex::new(false);

    pub struct SingleInstance;

    impl SingleInstance {
        pub fn acquire(_name: &str) -> Result<Self, InstanceError> {
            let mut held = LOCK.lock().unwrap();
            if *held {
                return Err(InstanceError::AlreadyRunning);
            }
            *held = true;
            Ok(Self)
        }
    }

    impl Drop for SingleInstance {
        fn drop(&mut self) {
            *LOCK.lock().unwrap() = false;
        }
    }
}

pub use platform::SingleInstance;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_is_rejected_until_first_drops() {
        let name = format!("Local\\bt-debug-visualizer-test-{}", std::process::id());
        let first = SingleInstance::acquire(&name).unwrap();
        match SingleInstance::acquire(&name) {
            Err(e) => assert_eq!(e.code(), ALREADY_RUNNING),
            Ok(_) => panic!("second acquire unexpectedly succeeded"),
        }
        drop(first);
        let third = SingleInstance::acquire(&name);
        assert!(third.is_ok());
    }
}