use crate::{
    engine::diff::{DiffHunk, diff_hunks_from_strings, extract_edit_hunks},
    harness::{
        HistoryMessage, NoticeLevel, SubagentStatus, ToolOutput, ToolRendererRegistry, TuiEvent,
    },
    ui::scrollback::{
        EntryId, RenderBlock, ScrollbackEntry, ScrollbackState, ToolBlockData, ToolCallBlock,
        blocks::{SessionEvent, SubagentBlock, SubagentBlockKind, tool::*},
    },
};
use serde_json::Value;
use std::{collections::HashMap, time::Duration};

/// Drop complete leading blank lines (spaces/tabs followed by `\n`) while preserving
/// indentation on the first non-empty line.
fn strip_leading_blank_lines(mut text: &str) -> &str {
    loop {
        let Some(nl) = text.find('\n') else {
            return text;
        };
        if text[..nl].trim().is_empty() {
            text = &text[nl + 1..];
        } else {
            return text;
        }
    }
}

#[derive(Default)]
pub(super) struct Transcript {
    pub state: ScrollbackState,
    messages: HashMap<(bool, usize), EntryId>,
    tools: HashMap<String, (EntryId, ToolBlockData)>,
    agents: HashMap<String, EntryId>,
    pending: Option<(EntryId, String, String)>,
}

impl Transcript {
    pub fn restore(&mut self, history: Vec<HistoryMessage>, renderers: &ToolRendererRegistry) {
        self.state.begin_batch();
        for message in history {
            match message {
                HistoryMessage::User { text, steered } => self.user(text, steered),
                HistoryMessage::Assistant {
                    thinking,
                    text,
                    error,
                } => {
                    if let Some(thinking) = thinking {
                        let trimmed = strip_leading_blank_lines(thinking.trim_end());
                        if !trimmed.is_empty() {
                            self.state.push_block(RenderBlock::thinking(trimmed));
                        }
                    }
                    let trimmed_text = strip_leading_blank_lines(text.trim_end());
                    if !trimmed_text.is_empty() {
                        self.state.add_agent(trimmed_text);
                    }
                    if let Some(error) = error {
                        self.notice(NoticeLevel::Error, error);
                    }
                }
                HistoryMessage::Tool {
                    call_id: _,
                    name,
                    effective_name,
                    args,
                    output,
                } => {
                    let (resolved_name, resolved_args, delegated) =
                        unwrap_tool_call(&name, effective_name, args);
                    let data = tool_data_with_delegation(
                        resolved_name,
                        resolved_args,
                        Some(output),
                        delegated,
                    );
                    self.state.add_tool(data, renderers);
                }
                HistoryMessage::Notice { level, message } => self.notice(level, message),
            }
        }
        self.state.end_batch();
    }

    pub fn pending_user(&mut self, text: String) {
        self.pending_user_with_submitted(text.clone(), text);
    }

    pub fn pending_user_with_submitted(&mut self, display: String, submitted: String) {
        let id = self.state.add_user(display.clone());
        self.state.set_pending_user_input(id, true);
        self.pending = Some((id, display, submitted));
    }

    fn user(&mut self, text: String, steered: bool) {
        if !steered
            && self.pending.as_ref().is_some_and(|(_, display, draft)| {
                let draft_trimmed = draft.trim();
                let leading_stripped = super::image_paste::strip_leading_image_chips(&text);
                draft == &text
                    || display == &text
                    || (!draft_trimmed.is_empty()
                        && (leading_stripped.trim() == draft_trimmed
                            || super::image_paste::strip_image_chips_text(&text) == draft_trimmed))
                    || (draft_trimmed.is_empty()
                        && leading_stripped.trim().is_empty()
                        && display.contains("[Image #"))
            })
        {
            self.finish_pending();
            return;
        }
        let block = if steered {
            RenderBlock::interjection_prompt(text)
        } else {
            RenderBlock::user_prompt(text)
        };
        let id = self.state.push_block(block);
        self.state
            .follow_new_turn(self.state.index_of_id(id), false);
    }

    pub fn finish_pending(&mut self) {
        if let Some((id, _, _)) = self.pending.take() {
            self.state.set_pending_user_input(id, false);
        }
    }

    pub fn active_tool(&self) -> Option<&str> {
        self.tools
            .values()
            .max_by_key(|(id, _)| id.value())
            .map(|(_, data)| data.name.as_str())
    }

    pub fn last_assistant_text(&self) -> Option<String> {
        let len = self.state.len();
        for idx in (0..len).rev() {
            if let Some(entry) = self.state.get(idx)
                && let RenderBlock::AgentMessage(msg) = &entry.block
            {
                let text = msg.copy_text(false);
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    pub fn export_markdown(&self) -> String {
        let len = self.state.len();
        let blocks: Vec<&RenderBlock> = (0..len)
            .filter_map(|idx| self.state.get(idx).map(|entry| &entry.block))
            .collect();
        crate::ui::scrollback::export::render_blocks_to_markdown(blocks)
    }

    pub fn notice(&mut self, level: NoticeLevel, text: String) {
        self.state.add_notice(match level {
            NoticeLevel::Info | NoticeLevel::Success => SessionEvent::Notice(text),
            NoticeLevel::Warning => SessionEvent::Warning(text),
            NoticeLevel::Error => SessionEvent::TurnFailed(text),
        });
    }

    fn delta(&mut self, thinking: bool, index: usize, text: &str) {
        let key = (thinking, index);
        let (id, chunk) = if let Some(&id) = self.messages.get(&key) {
            (id, text)
        } else {
            if text.trim().is_empty() {
                return;
            }
            if !thinking {
                self.finish_active_thinking();
            }
            let trimmed = strip_leading_blank_lines(text);
            let id = if thinking {
                self.state.start_thinking()
            } else {
                self.state.start_streaming_agent()
            };
            self.messages.insert(key, id);
            (id, trimmed)
        };
        if thinking {
            self.state.push_chunk_to_thinking(id, chunk);
        } else {
            self.state.push_chunk_to_agent(id, chunk);
        }
    }

    fn finish_entry(&mut self, thinking: bool, id: EntryId) {
        if thinking {
            let is_empty = self.state.get_by_id(id).is_some_and(
                |e| matches!(&e.block, RenderBlock::Thinking(t) if t.text().trim().is_empty()),
            );
            if is_empty {
                self.state.remove_entry(id);
                return;
            }
            self.state.finish_running(id);
            return;
        }

        let trimmed_replacement = self.state.get_by_id(id).and_then(|e| {
            let RenderBlock::AgentMessage(msg) = &e.block else {
                return None;
            };
            let raw = msg.text();
            let trimmed = strip_leading_blank_lines(raw.trim_end());
            if trimmed.is_empty() {
                Some(None)
            } else if trimmed.len() < raw.len() {
                Some(Some(trimmed.to_owned()))
            } else {
                None
            }
        });

        match trimmed_replacement {
            Some(None) => {
                self.state.remove_entry(id);
            }
            Some(Some(trimmed)) => {
                if let Some(entry) = self.state.get_by_id_mut(id) {
                    entry.block = RenderBlock::agent_message(trimmed);
                    entry.invalidate_cache();
                }
                self.state.mark_height_dirty(id);
                self.state.finish_running(id);
            }
            None => {
                self.state.finish_running(id);
            }
        }
    }

    fn finish_active_thinking(&mut self) {
        let thinking_keys: Vec<(bool, usize)> = self
            .messages
            .keys()
            .copied()
            .filter(|(is_thinking, _)| *is_thinking)
            .collect();
        for key in thinking_keys {
            if let Some(id) = self.messages.remove(&key) {
                self.finish_entry(true, id);
            }
        }
    }

    fn finish_active_messages(&mut self) {
        let entries: Vec<((bool, usize), EntryId)> = self.messages.drain().collect();
        for ((thinking, _), id) in entries {
            self.finish_entry(thinking, id);
        }
    }

    fn finish_message(&mut self, error: Option<String>) {
        self.finish_active_messages();
        if let Some(error) = error {
            self.notice(NoticeLevel::Error, error);
        }
    }

    pub fn event(&mut self, event: TuiEvent, renderers: &ToolRendererRegistry) {
        match event {
            TuiEvent::UserMessage { text, steered, .. } => self.user(text, steered),
            TuiEvent::TextDelta { block_index, delta } => self.delta(false, block_index, &delta),
            TuiEvent::ThinkingDelta { block_index, delta } => self.delta(true, block_index, &delta),
            TuiEvent::ThinkingRedacted { block_index } => {
                if let Some(id) = self.messages.remove(&(true, block_index)) {
                    self.state.remove_entry(id);
                }
            }
            TuiEvent::AssistantMessageEnd { error } => self.finish_message(error),
            TuiEvent::ToolStart {
                call_id,
                name,
                effective_name,
                args,
            } => {
                self.finish_active_messages();
                let (resolved_name, resolved_args, delegated) =
                    unwrap_tool_call(&name, effective_name, args);
                let data = tool_data_with_delegation(resolved_name, resolved_args, None, delegated);
                let id = self.state.start_tool(data.clone(), renderers);
                self.tools.insert(call_id, (id, data));
            }
            TuiEvent::ToolUpdate {
                call_id,
                mut output,
            } => {
                if let Some((id, data)) = self.tools.get_mut(&call_id) {
                    if matches!(data.block, ToolCallBlock::Execute(_)) {
                        accumulate_output(data, &mut output);
                    }
                    let delegated = matches!(data.block, ToolCallBlock::UseTool(_));
                    *data = tool_data_with_delegation(
                        data.name.clone(),
                        data.args.clone(),
                        Some(output),
                        delegated,
                    );
                    self.state.update_tool(*id, data.clone(), renderers, false);
                }
            }
            TuiEvent::ToolEnd {
                call_id,
                name,
                effective_name,
                mut output,
            } => {
                let (id, previous) = self.tools.remove(&call_id).unwrap_or_else(|| {
                    let (resolved_name, resolved_args, delegated) =
                        unwrap_tool_call(&name, effective_name.clone(), Value::Null);
                    let data =
                        tool_data_with_delegation(resolved_name, resolved_args, None, delegated);
                    (self.state.start_tool(data.clone(), renderers), data)
                });
                if matches!(previous.block, ToolCallBlock::Execute(_)) {
                    if !output.is_error
                        && let Some(text) = output
                            .structured
                            .as_ref()
                            .and_then(|v| v["output"].as_str())
                    {
                        output.text = text.to_owned();
                    }
                    if output.text.is_empty() {
                        accumulate_output(&previous, &mut output);
                    }
                }
                let is_local_bash = effective_name.as_deref() == Some("!");
                let delegated =
                    name == "call_tool" || matches!(previous.block, ToolCallBlock::UseTool(_));
                let data = tool_data_with_delegation(
                    effective_name.unwrap_or(previous.name),
                    previous.args,
                    Some(output),
                    delegated,
                );
                self.state.update_tool(id, data, renderers, true);
                if is_local_bash && let Some(entry) = self.state.get_by_id_mut(id) {
                    entry.set_display_mode(crate::ui::scrollback::DisplayMode::Expanded);
                    self.state.mark_height_dirty(id);
                }
            }
            TuiEvent::SubagentEvent(update) => {
                let mut block = SubagentBlock::started(
                    update.task,
                    &update.id,
                    update.label,
                    None,
                    None,
                    None,
                    false,
                );
                block.activity_label = update.detail;
                let running = update.status == SubagentStatus::Running;
                block.kind = match update.status {
                    SubagentStatus::Running => SubagentBlockKind::Started,
                    SubagentStatus::Cancelled => SubagentBlockKind::Cancelled {
                        elapsed: Duration::ZERO,
                    },
                    SubagentStatus::Completed { .. } => SubagentBlockKind::Completed {
                        elapsed: Duration::ZERO,
                    },
                    SubagentStatus::Failed { error } => SubagentBlockKind::Failed {
                        elapsed: Duration::ZERO,
                        error: Some(error),
                    },
                };
                let block = RenderBlock::Subagent(block);
                if let Some(&id) = self.agents.get(&update.id) {
                    if let Some(entry) = self.state.get_by_id_mut(id) {
                        entry.block = block;
                        entry.invalidate_cache();
                    }
                    self.state.set_entry_running(id, running);
                    self.state.mark_height_dirty(id);
                } else {
                    let entry = if running {
                        ScrollbackEntry::running(block)
                    } else {
                        ScrollbackEntry::new(block)
                    };
                    self.agents.insert(update.id, self.state.push(entry));
                }
            }
            TuiEvent::TurnEnded => {
                self.finish_pending();
                self.finish_message(None);
                for (_, (id, _)) in self.tools.drain() {
                    self.state.finish_running(id);
                }
            }
            TuiEvent::SessionNotice { level, message } => self.notice(level, message),
            TuiEvent::Error(message) => self.notice(NoticeLevel::Error, message),
            _ => {}
        }
    }
}

fn accumulate_output(previous: &ToolBlockData, next: &mut ToolOutput) {
    if let Some(previous) = &previous.output {
        let mut text = previous.text.clone();
        text.push_str(&next.text);
        next.text = text;
    }
}

fn edit_hunks(args: &Value, details: Option<&Value>) -> Vec<DiffHunk> {
    let (hunks, _) = details.map(extract_edit_hunks).unwrap_or_default();
    if !hunks.is_empty() {
        return hunks;
    }
    args["edits"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(args))
        .iter()
        .filter_map(|edit| {
            let old = edit["oldText"]
                .as_str()
                .or_else(|| edit["old_string"].as_str())?;
            let new = edit["newText"]
                .as_str()
                .or_else(|| edit["new_string"].as_str())?;
            Some(diff_hunks_from_strings(
                old,
                new,
                edit["start_line"].as_u64().unwrap_or(1) as usize,
            ))
        })
        .flatten()
        .collect()
}

fn unwrap_tool_call(
    name: &str,
    effective_name: Option<String>,
    mut args: Value,
) -> (String, Value, bool) {
    let delegated = name == "call_tool";
    let effective = effective_name.or_else(|| {
        delegated
            .then(|| args["name"].as_str().map(str::to_owned))
            .flatten()
    });
    if delegated && let Some(inner) = args.get_mut("arguments") {
        args = inner.take();
    }
    (
        effective.unwrap_or_else(|| name.to_owned()),
        args,
        delegated,
    )
}

fn json_arg_pairs(args: &Value) -> Vec<(String, String)> {
    let source = args
        .get("arguments")
        .filter(|v| v.is_object())
        .unwrap_or(args);
    let Some(obj) = source.as_object() else {
        return Vec::new();
    };
    obj.iter()
        .map(|(k, v)| {
            let formatted = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (k.clone(), formatted)
        })
        .collect()
}

fn build_search_block(
    name: &str,
    args: &Value,
    output: Option<&ToolOutput>,
) -> SearchToolCallBlock {
    let lower = name.to_ascii_lowercase();
    let is_find = matches!(lower.as_str(), "find" | "glob");
    let raw_pattern = args["pattern"]
        .as_str()
        .or_else(|| args["query"].as_str())
        .unwrap_or_default();
    let mut block = if is_find {
        SearchToolCallBlock::new("")
    } else {
        SearchToolCallBlock::new(raw_pattern)
    };
    block.meta.path = args["path"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if is_find {
        block.meta.glob = args["glob"]
            .as_str()
            .or_else(|| (!raw_pattern.is_empty()).then_some(raw_pattern))
            .map(str::to_owned);
        block.meta.output_mode = SearchOutputMode::FilesWithMatches;
    } else {
        block.meta.glob = args["glob"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        block.meta.file_type = args["type"]
            .as_str()
            .or_else(|| args["file_type"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        block.meta.case_insensitive = args["ignore_case"]
            .as_bool()
            .or_else(|| args["-i"].as_bool())
            .unwrap_or(false);
        block.meta.multiline = args["multiline"].as_bool().unwrap_or(false);
        block.meta.output_mode = SearchOutputMode::from_str_opt(args["output_mode"].as_str());
    }

    if let Some(out) = output
        && !out.is_error
    {
        let details_matches = out.details["matches"].as_u64().map(|n| n as usize);
        match block.meta.output_mode {
            SearchOutputMode::FilesWithMatches => {
                for line in out.text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty()
                        || trimmed.starts_with("... (")
                        || trimmed.eq_ignore_ascii_case("no matches found")
                        || trimmed.eq_ignore_ascii_case("no files found")
                    {
                        continue;
                    }
                    block.file_paths.push(trimmed.to_owned());
                }
                block.match_count = details_matches.unwrap_or(block.file_paths.len());
            }
            SearchOutputMode::Count => {
                let mut total = 0usize;
                for line in out.text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with("... (") {
                        continue;
                    }
                    if let Some((path, count_str)) = trimmed.rsplit_once(':')
                        && let Ok(count) = count_str.trim().parse::<usize>()
                    {
                        block.file_paths.push(path.to_owned());
                        total += count;
                    }
                }
                block.match_count = details_matches.unwrap_or(total);
            }
            SearchOutputMode::Content => {
                let mut total = 0usize;
                let mut file_indices: HashMap<String, usize> = HashMap::new();
                for line in out.text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty()
                        || trimmed.starts_with("... (")
                        || trimmed.eq_ignore_ascii_case("no matches found")
                    {
                        continue;
                    }
                    if let Some((path, rest)) = line.split_once(':')
                        && let Some((line_no_str, content)) = rest.split_once(':')
                        && let Ok(line_number) = line_no_str.trim().parse::<usize>()
                    {
                        let idx = match file_indices.get(path) {
                            Some(&idx) => idx,
                            None => {
                                let idx = block.file_matches.len();
                                block.file_matches.push(SearchFileMatch {
                                    path: path.to_owned(),
                                    matches: Vec::new(),
                                });
                                file_indices.insert(path.to_owned(), idx);
                                idx
                            }
                        };
                        block.file_matches[idx].matches.push(SearchLineMatch {
                            line_number,
                            content: content.to_owned(),
                        });
                        total += 1;
                    }
                }
                block.match_count = details_matches.unwrap_or(total);
            }
        }
    }
    block
}

pub(super) fn tool_data(name: String, args: Value, output: Option<ToolOutput>) -> ToolBlockData {
    tool_data_with_delegation(name, args, output, false)
}

fn tool_data_with_delegation(
    name: String,
    args: Value,
    output: Option<ToolOutput>,
    delegated: bool,
) -> ToolBlockData {
    let field = |key: &str| args[key].as_str().unwrap_or_default();
    let path = field("path");
    let category = ToolCategory::classify(&name);
    let block = match category {
        ToolCategory::Execute => {
            let command = args["cmd"].as_str().unwrap_or_else(|| field("command"));
            ToolCallBlock::Execute(ExecuteToolCallBlock::new(command))
        }
        ToolCategory::WriteStdin => {
            ToolCallBlock::Execute(ExecuteToolCallBlock::new(field("chars")))
        }
        ToolCategory::Read => {
            let mut read = ReadToolCallBlock::new(path);
            if let Some(output) = output.as_ref() {
                let offset = output.details["offset"]
                    .as_u64()
                    .or_else(|| args["offset"].as_u64())
                    .unwrap_or(1) as usize;
                if let Some(count) = output.details["returned_lines"].as_u64().filter(|n| *n > 0) {
                    read = read.with_line_range(LineRange::new(
                        offset,
                        offset.saturating_add(count as usize - 1),
                    ));
                }
                read.total_lines = output.details["total_lines"].as_u64().map(|n| n as usize);
            }
            ToolCallBlock::Read(read)
        }
        ToolCategory::Edit => ToolCallBlock::Edit(EditToolCallBlock::new(
            path,
            edit_hunks(&args, output.as_ref().map(|o| &o.details)),
        )),
        ToolCategory::Write => {
            if args["content"].is_string() {
                ToolCallBlock::Edit(EditToolCallBlock::new(
                    path,
                    diff_hunks_from_strings("", field("content"), 1),
                ))
            } else {
                ToolCallBlock::Edit(EditToolCallBlock::new(path, Vec::new()))
            }
        }
        ToolCategory::ListDir => ToolCallBlock::ListDir(ListDirToolCallBlock::new(path)),
        ToolCategory::Search => {
            ToolCallBlock::Search(build_search_block(&name, &args, output.as_ref()))
        }
        ToolCategory::WebFetch => ToolCallBlock::WebFetch(WebFetchToolCallBlock::new(field("url"))),
        ToolCategory::WebSearch => {
            let mut ws = WebSearchToolCallBlock::new(field("query"));
            if let Some(out) = output.as_ref()
                && !out.is_error
                && !out.text.is_empty()
            {
                ws.content = Some(out.text.clone());
            }
            ToolCallBlock::WebSearch(ws)
        }
        ToolCategory::IntegrationSearch => {
            let mut search = IntegrationSearchToolCallBlock::new(field("query"));
            search.limit = args["limit"].as_u64().and_then(|n| u8::try_from(n).ok());
            if let Some(out) = output.as_ref()
                && !out.is_error
                && !out.text.is_empty()
            {
                search.content = Some(out.text.clone());
                if let Some(count) = out.details["count"]
                    .as_u64()
                    .or_else(|| out.details["matches"].as_u64())
                {
                    search.result_count = count as usize;
                }
            }
            ToolCallBlock::IntegrationSearch(search)
        }
        ToolCategory::UseTool => {
            let target = args["name"].as_str().unwrap_or(&name);
            let mut use_tool = UseToolCallBlock::new(target);
            use_tool.input_args = json_arg_pairs(&args);
            ToolCallBlock::UseTool(use_tool)
        }
        ToolCategory::Skill => {
            let summary = args["name"]
                .as_str()
                .or_else(|| args["skill"].as_str())
                .or_else(|| args["path"].as_str())
                .unwrap_or_default();
            ToolCallBlock::Skill(OtherToolCallBlock::new("Skill", summary))
        }
        ToolCategory::ApplyPatch => {
            let (mut hunks, _) = output
                .as_ref()
                .map(|o| extract_edit_hunks(&o.details))
                .unwrap_or_default();
            let patch = field("patch");
            let path = patch
                .lines()
                .find_map(|line| {
                    line.strip_prefix("*** Update File: ")
                        .or_else(|| line.strip_prefix("*** Add File: "))
                })
                .unwrap_or(path);
            if hunks.is_empty() {
                hunks = patch_hunks(patch);
            }
            ToolCallBlock::Edit(EditToolCallBlock::new(path, hunks))
        }
        ToolCategory::Other if delegated => {
            let mut use_tool = UseToolCallBlock::new(&name);
            use_tool.input_args = json_arg_pairs(&args);
            ToolCallBlock::UseTool(use_tool)
        }
        ToolCategory::Other => {
            let summary = ["path", "pattern", "query", "command", "url", "reason"]
                .into_iter()
                .find_map(|key| args[key].as_str())
                .unwrap_or_default();
            ToolCallBlock::Other(OtherToolCallBlock::new(&name, summary))
        }
    };
    ToolBlockData {
        name,
        args,
        block,
        output,
    }
}

fn patch_hunks(patch: &str) -> Vec<DiffHunk> {
    use crate::engine::diff::DiffLine;
    use similar::ChangeTag;

    let (mut old, mut new) = (1, 1);
    let mut hunks = Vec::new();
    let mut hunk = Vec::new();
    for line in patch.lines() {
        if line.starts_with("*** ") || line.starts_with("@@") {
            if !hunk.is_empty() {
                hunks.push(std::mem::take(&mut hunk));
            }
            if line.starts_with("*** ") {
                (old, new) = (1, 1);
            } else if let Some((a, b)) = line.strip_prefix("@@ -").and_then(|s| s.split_once(" +"))
            {
                let number = |s: &str| s.split([',', ' ']).next()?.parse::<usize>().ok();
                if let (Some(a), Some(b)) = (number(a), number(b)) {
                    (old, new) = (a, b);
                }
            }
            continue;
        }
        let (tag, text) = match line.as_bytes().first() {
            Some(b'+') => (ChangeTag::Insert, &line[1..]),
            Some(b'-') => (ChangeTag::Delete, &line[1..]),
            Some(b' ') => (ChangeTag::Equal, &line[1..]),
            _ => continue,
        };
        hunk.push(DiffLine {
            text: text.to_owned(),
            lo: old,
            ln: new,
            tag,
        });
        old += usize::from(tag != ChangeTag::Insert);
        new += usize::from(tag != ChangeTag::Delete);
    }
    if !hunk.is_empty() {
        hunks.push(hunk);
    }
    hunks
}
