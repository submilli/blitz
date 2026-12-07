//! Resolve style and layout

use blitz_traits::{node_id::NodeId, shell::Viewport};
use std::cell::RefCell;

use debug_timer::debug_timer;
use kurbo::{Affine, Rect};
use parley::LayoutContext;
use selectors::Element as _;
use style::dom::TDocument;

#[cfg(feature = "parallel-construct")]
use rayon::prelude::*;

// FIXME: static thread_local FontCtx isn't necessarily correct in multi-document context.
// Should use thread_local crate with ThreadLocal value store in the Document.
thread_local! {
    pub(crate) static LAYOUT_CTX: RefCell<Option<Box<LayoutContext<TextBrush>>>> = const { RefCell::new(None) };
}

use taffy::AvailableSpace;

use crate::{
    BaseDocument,
    layout::{
        box_depth::{box_depth, construct_at_box_depth, past_box_depth},
        construct::{
            ConstructionTask, ConstructionTaskData, ConstructionTaskResult,
            ConstructionTaskResultData, LayoutChildren, build_inline_layout_into,
            collect_layout_children,
        },
        damage::{ALL_DAMAGE, CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC},
    },
    node::{NodeFlags, TextBrush},
};

/// Resolves overlapping document trees during one script-free rendering opportunity.
/// Start a fresh pass after script, DOM mutations or an independent geometry flush.
#[derive(Default)]
pub struct RenderPass {
    /// The embedding depth affects box construction even at the same viewport size.
    resolved_depths: std::collections::HashMap<usize, usize>,
}

impl RenderPass {
    pub fn resolve(&mut self, document: &mut BaseDocument, time: f64) {
        document.resolve_in_pass(time, Some(self));
    }
}

impl BaseDocument {
    /// Ingest resource completions, then restyle and lay out the tree.
    pub fn resolve(&mut self, current_time_for_animations: f64) {
        self.resolve_in_pass(current_time_for_animations, None);
    }

    fn resolve_in_pass(&mut self, time: f64, mut pass: Option<&mut RenderPass>) {
        if self.drain_document_messages()
            && let Some(pass) = pass.as_deref_mut()
        {
            pass.resolved_depths.remove(&self.id());
        }
        // Normal rendering waits for critical sheets to avoid painting an
        // incomplete cascade and starting transitions from unstyled values.
        if self.has_pending_critical_resources() {
            return;
        }
        self.layout_document_tree(time, true, pass);
    }

    /// Synchronous geometry reads flush rendering without delivering queued
    /// resource completions in the middle of the caller's script.
    pub fn flush_style_and_layout(&mut self, current_time_for_animations: f64) {
        self.layout_document_tree(current_time_for_animations, false, None);
    }

    /// Measure an embedding element before attaching a child document. Only
    /// its owner participates in layout, so sibling documents keep queued
    /// resource completions until their next rendering opportunity.
    pub fn measure_frame_viewport(&mut self, node: NodeId, time: f64) -> Option<Viewport> {
        self.get_node(node)?.element_data()?;
        self.layout_this_document(time);
        self.frame_viewport(node)
    }

    fn frame_viewport(&self, node: NodeId) -> Option<Viewport> {
        let host = self.get_node(node)?;
        let element = host.element_data()?;
        let (width, height) = if element.name.local == markup5ever::local_name!("iframe") {
            self.frame_content_sizes
                .get(&node)
                .copied()
                .unwrap_or_default()
        } else {
            let layout = host.final_layout();
            (layout.content_box_width(), layout.content_box_height())
        };
        let mut viewport = self.get_viewport();
        let scale = viewport.scale();
        viewport.window_size = ((width * scale) as u32, (height * scale) as u32);
        Some(viewport)
    }

    fn layout_this_document(&mut self, current_time_for_animations: f64) -> bool {
        // Geometry/style reads commonly pass zero. They must not rewind an
        // animation timeline already advanced by the embedder's rendering clock.
        self.advance_animation_time(current_time_for_animations);
        let current_time_for_animations = self.animation_time;
        if TDocument::as_node(&self.root_node())
            .first_element_child()
            .is_none()
        {
            #[cfg(feature = "tracing")]
            tracing::warn!("No DOM - not resolving");
            return false;
        }

        // Shadow hosts style and lay out their shadow trees (the flat tree),
        // each with its own stylesheets.
        self.compose_shadow_trees();
        self.flush_shadow_styles();

        // Synchronous reads must reflect changes to loaded sheets even while
        // another sheet is pending. They never deliver that pending response.

        self.resolve_scroll_animation();

        // Drop scrollbar-activity entries whose fade-out has finished (also
        // sheds entries for removed nodes).
        {
            use crate::node::scrollbar::{FADE_DELAY, FADE_DURATION};
            let now = self.now_ms();
            self.scrollbar_activity.retain(|_, last| {
                now - *last < (FADE_DELAY + FADE_DURATION).as_secs_f64() * 1000.0
            });
        }

        let root_node_id = self.root_element().id;
        debug_timer!(timer, feature = "log-phase-times");

        // Apply any device changes (viewport resize, zoom, color-scheme, etc)
        // accumulated since the last resolve as a single device rebuild.
        self.flush_pending_device_changes();

        // we need to resolve stylist first since it will need to drive our layout bits
        self.resolve_stylist(current_time_for_animations);
        timer.record_time("style");

        // Non-incremental mode is "every node is damaged every frame": mark the
        // whole tree and let the same damage pipeline reconstruct and relayout
        // everything.
        if !self.incremental_layout {
            self.mark_all_damaged();
            timer.record_time("mark_all");
        }

        // Propagate damage flags (from mutation and restyles) up and down the tree
        self.propagate_damage_flags(root_node_id);
        timer.record_time("damage");

        // Fix up tree for layout (insert anonymous blocks as necessary, etc)
        self.resolve_layout_children();
        #[cfg(debug_assertions)]
        self.assert_layout_parents_consistent();
        timer.record_time("construct");

        self.resolve_deferred_tasks();
        // Flush background/mask images from style to dedicated storage on the
        // nodes whose style changed (queued by the style traversal and by
        // pseudo-element box construction), fetching any not-yet-loaded images.
        self.flush_pending_style_images();
        timer.record_time("pconstruct");

        // Next we resolve layout with the data resolved by stlist
        self.resolve_layout();
        timer.record_time("layout");
        self.nodes.bump_geometry_generation();

        // Resolve transforms
        self.resolve_transforms(root_node_id);
        timer.record_time("transform");

        // Build paint children / stacking contexts for damaged subtrees. Runs
        // after layout and transforms so that stacking-context roots created by
        // this frame's transforms are picked up, and before damage is cleared.
        self.build_paint_tree(root_node_id);
        timer.record_time("paint_tree");

        // Clear all damage and dirty flags, walking only subtrees which are
        // marked as (potentially) containing damage.
        let doc_node_id = self.root_node().id;
        self.clear_damage_and_dirty_flags(doc_node_id);
        timer.record_time("c_damage");

        // Re-resolve the hover node from the pointer position against the fresh
        // layout. This must run *after* the damage/dirty flags are cleared
        // above, so that the restyle hint and ancestor `dirty_descendants`
        // flags set by any resulting hover change survive into the next resolve
        // pass (the clearing loop would otherwise wipe them). Any resulting
        // restyle is picked up on the next resolve pass; a redraw is requested
        // if the hovered node actually changes.
        self.refresh_hover();

        timer.print_times(&format!("Document layout({}): ", self.id()));
        true
    }

    fn layout_document_tree(
        &mut self,
        time: f64,
        deliver_resources: bool,
        mut pass: Option<&mut RenderPass>,
    ) {
        debug_timer!(timer, feature = "log-phase-times");
        let resolved = pass.as_ref().is_some_and(|pass| {
            pass.resolved_depths.get(&self.id()) == Some(&self.box_depth_base)
                && time <= self.animation_time
                && self.pending_device_changes.is_empty()
                && !self.root_node().has_dirty_descendants()
                && !self.is_animating()
        });
        if !resolved {
            if !self.layout_this_document(time) {
                return;
            }
            if let Some(pass) = pass.as_deref_mut() {
                pass.resolved_depths.insert(self.id(), self.box_depth_base);
            }
        }
        let time = self.animation_time;
        timer.record_time("owner");
        let mut subdoc_is_animating = false;
        for &node_id in &self.sub_document_nodes {
            let Some(viewport) = self.frame_viewport(node_id) else {
                continue;
            };
            let box_depth_base = self.box_depth_base + box_depth(&self.nodes, node_id) + 1;
            let node = &mut self.nodes[node_id];
            if let Some(mut sub_doc) = node.subdoc_mut().map(|doc| doc.inner_mut()) {
                sub_doc.set_viewport(viewport);
                sub_doc.box_depth_base = box_depth_base;
                if deliver_resources {
                    sub_doc.resolve_in_pass(time, pass.as_deref_mut());
                } else {
                    sub_doc.flush_style_and_layout(time);
                }
                subdoc_is_animating |= sub_doc.is_animating();
            }
        }
        self.subdoc_is_animating = subdoc_is_animating;
        timer.record_time("subdocs");
        timer.print_times(&format!("Resolve({}): ", self.id()));
    }

    fn resolve_transforms(&mut self, node_id: NodeId) -> Rect {
        if !self.nodes.contains_key(node_id) {
            return Rect::ZERO;
        }

        let scale = self.viewport.scale_f64();

        if !self.nodes[node_id]
            .damage()
            .map(|d| d.contains(style::selector_parser::RestyleDamage::RECALCULATE_OVERFLOW))
            .unwrap_or(false)
        {
            let node = &self.nodes[node_id];
            let location = node.final_layout().location.map(|v| v as f64 * scale);

            let mut transform = Affine::translate((location.x, location.y));
            if let Some(t) = node.transform().as_deref() {
                transform *= *t
            }

            let overflow = *node.scrollable_overflow();
            return transform.transform_rect_bbox(overflow);
        }

        let transform = self.nodes[node_id].set_transform(scale as f32);

        let w = self.nodes[node_id].final_layout().size.width as f64 * scale;
        let h = self.nodes[node_id].final_layout().size.height as f64 * scale;
        let mut overflow = Rect::new(0.0, 0.0, w, h);

        let layout_children = std::mem::take(self.nodes[node_id].layout_children.get_mut());

        if let Some(ref children) = layout_children {
            for &child_id in children {
                // Out-of-flow children are laid out relative to their containing
                // block, not their DOM parent: they are visited (and their overflow
                // accounted for) via the containing block's hoisted list below.
                if self.nodes[child_id].is_out_of_flow() {
                    continue;
                }
                let child_rect_in_self = self.resolve_transforms(child_id);
                overflow = overflow.union(child_rect_in_self);
            }
        }
        let hoisted_children =
            std::mem::take(&mut *self.nodes[node_id].hoisted_children.borrow_mut());
        for &child_id in &hoisted_children {
            if !self.nodes.contains_key(child_id) {
                continue;
            }
            let child_rect_in_self = self.resolve_transforms(child_id);
            overflow = overflow.union(child_rect_in_self);
        }
        *self.nodes[node_id].hoisted_children.borrow_mut() = hoisted_children;
        for pseudo in [self.nodes[node_id].before(), self.nodes[node_id].after()] {
            let Some(pseudo) = pseudo else { continue };
            if self.nodes[pseudo].is_out_of_flow() {
                continue;
            }
            let child_rect_in_self = self.resolve_transforms(pseudo);
            overflow = overflow.union(child_rect_in_self);
        }

        *self.nodes[node_id].scrollable_overflow_mut() = overflow;
        *self.nodes[node_id].layout_children.get_mut() = layout_children;

        let scaled_x = self.nodes[node_id].final_layout().location.x as f64 * scale;
        let scaled_y = self.nodes[node_id].final_layout().location.y as f64 * scale;

        let full = if let Some(t) = transform {
            Affine::translate((scaled_x, scaled_y)) * t
        } else {
            Affine::translate((scaled_x, scaled_y))
        };

        full.transform_rect_bbox(overflow)
    }

    /// Ensure that the layout_children field is populated for all nodes
    pub fn resolve_layout_children(&mut self) {
        resolve_layout_children_recursive(self, self.root_node().id, self.box_depth_base, false);

        /// `rebuild`: construct the box even if undamaged, because an
        /// ancestor at the box depth limit (`box_depth`) omitted it. Returns
        /// whether boxes were omitted or rebuilt for the limit at or below
        /// the node: damage did not invalidate the layouts cached above them.
        fn resolve_layout_children_recursive(
            doc: &mut BaseDocument,
            node_id: NodeId,
            depth: usize,
            rebuild: bool,
        ) -> bool {
            // Anonymous blocks and pseudo-elements can be removed from the slab
            // between render passes. Bail out rather than panicking on a stale key.
            if doc.nodes.get(node_id).is_none() {
                return false;
            }

            let mut damage = doc.nodes[node_id].damage().unwrap_or(ALL_DAMAGE);
            let omitted = doc.nodes[node_id]
                .flags
                .contains(NodeFlags::HAS_OMITTED_BOXES);

            if past_box_depth(depth + 1) {
                return construct_at_box_depth(doc, node_id, damage, rebuild);
            }

            // A box omitted, or whose descendants were omitted, when it sat
            // deeper is constructed again, with them.
            let rebuild = rebuild || omitted;
            let mut changed = rebuild;
            if damage.intersects(CONSTRUCT_FC | CONSTRUCT_BOX) || rebuild {
                //} || flags.contains(NodeFlags::IS_INLINE_ROOT) {

                // Deallocate the anonymous blocks created for this node in the
                // previous construction round. They live only in the slab, so
                // reconstructing without freeing them would leak a slab entry per
                // anonymous block per reconstruction.
                let old_anonymous_blocks = std::mem::take(&mut doc.nodes[node_id].anonymous_blocks);
                for anon_id in old_anonymous_blocks {
                    doc.deallocate_anonymous_block(anon_id);
                }

                let mut collected = LayoutChildren::default();
                collect_layout_children(doc, node_id, &mut collected, depth);
                let layout_children = collected.children;
                doc.nodes[node_id].anonymous_blocks = collected.anonymous_blocks;

                // Recurse into newly collected layout children
                for child_id in layout_children.iter().copied() {
                    changed |= resolve_layout_children_recursive(doc, child_id, depth + 1, rebuild);
                    doc.nodes[child_id].layout_parent.set(Some(node_id));
                    if let Some(mut data) = doc.nodes[child_id]
                        .try_stylo_element_data_mut()
                        .and_then(|s| s.get_mut())
                    {
                        data.damage
                            .remove(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                }

                *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children.clone());
                // *doc.nodes[node_id].paint_children.borrow_mut() = Some(layout_children);

                damage.remove(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            } else {
                //if damage.contains(CONSTRUCT_DESCENDENT) {
                let layout_children = doc.nodes[node_id].layout_children.borrow_mut().take();
                if let Some(layout_children) = layout_children {
                    for child_id in layout_children.iter().copied() {
                        // Anonymous blocks and pseudo-elements can be removed from the
                        // slab between render passes; skip stale IDs.
                        if !doc.nodes.contains_key(child_id) {
                            continue;
                        }
                        changed |=
                            resolve_layout_children_recursive(doc, child_id, depth + 1, false);
                        doc.nodes[child_id].layout_parent.set(Some(node_id));
                    }

                    *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children);
                }

                // damage.remove(CONSTRUCT_DESCENDENT);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            }

            let node = &mut doc.nodes[node_id];
            node.set_damage(damage);
            if changed {
                node.invalidate_layout_cache();
            }
            changed
        }
    }

    /// Every layout child must point back at its container via
    /// `layout_parent`, which `propagate_damage_flags` relies on to reach
    /// anonymous boxes.
    #[cfg(debug_assertions)]
    fn assert_layout_parents_consistent(&self) {
        for (parent_id, node) in self.nodes.iter() {
            if !node.flags.contains(crate::node::NodeFlags::IS_IN_DOCUMENT) {
                continue;
            }
            let Some(children) = node.layout_children.borrow().clone() else {
                continue;
            };
            for child_id in children {
                let Some(child) = self.nodes.get(child_id) else {
                    panic!("layout child {child_id:?} of {parent_id:?} is not in the slab");
                };
                debug_assert_eq!(
                    child.layout_parent.get(),
                    Some(parent_id),
                    "layout_parent of {child_id:?} does not point at its layout container {parent_id:?}"
                );
            }
        }
    }

    pub fn resolve_deferred_tasks(&mut self) {
        let mut deferred_construction_nodes = std::mem::take(&mut self.deferred_construction_nodes);

        // Deduplicate deferred tasks by node_id to avoid redundant work
        deferred_construction_nodes.sort_unstable_by_key(|task| task.node_id);
        deferred_construction_nodes.dedup_by_key(|task| task.node_id);

        #[cfg(feature = "parallel-construct")]
        let iter = deferred_construction_nodes.into_par_iter();
        #[cfg(not(feature = "parallel-construct"))]
        let iter = deferred_construction_nodes.into_iter();

        let results: Vec<ConstructionTaskResult> = iter
            .map(|task: ConstructionTask| match task.data {
                ConstructionTaskData::InlineLayout(mut layout) => {
                    #[cfg(feature = "parallel-construct")]
                    let mut layout_ctx = LAYOUT_CTX
                        .take()
                        .unwrap_or_else(|| Box::new(LayoutContext::new()));
                    #[cfg(feature = "parallel-construct")]
                    let layout_ctx_mut = &mut layout_ctx;

                    #[cfg(feature = "parallel-construct")]
                    let mut font_ctx = self
                        .thread_font_contexts
                        .get_or(|| RefCell::new(Box::new(self.font_ctx.lock().unwrap().clone())))
                        .borrow_mut();
                    #[cfg(feature = "parallel-construct")]
                    let font_ctx_mut = &mut *font_ctx;

                    #[cfg(not(feature = "parallel-construct"))]
                    let layout_ctx_mut = &mut self.layout_ctx;
                    #[cfg(not(feature = "parallel-construct"))]
                    let font_ctx_mut = &mut *self.font_ctx.lock().unwrap();

                    layout.content_widths = None;
                    build_inline_layout_into(
                        &self.nodes,
                        layout_ctx_mut,
                        font_ctx_mut,
                        &mut layout,
                        self.viewport.scale(),
                        task.node_id,
                        task.depth,
                    );

                    #[cfg(feature = "parallel-construct")]
                    {
                        LAYOUT_CTX.set(Some(layout_ctx));
                    }

                    // If layout doesn't contain any inline boxes, then it is safe to populate the content_widths
                    // cache during this parallelized stage.
                    // if layout.layout.inline_boxes().is_empty() {
                    //     layout.content_widths();
                    // }

                    ConstructionTaskResult {
                        node_id: task.node_id,
                        data: ConstructionTaskResultData::InlineLayout(layout),
                    }
                }
            })
            .collect();

        for result in results {
            match result.data {
                ConstructionTaskResultData::InlineLayout(layout) => {
                    self.nodes[result.node_id].clear_layout_cache();
                    self.nodes[result.node_id]
                        .element_data_mut()
                        .unwrap()
                        .inline_layout_data = Some(layout);
                }
            }
        }

        self.deferred_construction_nodes.clear();
    }

    /// Walk the nodes now that they're properly styled and transfer their styles to the taffy style system
    ///
    /// TODO: update taffy to use an associated type instead of slab key
    /// TODO: update taffy to support traited styles so we don't even need to rely on taffy for storage
    pub fn resolve_layout(&mut self) {
        let size = self.stylist.device().au_viewport_size();

        let available_space = taffy::Size {
            width: AvailableSpace::Definite(size.width.to_f32_px()),
            height: AvailableSpace::Definite(size.height.to_f32_px()),
        };

        let root_element_id = crate::taffy_node_id(self.root_element().id);

        // println!("\n\nRESOLVE LAYOUT\n===========\n");

        taffy::compute_root_layout(self, root_element_id, available_space);
        taffy::round_layout(self, root_element_id);

        // println!("\n\n");
        // taffy::print_tree(self, root_node_id)
    }
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
