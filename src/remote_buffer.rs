//! A buffer in another process, for the window messages of common controls
//! that pass a pointer: the control reads and writes the structure where the
//! pointer leads, in its own process.

use std::cell::Cell;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::Threading::{
    IsWow64Process, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION,
    PROCESS_VM_READ, PROCESS_VM_WRITE,
};
use windows::core::BOOL;

use crate::win32_tree::send;

pub(crate) struct RemoteBuffer {
    process: HANDLE,
    buffer: *mut core::ffi::c_void,
    /// Whether the process is 32-bit, which lays structures out with 4-byte
    /// pointers and handles.
    pub narrow: bool,
    /// Set when a control did not answer in time. The message stays in its
    /// queue and may still write to the buffer, so the buffer is then left in
    /// place rather than freed.
    unanswered: Cell<bool>,
}

impl RemoteBuffer {
    /// `bytes` bytes in the process of `window`.
    pub fn open(window: HWND, bytes: usize) -> Option<Self> {
        let pid = crate::window::process_id(window.0 as isize);
        unsafe {
            let process = OpenProcess(
                PROCESS_VM_OPERATION
                    | PROCESS_VM_READ
                    | PROCESS_VM_WRITE
                    | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            )
            .ok()?;
            let mut wow64 = BOOL(0);
            let narrow = cfg!(target_pointer_width = "32")
                || (IsWow64Process(process, &mut wow64).is_ok() && wow64.as_bool());
            let buffer = VirtualAllocEx(
                process,
                None,
                bytes,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            if buffer.is_null() {
                let _ = CloseHandle(process);
                return None;
            }
            Some(Self {
                process,
                buffer,
                narrow,
                unanswered: Cell::new(false),
            })
        }
    }

    /// Where the buffer starts in the other process.
    pub fn address(&self) -> u64 {
        self.buffer as u64
    }

    /// Writes `bytes` at the start of the buffer.
    pub fn write(&self, bytes: &[u8]) -> Option<()> {
        unsafe {
            WriteProcessMemory(
                self.process,
                self.buffer,
                bytes.as_ptr().cast(),
                bytes.len(),
                None,
            )
            .ok()
        }
    }

    /// Reads `bytes.len()` bytes from `offset` into the buffer.
    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> Option<()> {
        unsafe {
            ReadProcessMemory(
                self.process,
                (self.buffer as usize + offset) as *const _,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                None,
            )
            .ok()
        }
    }

    /// Sends `message` to `window` with the buffer as its `lParam`.
    pub fn ask(&self, window: HWND, message: u32, wparam: usize) -> Option<usize> {
        let answer = send(window, message, wparam, self.buffer as isize);
        if answer.is_none() {
            self.unanswered.set(true);
        }
        answer
    }

    /// Sends `message` to `window` with the buffer as its `wParam`.
    pub fn ask_wparam(&self, window: HWND, message: u32, lparam: isize) -> Option<usize> {
        let answer = send(window, message, self.buffer as usize, lparam);
        if answer.is_none() {
            self.unanswered.set(true);
        }
        answer
    }

    /// Whether a control did not answer, so that it is asked nothing more.
    pub fn is_unanswered(&self) -> bool {
        self.unanswered.get()
    }
}

impl Drop for RemoteBuffer {
    fn drop(&mut self) {
        unsafe {
            if !self.unanswered.get() {
                let _ = VirtualFreeEx(self.process, self.buffer, 0, MEM_RELEASE);
            }
            let _ = CloseHandle(self.process);
        }
    }
}
