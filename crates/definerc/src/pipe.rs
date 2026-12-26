//! The server end of the pipe the camera hook reports through
//! (`\\.\pipe\DefinerCCameraState`, see `definerc-core` for the lines).
//!
//! The hook runs inside Windows' camera processes, as the signed-in user or as
//! LocalSystem, so the pipe accepts both. One thread waits for connections and
//! hands every client its own reader thread; what the readers see crosses to the
//! UI thread through a `naui` channel.

use std::thread;
use std::time::Duration;

use naui::Sender;
use definerc_core::report::PIPE_NAME;
use definerc_core::sys::wide;
use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    ReadFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

/// What one client of the pipe said.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Message {
    /// The component changed the state it reports.
    State { client: u64, phase: u8, pid: u32 },
    /// The component is gone: its process ended or it closed the pipe.
    Gone(u64),
}

fn parse(line: &[u8], client: u64) -> Option<Message> {
    let text = std::str::from_utf8(line).ok()?;
    let mut words = text.trim().split(' ');
    match words.next()? {
        "STATE" => {}
        _ => return None,
    }
    let phase = words.next()?.parse::<u8>().ok()?;
    let pid = words.next()?.parse::<u32>().ok()?;
    Some(Message::State { client, phase, pid })
}

/// Full access for the system and administrators, read and write for whoever is
/// signed in (the hook may run in the user's session or in the camera service).
fn security() -> Option<SECURITY_ATTRIBUTES> {
    let sddl = wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;LS)(A;;GRGW;;;IU)");
    let mut descriptor = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1,
            &mut descriptor,
            None,
        )
        .ok()?;
    }
    // The descriptor is kept for the life of the process: the pipes refer to it.
    Some(SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    })
}

fn read_loop(pipe: HANDLE, client: u64, sender: Sender<Message>) {
    let mut buffer = [0u8; 1024];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let mut read = 0u32;
        let ok = unsafe { ReadFile(pipe, Some(&mut buffer), Some(&mut read), None) };
        if ok.is_err() || read == 0 {
            break;
        }
        pending.extend_from_slice(&buffer[..read as usize]);
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = pending.drain(..=pos).collect();
            if let Some(message) = parse(&line, client) {
                let _ = sender.send(message);
            }
        }
        // A client that never sends a newline is not one of ours: drop its bytes.
        if pending.len() > 8192 {
            pending.clear();
        }
    }
    let _ = sender.send(Message::Gone(client));
    unsafe {
        let _ = CloseHandle(pipe);
    }
}

fn accept_loop(sender: Sender<Message>) {
    let name = wide(PIPE_NAME);
    let Some(security) = security() else {
        return;
    };
    let mut next_client = 1u64;
    // Only the first instance carries FILE_FLAG_FIRST_PIPE_INSTANCE.
    let mut first = true;
    loop {
        // FILE_FLAG_FIRST_PIPE_INSTANCE fails if anything else already owns the
        // name (a copy of the app that is still shutting down, for example). In
        // that case nothing is served until that owner is gone: a client must
        // never reach a pipe that is not ours.
        let mode = PIPE_ACCESS_DUPLEX
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                FILE_FLAGS_AND_ATTRIBUTES(0)
            };
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                Some(&security),
            )
        };
        if pipe.is_invalid() {
            thread::sleep(Duration::from_secs(2));
            continue;
        }
        first = false;
        let connected = match unsafe { ConnectNamedPipe(pipe, None) } {
            Ok(()) => true,
            // The client got in between the two calls; it is connected already.
            Err(e) => e.code() == HRESULT::from_win32(ERROR_PIPE_CONNECTED.0),
        };
        if connected {
            let client = next_client;
            next_client += 1;
            let reader = sender.clone();
            let pipe_raw = pipe.0 as isize;
            let _ = thread::Builder::new()
                .name("DefinerC-PipeReader".into())
                .spawn(move || read_loop(HANDLE(pipe_raw as *mut _), client, reader));
        } else {
            unsafe {
                let _ = CloseHandle(pipe);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Starts serving the pipe. What the clients report arrives on the UI thread.
pub fn spawn(sender: Sender<Message>) {
    let _ = thread::Builder::new()
        .name("DefinerC-PipeServer".into())
        .spawn(move || accept_loop(sender));
}
