//! Interactive conversion lifecycle: a chooser, one cancellable worker, and
//! atomic installation of a native mode in the originating frame's Tab cycle.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use anyhow::{Context, Result};
use peek_foundation::viewer::modes::{InfoMode, Mode, ModeId, RenderCtx};
use peek_foundation::viewer::ui::prompt::Prompt;
use peek_foundation::viewer::ui::{content_rows, terminal_cols};
use peek_io::InputSource;
use peek_types::types::pdf;
use peek_types::types::transform::{self, CancelToken, Converted, Target};

use super::frame::capture_position;
use super::prompt::PromptKind;
use super::state::ViewerState;
use super::transformed::TransformedMode;

pub(super) struct TransformJob {
    receiver: Receiver<Result<Converted>>,
    cancel: CancelToken,
    frame: u64,
    from: String,
    target: Target,
    cancelled: bool,
}

impl Drop for TransformJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl ViewerState {
    pub(super) fn begin_transform(&mut self) {
        if self.transform_job.is_some() {
            self.flash = Some("conversion is still running; Esc cancels".into());
            return;
        }
        if self.frame().deferred.is_some() {
            self.flash = Some("press Enter to load the document before transforming".into());
            return;
        }
        if matches!(
            self.frame().detected.file_type,
            peek_detect::FileType::Directory
                | peek_detect::FileType::Pdf(_)
                | peek_detect::FileType::Spreadsheet(_)
                | peek_detect::FileType::Presentation(_)
        ) {
            self.flash = Some("transformation is not available for this file type".into());
            return;
        }
        let suggested = transform::suggest(&self.frame().source, &self.frame().detected);
        if let Some(from) = suggested {
            self.choose_transform_target(from.into(), false);
        } else {
            self.choose_transform_source(None);
        }
    }

    pub(super) fn choose_transform_source(&mut self, suggested: Option<&str>) {
        self.prompt = Some((
            Prompt::choices(
                "Transform from",
                transform::SOURCE_FORMATS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                suggested,
            ),
            PromptKind::TransformSource,
        ));
    }

    pub(super) fn confirm_transform_source(&mut self, value: &str) {
        let from = value.trim().to_ascii_lowercase();
        if !transform::SOURCE_FORMATS.contains(&from.as_str()) {
            self.prompt = Some((
                Prompt::choices(
                    "Unknown source; choose format",
                    transform::SOURCE_FORMATS
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    None,
                ),
                PromptKind::TransformSource,
            ));
            return;
        }
        self.choose_transform_target(from, false);
    }

    fn choose_transform_target(&mut self, from: String, invalid: bool) {
        let pdf_available = pdf::package::available();
        let mut choices = vec![
            "Markdown".into(),
            "HTML".into(),
            "Text".into(),
            "Terminal".into(),
        ];
        if pdf_available {
            choices.push("PDF".into());
        }
        let title = format!(
            "{} {from} to{}",
            if invalid {
                "Choose format for"
            } else {
                "Transform"
            },
            if pdf_available {
                " (^R:source format)"
            } else {
                " (^R:source format; PDF unavailable: Pdfium missing)"
            }
        );
        self.prompt = Some((
            Prompt::choices(title, choices, None),
            PromptKind::TransformTarget { from },
        ));
    }

    pub(super) fn confirm_transform_target(&mut self, from: String, value: &str) {
        let Some(target) = Target::parse(value) else {
            self.choose_transform_target(from, true);
            return;
        };
        if target == Target::Pdf && !pdf::package::available() {
            self.choose_transform_target(from, true);
            return;
        }
        let source = self.frame().source.clone();
        let frame = self.frame().identity;
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let worker_from = from.clone();
        let columns = terminal_cols().max(1);
        let (sender, receiver) = mpsc::sync_channel(1);
        match std::thread::Builder::new()
            .name("document-transform".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    transform::convert(&source, &worker_from, target, worker_cancel, columns)
                })
                .unwrap_or_else(|_| Err(anyhow::anyhow!("conversion failed inside Weavon")));
                let _ = sender.send(result);
            }) {
            Ok(_) => {
                self.transform_job = Some(TransformJob {
                    receiver,
                    cancel,
                    frame,
                    from,
                    target,
                    cancelled: false,
                })
            }
            Err(error) => self.flash = Some(format!("cannot start conversion: {error}")),
        }
    }

    pub(super) fn cancel_transform(&mut self) -> bool {
        let Some(job) = &mut self.transform_job else {
            return false;
        };
        job.cancel.cancel();
        job.cancelled = true;
        self.flash = Some("conversion cancelled".into());
        true
    }

    pub(crate) fn transform_timeout(&self) -> Option<Duration> {
        self.transform_job
            .as_ref()
            .map(|_| Duration::from_millis(50))
    }

    pub(crate) fn transform_hint(&self) -> Option<String> {
        self.transform_job.as_ref().map(|job| {
            if job.cancelled {
                "Cancelling conversion…".into()
            } else {
                format!(
                    "Converting {} → {} · Esc:cancel",
                    job.from,
                    job.target.label()
                )
            }
        })
    }

    pub(crate) fn poll_transform(&mut self) -> bool {
        if self.prompt.is_some() {
            return false;
        }
        let Some(job) = &self.transform_job else {
            return false;
        };
        let result = match job.receiver.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("conversion worker stopped")),
            Ok(result) => result,
        };
        let job = self.transform_job.take().expect("job present");
        if job.cancelled || job.frame != self.frame().identity {
            return true;
        }
        let installed =
            result.and_then(|converted| self.install_transformed(converted, &job.from, job.target));
        if let Err(error) = installed {
            self.flash = Some(format!("transform failed: {error:#}"));
        }
        true
    }

    pub(super) fn install_transformed(
        &mut self,
        converted: Converted,
        from: &str,
        target: Target,
    ) -> Result<()> {
        let size = converted.bytes.len();
        let width_note = converted
            .columns
            .map_or(String::new(), |n| format!("; layout at {n} columns"));
        let source = InputSource::memory(converted.bytes, converted.name);
        let detected = if matches!(target, Target::Text | Target::Terminal) {
            peek_detect::Detected {
                file_type: peek_detect::FileType::SourceCode { syntax: None },
                magic_mime: None,
                decompressed_from: None,
            }
        } else {
            peek_detect::detect(&source)?
        };
        let wanted = if matches!(target, Target::Text | Target::Terminal) {
            ModeId::Content
        } else {
            ModeId::Rendered
        };
        let intent = if target == Target::Terminal {
            crate::compose::ComposeIntent::GeneratedTerminal
        } else {
            crate::compose::ComposeIntent::GeneratedNative
        };
        let inner = (self.mode_builder)(&source, &detected, intent)?
            .into_iter()
            .find(|mode| mode.id() == wanted)
            .context("converted document has no native display mode")?;
        let mut info = crate::gather::gather(&source, &detected)?;
        info.warnings.extend(converted.warnings.clone());
        let mut mode = TransformedMode {
            inner,
            source,
            detected,
            info,
            target: target.label(),
        };
        // Validate before replacing a usable transformed view. Native caches retain this work.
        let ctx = RenderCtx {
            graphics: self.screen.capabilities(),
            file_info: &self.frame().file_info,
            theme_name: self.current_theme,
            peek_theme: &self.peek_theme,
            render_opts: self.render_opts,
            term_cols: terminal_cols(),
            term_rows: content_rows(),
        };
        let _ = mode.render_window(&ctx, 0, content_rows())?;
        let frame = self.frame_mut();
        capture_position(frame);
        let index = if let Some(index) = frame.mode_index(ModeId::Transformed) {
            frame.modes[index] = Box::new(mode);
            frame.views[index] = None;
            frame.scroll[index] = 0;
            index
        } else {
            let index = frame
                .modes
                .iter()
                .position(|m| m.is_aux() || m.id() == ModeId::Info)
                .unwrap_or(frame.modes.len());
            frame.modes.insert(index, Box::new(mode));
            frame.views.insert(index, None);
            frame.scroll.insert(index, 0);
            if frame.active >= index {
                frame.active += 1;
            }
            if let Some(last) = &mut frame.last_primary
                && *last >= index
            {
                *last += 1;
            }
            index
        };
        frame
            .file_info
            .warnings
            .retain(|w| !w.starts_with("Transform warning: "));
        frame.file_info.warnings.extend(
            converted
                .warnings
                .into_iter()
                .map(|w| format!("Transform warning: {w}")),
        );
        if let Some(i) = frame.mode_index(ModeId::Info) {
            frame.modes[i] = Box::new(InfoMode::with_notes(vec![format!(
                "Transformation: {from} → {}, {size} bytes; temporary view{width_note}",
                target.label()
            )]));
            frame.views[i] = None;
        }
        peek_foundation::viewer::refresh_help(&mut frame.modes);
        if let Some(i) = frame.mode_index(ModeId::Help) {
            frame.views[i] = None;
        }
        self.set_active(index);
        self.screen.invalidate();
        self.flash = Some(format!("converted to {}", target.label()));
        Ok(())
    }
}
