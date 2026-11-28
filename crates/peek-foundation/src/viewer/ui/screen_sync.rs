//! Keep Kitty image replacement and upload retirement in one visible update.
//! The guard ends synchronization even when drawing fails or unwinds.

use std::io::{self, Write};

use anyhow::Result;
use crossterm::ExecutableCommand;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};

struct Update<'a, W: Write> {
    out: &'a mut W,
    active: bool,
}

impl<W: Write> Update<'_, W> {
    fn end(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.active) {
            self.out.execute(EndSynchronizedUpdate)?;
        }
        self.out.flush()
    }
}

impl<W: Write> Drop for Update<'_, W> {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

pub(super) fn draw<W: Write>(
    out: &mut W,
    synchronized: bool,
    draw: impl FnOnce(&mut W) -> Result<()>,
) -> Result<()> {
    let mut update = Update {
        out,
        active: synchronized,
    };
    if synchronized {
        update.out.execute(BeginSynchronizedUpdate)?;
    }
    let result = draw(update.out);
    let end = update.end().map_err(Into::into);
    result.and(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_errors_and_panics_end_synchronization() {
        for fail in [false, true] {
            let mut out = Vec::new();
            let result = draw(&mut out, true, |out| {
                out.write_all(b"replacement;retire-old")?;
                if fail {
                    anyhow::bail!("draw failed")
                }
                Ok(())
            });
            assert_eq!(result.is_err(), fail);
            assert_eq!(out, b"\x1b[?2026hreplacement;retire-old\x1b[?2026l");
        }
        let mut out = Vec::new();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = draw(&mut out, true, |_| -> Result<()> { panic!("draw panic") });
        }));
        assert!(panic.is_err());
        assert_eq!(out, b"\x1b[?2026h\x1b[?2026l");
        let mut out = Vec::new();
        draw(&mut out, false, |out| Ok(out.write_all(b"ordinary")?)).expect("draw");
        assert_eq!(out, b"ordinary");
    }
}
