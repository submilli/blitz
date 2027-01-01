use std::collections::HashSet;

use crate::dom_events::EventTargetId;
use crate::{BaseDocument, NodeId};

pub(super) const INLINE_SURVIVOR_LIMIT: usize = 16;

impl BaseDocument {
    /// Release detached native nodes not reachable from engine or embedder roots.
    ///
    /// The embedder must supply every node reachable from its wrappers, parser,
    /// and suspended continuations at an exclusive checkpoint. The graph is
    /// recomputed here; a previously obtained snapshot cannot authorize removal.
    /// This does not dispatch events, process messages, or run layout. Affected
    /// derived caches are scrubbed before slots are freed and marked for rebuild.
    /// Returned generation IDs can be used to prune embedder caches.
    pub fn reclaim_detached_nodes(&mut self, embedder_roots: &[NodeId]) -> Vec<NodeId> {
        // Native work already roots the document. Only embedders need its
        // incoming ownership edges in the snapshot.
        let graph = self.collect_reachability(Some(self.root_node_id));
        // The tree still has exactly the generations captured by this fresh graph.
        let live = graph.retained_with(embedder_roots, |id| self.nodes.contains_exact_id(id));
        let mut dead = graph.nodes;
        // When few nodes survive, a short inline scan avoids hashing every
        // discarded ID. Keep the scan bounded for larger live documents.
        if live.len() <= INLINE_SURVIVOR_LIMIT {
            let survivors: smallvec::SmallVec<[NodeId; INLINE_SURVIVOR_LIMIT]> =
                live.iter().copied().collect();
            dead.retain(|id| !survivors.contains(id));
        } else {
            dead.retain(|id| !live.contains(id));
        }
        if dead.is_empty() {
            return dead;
        }
        super::caches::prune(self, &live);
        self.prune_reclaimed_indexes(&live);
        self.prune_attribute_records_for_tree(&live);
        for &id in &dead {
            self.title_snapshots.remove(id);
            self.parser_forms.remove(id);
            self.event_listeners.remove_target(EventTargetId::Node(id));
        }
        self.nodes.remove_swept(&dead);
        dead
    }

    fn prune_reclaimed_indexes(&mut self, live: &HashSet<NodeId>) {
        self.nodes_to_id.retain(|_, ids| {
            ids.retain(|id| live.contains(id));
            !ids.is_empty()
        });
        self.inert_documents.retain(|id| live.contains(id));
        self.shadow_hosts.retain(|id| live.contains(id));
        self.scrollbar_activity.retain(|id, _| live.contains(id));
        self.snapshots.retain(|node, _| {
            self.nodes
                .node_for_style_identity(node.id())
                .is_some_and(|id| live.contains(&id))
        });
        self.animations.sets.write().retain(|key, _| {
            self.nodes
                .node_for_style_identity(key.node.id())
                .is_some_and(|id| live.contains(&id))
        });
        let guard = self.guard.read();
        let previous_sheets = self.nodes_to_stylesheet.len();
        self.nodes_to_stylesheet.retain(|id, sheet| {
            if live.contains(id) {
                return true;
            }
            self.stylist.remove_stylesheet(sheet.clone(), &guard);
            false
        });
        if previous_sheets != self.nodes_to_stylesheet.len() {
            self.stylesheet_generation += 1;
            self.stylist
                .force_stylesheet_origins_dirty(style::stylesheets::OriginSet::all());
        }
        for &id in live {
            if let Some(styles) = &mut self.nodes[id].shadow_styles {
                let before = styles.sheets.len();
                styles.sheets.retain(|id, _| live.contains(id));
                styles.dirty |= before != styles.sheets.len();
            }
        }
    }
}
