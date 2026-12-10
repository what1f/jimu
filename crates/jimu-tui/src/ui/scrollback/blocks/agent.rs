use std::cell::RefCell;

use crate::engine::theme::{Theme, ThemeKind};
use crate::ui::scrollback::block::BlockContent;
use crate::ui::scrollback::types::{AccentStyle, BlockContext, BlockOutput};

use super::markdown_content::MarkdownContent;
use super::mermaid_content::{self, MermaidContent};
use crate::ui::scrollback::appearance::{AppearanceConfig, RenderMermaid};

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderedCacheKey {
    width: u16,
    generation: u64,
    theme: ThemeKind,
    render_mermaid: RenderMermaid,
    inline_active: bool,
    native_scrollback_media: bool,
}

#[derive(Debug, Clone)]
struct RenderedCache {
    key: RenderedCacheKey,
    output: BlockOutput,
    media: Vec<crate::ui::scrollback::block::AnchoredMedia>,
    affordances: Vec<mermaid_content::DiagramAffordance>,
}

/// Block displaying an agent message with streaming markdown support. When text arrives in chunks, call
/// `push_chunk()` to append without re-rendering everything.
#[derive(Debug, Clone)]
pub struct AgentMessageBlock {
    content: MarkdownContent,
    /// Cached image references extracted from the markdown source.
    image_refs: Vec<crate::ui::scrollback::media::ScrollbackImageRef>,
    /// Cached video references extracted from the markdown source.
    video_refs: Vec<crate::ui::scrollback::media::ScrollbackVideoRef>,
    /// Detected ` ```mermaid ` diagrams and render skeleton (populated at construction/finish,
    /// and refreshed lazily during streaming as soon as a mermaid fence closes).
    mermaid: MermaidContent,
    /// Whether streaming chunks may contain a ` ```mermaid ` fence (avoids per-frame scanning on
    /// ordinary prose replies).
    may_have_mermaid: bool,
    /// Per-frame memo for `rendered_output` so `output()`, `inline_media_placements()`, and
    /// `diagram_affordances()` share one build instead of recomputing 3 times per frame.
    rendered_cache: RefCell<Option<RenderedCache>>,
}

impl AgentMessageBlock {
    /// Create a new agent message block with complete text.
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let image_refs = crate::ui::scrollback::media::extract_image_refs(&text);
        let video_refs = crate::ui::scrollback::media::extract_video_refs(&text);
        let has_mermaid = text.contains("mermaid") || text.contains("Mermaid");
        let content = MarkdownContent::new(text);
        // Only trigger eager markdown parsing when the text may actually contain a mermaid fence.
        let mermaid = if has_mermaid {
            content.mermaid_content()
        } else {
            MermaidContent::default()
        };
        Self {
            content,
            image_refs,
            video_refs,
            mermaid,
            may_have_mermaid: has_mermaid,
            rendered_cache: RefCell::new(None),
        }
    }

    /// Create an empty block for streaming.
    pub fn streaming() -> Self {
        Self {
            content: MarkdownContent::streaming(),
            image_refs: Vec::new(),
            video_refs: Vec::new(),
            mermaid: MermaidContent::default(),
            may_have_mermaid: false,
            rendered_cache: RefCell::new(None),
        }
    }

    /// Push a streaming chunk of markdown text.
    pub fn push_chunk(&mut self, chunk: &str) {
        if !self.may_have_mermaid && (chunk.contains('`') || chunk.contains('~')) {
            self.may_have_mermaid = true;
        }
        self.content.push_chunk(chunk);
    }

    /// Push a chunk without rendering immediately.
    pub fn push_chunk_deferred(&mut self, chunk: &str) {
        if !self.may_have_mermaid && (chunk.contains('`') || chunk.contains('~')) {
            self.may_have_mermaid = true;
        }
        self.content.push_chunk_deferred(chunk);
    }

    /// Get the source markdown text.
    pub fn text(&self) -> String {
        self.content.text()
    }

    /// Whether the source markdown is empty (zero-alloc, unlike `text()`).
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Finish streaming and do a full re-render for safety.
    pub fn finish(&mut self) {
        self.content.finish();
        let (image_refs, video_refs, has_mermaid) = self.content.with_source(|text| {
            (
                crate::ui::scrollback::media::extract_image_refs(text),
                crate::ui::scrollback::media::extract_video_refs(text),
                text.contains("mermaid") || text.contains("Mermaid"),
            )
        });
        self.image_refs = image_refs;
        self.video_refs = video_refs;
        self.may_have_mermaid = has_mermaid;
        // Detection runs once the render is final, after the renderer freezes, never per streaming chunk
        self.mermaid = if has_mermaid {
            self.content.mermaid_content()
        } else {
            MermaidContent::default()
        };
        *self.rendered_cache.borrow_mut() = None;
    }

    /// The detected Mermaid diagrams for this message (empty until finished or constructed from complete text).
    pub fn mermaid(&self) -> &MermaidContent {
        &self.mermaid
    }

    /// Set the raw mode, re-rendering if it changed.
    pub fn set_raw_mode(&mut self, raw: bool) {
        self.content.set_raw_mode(raw);
        *self.rendered_cache.borrow_mut() = None;
    }

    /// Access the underlying markdown content (for viewer item building).
    pub fn content(&self) -> &MarkdownContent {
        &self.content
    }

    /// Evict rebuildable wrap and rendered-mermaid caches when scrolled far off-screen.
    pub fn evict_render_caches(&self) {
        self.content.evict_wrap_cache();
        *self.rendered_cache.borrow_mut() = None;
    }

    /// Mutable access to the underlying markdown content.
    pub fn content_mut(&mut self) -> &mut MarkdownContent {
        &mut self.content
    }

    /// Get copyable text for this block.
    /// When `raw` is true, returns the raw markdown source.
    /// When `raw` is false, returns the rendered text (styles stripped).
    pub fn copy_text(&self, raw: bool) -> String {
        if raw {
            self.content.text()
        } else {
            self.content.rendered_plain_text()
        }
    }
}

impl AgentMessageBlock {
    /// Resolve the diagram display mode from the user setting without building `output()`; cheap enough to gate the per-frame affordance path.
    fn mermaid_display_mode(
        &self,
        appearance: &AppearanceConfig,
    ) -> mermaid_content::MermaidDisplay {
        // Minimal mode commits static text with no draw loop to paint the clickable affordance row, so suppress it there
        // The diagram art still renders; its source stays natively selectable
        // The inline-overlay force-off flag is set iff minimal
        mermaid_content::mermaid_display_static(
            appearance.render_mermaid,
            !cfg!(feature = "mermaid")
                || crate::engine::terminal::image::scrollback_inline_overlay_forced_off(),
        )
    }

    /// Whether this block currently has at least one closed ` ```mermaid ` diagram ready to render
    /// (works both after `finish()` and immediately during streaming once a fence closes).
    fn has_active_mermaid(&self) -> bool {
        if !self.mermaid.is_empty() {
            return true;
        }
        self.may_have_mermaid && self.content.has_closed_mermaid_blocks()
    }

    /// Compute or reuse the cached `(output, media, affordances)` tuple for `ctx`.
    /// Keyed on `(width, generation, theme, render_mermaid, inline_active)` so `output()`,
    /// `inline_media_placements()`, and `diagram_affordances()` never rebuild 3 times per frame.
    fn with_rendered_cache<R>(&self, ctx: &BlockContext, f: impl FnOnce(&RenderedCache) -> R) -> R {
        let inline_active = mermaid_content::inline_mermaid_active_for(
            ctx.appearance.render_mermaid,
            ctx.inline_media_active(),
        );
        let key = RenderedCacheKey {
            width: ctx.width,
            generation: self.content.generation(),
            theme: Theme::current_kind(),
            render_mermaid: ctx.appearance.render_mermaid,
            inline_active,
            native_scrollback_media: ctx.native_scrollback_media,
        };

        let needs_rebuild = self
            .rendered_cache
            .borrow()
            .as_ref()
            .is_none_or(|cached| cached.key != key);

        if needs_rebuild {
            let mut out = self.content.output(ctx.width as usize);
            let live_mermaid = if self.mermaid.is_empty() {
                Some(self.content.mermaid_content())
            } else {
                None
            };
            let mermaid = live_mermaid.as_ref().unwrap_or(&self.mermaid);
            let ranges = self.content.mermaid_block_ranges();
            let with_affordances = !ctx.native_scrollback_media
                && !self.mermaid.is_empty()
                && self.mermaid_display_mode(&ctx.appearance)
                    == mermaid_content::MermaidDisplay::Affordances;

            #[cfg(all(feature = "mermaid", feature = "inline-image"))]
            let (media, affordances) = if inline_active {
                mermaid_content::apply_inline_mermaid_diagrams(
                    &mut out,
                    &ranges,
                    ctx.width,
                    with_affordances,
                    |idx| mermaid.source(idx).unwrap_or_default().to_string(),
                )
            } else if with_affordances {
                let a = mermaid_content::apply_affordance_rows(&mut out, &ranges, |idx| {
                    mermaid.source(idx).unwrap_or_default().to_string()
                });
                (Vec::new(), a)
            } else {
                (Vec::new(), Vec::new())
            };

            #[cfg(not(all(feature = "mermaid", feature = "inline-image")))]
            let (media, affordances) = {
                let a = if with_affordances {
                    mermaid_content::apply_affordance_rows(&mut out, &ranges, |idx| {
                        mermaid.source(idx).unwrap_or_default().to_string()
                    })
                } else {
                    Vec::new()
                };
                (Vec::new(), a)
            };

            *self.rendered_cache.borrow_mut() = Some(RenderedCache {
                key,
                output: out,
                media,
                affordances,
            });
        }

        let guard = self.rendered_cache.borrow();
        f(guard.as_ref().expect("rendered cache populated"))
    }
}

impl BlockContent for AgentMessageBlock {
    fn output(&self, ctx: &BlockContext) -> BlockOutput {
        // Common path: no closed diagrams (or raw mode) renders plain markdown with zero extra work.
        if ctx.raw || !self.has_active_mermaid() {
            return self.content.output(ctx.width as usize);
        }
        self.with_rendered_cache(ctx, |c| c.output.clone())
    }

    fn inline_media_placements(
        &self,
        ctx: &BlockContext,
    ) -> Vec<crate::ui::scrollback::block::AnchoredMedia> {
        if ctx.raw
            || !mermaid_content::inline_mermaid_active_for(
                ctx.appearance.render_mermaid,
                ctx.inline_media_active(),
            )
            || !self.has_active_mermaid()
        {
            return Vec::new();
        }
        self.with_rendered_cache(ctx, |c| c.media.clone())
    }

    fn diagram_affordances(&self, ctx: &BlockContext) -> Vec<mermaid_content::DiagramAffordance> {
        // Affordance rows exist only under the affordance display with diagrams
        // For every other (much more common) case, return without building output()
        if ctx.raw
            || self.mermaid.is_empty()
            || self.mermaid_display_mode(&ctx.appearance)
                != mermaid_content::MermaidDisplay::Affordances
        {
            return Vec::new();
        }
        self.with_rendered_cache(ctx, |c| c.affordances.clone())
    }

    fn estimate_extra_rows(&self, appearance: &AppearanceConfig) -> u16 {
        // Each diagram inserts one treatment row (affordance row or fallback caption) into output() that the source-text estimate can't see
        // Count one per diagram (a safe over-estimate if a range is empty) so the off-screen estimate never under-reserves
        // Raw mode and the `off` setting add no such row
        if self.mermaid.is_empty()
            || self.content.is_raw()
            || self.mermaid_display_mode(appearance) == mermaid_content::MermaidDisplay::SourceOnly
        {
            return 0;
        }
        self.mermaid.len() as u16
    }

    fn accent(&self, _ctx: &BlockContext) -> Option<AccentStyle> {
        None
    }

    fn has_vpad_for(&self, _appearance: &AppearanceConfig) -> bool {
        false
    }

    fn has_raw_mode(&self) -> bool {
        true
    }

    fn is_foldable(&self) -> bool {
        false
    }

    fn image_references(&self) -> &[crate::ui::scrollback::media::ScrollbackImageRef] {
        &self.image_refs
    }

    fn video_references(&self) -> &[crate::ui::scrollback::media::ScrollbackVideoRef] {
        &self.video_refs
    }
}
