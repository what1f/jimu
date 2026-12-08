use ratatui::style::Modifier;
use ratatui::text::{Line, Span, Text};

use super::TOOL_HEADER_RANGE;
use crate::engine::render::wrapping::word_wrap_lines_with_joiners;
use crate::engine::theme::Theme;
use crate::ui::scrollback::appearance::AppearanceConfig;
use crate::ui::scrollback::appearance::ExecuteHeaderStyle;
use crate::ui::scrollback::block::BlockContent;
use crate::ui::scrollback::types::{
    AccentStyle, BlockBackground, BlockContext, BlockLine, BlockOutput, DisplayMode, Selectable,
};

const EXECUTE_STDOUT_RANGE_BASE: u16 = 1;

/// Execute tool call: runs a shell command.
#[derive(Debug, Clone)]
pub struct ExecuteToolCallBlock {
    /// Full command that was run (the source of truth for search, copy_meta, and export).
    pub command: String,
    /// Error message if the command failed (None means success).
    pub error: Option<String>,
    /// Optional description of what the command does.
    pub description: Option<String>,
    /// The terminal output. Streamed incrementally.
    pub output: Option<String>,
    /// When the tool started running.
    pub started_at: Option<std::time::Instant>,
    /// Elapsed time in ms after completion.
    pub elapsed_ms: Option<i64>,
    /// Whether this is a user-initiated bash-mode (`!`) command.
    /// Streams as a truncated live tail, expands to full output on finish.
    pub bash_mode: bool,
    /// Peeled display form for the header; `command` stays the full source of truth.
    pub header_display: Option<String>,
    /// Actual tool name (e.g. `exec_command`, `write_stdin`) preserved for `ToolRowView`.
    pub tool_name: Option<String>,
}
impl ExecuteToolCallBlock {
    /// Create a new execute block. Pre-completed blocks never get timing; they show `"-"`.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            error: None,
            description: None,
            output: None,
            started_at: None,
            elapsed_ms: None,
            bash_mode: false,
            header_display: None,
            tool_name: None,
        }
    }

    /// Set error (marks as failed).
    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }

    /// Set description.
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set output.
    pub fn with_output(mut self, output: impl Into<String>) -> Self {
        self.output = Some(output.into());
        self
    }

    /// Push streaming output chunk.
    pub fn push_output(&mut self, chunk: &str) {
        match &mut self.output {
            Some(o) => o.push_str(chunk),
            None => self.output = Some(chunk.to_string()),
        }
    }

    /// Finalize elapsed time from `started_at`.
    ///
    /// Idempotent: no-op if `started_at` is `None` (pre-completed block) or if `elapsed_ms` is already set (already finalized).
    pub fn finish(&mut self) {
        if self.elapsed_ms.is_some() {
            return;
        }
        if let Some(start) = self.started_at {
            self.elapsed_ms = Some(start.elapsed().as_millis() as i64);
        }
    }

    /// Set error (mutable); compute elapsed time if not already set.
    pub fn set_error(&mut self, error: Option<String>) {
        if self.elapsed_ms.is_none()
            && let Some(start) = self.started_at
        {
            self.elapsed_ms = Some(start.elapsed().as_millis() as i64);
        }
        self.error = error;
    }

    /// Check if successful (no error).
    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }

    /// Get elapsed time in ms. Returns current elapsed if still running, or stored value if finished.
    pub fn elapsed_ms(&self) -> Option<i64> {
        match self.elapsed_ms {
            Some(ms) => Some(ms),
            None => self
                .started_at
                .map(|start| start.elapsed().as_millis() as i64),
        }
    }

    /// Get copyable text for this block (stdout output).
    ///
    /// Returns the output string if available, or empty string if no output.
    pub fn copy_text(&self) -> String {
        self.output
            .as_deref()
            .map(crate::engine::render::terminal_output::render_terminal_plain)
            .unwrap_or_default()
    }

    /// Display form of the command for the header (may peel `cd &&` prefix).
    /// Preserves physical newlines so soft-wrap / copy can keep line structure.
    /// Callers that need a single ratatui line must flatten themselves.
    fn command_display(&self) -> &str {
        self.header_display.as_deref().unwrap_or(&self.command)
    }

    /// Non-empty description for the header title, if the model supplied one.
    /// When `strip_run_prefix` is true (Label style already has a bold `Run ` prefix), a leading `Run` / `Running` on the description is dropped.
    /// This keeps `Run Run the tests` from ever rendering.
    fn description_display(&self, strip_run_prefix: bool) -> Option<String> {
        self.description.as_ref().and_then(|d| {
            let trimmed = d.trim();
            if trimmed.is_empty() {
                return None;
            }
            // Collapse newlines so the title stays one logical line (`wrap_header_hanging` may still soft-wrap for width)
            let mut text = trimmed.replace('\n', " ");
            if strip_run_prefix {
                text = strip_leading_run_word(&text);
                if text.is_empty() {
                    return None;
                }
            }
            Some(text)
        })
    }

    /// `$ command` line (shell prompt style). Sole header when there is no description. secondary line when there is
    /// one. Flattens newlines for single-line layouts (collapsed truncate). Expanded rendering uses soft-wrap via
    /// [`Self::push_shell_command_soft_wrap`].
    fn shell_command_line(&self, theme: &Theme, muted_command: bool) -> Line<'static> {
        let command = self.command_display().replace('\n', " ");
        let command = if command.trim().is_empty() {
            "\u{2026}".to_string()
        } else {
            command
        };
        let command_spans: Vec<Span<'static>> = if muted_command || command == "\u{2026}" {
            vec![Span::styled(command, theme.muted())]
        } else {
            crate::ui::scrollback::command::highlight_bash_command(&command)
        };
        // `$` uses gray_dim: dimmer than muted, no bold
        let mut spans = vec![Span::styled("$ ", theme.dim())];
        spans.extend(command_spans);
        Line::from(spans)
    }

    /// Prefix spans for a soft-wrapped command header (`$ ` or `Run [(user) ]`).
    ///
    /// Returns `(prefix_spans, hang_width)`; hang is the display width of the first-row prefix so continuations indent under the command body.
    fn command_header_prefix(
        &self,
        theme: &Theme,
        header_style: ExecuteHeaderStyle,
        muted_command: bool,
    ) -> (Vec<Span<'static>>, usize) {
        use unicode_width::UnicodeWidthStr;
        match header_style {
            ExecuteHeaderStyle::Shell => {
                let prefix = "$ ";
                (
                    vec![Span::styled(prefix.to_string(), theme.dim())],
                    UnicodeWidthStr::width(prefix),
                )
            }
            ExecuteHeaderStyle::Label => {
                let label_style = if muted_command {
                    theme.muted().add_modifier(Modifier::BOLD)
                } else {
                    theme.primary().add_modifier(Modifier::BOLD)
                };
                let mut spans = vec![Span::styled("Run ".to_string(), label_style)];
                let mut hang = UnicodeWidthStr::width("Run ");
                if self.bash_mode {
                    spans.push(Span::styled("(user) ".to_string(), theme.muted()));
                    hang += UnicodeWidthStr::width("(user) ");
                }
                (spans, hang)
            }
        }
    }

    /// Multi-line command header using permission-panel soft-wrap (operators and quotes).
    ///
    /// Used for both Shell (`$ command`) and Label (`Run [(user) ]command`) so physical newlines / `\` continuations match the permission overlay.
    fn push_command_soft_wrap(
        &self,
        lines: &mut Vec<BlockLine>,
        theme: &Theme,
        header_style: ExecuteHeaderStyle,
        muted_command: bool,
        width: usize,
        extra_indent: usize,
    ) {
        let command = self.command_display();
        let command = if command.trim().is_empty() {
            "\u{2026}"
        } else {
            command
        };
        let (prefix_spans, prefix_w) =
            self.command_header_prefix(theme, header_style, muted_command);
        let prefix_span_count = prefix_spans.len();
        let hang = extra_indent.saturating_add(prefix_w);
        let cmd_width = width.saturating_sub(hang).max(1);

        let cmd_rows: Vec<Line<'static>> = if muted_command || command == "\u{2026}" {
            let style = theme.muted();
            let flat = command.replace('\n', " ");
            let line = Line::from(Span::styled(flat, style));
            crate::engine::render::wrapping::word_wrap_lines(std::iter::once(line), cmd_width)
        } else {
            crate::ui::scrollback::command::render_bash_command_display_lines(command, cmd_width)
        };

        let hang_indent: String = " ".repeat(hang);
        if cmd_rows.is_empty() {
            lines.push(BlockLine {
                selectable: Selectable::None,
                selection_range: Some(TOOL_HEADER_RANGE),
                content: Line::from(prefix_spans),
                ..Default::default()
            });
            return;
        }
        for (i, row) in cmd_rows.into_iter().enumerate() {
            let mut spans = if i == 0 {
                prefix_spans.clone()
            } else {
                vec![Span::raw(hang_indent.clone())]
            };
            spans.extend(row.spans);
            let total = spans.len();
            let select_start = if i == 0 {
                prefix_span_count.min(total)
            } else {
                0
            };
            lines.push(BlockLine {
                selectable: Selectable::Spans(select_start..total),
                selection_range: Some(TOOL_HEADER_RANGE),
                // Preserve physical/soft-wrap structure as newlines when copying.
                joiner: if i == 0 { None } else { Some("\n".to_string()) },
                content: Line::from(spans),
                ..Default::default()
            });
        }
    }

    /// Primary title line for Label style: `Run [(user) ]<description|command>`.
    ///
    /// When `title` is empty (eager placeholder before `raw_input.command` arrives), renders `Run …` so we never flash an internal tool id.
    fn label_title_line(
        &self,
        theme: &Theme,
        muted_command: bool,
        title: &str,
        highlight_as_command: bool,
    ) -> Line<'static> {
        let label_style = if muted_command {
            theme.muted().add_modifier(Modifier::BOLD)
        } else {
            theme.primary().add_modifier(Modifier::BOLD)
        };
        let mut spans = vec![Span::styled("Run ", label_style)];
        if self.bash_mode {
            // Same style as session event messages (e.g. "Worked for 2.3s")
            spans.push(Span::styled("(user) ", theme.muted()));
        }
        // Single ratatui Line: never pass raw newlines (callers that need multi-line command display use `push_command_soft_wrap`)
        let title_owned;
        let title = if title.trim().is_empty() {
            "\u{2026}" // …
        } else if title.contains('\n') {
            title_owned = title.replace('\n', " ");
            title_owned.as_str()
        } else {
            title
        };
        if highlight_as_command && !muted_command && title != "\u{2026}" {
            spans.extend(crate::ui::scrollback::command::highlight_bash_command(
                title,
            ));
        } else if muted_command {
            spans.push(Span::styled(title.to_string(), theme.muted()));
        } else {
            // Description (or loading ellipsis): plain primary text.
            spans.push(Span::styled(title.to_string(), theme.primary()));
        }
        Line::from(spans)
    }

    /// Description-first when a description exists; collapsed mode omits the command line for density.
    /// When `muted`, command/description body uses muted gray. Prefix spans (`Run `, `(user) `, `$ `) are not selectable.
    fn header_lines(
        &self,
        theme: &Theme,
        header_style: ExecuteHeaderStyle,
        muted_command: bool,
        include_command: bool,
    ) -> Vec<(Line<'static>, usize)> {
        let strip_run = matches!(header_style, ExecuteHeaderStyle::Label);
        match self.description_display(strip_run) {
            Some(desc) => {
                let title = match header_style {
                    ExecuteHeaderStyle::Label => {
                        let prefix_spans = if self.bash_mode { 2 } else { 1 };
                        (
                            self.label_title_line(theme, muted_command, &desc, false),
                            prefix_spans,
                        )
                    }
                    ExecuteHeaderStyle::Shell => {
                        // Description as plain title (no `$`); command follows when included.
                        let style = if muted_command {
                            theme.muted()
                        } else {
                            theme.primary()
                        };
                        (Line::from(Span::styled(desc, style)), 0)
                    }
                };
                if include_command {
                    let cmd = (self.shell_command_line(theme, muted_command), 1);
                    vec![title, cmd]
                } else {
                    vec![title]
                }
            }
            None => {
                // No description: single-line header (callers that soft-wrap the command as title use `push_command_soft_wrap` instead)
                // Flatten newlines; raw `\n` is invalid inside one ratatui Line
                let line = match header_style {
                    ExecuteHeaderStyle::Shell => self.shell_command_line(theme, muted_command),
                    ExecuteHeaderStyle::Label => {
                        let flat = self.command_display().replace('\n', " ");
                        self.label_title_line(theme, muted_command, &flat, true)
                    }
                };
                let prefix_spans = match header_style {
                    ExecuteHeaderStyle::Shell => 1,
                    ExecuteHeaderStyle::Label => {
                        if self.bash_mode {
                            2
                        } else {
                            1
                        }
                    }
                };
                vec![(line, prefix_spans)]
            }
        }
    }

    /// `include_command` is false in collapsed mode so a description title alone is shown without the command line.
    /// `width` must already be the block content width (bullet accounted for). Do not also pass bullet width as
    /// `extra_indent`. hang is only for the `$` / `Run` prefix.
    #[allow(clippy::too_many_arguments)]
    fn push_header_lines(
        &self,
        lines: &mut Vec<BlockLine>,
        theme: &Theme,
        header_style: ExecuteHeaderStyle,
        muted_command: bool,
        width: usize,
        extra_indent: usize,
        truncate_to_width: bool,
        include_command: bool,
    ) {
        let strip_run = matches!(header_style, ExecuteHeaderStyle::Label);
        // Expanded/truncated: command-as-title soft-wrap (Shell and Label)
        if !truncate_to_width && include_command && self.description_display(strip_run).is_none() {
            self.push_command_soft_wrap(
                lines,
                theme,
                header_style,
                muted_command,
                width,
                extra_indent,
            );
            return;
        }
        // Description title (word-wrap) then soft-wrapped `$ command` (both styles).
        if !truncate_to_width && include_command && self.description_display(strip_run).is_some() {
            let headers = self.header_lines(theme, header_style, muted_command, false);
            for (line, prefix_spans) in headers {
                let wrapped =
                    crate::engine::render::wrapping::wrap_header_hanging(line, width, extra_indent);
                for (i, wrapped_line) in wrapped.into_iter().enumerate() {
                    let total = wrapped_line.spans.len();
                    let start = if i == 0 { prefix_spans.min(total) } else { 0 };
                    lines.push(BlockLine {
                        selectable: Selectable::Spans(start..total),
                        selection_range: Some(TOOL_HEADER_RANGE),
                        joiner: if i == 0 { None } else { Some(" ".to_string()) },
                        content: wrapped_line,
                        ..Default::default()
                    });
                }
            }
            // Secondary command line is always shell-style (`$ …`).
            self.push_command_soft_wrap(
                lines,
                theme,
                ExecuteHeaderStyle::Shell,
                muted_command,
                width,
                extra_indent,
            );
            return;
        }

        let headers = self.header_lines(theme, header_style, muted_command, include_command);
        for (line, prefix_spans) in headers {
            if truncate_to_width {
                let line = crate::engine::render::line_utils::truncate_line(line, width);
                let total = line.spans.len();
                let start = prefix_spans.min(total);
                lines.push(BlockLine {
                    selectable: Selectable::Spans(start..total),
                    selection_range: Some(TOOL_HEADER_RANGE),
                    content: line,
                    ..Default::default()
                });
            } else {
                let wrapped =
                    crate::engine::render::wrapping::wrap_header_hanging(line, width, extra_indent);
                for (i, wrapped_line) in wrapped.into_iter().enumerate() {
                    let total = wrapped_line.spans.len();
                    // Only the first wrapped segment of each logical header line has the prefix (`Run ` / `$ `); continuations are fully selectable
                    let start = if i == 0 { prefix_spans.min(total) } else { 0 };
                    lines.push(BlockLine {
                        selectable: Selectable::Spans(start..total),
                        selection_range: Some(TOOL_HEADER_RANGE),
                        joiner: if i == 0 { None } else { Some(" ".to_string()) },
                        content: wrapped_line,
                        ..Default::default()
                    });
                }
            }
        }
    }

    /// Render with optional truncation.
    /// If `truncate` is Some((first, last)), shows first N lines, ellipsis, last M lines.
    /// If `truncate` is None, shows all output lines.
    fn render_with_truncation(
        &self,
        theme: &Theme,
        width: usize,
        truncate: Option<(usize, usize)>,
        header_style: ExecuteHeaderStyle,
        extra_indent: usize,
        result_pad: usize,
    ) -> BlockOutput {
        let mut lines: Vec<BlockLine> = Vec::new();
        self.push_header_lines(
            &mut lines,
            theme,
            header_style,
            false,
            width,
            extra_indent,
            false,
            true, // include $ command when expanded/truncated
        );

        if self.output.is_none()
            && let Some(error) = &self.error
            && !error.is_empty()
        {
            lines.push(BlockLine::separator(Line::from("")));
            let error_style = ratatui::style::Style::default().fg(theme.accent_error);
            let err_pad = " ".repeat(result_pad);
            for line in error.lines() {
                lines.push(BlockLine::separator(Line::from(Span::styled(
                    format!("{err_pad}{line}"),
                    error_style,
                ))));
            }
        }

        if let Some(output) = &self.output
            && !output.is_empty()
        {
            lines.push(BlockLine::separator(Line::from("")));

            let wrap_width = width.saturating_sub(2 + result_pad).max(20);
            let pad = " ".repeat(result_pad);
            let apply_pad = |mut line: BlockLine| -> BlockLine {
                if result_pad == 0 {
                    return line;
                }
                line.content.spans.insert(0, Span::raw(pad.clone()));
                crate::ui::scrollback::types::shift_selection_metadata_for_prefix(&mut line, 1);
                line
            };

            // Fast head+tail path for Truncated mode: avoid running full VTE `TermSink`
            // (~24 B/char) and word-wrapping over thousands of hidden middle lines.
            if let Some((first, last)) = truncate
                && let Some(fast_lines) = try_render_truncated_fast(
                    output,
                    theme.primary(),
                    theme.muted(),
                    theme.bg_dark,
                    wrap_width,
                    first,
                    last,
                    &apply_pad,
                )
            {
                lines.extend(fast_lines);
                return BlockOutput { lines };
            }

            // Default foreground for the output body
            // Under the terminal-native (minimal) palette, muted used to collapse to ANSI bright black and washed out on many dark profiles
            // Content must track the terminal's default fg (`primary` / Reset); labels / chrome stay on `muted`/`dim`
            let styled_lines: Vec<Line<'static>> =
                crate::engine::render::terminal_output::render_terminal_lines(
                    output,
                    theme.primary(),
                )
                .into_iter()
                .map(|rl| rl.line)
                .collect();

            let (wrapped, joiners) = word_wrap_lines_with_joiners(styled_lines, wrap_width);
            let total = wrapped.len();

            // Apply truncation if specified and content exceeds limits
            if let Some((first, last)) = truncate {
                let threshold = first + last;
                if total > threshold {
                    // First N lines: stdout range base
                    for (wrapped_line, joiner) in wrapped.iter().zip(joiners.iter()).take(first) {
                        lines.push(apply_pad(
                            BlockLine::styled(wrapped_line.clone())
                                .with_panel_background(theme.bg_dark)
                                .with_selection_range(Some(EXECUTE_STDOUT_RANGE_BASE))
                                .with_joiner(joiner.clone()),
                        ));
                    }
                    let hidden = total - threshold;
                    lines.push(apply_pad(
                        BlockLine::separator(Line::from(Span::styled(
                            format!("\u{2026} +{hidden} lines"),
                            theme.muted(),
                        )))
                        .with_panel_background(theme.bg_dark),
                    ));
                    // Last M lines: range base + 1 (distinct from first chunk)
                    for (wrapped_line, joiner) in
                        wrapped.iter().zip(joiners.iter()).skip(total - last)
                    {
                        lines.push(apply_pad(
                            BlockLine::styled(wrapped_line.clone())
                                .with_panel_background(theme.bg_dark)
                                .with_selection_range(Some(EXECUTE_STDOUT_RANGE_BASE + 1))
                                .with_joiner(joiner.clone()),
                        ));
                    }
                } else {
                    // Content fits, show all with same range
                    for (wrapped_line, joiner) in wrapped.into_iter().zip(joiners) {
                        lines.push(apply_pad(
                            BlockLine::styled(wrapped_line)
                                .with_panel_background(theme.bg_dark)
                                .with_selection_range(Some(EXECUTE_STDOUT_RANGE_BASE))
                                .with_joiner(joiner),
                        ));
                    }
                }
            } else {
                // No truncation, show all with same range
                for (wrapped_line, joiner) in wrapped.into_iter().zip(joiners) {
                    lines.push(apply_pad(
                        BlockLine::styled(wrapped_line)
                            .with_panel_background(theme.bg_dark)
                            .with_selection_range(Some(EXECUTE_STDOUT_RANGE_BASE))
                            .with_joiner(joiner),
                    ));
                }
            }
        }

        BlockOutput { lines }
    }
}

/// Returns `true` if `output` contains carriage returns, backspaces, or non-SGR CSI cursor/erase
/// sequences that can rewrite previous lines (requiring full VTE emulation).
fn has_cursor_rewriting_controls(output: &str) -> bool {
    let bytes = output.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' | 0x08 | 0x0b | 0x0c => return true,
            0x1b => {
                if bytes.get(i + 1) == Some(&b'[') {
                    i += 2;
                    while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                        i += 1;
                    }
                    // SGR ends with `m`; any other CSI final byte moves/erases screen state.
                    if bytes.get(i) != Some(&b'm') {
                        return true;
                    }
                } else {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Zero-alloc wrapped row count estimate for a single line containing optional ANSI SGR escapes.
fn wrapped_rows_for_sgr_line(line: &str, wrap_width: usize) -> usize {
    use unicode_width::UnicodeWidthChar;
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut col = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'm' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let b = bytes[i];
        if b < 0x80 {
            if b == b'\t' {
                col = (col / 8 + 1) * 8;
            } else {
                col += 1;
            }
            i += 1;
        } else if let Some(ch) = line[i..].chars().next() {
            col += ch.width().unwrap_or(0);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if col == 0 {
        1
    } else {
        col.div_ceil(wrap_width.max(1))
    }
}

/// Render ONLY head `first` + tail `last` lines through `TermSink` and `word_wrap` when output
/// clearly exceeds truncation limits and has no cursor-rewriting controls.
#[allow(clippy::too_many_arguments)]
fn try_render_truncated_fast(
    output: &str,
    primary: ratatui::style::Style,
    muted: ratatui::style::Style,
    bg_dark: ratatui::style::Color,
    wrap_width: usize,
    first: usize,
    last: usize,
    apply_pad: &impl Fn(BlockLine) -> BlockLine,
) -> Option<Vec<BlockLine>> {
    let threshold = first + last;
    if threshold == 0 {
        return None;
    }
    // Strip a single trailing newline to mirror `TermSink::finish`.
    let trimmed = output.strip_suffix('\n').unwrap_or(output);
    let raw_lines: Vec<&str> = trimmed.split('\n').collect();
    if raw_lines.len() <= threshold + 4 {
        return None;
    }
    if has_cursor_rewriting_controls(trimmed) {
        return None;
    }

    // Take `first` raw head lines and `last` raw tail lines (since wrapping only increases line
    // count, these always contain at least `first` wrapped head rows and `last` wrapped tail rows).
    let head_raw = raw_lines[..first].join("\n");
    let head_styled: Vec<Line<'static>> =
        crate::engine::render::terminal_output::render_terminal_lines(&head_raw, primary)
            .into_iter()
            .map(|rl| rl.line)
            .collect();
    let (head_wrapped, head_joiners) = word_wrap_lines_with_joiners(head_styled, wrap_width);

    let tail_start_idx = raw_lines.len() - last;
    let tail_raw = raw_lines[tail_start_idx..].join("\n");
    let tail_styled: Vec<Line<'static>> =
        crate::engine::render::terminal_output::render_terminal_lines(&tail_raw, primary)
            .into_iter()
            .map(|rl| rl.line)
            .collect();
    let (tail_wrapped, tail_joiners) = word_wrap_lines_with_joiners(tail_styled, wrap_width);

    let middle_rows: usize = raw_lines[first..tail_start_idx]
        .iter()
        .map(|l| wrapped_rows_for_sgr_line(l, wrap_width))
        .sum();
    let total = head_wrapped.len() + middle_rows + tail_wrapped.len();
    if total <= threshold {
        return None;
    }

    let mut out = Vec::with_capacity(threshold + 1);
    for (wrapped_line, joiner) in head_wrapped.into_iter().zip(head_joiners).take(first) {
        out.push(apply_pad(
            BlockLine::styled(wrapped_line)
                .with_panel_background(bg_dark)
                .with_selection_range(Some(EXECUTE_STDOUT_RANGE_BASE))
                .with_joiner(joiner),
        ));
    }
    let hidden = total - threshold;
    out.push(apply_pad(
        BlockLine::separator(Line::from(Span::styled(
            format!("\u{2026} +{hidden} lines"),
            muted,
        )))
        .with_panel_background(bg_dark),
    ));
    let tail_skip = tail_wrapped.len().saturating_sub(last);
    for (wrapped_line, joiner) in tail_wrapped.into_iter().zip(tail_joiners).skip(tail_skip) {
        out.push(apply_pad(
            BlockLine::styled(wrapped_line)
                .with_panel_background(bg_dark)
                .with_selection_range(Some(EXECUTE_STDOUT_RANGE_BASE + 1))
                .with_joiner(joiner),
        ));
    }
    Some(out)
}

/// Drop a leading `Run` / `Running` word (case-insensitive) plus following whitespace so Label headers do not read `Run Run the tests`.
fn strip_leading_run_word(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let rest = if let Some(rest) = lower.strip_prefix("running") {
        rest
    } else if let Some(rest) = lower.strip_prefix("run") {
        rest
    } else {
        return s.to_string();
    };
    // Require a word boundary after Run/Running (space or end).
    if rest.is_empty() {
        return String::new();
    }
    if !rest.starts_with(|c: char| c.is_whitespace()) {
        return s.to_string();
    }
    // Map back to original casing via byte length of the prefix consumed (`to_ascii_lowercase` preserves length for ASCII prefixes)
    let prefix_len = s.len() - rest.len();
    s.get(prefix_len..)
        .map(|rest| rest.trim_start().to_string())
        .unwrap_or_else(|| s.to_string())
}

impl BlockContent for ExecuteToolCallBlock {
    fn output(&self, ctx: &BlockContext) -> BlockOutput {
        let theme = Theme::current();
        let config = &ctx.appearance.scrollback.blocks.execute;
        let header_style = config.header_style;

        // Content width already nets out the bullet; hang indent is only for `$` / `Run` prefix (adding the bullet again would double-count it)
        let content_width = ctx.content_width();
        // Minimal drops the accent gutter; pad results by `$ ` so they line up with the command.
        let result_pad = if ctx.appearance.scrollback.blocks.thinking.rail_under_bullet {
            2
        } else {
            0
        };

        match ctx.mode {
            DisplayMode::Collapsed => {
                let muted = ctx.mute_when_collapsed(config.muted_command_collapsed);
                let mut lines = Vec::new();
                // Collapsed: description title only (no `$ command`) for density; without description, still show the single-line command header
                self.push_header_lines(
                    &mut lines,
                    &theme,
                    header_style,
                    muted,
                    content_width,
                    0,
                    true,
                    false, // hide command when description is the title
                );
                BlockOutput { lines }
            }
            DisplayMode::Truncated => self.render_with_truncation(
                &theme,
                content_width,
                Some((config.first_lines as usize, config.last_lines as usize)),
                header_style,
                0,
                result_pad,
            ),
            DisplayMode::Expanded => self.render_with_truncation(
                &theme,
                content_width,
                None,
                header_style,
                0,
                result_pad,
            ),
        }
    }

    fn accent(&self, ctx: &BlockContext) -> Option<AccentStyle> {
        if !ctx.appearance.scrollback.blocks.execute.accent_enabled {
            return None;
        }
        let theme = Theme::current();
        if self.error.is_some() {
            Some(AccentStyle::static_color(theme.accent_error))
        } else if ctx.is_running {
            Some(AccentStyle::animated(
                ctx.appearance.scrollback.blocks.execute.running_accent,
            ))
        } else {
            Some(AccentStyle::static_color(theme.accent_success))
        }
    }

    fn has_vpad_for(&self, _appearance: &AppearanceConfig) -> bool {
        false
    }

    fn background(&self, _ctx: &BlockContext) -> BlockBackground {
        BlockBackground::None
    }

    fn has_raw_mode(&self) -> bool {
        false
    }

    fn is_foldable(&self) -> bool {
        // Collapsed with a description hides `$ command`; expand reveals it (and output/error when present)
        // A bare "Run"/"Running" description strips to empty under Label-style stripping
        // Its collapsed and expanded headers are then identical, so it must not claim a fold
        self.description_display(true).is_some() || self.output.is_some() || self.error.is_some()
    }

    /// Minimum fold mode used by collapse and the running expand chevron. Agent tools default to Collapsed (title
    /// only), no auto-expand. When finished, Collapsed is always the true minimum (user can fold to title-only).
    fn collapse_mode(&self, is_running: bool) -> DisplayMode {
        if self.bash_mode && is_running {
            DisplayMode::Truncated
        } else {
            DisplayMode::Collapsed
        }
    }

    /// Agent tools start Collapsed (no auto-expand of stdout). User `!` bash defaults to Truncated so a kind-upgrade or
    /// first materialize lands Truncated. `finish_running` then expands because the mode is not Collapsed. Same-kind
    /// completion preserves Truncated rather than resetting.
    fn default_display_mode(&self) -> DisplayMode {
        if self.bash_mode {
            DisplayMode::Truncated
        } else {
            DisplayMode::Collapsed
        }
    }

    fn finished_display_mode(&self) -> Option<DisplayMode> {
        if self.bash_mode {
            // Interactive bash: full output on finish, like a terminal; the streaming preview would silently drop the middle lines
            Some(DisplayMode::Expanded)
        } else {
            // Agent tools: do **not** force a mode on finish.
            // - Never auto-expanded at start (default Collapsed).
            // - If the user manually expanded while running, keep that mode (no snap-shut). If they left it collapsed, it stays collapsed.
            None
        }
    }

    fn preamble(&self, ctx: &BlockContext) -> Option<Text<'static>> {
        let theme = Theme::current();
        let header_style = ctx.appearance.scrollback.blocks.execute.header_style;

        // `header_lines` flattens `\n` to spaces, which smashes multi-line commands into one run-on row in the block viewer
        // The viewer draws no bullet, so `ctx.width` (not `content_width()`) is the row width
        let mut header_rows = Vec::new();
        self.push_header_lines(
            &mut header_rows,
            &theme,
            header_style,
            /*muted_command*/ false,
            ctx.width as usize,
            /*extra_indent*/ 0,
            /*truncate_to_width*/ false,
            /*include_command*/ true,
        );
        let mut lines: Vec<Line<'static>> =
            header_rows.into_iter().map(|row| row.content).collect();

        if self.output.is_none()
            && let Some(error) = &self.error
            && !error.is_empty()
        {
            lines.push(Line::from(""));
            let error_style = ratatui::style::Style::default().fg(theme.accent_error);
            for line in error.lines() {
                lines.push(Line::from(Span::styled(line.to_string(), error_style)));
            }
        }

        Some(Text::from(lines))
    }
}
