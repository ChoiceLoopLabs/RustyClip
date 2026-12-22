//! Best-effort clipboard write. Never clear or replace the clipboard on failure.
use std::{thread, time::Duration};

use anyhow::{anyhow, Context, Result};
use arboard::{Clipboard, Error};

/// Run from a worker / blocking task, not the tray thread. Interrupting a busy
/// clipboard is unnecessary; retry briefly if another app is momentarily using it.
pub fn copy_text(text: &str) -> Result<()> {
    if text.is_empty() || text.contains('\0') {
        return Err(anyhow!("refusing to copy an empty or invalid link"));
    }

    for delay_ms in [0, 20, 45, 80, 155] {
        if delay_ms != 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }
        let result = Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text));
        match result {
            Ok(()) => return Ok(()),
            Err(Error::ClipboardOccupied) if delay_ms != 155 => continue,
            Err(error) => return Err(error).context("could not copy the clip link to clipboard"),
        }
    }
    Err(anyhow!("clipboard is busy"))
}
