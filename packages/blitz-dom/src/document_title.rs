//! Document titles use ordinary-tree selection and direct child Text content.
//! https://html.spec.whatwg.org/multipage/dom.html#document.title
use crate::{BaseDocument, DocumentMutator, DomString, NodeBudgetExceeded, NodeId, QualName, ns};

/// The native mutation closure, exposed so embedders can admit retained payload.
#[derive(Clone, Debug)]
pub enum DocumentTitleEdit {
    Existing(NodeId),
    Create {
        parent: NodeId,
        name: QualName,
        before: Option<NodeId>,
    },
}

#[derive(Clone, Copy, Default)]
pub(crate) enum SvgTitleTarget {
    #[default]
    None,
    Local(NodeId),
    Foreign,
    // A pre-populated root notifies its HTML title before Chrome switches
    // document-element selection to SVG. SVG writes then have no SVG target.
    HtmlAtInsertion(NodeId),
}

// One adapter-sized output across the arena, independent of DOM text.
// A failed notification must report a limit error, never an older value.
const SNAPSHOT_UNITS: usize = 1024 * 1024;

#[derive(Default)]
pub(crate) struct TitleSnapshots {
    values: std::collections::HashMap<NodeId, Option<Box<[u16]>>>,
    used: usize,
}

impl TitleSnapshots {
    pub(crate) fn remove(&mut self, document: NodeId) {
        if let Some(Some(value)) = self.values.remove(&document) {
            self.used -= value.len();
        }
    }

    fn read(&self, document: NodeId, limit: usize) -> Option<DomString> {
        let Some(entry) = self.values.get(&document) else {
            return Some(DomString::default());
        };
        let units = entry.as_ref()?;
        (units.len() <= limit).then(|| DomString::from_utf16(units.to_vec()))
    }
}

impl BaseDocument {
    /// A later HTML title notification can invalidate a foreign registration
    /// before its target returns or the embedder next builds its GC graph.
    pub fn has_foreign_svg_title(&self, document: NodeId) -> bool {
        self.get_node(document).is_some_and(|node| {
            matches!(&node.data, crate::NodeData::Document(data)
                if matches!(data.svg_title_target, SvgTitleTarget::Foreign))
        })
    }

    /// The appropriate title element, including SVG's direct-child rule.
    pub fn document_title_element(&self, document: NodeId) -> Option<NodeId> {
        let root = self.document_title_root(document)?;
        if self.title_name_is(root, ns!(svg), "svg") {
            return self.nodes[root]
                .children
                .iter()
                .copied()
                .find(|&id| self.title_name_is(id, ns!(svg), "title"));
        }
        self.first_html_title(document)
    }

    fn first_html_title(&self, root: NodeId) -> Option<NodeId> {
        if self.title_name_is(root, ns!(html), "title") {
            return Some(root);
        }
        let mut work = self.nodes[root]
            .children
            .iter()
            .rev()
            .copied()
            .collect::<Vec<_>>();
        while let Some(id) = work.pop() {
            if self.title_name_is(id, ns!(html), "title") {
                return Some(id);
            }
            work.extend(self.nodes[id].children.iter().rev().copied());
        }
        None
    }

    /// On committed cross-arena adoption, hand the embedder the directed
    /// registrations whose targets moved. The registering document can differ
    /// from the current owner after a previous same-arena adoption.
    pub fn take_moved_svg_titles(
        &mut self,
        moved: &std::collections::HashMap<NodeId, NodeId>,
    ) -> Vec<(NodeId, NodeId)> {
        let mut registrations = Vec::new();
        if !moved
            .keys()
            .any(|&id| self.title_name_is(id, ns!(svg), "title"))
        {
            return registrations;
        }
        for (document, node) in self.nodes.iter_mut() {
            if let crate::NodeData::Document(data) = &mut node.data
                && let SvgTitleTarget::Local(title) = data.svg_title_target
                && let Some(&destination) = moved.get(&title)
            {
                data.svg_title_target = SvgTitleTarget::Foreign;
                registrations.push((document, destination));
            }
        }
        registrations
    }

    /// Restore a registration when the adopted title returns to this arena.
    pub fn restore_svg_title(&mut self, document: NodeId, title: NodeId) {
        if self.has_foreign_svg_title(document)
            && self.get_node(title).is_some()
            && self.title_name_is(title, ns!(svg), "title")
            && let Some(node) = self.nodes.get_mut(document)
            && let crate::NodeData::Document(data) = &mut node.data
        {
            data.svg_title_target = SvgTitleTarget::Local(title);
        }
    }

    fn snapshot_title(&mut self, document: NodeId, title: NodeId) {
        self.title_snapshots.remove(document);
        let available = SNAPSHOT_UNITS - self.title_snapshots.used;
        let value = self
            .normalized_title(title, available)
            .map(Vec::into_boxed_slice);
        if let Some(units) = &value {
            self.title_snapshots.used += units.len();
        }
        self.title_snapshots.values.insert(document, value);
    }

    /// Admit the normalized output, including a pending collapsed space, before
    /// appending any code units. Ignored descendants never allocate text output.
    ///
    /// In non-SVG documents with SVG roots, read the last HTML title
    /// notification (initially empty), even after its SVG target moves.
    /// If the arena could not retain that value, return None until a new
    /// notification succeeds. Freeing space cannot reconstruct past text.
    pub fn document_title_with_limit(
        &self,
        document: NodeId,
        max_units: usize,
    ) -> Option<DomString> {
        let root = self.document_title_root(document);
        if self.title_snapshots.values.contains_key(&document)
            || root.is_some_and(|id| self.title_name_is(id, ns!(svg), "svg"))
                && self.document_metadata(document).document_type != crate::DocumentType::Svg
        {
            return self.title_snapshots.read(document, max_units);
        }
        let Some(title) = self.document_title_element(document) else {
            return Some(DomString::default());
        };
        self.normalized_title(title, max_units)
            .map(DomString::from_utf16)
    }

    fn normalized_title(&self, title: NodeId, max_units: usize) -> Option<Vec<u16>> {
        let mut output = Vec::new();
        let mut pending_space = false;
        for &child in &self.nodes[title].children {
            let Some(text) = self.nodes[child].text_data() else {
                continue;
            };
            for unit in text.content.utf16_units() {
                // Chrome folds C0 controls except vertical tab, plus space and DEL.
                if matches!(unit, 0..=10 | 12..=32 | 127) {
                    pending_space = !output.is_empty();
                    continue;
                }
                let additional = 1 + usize::from(pending_space);
                if additional > max_units.saturating_sub(output.len()) {
                    return None;
                }
                if pending_space {
                    output.push(32);
                }
                output.push(unit);
                pending_space = false;
            }
        }
        Some(output)
    }

    /// No mutation occurs while inspecting this plan. Callers must use it without
    /// yielding or running script before the admitted native mutation.
    pub fn document_title_edit(&self, document: NodeId) -> Option<DocumentTitleEdit> {
        let root = self.document_title_root(document)?;
        let svg = self.title_name_is(root, ns!(svg), "svg");
        if !svg && self.nodes[root].element_data()?.name.ns != ns!(html) {
            return None;
        }
        // Only SVG documents register SVG title children on insertion or
        // removal in Chrome. Other documents keep the registered target
        // across root replacement, removal and same-arena adoption.
        let target =
            if svg && self.document_metadata(document).document_type != crate::DocumentType::Svg {
                let crate::NodeData::Document(data) = &self.nodes[document].data else {
                    return None;
                };
                match data.svg_title_target {
                    SvgTitleTarget::Local(id) => self.get_node(id).map(|_| id),
                    SvgTitleTarget::HtmlAtInsertion(id) if self.tree_root(id) == document => {
                        return None;
                    }
                    SvgTitleTarget::HtmlAtInsertion(_)
                    | SvgTitleTarget::None
                    | SvgTitleTarget::Foreign => None,
                }
            } else {
                self.document_title_element(document)
            };
        if let Some(title) = target {
            return Some(DocumentTitleEdit::Existing(title));
        }
        // Preserve the shared head lookup, including Chrome's HTML div-root edge.
        let parent = if svg {
            root
        } else {
            self.document_head(document)?
        };
        Some(DocumentTitleEdit::Create {
            parent,
            name: QualName::new(None, if svg { ns!(svg) } else { ns!(html) }, "title".into()),
            before: svg
                .then(|| self.nodes[parent].children.first().copied())
                .flatten(),
        })
    }

    fn document_title_root(&self, document: NodeId) -> Option<NodeId> {
        let node = self.get_node(document)?;
        if !matches!(node.data, crate::NodeData::Document(_)) {
            return None;
        }
        node.children
            .iter()
            .copied()
            .find(|&id| self.nodes[id].element_data().is_some())
    }

    fn title_name_is(&self, id: NodeId, namespace: crate::Namespace, local: &str) -> bool {
        self.nodes[id].element_data().is_some_and(|element| {
            element.name.ns == namespace && element.name.local.as_ref() == local
        })
    }
}

impl DocumentMutator<'_> {
    pub(crate) fn title_children_changed(&mut self, parent: NodeId) {
        if !self.doc.title_snapshots.values.is_empty() {
            let document = self.doc.node_document(parent);
            if let crate::NodeData::Document(data) = &self.doc.nodes[document].data
                && let SvgTitleTarget::HtmlAtInsertion(id) = data.svg_title_target
                && self.doc.tree_root(id) != document
            {
                self.doc.title_snapshots.remove(document);
            }
        }
        if self.doc.title_name_is(parent, ns!(html), "title") {
            self.register_mixed_title(parent, 0..0);
        }
    }

    // Chrome processes insertion notifications in tree order. Blitz splices
    // the entire batch first, so later siblings must be hidden when selecting
    // the first direct SVG title at the last HTML title notification.
    pub(crate) fn title_nodes_inserted(&mut self, parent: NodeId, added: &[NodeId], index: usize) {
        if self.doc.title_name_is(parent, ns!(html), "title") {
            self.register_mixed_title(parent, 0..0);
            return;
        }
        // Ignore unrelated insertions before scanning a potentially long
        // document prologue or walking the parent chain.
        let Some(last) = added
            .iter()
            .rposition(|&node| self.doc.first_html_title(node).is_some())
        else {
            return;
        };
        self.register_mixed_title(parent, index + last + 1..index + added.len());
    }

    fn register_mixed_title(&mut self, parent: NodeId, later_siblings: std::ops::Range<usize>) {
        let document = self.doc.node_document(parent);
        let Some(root) = self.doc.document_title_root(document) else {
            return;
        };
        if self.doc.tree_root(parent) != document {
            return;
        }
        if !self.doc.title_name_is(root, ns!(svg), "svg")
            || self.doc.document_metadata(document).document_type == crate::DocumentType::Svg
        {
            self.doc.title_snapshots.remove(document);
            return;
        }
        if parent == document {
            if let Some(html) = self.doc.first_html_title(root) {
                self.doc.snapshot_title(document, html);
                if let crate::NodeData::Document(data) = &mut self.doc.nodes[document].data {
                    data.svg_title_target = SvgTitleTarget::HtmlAtInsertion(html);
                }
            }
            return;
        }
        let hidden = if parent == root { later_siblings } else { 0..0 };
        let target = self.doc.nodes[root]
            .children
            .iter()
            .enumerate()
            .find(|(i, id)| !hidden.contains(i) && self.doc.title_name_is(**id, ns!(svg), "title"))
            .map_or(SvgTitleTarget::None, |(_, &id)| SvgTitleTarget::Local(id));
        if let SvgTitleTarget::Local(title) = target {
            self.doc.snapshot_title(document, title);
        }
        if let crate::NodeData::Document(data) = &mut self.doc.nodes[document].data {
            data.svg_title_target = target;
        }
    }

    /// Admit the entire title/text mutation before allocating or detaching nodes.
    /// The embedder separately admits retained payload. No parser or JS runs.
    pub fn try_set_document_title(
        &mut self,
        document: NodeId,
        value: DomString,
    ) -> Result<(), NodeBudgetExceeded> {
        let Some(edit) = self.doc.document_title_edit(document) else {
            return Ok(());
        };
        self.doc.check_node_allocation(
            usize::from(matches!(edit, DocumentTitleEdit::Create { .. }))
                + usize::from(!value.is_empty()),
        )?;
        let title = match edit {
            DocumentTitleEdit::Existing(id) => id,
            DocumentTitleEdit::Create {
                parent,
                name,
                before,
            } => {
                let remember = name.ns == ns!(svg)
                    && self.doc.document_metadata(document).document_type
                        != crate::DocumentType::Svg;
                let id = self.create_element(name, Vec::new());
                // A newly created title can always be inserted under the live
                // selected element; the native plan contains no author input.
                if let Some(before) = before {
                    self.insert_nodes_before(before, &[id]);
                } else {
                    self.append_children(parent, &[id]);
                }
                if remember
                    && let crate::NodeData::Document(data) = &mut self.doc.nodes[document].data
                {
                    data.svg_title_target = SvgTitleTarget::Local(id);
                }
                id
            }
        };
        self.set_text_content(title, value);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
