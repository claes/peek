//! Opt-in development timings for the PDF rendering pipeline. The
//! benchmark harness captures stderr separately from the terminal.

use std::sync::OnceLock;
use std::time::Instant;

pub struct PdfTimer {
    stage: &'static str,
    started: Option<Instant>,
}

impl PdfTimer {
    pub fn start(stage: &'static str) -> Self {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        let enabled = cfg!(debug_assertions)
            && *ENABLED.get_or_init(|| std::env::var_os("PEEK_PDF_PROFILE").is_some());
        Self {
            stage,
            started: enabled.then(Instant::now),
        }
    }
}

impl Drop for PdfTimer {
    fn drop(&mut self) {
        if let Some(started) = self.started {
            eprintln!(
                "PEEK_PDF_TIMING {} {:.3}",
                self.stage,
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}
