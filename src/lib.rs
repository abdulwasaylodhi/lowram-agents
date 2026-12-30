//! Shared helpers for the three lowram-agents tools: `heavy`, `nightshift` and `review-gate`.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch, as a float (what the queue file stores).
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Windows process creation flags; unused elsewhere.
pub mod winflags {
    pub const BELOW_NORMAL: u32 = 0x0000_4000;
    pub const IDLE: u32 = 0x0000_0040;
    pub const DETACHED: u32 = 0x0000_0008;
    pub const NEW_GROUP: u32 = 0x0000_0200;
    pub const NO_WINDOW: u32 = 0x0800_0000;
}

/// Hide the console window of a child process on Windows (no-op elsewhere).
pub fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(winflags::NO_WINDOW);
    }
    cmd
}

/// Keep the machine from idle-sleeping while long work runs.
///
/// * Windows: `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` on the calling thread; only *idle* sleep is
///   blocked, so the lid, the power button and Start > Sleep still work. `false` clears it.
/// * macOS: `caffeinate -i -w <pid>` for the given process, which ends by itself when that process exits.
/// * Linux: nothing (use `systemd-inhibit` around the whole command if you need it).
///
/// Every failure is ignored: staying awake is a nice-to-have, never a reason to fail a job.
pub fn keep_awake(on: bool, pid: Option<u32>) {
    #[cfg(windows)]
    {
        let _ = pid;
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
        let flags = if on {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe {
            windows_sys::Win32::System::Power::SetThreadExecutionState(flags);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let (true, Some(pid)) = (on, pid) {
            let _ = std::process::Command::new("caffeinate")
                .args(["-i", "-w", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (on, pid);
    }
}
