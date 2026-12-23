//! Lets one test run at a time use windows, because all of them share the clipboard.

use std::ptr::{null, null_mut};

use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::{
        DataExchange::GetClipboardSequenceNumber,
        Threading::{CreateMutexW, INFINITE, ReleaseMutex, WaitForSingleObject},
    },
    UI::WindowsAndMessaging::GetDesktopWindow,
};

/// Keeps the window tests of other processes waiting. At the end, the text that was on the
/// clipboard before is put back. Other content is lost if the test copied something.
pub struct Turn {
    mutex: HANDLE,
    text: Option<Vec<u16>>,
    sequence: u32,
}

impl Turn {
    pub fn take() -> Self {
        unsafe {
            let mutex = CreateMutexW(null(), 0, windows_sys::w!("Local\\Lightpad.Tests"));
            assert!(!mutex.is_null());
            WaitForSingleObject(mutex, INFINITE);
            Self {
                mutex,
                text: crate::editor::clipboard_text(null_mut()),
                sequence: GetClipboardSequenceNumber(),
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        unsafe {
            if GetClipboardSequenceNumber() != self.sequence {
                let text = self.text.as_deref().unwrap_or_default();
                crate::editor::set_clipboard_text(GetDesktopWindow(), text);
            }
            ReleaseMutex(self.mutex);
            CloseHandle(self.mutex);
        }
    }
}
