//! A generated document in the original frame's Tab cycle. All display and input
//! behavior belongs to its native mode; source coordinates stay private here.

use std::time::Duration;

use anyhow::Result;
use peek_detect::Detected;
use peek_foundation::info::FileInfo;
use peek_foundation::output::PrintOutput;
use peek_foundation::viewer::modes::{
    DescendFrame, ExtractTarget, Handled, Mode, ModeId, ParentNav, Position, RenderCtx, Window,
};
use peek_foundation::viewer::search::{SearchQuery, SearchTarget};
use peek_foundation::viewer::ui::{Action, HelpEntry};
use peek_io::InputSource;
use peek_theme::PeekTheme;
use syntect::highlighting::Color;

pub(super) struct TransformedMode {
    pub inner: Box<dyn Mode>,
    pub source: InputSource,
    pub detected: Detected,
    pub info: FileInfo,
    pub target: &'static str,
}

impl Mode for TransformedMode {
    fn id(&self) -> ModeId {
        ModeId::Transformed
    }
    fn label(&self) -> &str {
        "Transformed"
    }
    fn source_context(&self) -> Option<(&InputSource, &Detected)> {
        Some((&self.source, &self.detected))
    }
    fn render_window(&mut self, ctx: &RenderCtx, scroll: usize, rows: usize) -> Result<Window> {
        let context = RenderCtx {
            graphics: ctx.graphics,
            file_info: &self.info,
            theme_name: ctx.theme_name,
            peek_theme: ctx.peek_theme,
            render_opts: ctx.render_opts,
            term_cols: ctx.term_cols,
            term_rows: ctx.term_rows,
        };
        self.inner.render_window(&context, scroll, rows)
    }
    fn render_to_pipe(&mut self, ctx: &RenderCtx, out: &mut PrintOutput) -> Result<()> {
        let context = RenderCtx {
            graphics: ctx.graphics,
            file_info: &self.info,
            theme_name: ctx.theme_name,
            peek_theme: ctx.peek_theme,
            render_opts: ctx.render_opts,
            term_cols: ctx.term_cols,
            term_rows: ctx.term_rows,
        };
        self.inner.render_to_pipe(&context, out)
    }
    fn total_lines(&self) -> Option<usize> {
        self.inner.total_lines()
    }
    fn owns_scroll(&self) -> bool {
        self.inner.owns_scroll()
    }
    fn scroll(&mut self, action: Action) -> bool {
        self.inner.scroll(action)
    }
    fn rerender_on_resize(&self) -> bool {
        self.inner.rerender_on_resize()
    }
    fn on_resize(&mut self, cols: usize, rows: usize) {
        self.inner.on_resize(cols, rows);
    }
    fn status_segments(&self, theme: &PeekTheme) -> Vec<(String, Color)> {
        let mut segments = vec![(self.target.to_string(), theme.accent)];
        segments.extend(self.inner.status_segments(theme));
        segments
    }
    fn status_hints(&self, has_return: bool) -> Vec<&'static str> {
        self.inner.status_hints(has_return)
    }
    fn extra_actions(&self) -> &'static [HelpEntry] {
        self.inner.extra_actions()
    }
    fn help_entries(&self) -> Vec<HelpEntry> {
        self.inner.help_entries()
    }
    fn handle(&mut self, action: Action) -> Handled {
        self.inner.handle(action)
    }
    fn next_tick(&self) -> Option<Duration> {
        self.inner.next_tick()
    }
    fn tick(&mut self) -> bool {
        self.inner.tick()
    }
    // Deliberately do not participate in the original frame's position domain.
    fn tracks_position(&self) -> bool {
        false
    }
    fn position(&self) -> Position {
        self.inner.position()
    }
    fn set_position(&mut self, pos: Position, _: &InputSource) {
        self.inner.set_position(pos, &self.source);
    }
    fn jump_position(&mut self, pos: Position, _: &InputSource) {
        self.inner.jump_position(pos, &self.source);
    }
    fn take_warnings(&mut self) -> Vec<String> {
        self.inner
            .take_warnings()
            .into_iter()
            .map(|warning| format!("Transform warning: {warning}"))
            .collect()
    }
    fn extract_target(&self) -> Option<ExtractTarget> {
        self.inner.extract_target()
    }
    fn selected_extract_size(&self) -> Option<u64> {
        self.inner.selected_extract_size()
    }
    fn build_descend_frame(&mut self) -> Option<Result<DescendFrame>> {
        self.inner.build_descend_frame()
    }
    fn select_jump(&self) -> Option<(ModeId, Position)> {
        self.inner
            .select_jump()
            .map(|(_, pos)| (ModeId::Transformed, pos))
    }
    fn set_search(&mut self, query: Option<&SearchQuery>) -> SearchTarget {
        self.inner.set_search(query)
    }
    fn parent_nav(&mut self) -> ParentNav {
        self.inner.parent_nav()
    }
    fn select_entry(&mut self, name: &str) {
        self.inner.select_entry(name);
    }
}
