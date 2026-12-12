use crate::skills::{Skill, SkillCatalog, escape_xml};
use jimu_ai::ContentPart;
use jimu_session::{
    SessionEntry, SessionError, SessionManager, context_block_to_agent_message,
    estimate_agent_message_tokens,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

pub const SKILLS_CONTEXT_NAME: &str = "skills";
pub const POST_COMPACT_SKILLS_CONTEXT_NAME: &str = "post_compact_skills";
const SKILL_STATE_ENTRY: &str = "kit.known_skills";
const INVOKED_SKILLS_ENTRY: &str = "kit.invoked_skills";

/// Maximum tokens restored per explicitly invoked skill body after compaction.
pub const POST_COMPACT_SKILL_SINGLE_MAX_TOKENS: u64 = 5_000;

/// Maximum cumulative token pool for restored invoked skill bodies after compaction.
pub const POST_COMPACT_SKILLS_MAX_POOL_TOKENS: u64 = 25_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct KnownSkillLocation {
    file_path: String,
    canonical_path: String,
}

/// Records which skills (`name -> location`) the active branch has already presented to the model,
/// plus the MRU list of skills explicitly invoked on this branch (for post-compaction restoration).
#[derive(Default)]
pub struct SkillContextState {
    entries: Option<BTreeMap<String, KnownSkillLocation>>,
    persisted_entries: Option<BTreeMap<String, KnownSkillLocation>>,
    invoked_skills: Vec<String>,
    persisted_invoked: Vec<String>,
    pending_mention: Option<String>,
    has_named_context: bool,
}

impl SkillContextState {
    pub fn from_branch(session: &SessionManager) -> Self {
        let has_named_context = session
            .latest_named_context_on_branch(SKILLS_CONTEXT_NAME)
            .is_some();
        let entries = session
            .latest_custom_since_compaction(SKILL_STATE_ENTRY)
            .and_then(|data| {
                serde_json::from_value::<BTreeMap<String, KnownSkillLocation>>(data).ok()
            });
        let invoked_skills = session
            .latest_custom_on_branch(INVOKED_SKILLS_ENTRY)
            .and_then(|data| serde_json::from_value::<Vec<String>>(data).ok())
            .unwrap_or_default();
        Self {
            persisted_entries: entries.clone(),
            entries,
            persisted_invoked: invoked_skills.clone(),
            invoked_skills,
            pending_mention: None,
            has_named_context,
        }
    }
}

impl SkillContextState {
    /// Expand leading `/<skill> [args]` (or `/skill:<skill> [args]`) invocations and explicit
    /// `/skill` / `$skill` mentions across one or more non-meta user message texts.
    ///
    /// Leading invocations receive argument substitution; remaining mentions are deduplicated
    /// against already-expanded skills and expanded with empty arguments. Disk read errors fall
    /// back to `<skill_mention name="..." location="..." error="..." />`.
    pub fn render_explicit_skills(skills: &SkillCatalog, texts: &[&str]) -> Option<String> {
        Self::render_explicit_skills_with_names(skills, texts).0
    }

    /// Like [`Self::render_explicit_skills`], also returning the ordered list of invoked skill names.
    pub fn render_explicit_skills_with_names(
        skills: &SkillCatalog,
        texts: &[&str],
    ) -> (Option<String>, Vec<String>) {
        let mut seen_leading: HashSet<(String, String)> = HashSet::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut invoked_names: Vec<String> = Vec::new();
        let mut blocks: Vec<String> = Vec::new();

        for text in texts {
            let remaining = if let Some((skill, args)) = skills.match_leading_invocation(text) {
                let key = (skill.name.clone(), args.to_owned());
                if seen_leading.insert(key) {
                    blocks.push(render_skill_block(skill, args));
                }
                if seen_names.insert(skill.name.clone()) {
                    invoked_names.push(skill.name.clone());
                }
                args
            } else {
                *text
            };

            for skill in skills.resolve_explicit_mentions(remaining) {
                if seen_names.insert(skill.name.clone()) {
                    blocks.push(render_skill_block(&skill, ""));
                    invoked_names.push(skill.name.clone());
                }
            }
        }

        let xml = (!blocks.is_empty()).then(|| blocks.join("\n\n"));
        (xml, invoked_names)
    }

    /// Record explicitly invoked skill names in MRU order (most recently invoked at the back).
    pub fn record_invoked_skills(&mut self, names: &[String]) {
        for name in names {
            if let Some(pos) = self.invoked_skills.iter().position(|n| n == name) {
                self.invoked_skills.remove(pos);
            }
            self.invoked_skills.push(name.clone());
        }
    }

    /// Render a post-compaction restoration block containing bodies of explicitly invoked skills
    /// (newest-first, capped at `5_000` tokens per skill and `min(25_000, context_window / 8)` total).
    pub fn render_post_compact_invoked_skills(
        &self,
        skills: &SkillCatalog,
        context_window: u32,
    ) -> Option<String> {
        if self.invoked_skills.is_empty() {
            return None;
        }
        let pool_tokens = if context_window == 0 {
            POST_COMPACT_SKILLS_MAX_POOL_TOKENS
        } else {
            (u64::from(context_window) / 8).min(POST_COMPACT_SKILLS_MAX_POOL_TOKENS)
        };
        if pool_tokens == 0 {
            return None;
        }

        let mut remaining = pool_tokens;
        let mut blocks: Vec<String> = Vec::new();
        let mut omitted: Vec<String> = Vec::new();

        for name in self.invoked_skills.iter().rev() {
            let Some(skill) = skills.get(name) else {
                continue;
            };
            let path_display = skill.file_path.to_string_lossy();
            if remaining == 0 {
                omitted.push(format!("{} ({})", skill.name, path_display));
                continue;
            }
            let rendered = render_skill_block(skill, "");
            let cap_tokens = POST_COMPACT_SKILL_SINGLE_MAX_TOKENS.min(remaining);
            let cap_bytes = (cap_tokens as usize).saturating_mul(4);
            let final_block = if rendered.len() <= cap_bytes {
                rendered
            } else {
                let suffix = format!("\n[...truncated, full skill at {path_display}]");
                truncate_utf8_with_suffix(&rendered, cap_bytes, &suffix)
            };
            let used = (final_block.len() as u64).div_ceil(4).max(1);
            remaining = remaining.saturating_sub(used);
            blocks.push(final_block);
        }

        if blocks.is_empty() && omitted.is_empty() {
            return None;
        }

        let mut out = String::from(
            "The following skills were explicitly invoked earlier in this session and are restored after compaction:\n\n",
        );
        out.push_str(&blocks.join("\n\n"));
        if !omitted.is_empty() {
            if !blocks.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str("Earlier invoked skills (body omitted due to budget; read on demand): ");
            out.push_str(&omitted.join(", "));
        }
        Some(out)
    }

    /// Estimate token cost of the skill catalog/diff and explicit skill expansions that would be
    /// flushed for the upcoming turn.
    pub fn estimate_pending_context_tokens(
        &self,
        skills: &SkillCatalog,
        skill_expansion_xml: Option<&str>,
    ) -> u64 {
        let mut total = 0u64;
        let current = current_known_skills(skills);
        if self.entries.as_ref() != Some(&current) {
            match build_skill_catalog_update(
                skills,
                self.entries.as_ref(),
                self.has_named_context,
                &current,
            ) {
                SkillCatalogUpdate::Diff(text) => {
                    let msg = context_block_to_agent_message("context", &text, 0);
                    total = total.saturating_add(estimate_agent_message_tokens(&msg));
                }
                SkillCatalogUpdate::Named(text) => {
                    let msg = context_block_to_agent_message(SKILLS_CONTEXT_NAME, &text, 0);
                    total = total.saturating_add(estimate_agent_message_tokens(&msg));
                }
                SkillCatalogUpdate::None => {}
            }
        }
        if let Some(xml) = skill_expansion_xml {
            let msg = context_block_to_agent_message("context", xml, 0);
            total = total.saturating_add(estimate_agent_message_tokens(&msg));
        }
        total
    }

    /// Append the current catalog or its incremental changes and expand explicit skill references.
    pub fn flush_for_prompt(
        &mut self,
        session: &mut SessionManager,
        skills: &SkillCatalog,
        content: Option<&[ContentPart]>,
    ) -> Result<Vec<SessionEntry>, SessionError> {
        let (expansion, invoked) = content
            .map(|parts| {
                let text = extract_text_from_parts(parts);
                Self::render_explicit_skills_with_names(skills, &[text.as_str()])
            })
            .unwrap_or((None, Vec::new()));
        self.record_invoked_skills(&invoked);
        self.flush_for_prompt_with_expansion(session, skills, expansion.as_deref())
    }

    /// Flush skill catalog/diff updates plus an optional pre-rendered skill expansion block.
    pub fn flush_for_prompt_with_expansion(
        &mut self,
        session: &mut SessionManager,
        skills: &SkillCatalog,
        skill_expansion_xml: Option<&str>,
    ) -> Result<Vec<SessionEntry>, SessionError> {
        let current = current_known_skills(skills);
        if self.entries.as_ref() != Some(&current) {
            queue_skill_context(session, skills, self, &current);
            self.entries = Some(current.clone());
        }
        if let Some(expansion_xml) = skill_expansion_xml
            && self.pending_mention.as_deref() != Some(expansion_xml)
        {
            session.append_context(expansion_xml);
            self.pending_mention = Some(expansion_xml.to_owned());
        }
        let flushed = session.flush_pending_context()?;
        self.pending_mention = None;
        if self.persisted_entries.as_ref() != Some(&current) {
            let data = serde_json::to_value(&current)?;
            session.append_custom(SKILL_STATE_ENTRY, data)?;
            self.persisted_entries = Some(current);
        }
        if self.persisted_invoked != self.invoked_skills {
            let data = serde_json::to_value(&self.invoked_skills)?;
            session.append_custom(INVOKED_SKILLS_ENTRY, data)?;
            self.persisted_invoked = self.invoked_skills.clone();
        }

        Ok(flushed)
    }

    pub fn restore_fork(&mut self, session: &mut SessionManager, catalog: Option<&str>) {
        let mut restored = Self::from_branch(session);
        if let Some(catalog) = catalog {
            session.set_context(SKILLS_CONTEXT_NAME, catalog);
        } else if self.has_named_context {
            session.set_context(SKILLS_CONTEXT_NAME, SkillCatalog::empty_context());
            restored.has_named_context = true;
        }
        *self = restored;
    }

    pub fn reset_after_compaction(&mut self) {
        self.entries = None;
        self.persisted_entries = None;
        self.pending_mention = None;
    }
}

fn truncate_utf8_with_suffix(text: &str, max_bytes: usize, suffix: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= suffix.len() {
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - suffix.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&text[..end]);
    out.push_str(suffix);
    out
}

fn extract_text_from_parts(content: &[ContentPart]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_skill_block(skill: &Skill, args: &str) -> String {
    match skill.render_invocation(args) {
        Ok(expanded) => expanded,
        Err(err) => format!(
            "<skill_mention name=\"{}\" location=\"{}\" error=\"{}\" />",
            escape_xml(&skill.name),
            escape_xml(&skill.file_path.to_string_lossy()),
            escape_xml(&err.to_string()),
        ),
    }
}

enum SkillCatalogUpdate {
    None,
    Named(String),
    Diff(String),
}

fn build_skill_catalog_update(
    catalog: &SkillCatalog,
    previous: Option<&BTreeMap<String, KnownSkillLocation>>,
    has_named_context: bool,
    current: &BTreeMap<String, KnownSkillLocation>,
) -> SkillCatalogUpdate {
    if let Some(previous) = previous {
        let removed: Vec<_> = previous
            .keys()
            .filter(|name| !current.contains_key(*name))
            .collect();
        let is_added_or_moved = |skill: &Skill| {
            previous.get(&skill.name).is_none_or(|prev| {
                prev.file_path.as_str() != skill.file_path.to_string_lossy()
                    || prev.canonical_path.as_str() != skill.canonical_path.to_string_lossy()
            })
        };
        let added = catalog.format_visible(is_added_or_moved);
        if added.is_some() || !removed.is_empty() {
            let mut diff = String::from("# Skills changed");
            if let Some(added) = added {
                diff.push('\n');
                diff.push_str(&added);
            }
            for name in removed {
                diff.push_str(&format!(
                    "\nThe {} skill has been removed and is unavailable.",
                    escape_xml(name)
                ));
            }
            SkillCatalogUpdate::Diff(diff)
        } else {
            SkillCatalogUpdate::None
        }
    } else if let Some(xml) = catalog.format_for_context() {
        SkillCatalogUpdate::Named(xml)
    } else if has_named_context {
        SkillCatalogUpdate::Named(SkillCatalog::empty_context().to_owned())
    } else {
        SkillCatalogUpdate::None
    }
}

fn current_known_skills(catalog: &SkillCatalog) -> BTreeMap<String, KnownSkillLocation> {
    catalog
        .visible()
        .map(|skill| {
            (
                skill.name.clone(),
                KnownSkillLocation {
                    file_path: skill.file_path.to_string_lossy().into_owned(),
                    canonical_path: skill.canonical_path.to_string_lossy().into_owned(),
                },
            )
        })
        .collect()
}

fn queue_skill_context(
    session: &mut SessionManager,
    catalog: &SkillCatalog,
    known: &mut SkillContextState,
    current: &BTreeMap<String, KnownSkillLocation>,
) {
    match build_skill_catalog_update(
        catalog,
        known.entries.as_ref(),
        known.has_named_context,
        current,
    ) {
        SkillCatalogUpdate::Diff(diff) => session.append_context(diff),
        SkillCatalogUpdate::Named(xml) => {
            session.set_context(SKILLS_CONTEXT_NAME, xml);
            known.has_named_context = true;
        }
        SkillCatalogUpdate::None => {}
    }
}
