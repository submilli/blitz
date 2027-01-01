use blitz_traits::node_id::NodeId;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::ops::{Deref, DerefMut};

use crate::custom_elements::{CustomElementReaction, CustomElementState};
use crate::layout::damage::ALL_DAMAGE;
use crate::mutations::MutationRecord;
use crate::net::{ResourceHandler, StylesheetHandler};
use crate::node::{CanvasData, NodeFlags, SpecialElementData};
use crate::stylo_device::DeviceChanges;
use crate::{Attribute, BaseDocument, Document, ElementData, Node, NodeData, QualName, local_name};
// The tests import this macro within their own module.
#[cfg(feature = "file-input")]
use crate::qual_name;
use blitz_traits::shell::Viewport;
use style::Atom;
use style::invalidation::element::restyle_hints::RestyleHint;
use thin_vec::ThinVec;

macro_rules! tag_and_attr {
    ($tag:tt, $attr:tt) => {
        (&local_name!($tag), &local_name!($attr))
    };
}

#[derive(Debug, Clone)]
pub enum AppendTextErr {
    /// The node is not a text node
    NotTextNode,
}

/// Operations that happen almost immediately, but are deferred within a
/// function for borrow-checker reasons.
enum SpecialOp {
    LoadImageInput(NodeId),
    LoadIframe(NodeId),
    LoadStylesheet(NodeId),
    UnloadStylesheet(NodeId),
    LoadCustomPaintSource(NodeId),
    ProcessButtonInput(NodeId),
    UnloadSubDocument(NodeId),
    #[cfg(feature = "custom-widget")]
    UnloadCustomWidget(NodeId),
}

pub(crate) struct Replacement {
    pub removed: NodeId,
    pub fragment: Option<NodeId>,
}

pub struct DocumentMutator<'doc> {
    /// Document is public as an escape hatch, but users of this API should ideally avoid using it
    /// and prefer exposing additional functionality in DocumentMutator.
    pub doc: &'doc mut BaseDocument,

    eager_op_queue: Vec<SpecialOp>,
    pub(crate) unchanged_textarea_children: Option<NodeId>,

    /// An unobservable fragment context must not select its temporary children.
    pub(crate) selection_scratch: Option<NodeId>,

    // Tracked nodes for deferred processing when mutations have completed
    title_node: Option<NodeId>,
    style_nodes: HashSet<NodeId>,

    /// Whether an element/attribute that affect animation status has been seen
    recompute_is_animating: bool,

    /// Whether any mutation that affects rendered output has been performed
    mutations_occurred: bool,

    /// The (latest) node which has been mounted in and had autofocus=true, if any
    #[cfg(feature = "autofocus")]
    node_to_autofocus: Option<NodeId>,
}

impl Drop for DocumentMutator<'_> {
    fn drop(&mut self) {
        self.flush(); // Defined at bottom of file
        self.doc.refresh_dirty_slots();
        self.doc.refresh_custom_form_associations();
        self.doc.dom_generation += 1;
        if self.mutations_occurred {
            self.doc.shell_provider.request_redraw();
        }
    }
}

impl DocumentMutator<'_> {
    pub fn new<'doc>(doc: &'doc mut BaseDocument) -> DocumentMutator<'doc> {
        DocumentMutator {
            doc,
            eager_op_queue: Vec::new(),
            unchanged_textarea_children: None,
            selection_scratch: None,
            title_node: None,
            style_nodes: HashSet::new(),
            recompute_is_animating: false,
            mutations_occurred: false,
            #[cfg(feature = "autofocus")]
            node_to_autofocus: None,
        }
    }

    // Query methods

    pub fn node_has_parent(&self, node_id: NodeId) -> bool {
        self.doc.nodes[node_id].parent.is_some()
    }

    pub fn previous_sibling_id(&self, node_id: NodeId) -> Option<NodeId> {
        self.doc.nodes[node_id].backward(1).map(|node| node.id)
    }

    pub fn next_sibling_id(&self, node_id: NodeId) -> Option<NodeId> {
        self.doc.nodes[node_id].forward(1).map(|node| node.id)
    }

    pub fn parent_id(&self, node_id: NodeId) -> Option<NodeId> {
        self.doc.nodes[node_id].parent
    }

    pub fn last_child_id(&self, node_id: NodeId) -> Option<NodeId> {
        self.doc.nodes[node_id].children.last().copied()
    }

    pub fn child_ids(&self, node_id: NodeId) -> ThinVec<NodeId> {
        self.doc.nodes[node_id].children.iter().copied().collect()
    }

    pub fn element_name(&self, node_id: NodeId) -> Option<&QualName> {
        self.doc.nodes[node_id].element_data().map(|el| &el.name)
    }

    pub fn node_at_path(&self, start_node_id: NodeId, path: &[u8]) -> NodeId {
        let mut current = &self.doc.nodes[start_node_id];
        for i in path {
            let new_id = current.children[*i as usize];
            current = &self.doc.nodes[new_id];
        }
        current.id
    }

    // Node creation methods

    pub fn create_comment_node(&mut self, contents: impl Into<crate::DomString>) -> NodeId {
        self.doc.create_node(NodeData::Comment {
            contents: contents.into(),
        })
    }

    /// A detached, inert `Document` node (for `DOMParser`,
    /// `createHTMLDocument`): it shares this tree's storage but is not the
    /// browsing context's document, so it is never styled or rendered.
    pub fn create_document_node(&mut self) -> NodeId {
        self.doc.create_node(NodeData::Document(Box::default()))
    }

    /// Give a secondary document a browsing context. Inert documents keep
    /// their tree connectivity without the active-document flags and effects.
    pub fn activate_document_node(&mut self, document: NodeId) {
        if self.doc.node_type(document) != crate::dom_api::node_type::DOCUMENT
            || self.doc.nodes[document].flags.is_in_document()
        {
            return;
        }
        self.process_added_subtree(document);
        self.doc.notify_inserted(document);
    }

    /// End the browsing context of a secondary document without destroying
    /// its DOM: retained wrappers can still read the disconnected tree.
    pub fn deactivate_document_node(&mut self, document: NodeId) {
        if self.doc.node_type(document) != crate::dom_api::node_type::DOCUMENT
            || !self.doc.nodes[document].flags.is_in_document()
        {
            return;
        }
        self.doc.notify_removing(document);
        self.process_removed_subtree(document, self.doc.is_recording_custom_element_reactions());
    }

    pub fn create_document_fragment(&mut self) -> NodeId {
        self.doc.create_node(NodeData::DocumentFragment)
    }

    pub fn create_doctype(&mut self, name: &str, public_id: &str, system_id: &str) -> NodeId {
        self.doc.create_node(NodeData::Doctype {
            name: name.to_string(),
            public_id: public_id.to_string(),
            system_id: system_id.to_string(),
        })
    }

    pub fn create_processing_instruction(
        &mut self,
        target: &str,
        contents: impl Into<crate::DomString>,
    ) -> NodeId {
        self.doc.create_node(NodeData::ProcessingInstruction {
            target: target.to_string(),
            contents: contents.into(),
        })
    }

    pub fn create_text_node(&mut self, text: impl Into<crate::DomString>) -> NodeId {
        self.doc.create_text_node(text)
    }

    /// Mark a `<script>` as created by the parser (which runs it itself) and,
    /// for fragment parsing, as already started (so it never runs).
    pub fn mark_script(&mut self, id: NodeId, parser_inserted: bool, already_started: bool) {
        if let Some(el) = self.doc.nodes[id].element_data_mut() {
            el.script_state.parser_inserted |= parser_inserted;
            el.script_state.already_started |= already_started;
        }
    }

    pub fn create_element(&mut self, name: QualName, attrs: Vec<Attribute>) -> NodeId {
        let mut data = ElementData::new(name, attrs);
        data.flush_style_attribute(
            self.doc.guard(),
            &self.doc.style_base_url(self.doc.root_node_id),
        );

        let id = self.doc.create_node(NodeData::Element(Box::new(data)));
        let node = self.doc.get_node_mut(id).unwrap();

        // Initialise style data
        *node.stylo_element_data_mut().ensure_init_mut() = style::data::ElementData {
            damage: ALL_DAMAGE,
            ..Default::default()
        };
        self.queue_image_update_if_sourced(id);
        #[cfg(feature = "svg")]
        self.fe_image_inserted(id);

        id
    }

    pub fn deep_clone_node(&mut self, node_id: NodeId) -> NodeId {
        self.doc.deep_clone_node(node_id)
    }

    /// Create (or return the existing) "template contents" fragment node for a
    /// `<template>` element. The contents node is detached from the tree (so it
    /// is inert: never styled or rendered) and is exposed to JavaScript as the
    /// template's `content` DocumentFragment.
    pub fn template_contents(&mut self, template_id: NodeId) -> NodeId {
        if let Some(contents_id) = self.try_template_contents(template_id) {
            return contents_id;
        }
        let contents_id = self.create_document_fragment();
        self.bind_template_contents(template_id, contents_id);
        contents_id
    }

    pub(crate) fn bind_template_contents(&mut self, template_id: NodeId, contents_id: NodeId) {
        self.set_node_document(contents_id, self.doc.template_document(template_id));
        if let Some(element) = self
            .doc
            .get_node_mut(template_id)
            .and_then(|node| node.element_data_mut())
        {
            element.template_contents = Some(contents_id);
            self.doc.nodes[contents_id].template_host = Some(template_id);
        }
    }

    /// The "template contents" fragment node of a `<template>` element (if any)
    pub fn try_template_contents(&self, template_id: NodeId) -> Option<NodeId> {
        self.doc
            .get_node(template_id)
            .and_then(|node| node.element_data())
            .and_then(|element| element.template_contents)
    }

    // Node mutation methods

    pub fn set_node_text(&mut self, node_id: NodeId, value: impl Into<crate::DomString>) {
        let value = value.into();
        if let Some(old) = self.doc.character_data_dom(node_id) {
            self.doc
                .notify_range_mutation(crate::ranges::RangeMutation::ReplaceData {
                    node: node_id,
                    offset: 0,
                    removed: old.to_utf16().len(),
                    added: value.to_utf16().len(),
                });
        }
        self.set_node_text_raw(node_id, value);
    }

    /// Update rendering and observer records after the caller adjusted ranges.
    pub(crate) fn set_node_text_raw(&mut self, node_id: NodeId, value: crate::DomString) {
        self.doc.split_text_edited(node_id);
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        if let NodeData::Text(text) = &self.doc.nodes[node_id].data {
            let old_value = text.content.clone();
            self.doc.record_mutation(MutationRecord::CharacterData {
                target: node_id,
                old_value,
            });
        }
        let node = &mut self.doc.nodes[node_id];

        let text = match node.data {
            NodeData::Text(ref mut text) => text,
            // TODO: otherwise this is basically element.textContent which is a bit different - need to parse as html
            _ => return,
        };

        let changed = text.content != value;
        if changed {
            self.mutations_occurred |= node_is_in_document;
            text.content = value;
            node.insert_damage(ALL_DAMAGE);
            // Mark ancestors dirty so the style traversal visits this subtree.
            // Without this, the traversal may skip nodes with pending damage.
            node.mark_ancestors_dirty();
            let parent_id = node.parent;

            // Also insert damage on the parent element, since text content changes
            // affect the parent's layout (text may wrap differently, change size, etc.)
            if let Some(parent_id) = parent_id {
                let parent = &mut self.doc.nodes[parent_id];
                parent.insert_damage(ALL_DAMAGE);
            }
            self.damage_select_of_option_text(node_id);

            self.maybe_record_node(parent_id);
        }
        if let Some(parent) = self.doc.nodes[node_id].parent {
            self.textarea_children_changed(parent);
            self.title_children_changed(parent);
        }
    }

    /// Damage the select whose option holds text in an unstyled subtree,
    /// where its damage is otherwise dropped: a select is laid out from its
    /// options' text, and an option's descendants are never styled. The
    /// walk is bounded: label text nested deeper than this is measured
    /// again when the select next rebuilds.
    fn damage_select_of_option_text(&mut self, node_id: NodeId) {
        const MAX_LABEL_NESTING: usize = 32;
        if !self.doc.nodes[node_id].flags.is_in_document() {
            return;
        }
        let mut ancestor = self.doc.nodes[node_id].parent;
        for _ in 0..MAX_LABEL_NESTING {
            let Some(id) = ancestor else {
                return;
            };
            if let Some(select) = self.doc.option_select(id) {
                self.doc.nodes[select].insert_damage(ALL_DAMAGE);
                return;
            }
            if self.doc.nodes[id].primary_styles().is_some() {
                return;
            }
            ancestor = self.doc.nodes[id].parent;
        }
    }

    pub fn append_text_to_node(
        &mut self,
        node_id: NodeId,
        text: &str,
    ) -> Result<(), AppendTextErr> {
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        if let Some(data) = self.doc.nodes[node_id].text_data() {
            let old_value = data.content.clone();
            self.doc.record_mutation(MutationRecord::CharacterData {
                target: node_id,
                old_value,
            });
        }
        let node = &mut self.doc.nodes[node_id];
        node.insert_damage(ALL_DAMAGE);
        node.mark_ancestors_dirty();
        match node.text_data_mut() {
            Some(data) => {
                data.content.push_str(text);
                self.mutations_occurred |= node_is_in_document;
                // A `<style>` (or `<title>`) whose text grew must be
                // re-processed; the parser appends long text in chunks.
                let parent_id = self.doc.nodes[node_id].parent;
                self.maybe_record_node(parent_id);
                if let Some(parent) = parent_id {
                    self.textarea_children_changed(parent);
                    self.title_children_changed(parent);
                }
                Ok(())
            }
            None => Err(AppendTextErr::NotTextNode),
        }
    }

    pub fn add_attrs_if_missing(&mut self, node_id: NodeId, attrs: Vec<Attribute>) {
        let node = &mut self.doc.nodes[node_id];
        node.insert_damage(ALL_DAMAGE);
        let element_data = node.element_data_mut().expect("Not an element");

        let existing_names = element_data
            .attrs
            .iter()
            .map(|e| e.name.clone())
            .collect::<HashSet<_>>();

        for attr in attrs
            .into_iter()
            .filter(|attr| !existing_names.contains(&attr.name))
        {
            self.set_attribute(node_id, attr.name, &attr.value);
        }
    }

    pub fn set_attribute(
        &mut self,
        node_id: NodeId,
        name: QualName,
        value: impl Into<crate::DomString>,
    ) {
        let value = value.into();
        let existed = self.doc.nodes[node_id]
            .element_data()
            .is_some_and(|e| e.attrs().iter().any(|a| a.name == name));
        if name.ns == markup5ever::ns!() && name.local == local_name!("form") {
            self.reset_parser_form_attribute(node_id);
        }
        let sanitize = self.input_sanitization_needed(node_id, &name, Some(value.as_str_lossy()));
        let current_value = self.value_before_sanitizer_change(node_id, &name);
        let cors_before = self.img_cors_setting(node_id, &name);
        let policy_before = self.img_referrer_policy(node_id, &name);
        self.img_source_changed(node_id, &name);
        self.set_attribute_inner(node_id, name.clone(), &value);
        #[cfg(feature = "svg")]
        self.fe_image_source_changed(node_id, &name);
        self.img_cors_setting_changed(node_id, cors_before);
        self.img_referrer_policy_changed(node_id, policy_before);
        self.doc.base_href_changed(node_id, &name);
        self.canvas_dimension_changed(node_id, &name);
        if sanitize {
            self.sanitize_changed_input_value(node_id, &name, current_value);
        }
        self.image_input_attribute_changed(node_id, &name);
        if name.local != local_name!("selected") || !existed {
            self.selection_attribute_changed(node_id, &name);
        }
        if name.ns == markup5ever::ns!() && name.local == local_name!("checked") {
            self.update_default_checkedness(node_id);
        }
    }

    /// HTML canvas reset steps apply only to unqualified width/height attributes.
    fn canvas_dimension_changed(&mut self, node_id: NodeId, name: &QualName) {
        if name.ns != markup5ever::ns!() || !matches!(name.local.as_ref(), "width" | "height") {
            return;
        }
        let Some(element) = self.doc.nodes[node_id].element_data_mut() else {
            return;
        };
        if element.name.ns == markup5ever::ns!(html) && element.name.local == local_name!("canvas")
        {
            element.canvas_dimension_revision = element.canvas_dimension_revision.wrapping_add(1);
        }
    }

    fn set_attribute_inner(
        &mut self,
        node_id: NodeId,
        name: QualName,
        dom_value: &crate::DomString,
    ) {
        let value = dom_value.as_str_lossy();
        let style_base = (name.local.as_ref() == "style").then(|| self.doc.style_base_url(node_id));
        if self.doc.custom_element_state(node_id) == CustomElementState::Custom
            && self.doc.is_recording_custom_element_reactions()
        {
            let old_value = self.doc.nodes[node_id].element_data().and_then(|el| {
                el.attrs()
                    .iter()
                    .find(|a| a.name == name)
                    .map(|a| a.value.clone())
            });
            self.doc
                .record_custom_element_reaction(CustomElementReaction::AttributeChanged {
                    element: node_id,
                    name: name.local.to_string(),
                    namespace: (name.ns != markup5ever::ns!()).then(|| name.ns.to_string()),
                    old_value,
                    new_value: Some(dom_value.clone()),
                });
        }
        if self.doc.observes_dom_changes() {
            let old_value = self.doc.nodes[node_id].element_data().and_then(|el| {
                el.attrs()
                    .iter()
                    .find(|a| a.name == name)
                    .map(|a| a.value.clone())
            });
            self.doc.record_mutation(MutationRecord::Attributes {
                target: node_id,
                name: name.local.to_string(),
                namespace: (name.ns != markup5ever::ns!()).then(|| name.ns.to_string()),
                old_value,
            });
        }
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        if node_is_in_document {
            self.doc.snapshot_node(node_id);

            let node = &mut self.doc.nodes[node_id];
            if let Some(mut data) = node.try_stylo_element_data_mut().and_then(|s| s.get_mut()) {
                data.hint |= RestyleHint::restyle_subtree();
                data.damage.insert(ALL_DAMAGE);
            }
            node.mark_damaged();

            // TODO: make this fine grained / conditional based on ElementSelectorFlags
            let parent = node.parent;
            if let Some(parent_id) = parent {
                let parent = &mut self.doc.nodes[parent_id];
                if let Some(mut data) = parent
                    .try_stylo_element_data_mut()
                    .and_then(|s| s.get_mut())
                {
                    data.hint |= RestyleHint::restyle_subtree();
                }
            }

            // Mark ancestors dirty so the style traversal visits this subtree.
            // Without this, the traversal may skip nodes with pending RestyleHint/damage
            // because it uses dirty_descendants flags to determine which subtrees to visit.
            self.doc.nodes[node_id].mark_ancestors_dirty();
        }

        if name.ns == markup5ever::ns!()
            && name.local == local_name!("id")
            && node_is_in_document
            && self.doc.containing_shadow_root(node_id).is_none()
        {
            if let Some(old_id) = self.doc.nodes[node_id]
                .element_data()
                .map(|element| element.id.clone())
            {
                if let Some(old_id) = old_id {
                    self.doc.remove_from_id_map(&old_id, node_id);
                }
                self.doc.add_to_id_map(value, node_id);
            }
        }

        let node = &mut self.doc.nodes[node_id];

        let NodeData::Element(ref mut element) = node.data else {
            return;
        };

        self.mutations_occurred |= node_is_in_document;
        // If element is a CustomWidget, then Ccall attribute_changed on it
        #[cfg(feature = "custom-widget")]
        if let SpecialElementData::CustomWidget(widget_data) = &mut element.special_data {
            let old_value = element
                .attrs
                .get(&name)
                .as_ref()
                .map(|attr| attr.value.as_str_lossy());
            widget_data
                .widget
                .attribute_changed(&name.local, old_value, Some(value));
        }

        element.attrs.set(name.clone(), dom_value);
        if name.ns != markup5ever::ns!() {
            return;
        }

        // Focusability is cached on the element and comes from these
        // attributes, so it has to follow a change to one of them: a widget
        // that hands the focus around its own children - a menu, a grid -
        // sets their tabindex after creating them.
        if name.local == local_name!("tabindex")
            || name.local == local_name!("href")
            || name.local == local_name!("disabled")
        {
            element.flush_is_focussable();
        }

        if name.local == local_name!("href") {
            element.flush_link_state();
        }

        let tag = &element.name.local;
        let attr = &name.local;

        if *attr == local_name!("type") && *tag == local_name!("style") {
            self.style_nodes.insert(node_id);
            return;
        }

        if *attr == local_name!("media")
            && (*tag == local_name!("style") || *tag == local_name!("link"))
        {
            self.doc.update_owner_stylesheet_media(node_id);
            return;
        }

        if *attr == local_name!("id") {
            element.id = Some(Atom::from(value))
        }

        if *attr == local_name!("style") {
            element.flush_style_attribute(
                &self.doc.guard,
                style_base
                    .as_ref()
                    .expect("style mutations capture their parser base"),
            );
            node.set_restyle_hint(RestyleHint::RESTYLE_STYLE_ATTRIBUTE);
            return;
        }

        if *attr == local_name!("disabled") && element.can_be_disabled() {
            node.disable();
            return;
        }

        // If node if not in the document, then don't apply any special behaviours
        // and simply set the attribute value
        if !node.flags.is_in_document() {
            return;
        }

        if (tag, attr) == tag_and_attr!("canvas", "src") {
            self.load_custom_paint_src(node_id);
        } else if (tag, attr) == tag_and_attr!("link", "href")
            || (tag, attr) == tag_and_attr!("link", "rel")
        {
            self.load_linked_stylesheet(node_id);
        } else if (tag, attr) == tag_and_attr!("iframe", "src")
            || (tag, attr) == tag_and_attr!("iframe", "srcdoc")
        {
            self.load_iframe(node_id);
        }
    }

    pub fn clear_attribute(&mut self, node_id: NodeId, name: QualName) {
        let existed = self.doc.nodes[node_id]
            .element_data()
            .is_some_and(|e| e.attrs().iter().any(|a| a.name == name));
        if existed && name.ns == markup5ever::ns!() && name.local == local_name!("form") {
            self.reset_parser_form_attribute(node_id);
        }
        let sanitize = self.input_sanitization_needed(node_id, &name, None);
        let current_value = self.value_before_sanitizer_change(node_id, &name);
        let cors_before = self.img_cors_setting(node_id, &name);
        let policy_before = self.img_referrer_policy(node_id, &name);
        if existed {
            self.img_source_changed(node_id, &name);
        }
        self.clear_attribute_inner(node_id, name.clone());
        #[cfg(feature = "svg")]
        if existed {
            self.fe_image_source_changed(node_id, &name);
        }
        self.img_cors_setting_changed(node_id, cors_before);
        self.img_referrer_policy_changed(node_id, policy_before);
        if existed {
            self.doc.base_href_changed(node_id, &name);
        }
        if existed && sanitize {
            self.sanitize_changed_input_value(node_id, &name, current_value);
        }
        self.image_input_attribute_changed(node_id, &name);
        if existed {
            self.canvas_dimension_changed(node_id, &name);
            self.selection_attribute_changed(node_id, &name);
            if name.ns == markup5ever::ns!() && name.local == local_name!("checked") {
                self.update_default_checkedness(node_id);
            }
        }
    }

    fn clear_attribute_inner(&mut self, node_id: NodeId, name: QualName) {
        let style_base = (name.local.as_ref() == "style").then(|| self.doc.style_base_url(node_id));
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        if node_is_in_document {
            self.doc.snapshot_node(node_id);

            let node = &mut self.doc.nodes[node_id];

            if let Some(mut data) = node.try_stylo_element_data_mut().and_then(|s| s.get_mut()) {
                data.hint |= RestyleHint::restyle_subtree();
                data.damage.insert(ALL_DAMAGE);
            }
            node.mark_damaged();

            // Mark ancestors dirty so the style traversal visits this subtree.
            // Without this, the traversal may skip nodes with pending RestyleHint/damage.
            node.mark_ancestors_dirty();
        }

        if name.ns == markup5ever::ns!() && name.local == local_name!("id") && node_is_in_document {
            if let Some(old_id) = self.doc.nodes[node_id]
                .element_data()
                .and_then(|element| element.id.clone())
            {
                self.doc.remove_from_id_map(&old_id, node_id);
            }
        }

        let node = &mut self.doc.nodes[node_id];

        let Some(element) = node.element_data_mut() else {
            return;
        };

        let removed_attr = element.attrs.remove(&name);
        let had_attr = removed_attr.is_some();
        if !had_attr {
            return;
        }
        self.doc.record_mutation(MutationRecord::Attributes {
            target: node_id,
            name: name.local.to_string(),
            namespace: (name.ns != markup5ever::ns!()).then(|| name.ns.to_string()),
            old_value: removed_attr.as_ref().map(|a| a.value.clone()),
        });
        if self.doc.custom_element_state(node_id) == CustomElementState::Custom {
            self.doc
                .record_custom_element_reaction(CustomElementReaction::AttributeChanged {
                    element: node_id,
                    name: name.local.to_string(),
                    namespace: (name.ns != markup5ever::ns!()).then(|| name.ns.to_string()),
                    old_value: removed_attr.as_ref().map(|a| a.value.clone()),
                    new_value: None,
                });
        }
        if let Some(attribute) = &removed_attr {
            self.doc
                .detach_attribute_record(node_id, &attribute.name, &attribute.value);
        }
        let node = &mut self.doc.nodes[node_id];
        let Some(element) = node.element_data_mut() else {
            return;
        };
        self.mutations_occurred |= node_is_in_document;

        // If element is a CustomWidget, then call attribute_changed on it
        #[cfg(feature = "custom-widget")]
        if let SpecialElementData::CustomWidget(widget_data) = &mut element.special_data {
            let old_value = removed_attr.as_ref().map(|attr| attr.value.as_str_lossy());
            widget_data
                .widget
                .attribute_changed(&name.local, old_value, None);
        }

        if name.ns != markup5ever::ns!() {
            return;
        }

        if name.local == local_name!("id") {
            element.id = None;
        }

        // As in `set_attribute`: taking one of these away can make the element
        // unfocusable again.
        if name.local == local_name!("tabindex")
            || name.local == local_name!("href")
            || name.local == local_name!("disabled")
        {
            element.flush_is_focussable();
        }

        if name.local == local_name!("href") {
            element.flush_link_state();
        }

        let tag = &element.name.local;
        let attr = &name.local;

        if *attr == local_name!("type") && *tag == local_name!("style") {
            self.style_nodes.insert(node_id);
            return;
        }

        if *attr == local_name!("media")
            && (*tag == local_name!("style") || *tag == local_name!("link"))
        {
            self.doc.update_owner_stylesheet_media(node_id);
            return;
        }

        if *attr == local_name!("disabled") && element.can_be_disabled() {
            node.enable();
            return;
        }

        if *attr == local_name!("style") {
            element.flush_style_attribute(
                &self.doc.guard,
                style_base
                    .as_ref()
                    .expect("style mutations capture their parser base"),
            );
            node.set_restyle_hint(RestyleHint::RESTYLE_STYLE_ATTRIBUTE);
        } else if (tag, attr) == tag_and_attr!("canvas", "src") {
            self.recompute_is_animating = true;
        } else if (tag, attr) == tag_and_attr!("link", "href") {
            self.unload_stylesheet(node_id);
        } else if (tag, attr) == tag_and_attr!("iframe", "srcdoc") && node_is_in_document {
            // Fall back to loading from the `src` attribute (if any)
            self.load_iframe(node_id);
        }
    }

    pub fn set_style_property(&mut self, node_id: NodeId, name: &str, value: &str) {
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        self.doc.set_style_property(node_id, name, value);
        self.mutations_occurred |= node_is_in_document;
    }

    pub fn remove_style_property(&mut self, node_id: NodeId, name: &str) {
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        self.doc.remove_style_property(node_id, name);
        self.mutations_occurred |= node_is_in_document;
    }

    pub fn set_sub_document(&mut self, node_id: NodeId, sub_document: Box<dyn Document>) {
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        self.doc.set_sub_document(node_id, sub_document);
        self.mutations_occurred |= node_is_in_document;
    }

    pub fn remove_sub_document(&mut self, node_id: NodeId) {
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        self.doc.remove_sub_document(node_id);
        self.mutations_occurred |= node_is_in_document;
    }

    #[cfg(feature = "custom-widget")]
    pub fn set_custom_widget(&mut self, node_id: NodeId, widget: Box<dyn crate::Widget>) {
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        self.doc.set_custom_widget(node_id, widget);
        self.mutations_occurred |= node_is_in_document;
    }

    #[cfg(feature = "custom-widget")]
    pub fn remove_custom_widget(&mut self, node_id: NodeId) {
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        self.doc.remove_custom_widget(node_id);
        self.mutations_occurred |= node_is_in_document;
    }

    /// Remove the node from it's parent but don't drop it
    pub fn remove_node(&mut self, node_id: NodeId) {
        if self.doc.observes_dom_changes() {
            if let Some((parent, previous_sibling, next_sibling)) =
                self.doc.position_in_parent(node_id)
            {
                self.doc.record_mutation(MutationRecord::ChildList {
                    target: parent,
                    added: Vec::new(),
                    removed: vec![node_id],
                    previous_sibling,
                    next_sibling,
                });
            }
        }
        self.remove_without_record(node_id);
    }

    pub(crate) fn remove_without_record(&mut self, node_id: NodeId) {
        let notify_disconnect = self.observes_disconnect(node_id);
        let Some(parent_id) = self.unlink(node_id, notify_disconnect) else {
            return;
        };
        self.doc.nodes[parent_id].children.remove_id(node_id);
        self.detached_from(parent_id);
    }

    /// Process `node_id`'s subtree as removed and clear its parent link,
    /// leaving the parent's child list to the caller. Returns the old
    /// parent.
    fn unlink(&mut self, node_id: NodeId, notify_disconnect: bool) -> Option<NodeId> {
        self.doc.notify_removing(node_id);
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        // Process the subtree *before* severing the parent link so that
        // interaction state referencing removed nodes can retarget to the
        // nearest surviving ancestor.
        self.reset_parser_forms_in_subtree(node_id);
        self.process_removed_subtree(node_id, notify_disconnect);
        let node = &mut self.doc.nodes[node_id];
        node.flat_parent.set(crate::node::FlatParent::Dom);
        let parent_id = node.parent.take()?;
        self.doc.refresh_custom_form_associations();
        // Detachment only changes inherited select context for an owned root.
        if self.doc.nodes[node_id].select_owner.is_some() {
            self.selection_inserted(&[node_id]);
        }
        self.mutations_occurred |= node_is_in_document;
        Some(parent_id)
    }

    /// Mark `parent_id` changed once children have been unlinked from it.
    fn detached_from(&mut self, parent_id: NodeId) {
        let parent = &mut self.doc.nodes[parent_id];
        parent.insert_damage(ALL_DAMAGE);
        // Mark ancestors dirty so the style traversal visits this subtree.
        parent.mark_ancestors_dirty();
        self.maybe_record_node(parent_id);
        self.selection_children_changed(parent_id);
        self.textarea_children_changed(parent_id);
        self.title_children_changed(parent_id);
    }

    /// Detach every child without dropping it. Indexed removals preserve the
    /// topology seen by each notification while keeping the batch linear.
    /// It records no mutations: its caller,
    /// `replace_all`, records one for the whole replacement.
    pub(crate) fn detach_children(&mut self, parent_id: NodeId) {
        let children = self.doc.nodes[parent_id].children.as_slice();
        if children.is_empty() {
            return;
        }
        let notify_disconnect = self.observes_disconnect(parent_id);
        if let &[child] = children {
            self.unlink(child, notify_disconnect);
            // Removing the key avoids clearing a formerly wide index by capacity.
            self.doc.nodes[parent_id].children.remove_id(child);
        } else {
            let snapshot = children.to_vec();
            for child in snapshot {
                self.unlink(child, notify_disconnect);
                self.doc.nodes[parent_id].children.remove_id(child);
            }
            self.doc.nodes[parent_id].children.clear();
        }
        self.detached_from(parent_id);
    }

    pub fn remove_and_drop_node(&mut self, node_id: NodeId) -> Option<Node> {
        self.remove_and_drop_node_with(node_id, &mut |_| {})
    }

    /// Like [`Self::remove_and_drop_node`], but calls `on_drop` with the id of
    /// every dropped node (the node itself and all of its descendants).
    pub fn remove_and_drop_node_with(
        &mut self,
        node_id: NodeId,
        on_drop: &mut dyn FnMut(NodeId),
    ) -> Option<Node> {
        self.doc.notify_removing(node_id);
        let node_is_in_document = self.doc.nodes[node_id].flags.is_in_document();
        self.reset_parser_forms_in_subtree(node_id);
        self.process_removed_subtree(node_id, self.observes_disconnect(node_id));

        let node = self.doc.drop_node_ignoring_parent_with(node_id, on_drop);
        self.mutations_occurred |= node_is_in_document;

        // Update child_idx values
        if let Some(parent_id) = node.as_ref().and_then(|node| node.parent) {
            let parent = &mut self.doc.nodes[parent_id];
            parent.insert_damage(ALL_DAMAGE);
            let parent_is_in_doc = parent.flags.is_in_document();

            // TODO: make this fine grained / conditional based on ElementSelectorFlags
            if parent_is_in_doc {
                if let Some(mut data) = parent
                    .try_stylo_element_data_mut()
                    .and_then(|s| s.get_mut())
                {
                    data.hint |= RestyleHint::restyle_subtree();
                }
                // Mark ancestors dirty so the style traversal visits this subtree.
                parent.mark_ancestors_dirty();
            }

            parent.children.remove_id(node_id);
            self.maybe_record_node(parent_id);
            self.selection_children_changed(parent_id);
            self.textarea_children_changed(parent_id);
            self.title_children_changed(parent_id);
        }

        node
    }

    pub fn remove_and_drop_all_children(&mut self, node_id: NodeId) {
        let parent = &mut self.doc.nodes[node_id];
        let parent_is_in_doc = parent.flags.is_in_document();

        // TODO: make this fine grained / conditional based on ElementSelectorFlags
        if parent_is_in_doc {
            if let Some(mut data) = parent
                .try_stylo_element_data_mut()
                .and_then(|s| s.get_mut())
            {
                data.hint |= RestyleHint::restyle_subtree();
            }
            // Mark ancestors dirty so the style traversal visits this subtree.
            parent.mark_ancestors_dirty();
        }

        let children = parent.children.to_vec();
        self.mutations_occurred |= parent_is_in_doc && !children.is_empty();
        let notify_disconnect = self.observes_disconnect(node_id);
        for child_id in children {
            self.doc.notify_removing(child_id);
            self.process_removed_subtree(child_id, notify_disconnect);
            self.doc.nodes[node_id].children.remove_id(child_id);
            let _ = self.doc.drop_node_ignoring_parent(child_id);
        }
        self.maybe_record_node(node_id);
        self.selection_children_changed(node_id);
        self.textarea_children_changed(node_id);
        self.title_children_changed(node_id);
    }

    // Tree mutation methods
    pub fn remove_node_if_unparented(&mut self, node_id: NodeId) {
        self.remove_node_if_unparented_with(node_id, &mut |_| {});
    }

    /// Like [`Self::remove_node_if_unparented`], but calls `on_drop` with the id of
    /// every dropped node (the node itself and all of its descendants).
    pub fn remove_node_if_unparented_with(
        &mut self,
        node_id: NodeId,
        on_drop: &mut dyn FnMut(NodeId),
    ) {
        if let Some(node) = self.doc.get_node(node_id) {
            if node.parent.is_none() {
                self.remove_and_drop_node_with(node_id, on_drop);
            }
        }
    }

    /// Remove all of the children from old_parent_id and append them to new_parent_id
    pub fn append_children(&mut self, parent_id: NodeId, child_ids: &[NodeId]) {
        self.insert_children_at(parent_id, child_ids, None, None);
    }

    pub fn insert_nodes_before(&mut self, anchor_node_id: NodeId, new_node_ids: &[NodeId]) {
        let parent_id = self.doc.nodes[anchor_node_id].parent.unwrap();
        self.insert_children_at(parent_id, new_node_ids, Some(anchor_node_id), None);
    }

    /// A replacement combines destination removal and insertion in one record.
    pub(crate) fn insert_children_at(
        &mut self,
        parent_id: NodeId,
        child_ids: &[NodeId],
        anchor: Option<NodeId>,
        replacement: Option<Replacement>,
    ) {
        let old_parents: HashSet<_> = child_ids
            .iter()
            .filter_map(|&id| self.doc.nodes[id].parent)
            .collect();
        let new_parent_is_in_document = self.doc.nodes[parent_id].flags.is_in_document();
        self.mutations_occurred |= new_parent_is_in_document && !child_ids.is_empty();
        // Detach the children from their old parents *before* inserting them into
        // the new parent (matching DOM `insertBefore` semantics). If a child is
        // being moved within the same parent then detaching it after insertion
        // would remove both the old and the newly-inserted entries from the
        // parent's child list, and anchor indices would be computed against a
        // child list that still contains the moved nodes.
        let recording = self.doc.observes_dom_changes();
        let fragment = replacement.as_ref().and_then(|record| record.fragment);
        if recording && let Some(fragment) = fragment {
            self.doc.record_mutation(MutationRecord::ChildList {
                target: fragment,
                added: Vec::new(),
                removed: child_ids.to_vec(),
                previous_sibling: None,
                next_sibling: None,
            });
        }
        let mut detached: HashMap<NodeId, HashSet<NodeId>> = HashMap::new();
        for child_id in child_ids.iter().copied() {
            self.reset_parser_forms_in_subtree(child_id);
            self.doc.notify_removing(child_id);
            let removal = (recording && fragment.is_none())
                .then(|| self.doc.position_in_parent(child_id))
                .flatten();
            if let Some((old_parent, previous_sibling, next_sibling)) = removal {
                self.doc.record_mutation(MutationRecord::ChildList {
                    target: old_parent,
                    added: Vec::new(),
                    removed: vec![child_id],
                    previous_sibling,
                    next_sibling,
                });
            }
            let child_was_in_doc = self.doc.nodes[child_id].flags.is_in_document();
            if child_was_in_doc && new_parent_is_in_document {
                self.doc.reset_subtree_scroll_state(child_id);
            }
            let child = &mut self.doc.nodes[child_id];
            self.mutations_occurred |= child_was_in_doc;
            let Some(old_parent_id) = child.parent.take() else {
                continue;
            };

            if child_was_in_doc
                && new_parent_is_in_document
                && self.doc.is_recording_custom_element_reactions()
            {
                self.doc.iter_subtree_mut(child_id, |id, doc| {
                    if doc.custom_element_state(id) == CustomElementState::Custom {
                        doc.record_custom_element_reaction(CustomElementReaction::Disconnected(id));
                    }
                });
            }
            let old_parent = &mut self.doc.nodes[old_parent_id];
            old_parent.insert_damage(ALL_DAMAGE);

            // TODO: make this fine grained / conditional based on ElementSelectorFlags
            if child_was_in_doc {
                if let Some(mut data) = old_parent
                    .try_stylo_element_data_mut()
                    .and_then(|s| s.get_mut())
                {
                    data.hint |= RestyleHint::restyle_subtree();
                }
                // Mark ancestors dirty so the style traversal visits this subtree.
                old_parent.mark_ancestors_dirty();
            }

            if (recording && fragment.is_none()) || self.doc.tree_observer.is_some() {
                // Each record names the siblings as they are at its removal.
                old_parent.children.remove_id(child_id);
            } else {
                detached.entry(old_parent_id).or_default().insert(child_id);
            }
            self.maybe_record_node(old_parent_id);
        }
        // One pass over each old parent's child list, so moving a
        // fragment's many children stays linear.
        for (old_parent_id, children) in detached {
            self.doc.nodes[old_parent_id]
                .children
                .retain(|id| !children.contains(id));
        }

        // A title losing a child must observe the tree before that child
        // can become the direct SVG title at its destination.
        for &old_parent in &old_parents {
            self.title_children_changed(old_parent);
        }

        self.doc.refresh_custom_form_associations();
        let new_parent = &mut self.doc.nodes[parent_id];
        new_parent.insert_damage(ALL_DAMAGE);

        // TODO: make this fine grained / conditional based on ElementSelectorFlags
        if new_parent_is_in_document {
            if let Some(mut data) = new_parent
                .try_stylo_element_data_mut()
                .and_then(|s| s.get_mut())
            {
                data.hint |= RestyleHint::restyle_subtree();
            }
            // Mark ancestors dirty so the style traversal visits this subtree.
            new_parent.mark_ancestors_dirty();
        }

        // A same-parent move can shift the anchor during detachment.
        let index = if let Some(anchor) = anchor {
            let index = new_parent.index_of_child(anchor).unwrap();
            new_parent.children.insert_slice(index, child_ids);
            index
        } else {
            let index = new_parent.children.len();
            new_parent.children.extend_from_slice(child_ids);
            index
        };

        if !child_ids.is_empty() {
            self.doc
                .notify_range_mutation(crate::ranges::RangeMutation::Insert {
                    parent: parent_id,
                    index,
                    count: child_ids.len(),
                });
        }

        for child_id in child_ids.iter().copied() {
            self.set_node_document(child_id, self.doc.node_document(parent_id));
            let child = &mut self.doc.nodes[child_id];
            let child_was_in_doc = child.flags.is_in_document();
            child.parent = Some(parent_id);
            // Its place in the flat tree is recomputed if the new parent is
            // a shadow host.
            child.flat_parent.set(crate::node::FlatParent::Dom);

            if new_parent_is_in_document && !child_was_in_doc {
                self.process_added_subtree(child_id);
            } else if !new_parent_is_in_document && child_was_in_doc {
                self.process_removed_subtree(
                    child_id,
                    self.doc.is_recording_custom_element_reactions(),
                );
            } else if child_was_in_doc {
                self.rescope_document_ids(child_id);
                self.rescope_stylesheets(child_id);
            }
            if !new_parent_is_in_document && self.doc.is_connected(child_id) {
                let styles = &mut self.style_nodes;
                self.doc
                    .iter_shadow_including_subtree_mut(child_id, |id, doc| {
                        if doc.nodes[id]
                            .data
                            .is_element_with_tag_name(&local_name!("style"))
                        {
                            styles.insert(id);
                        }
                    });
            }
            if new_parent_is_in_document
                && child_was_in_doc
                && self.doc.is_recording_custom_element_reactions()
            {
                // A move within the document disconnects and reconnects.
                self.doc.iter_subtree_mut(child_id, |id, doc| {
                    if matches!(
                        doc.custom_element_state(id),
                        CustomElementState::Custom | CustomElementState::Undefined
                    ) {
                        doc.record_custom_element_reaction(CustomElementReaction::Connected(id));
                    }
                });
            }
        }

        for &child_id in child_ids {
            self.doc.notify_inserted(child_id);
        }

        if self.doc.observes_dom_changes() && !child_ids.is_empty() {
            let siblings = &self.doc.nodes[parent_id].children;
            if let Some(first) = siblings.position(child_ids[0]) {
                let previous_sibling = first.checked_sub(1).map(|i| siblings[i]);
                let next_sibling = siblings.get(first + child_ids.len()).copied();
                self.doc.record_mutation(MutationRecord::ChildList {
                    target: parent_id,
                    added: child_ids.to_vec(),
                    removed: replacement.iter().map(|record| record.removed).collect(),
                    previous_sibling,
                    next_sibling,
                });
            }
        }

        self.maybe_record_node(parent_id);
        self.selection_inserted(child_ids);
        for old_parent in old_parents {
            self.selection_children_changed(old_parent);
            self.textarea_children_changed(old_parent);
        }
        self.selection_children_changed(parent_id);
        self.textarea_children_changed(parent_id);
        if !child_ids.is_empty() {
            self.title_nodes_inserted(parent_id, child_ids, index);
        }
    }

    // Tree mutation methods (that defer to other methods)
    pub fn insert_nodes_after(&mut self, anchor_node_id: NodeId, new_node_ids: &[NodeId]) {
        match self.next_sibling_id(anchor_node_id) {
            Some(id) => self.insert_nodes_before(id, new_node_ids),
            None => {
                let parent_id = self.parent_id(anchor_node_id).unwrap();
                self.append_children(parent_id, new_node_ids)
            }
        }
    }

    pub fn reparent_children(&mut self, old_parent_id: NodeId, new_parent_id: NodeId) {
        let child_ids = self.doc.nodes[old_parent_id].children.to_vec();
        self.maybe_record_node(old_parent_id);
        self.append_children(new_parent_id, &child_ids);
    }

    pub fn replace_node_with(&mut self, anchor_node_id: NodeId, new_node_ids: &[NodeId]) {
        self.insert_nodes_before(anchor_node_id, new_node_ids);
        self.remove_node(anchor_node_id);
    }

    // === ParentNode / ChildNode mixin mutation methods ===
    //
    // These implement the DOM spec's mutation semantics for the ParentNode and
    // ChildNode mixins (`append`/`prepend`/`replaceChildren` and
    // `before`/`after`/`replaceWith`). Callers pass lists of node ids with
    // string arguments already converted to (detached) text nodes and
    // DocumentFragment arguments already expanded into their children (per the
    // DOM spec's "insert a node" steps).

    /// Detach (rather than drop) any already-parented nodes, so that references
    /// to them (and their descendants) remain valid
    fn detach_all(&mut self, node_ids: &[NodeId]) {
        for node_id in node_ids {
            if self.node_has_parent(*node_id) {
                self.remove_node(*node_id);
            }
        }
    }

    /// The nearest sibling of `anchor_id` (in the direction given by `offset`:
    /// +1 = following, -1 = preceding) which is not in `excluded` — the spec's
    /// "viable next/previous sibling" for ChildNode mutation methods
    fn viable_sibling(
        &self,
        anchor_id: NodeId,
        offset: isize,
        excluded: &[NodeId],
    ) -> Option<NodeId> {
        let node = self.doc.get_node(anchor_id)?;
        let parent = self.doc.get_node(node.parent?)?;
        let mut index = parent.index_of_child(anchor_id)?;
        loop {
            index = index.checked_add_signed(offset)?;
            let sibling_id = *parent.children.get(index)?;
            if !excluded.contains(&sibling_id) {
                return Some(sibling_id);
            }
        }
    }

    /// ParentNode's `prepend()`: insert the nodes at the start of `parent_id`'s
    /// children (ParentNode's `append()` is [`append_children`](Self::append_children))
    pub fn prepend_nodes(&mut self, parent_id: NodeId, node_ids: &[NodeId]) {
        self.detach_all(node_ids);
        match self.child_ids(parent_id).first().copied() {
            Some(first_child_id) => self.insert_nodes_before(first_child_id, node_ids),
            None => self.append_children(parent_id, node_ids),
        }
    }

    /// ParentNode's `replaceChildren()`: replace all of `parent_id`'s children
    /// with the given nodes. The existing children are detached rather than
    /// dropped, so that references to them remain valid.
    pub fn replace_children(&mut self, parent_id: NodeId, node_ids: &[NodeId]) {
        self.detach_all(node_ids);
        for child_id in self.child_ids(parent_id) {
            self.remove_node(child_id);
        }
        self.append_children(parent_id, node_ids);
    }

    /// ChildNode's `before()`: insert the nodes before `anchor_id`. The
    /// insertion point is after the nearest preceding sibling which isn't
    /// itself being inserted (or at the start of the parent if there is none).
    /// Does nothing if the anchor has no parent.
    pub fn before_node(&mut self, anchor_id: NodeId, node_ids: &[NodeId]) {
        let Some(parent_id) = self.parent_id(anchor_id) else {
            return;
        };
        let viable_prev = self.viable_sibling(anchor_id, -1, node_ids);
        self.detach_all(node_ids);
        match viable_prev {
            Some(prev_id) => self.insert_nodes_after(prev_id, node_ids),
            None => match self.child_ids(parent_id).first().copied() {
                Some(first_child_id) => self.insert_nodes_before(first_child_id, node_ids),
                None => self.append_children(parent_id, node_ids),
            },
        }
    }

    /// ChildNode's `after()`: insert the nodes after `anchor_id`. The insertion
    /// point is before the nearest following sibling which isn't itself being
    /// inserted (or at the end of the parent if there is none). Does nothing if
    /// the anchor has no parent.
    pub fn after_node(&mut self, anchor_id: NodeId, node_ids: &[NodeId]) {
        let Some(parent_id) = self.parent_id(anchor_id) else {
            return;
        };
        let viable_next = self.viable_sibling(anchor_id, 1, node_ids);
        self.detach_all(node_ids);
        match viable_next {
            Some(next_id) => self.insert_nodes_before(next_id, node_ids),
            None => self.append_children(parent_id, node_ids),
        }
    }

    /// ChildNode's `replaceWith()`: replace `anchor_id` with the nodes in its
    /// parent's child list. If the anchor is itself one of the inserted nodes,
    /// they are inserted at its old position (the spec's "viable next sibling"
    /// handling). The anchor is detached rather than dropped, so references to
    /// it remain valid. Does nothing if the anchor has no parent.
    pub fn replace_with_nodes(&mut self, anchor_id: NodeId, node_ids: &[NodeId]) {
        let Some(parent_id) = self.parent_id(anchor_id) else {
            return;
        };
        let viable_next = self.viable_sibling(anchor_id, 1, node_ids);
        self.detach_all(node_ids);
        if self.node_has_parent(anchor_id) {
            self.replace_node_with(anchor_id, node_ids);
        } else {
            match viable_next {
                Some(next_id) => self.insert_nodes_before(next_id, node_ids),
                None => self.append_children(parent_id, node_ids),
            }
        }
    }
}

impl<'doc> DocumentMutator<'doc> {
    pub fn flush(&mut self) {
        self.doc.refresh_dirty_document_bases();
        if self.recompute_is_animating {
            self.doc.has_canvas = self.doc.compute_has_canvas();
        }

        // A rollback or replacement can drop queued scratch nodes before
        // this mutator is flushed. Only live identities still have work.
        if let Some(node) = self
            .title_node
            .take()
            .filter(|&id| is_window_title(self.doc, id))
            .and_then(|id| self.doc.nodes.get(id))
        {
            let title = node.text_content();
            self.doc.shell_provider.set_window_title(title);
        }

        // Add/Update inline stylesheets (<style> elements)
        for id in self.style_nodes.drain() {
            let Some(node) = self.doc.nodes.get(id) else {
                continue;
            };
            if node.flags.is_in_document() {
                self.doc.process_style_element(id);
            } else if self.doc.is_connected(id) {
                self.doc.process_inert_style_element(id);
            }
        }

        #[cfg(feature = "autofocus")]
        if let Some(node_id) = self.node_to_autofocus.take() {
            if self.doc.get_node(node_id).is_some() {
                self.doc.set_focus_to(node_id);
            }
        }

        self.run_image_updates_unembedded();
    }

    pub fn set_inner_html(&mut self, node_id: NodeId, html: &str) {
        self.remove_and_drop_all_children(node_id);
        self.doc
            .html_parser_provider
            .clone()
            .parse_inner_html(self, node_id, html);
    }

    fn flush_eager_ops(&mut self) {
        let mut ops = mem::take(&mut self.eager_op_queue);
        for op in ops.drain(0..) {
            match op {
                SpecialOp::LoadImageInput(node_id) => self.update_image_input(node_id, false),
                SpecialOp::LoadIframe(node_id) => self.load_iframe(node_id),
                SpecialOp::LoadStylesheet(node_id) => self.load_linked_stylesheet(node_id),
                SpecialOp::UnloadStylesheet(node_id) => self.unload_stylesheet(node_id),
                SpecialOp::LoadCustomPaintSource(node_id) => self.load_custom_paint_src(node_id),
                SpecialOp::ProcessButtonInput(node_id) => self.process_button_input(node_id),
                SpecialOp::UnloadSubDocument(node_id) => self.remove_sub_document(node_id),
                #[cfg(feature = "custom-widget")]
                SpecialOp::UnloadCustomWidget(node_id) => self.remove_custom_widget(node_id),
            }
        }

        // Queue is empty, but put Vec back anyway so allocation can be reused.
        self.eager_op_queue = ops;
    }

    /// Connect a shadow root attached to a connected host.
    pub(crate) fn connect_subtree(&mut self, node_id: NodeId) {
        self.process_added_subtree(node_id);
        self.doc.notify_inserted(node_id);
    }

    fn process_added_subtree(&mut self, node_id: NodeId) {
        let root = &mut self.doc.nodes[node_id];
        if root.is_text_node() && root.children.is_empty() {
            // Text cannot host a shadow tree or need element connection steps.
            root.flags.set(NodeFlags::IS_IN_DOCUMENT, true);
            root.insert_damage(ALL_DAMAGE);
            self.flush_eager_ops();
            return;
        }
        self.rescope_document_ids(node_id);
        self.doc
            .iter_shadow_including_subtree_mut(node_id, |node_id, doc| {
                if doc.is_recording_custom_element_reactions()
                    && matches!(
                        doc.custom_element_state(node_id),
                        CustomElementState::Custom | CustomElementState::Undefined
                    )
                {
                    doc.record_custom_element_reaction(CustomElementReaction::Connected(node_id));
                }
                #[cfg(feature = "svg")]
                doc.queue_fe_image_update(node_id);
                let node = &mut doc.nodes[node_id];
                node.flags.set(NodeFlags::IS_IN_DOCUMENT, true);
                node.insert_damage(ALL_DAMAGE);

                let window_title = is_window_title(doc, node_id);
                let node = &mut doc.nodes[node_id];
                let NodeData::Element(ref mut element) = node.data else {
                    return;
                };

                // Custom post-processing by element tag name
                let tag = element.name.local.as_ref();
                match tag {
                    "title" if window_title => self.title_node = Some(node_id),
                    "link" => self.eager_op_queue.push(SpecialOp::LoadStylesheet(node_id)),
                    "input" if element.is_image_input() => {
                        self.eager_op_queue.push(SpecialOp::LoadImageInput(node_id));
                    }
                    "iframe" => self.eager_op_queue.push(SpecialOp::LoadIframe(node_id)),
                    "canvas" => self
                        .eager_op_queue
                        .push(SpecialOp::LoadCustomPaintSource(node_id)),
                    "style" => {
                        self.style_nodes.insert(node_id);
                    }
                    "script"
                        if element.name.ns == markup5ever::ns!(html)
                            && !element.script_state.already_started
                            && !element.script_state.parser_inserted =>
                    {
                        doc.connected_scripts.push(node_id);
                    }
                    "button" | "fieldset" | "input" | "select" | "textarea" | "object"
                    | "output" => {
                        self.eager_op_queue
                            .push(SpecialOp::ProcessButtonInput(node_id));
                    }
                    _ => {}
                }

                #[cfg(feature = "autofocus")]
                if node.is_focussable() {
                    if let NodeData::Element(ref element) = node.data {
                        if let Some(value) = element.attr(local_name!("autofocus")) {
                            if value == "true" {
                                self.node_to_autofocus = Some(node_id);
                            }
                        }
                    }
                }
            });

        self.flush_eager_ops();
    }

    /// Only ordinary descendants share the inserted node's ID scope.
    /// Nested shadow trees stay outside the document index even on a move.
    fn rescope_document_ids(&mut self, node_id: NodeId) {
        let root = &self.doc.nodes[node_id];
        if root.is_text_node() && root.children.is_empty() {
            return;
        }

        let in_shadow = self.doc.containing_shadow_root(node_id).is_some();
        let mut stack = vec![node_id];
        while let Some(id) = stack.pop() {
            let node = &self.doc.nodes[id];
            stack.extend(node.children.iter().copied());
            if let Some(value) = node.attr(local_name!("id")).map(str::to_owned) {
                if in_shadow {
                    self.doc.remove_from_id_map(&value, id);
                } else {
                    self.doc.add_to_id_map(&value, id);
                }
            }
        }
    }

    /// Inert documents have DOM connectivity without active-document flags.
    fn observes_disconnect(&self, node_id: NodeId) -> bool {
        self.doc.is_recording_custom_element_reactions()
            && (self.doc.nodes[node_id].flags.is_in_document() || self.doc.is_connected(node_id))
    }

    fn process_removed_subtree(&mut self, node_id: NodeId, notify_disconnect: bool) {
        self.doc.reset_subtree_scroll_state(node_id);
        self.doc
            .iter_shadow_including_subtree_mut(node_id, |node_id, doc| {
                if notify_disconnect
                    && doc.custom_element_state(node_id) == CustomElementState::Custom
                {
                    doc.record_custom_element_reaction(CustomElementReaction::Disconnected(
                        node_id,
                    ));
                }
                doc.nodes[node_id]
                    .flags
                    .set(NodeFlags::IS_IN_DOCUMENT, false);
                #[cfg(feature = "svg")]
                doc.queue_fe_image_update(node_id);

                doc.frame_content_sizes.remove(&node_id);

                // Clear any interaction state that references this node, running
                // the usual teardown steps (unhover/unactive the surviving
                // ancestor chain, IME disable on blur of a focused input).
                doc.clear_interaction_state_for_removed_node(node_id);

                let node = &mut doc.nodes[node_id];

                // Clear the text selection if one of its endpoints references this node.
                // This prevents stale selection endpoint references.
                if doc.text_selection.anchor.node_or_parent == Some(node_id)
                    || doc.text_selection.focus.node_or_parent == Some(node_id)
                {
                    doc.text_selection.clear();
                }

                // Remove any snapshot for this node to prevent stale snapshot references
                // during style invalidation.
                if node.has_snapshot() {
                    let opaque_id = style::dom::TNode::opaque(&&*node);
                    doc.snapshots.remove(&opaque_id);
                    node.set_has_snapshot(false);
                }

                // If the node has an "id" attribute remove it from the ID map.
                if let Some(id_attr) = node.attr(local_name!("id")).map(ToString::to_string) {
                    doc.remove_from_id_map(&id_attr, node_id);
                }

                let node = &mut doc.nodes[node_id];
                let NodeData::Element(ref mut element) = node.data else {
                    return;
                };

                match &element.special_data {
                    SpecialElementData::SubDocument(_) => {
                        self.eager_op_queue
                            .push(SpecialOp::UnloadSubDocument(node_id));
                    }
                    #[cfg(feature = "custom-widget")]
                    SpecialElementData::CustomWidget(_) => {
                        self.eager_op_queue
                            .push(SpecialOp::UnloadCustomWidget(node_id));
                    }
                    SpecialElementData::Stylesheet(_) => self
                        .eager_op_queue
                        .push(SpecialOp::UnloadStylesheet(node_id)),
                    SpecialElementData::Image(_) => {}
                    SpecialElementData::Canvas(_) => {
                        self.recompute_is_animating = true;
                    }
                    SpecialElementData::TableRoot(_) => {}
                    SpecialElementData::TextInput(_) => {}
                    SpecialElementData::CheckboxInput(_) => {}
                    #[cfg(feature = "file-input")]
                    SpecialElementData::FileInput(_) => {}
                    SpecialElementData::None => {}
                }
            });

        self.flush_eager_ops();
    }

    fn maybe_record_node(&mut self, node_id: impl Into<Option<NodeId>>) {
        let Some(node_id) = node_id.into() else {
            return;
        };

        let Some(tag_name) = self.doc.nodes[node_id]
            .data
            .downcast_element()
            .map(|elem| &elem.name.local)
        else {
            return;
        };

        match tag_name.as_ref() {
            "title" if is_window_title(self.doc, node_id) => self.title_node = Some(node_id),
            "style" => {
                self.style_nodes.insert(node_id);
            }
            _ => {}
        }
    }

    fn load_linked_stylesheet(&mut self, target_id: NodeId) {
        let node = &self.doc.nodes[target_id];

        let mut is_in_head = false;
        let mut parent_id = node.parent;
        while let Some(id) = parent_id
            && !is_in_head
        {
            let parent = &self.doc.nodes[id];
            is_in_head |= parent.data.is_element_with_tag_name(&local_name!("head"));
            parent_id = parent.parent;
        }

        let rel_attr = node.attr(local_name!("rel"));
        let href_attr = node.attr(local_name!("href"));

        let (Some(rels), Some(href)) = (rel_attr, href_attr) else {
            return;
        };
        if !rels.split_ascii_whitespace().any(|rel| rel == "stylesheet") {
            return;
        }

        let Some(url) = self.doc.resolve_url(target_id, href) else {
            return;
        };
        let stylesheet_mode =
            blitz_traits::net::CorsSettings::from_attribute(node.attr(local_name!("crossorigin")));
        let handler = ResourceHandler::new(
            self.doc.tx.clone(),
            self.doc.id(),
            Some(self.doc.resource_pin(node.id)),
            self.doc.shell_provider.clone(),
            StylesheetHandler {
                source_url: url.clone(),
                guard: self.doc.guard.clone(),
                net_provider: self.doc.net_provider.clone(),
                abort_signal: self.doc.abort_signal.clone(),
            },
        );

        if is_in_head && !self.doc.net_provider.is_noop() {
            self.doc
                .pending_critical_resources
                .insert(handler.request_id());
        }

        self.doc.net_provider.fetch(
            self.doc.id(),
            self.doc.build_request(url).stylesheet(stylesheet_mode),
            Box::new(handler),
        );
    }

    /// After a move within the document: the sheets of `<style>` and
    /// `<link>` elements in the subtree may now belong to a different tree
    /// (the document's or a shadow root's).
    fn rescope_stylesheets(&mut self, node_id: NodeId) {
        let mut sheets = Vec::new();
        self.doc
            .iter_shadow_including_subtree_mut(node_id, |id, doc| {
                if let Some(element) = doc.nodes[id].element_data()
                    && let SpecialElementData::Stylesheet(sheet) = &element.special_data
                {
                    sheets.push((id, sheet.clone()));
                }
            });
        for (id, sheet) in sheets {
            self.doc.add_stylesheet_for_node(sheet, id);
        }
    }

    fn unload_stylesheet(&mut self, node_id: NodeId) {
        self.doc.clear_owner_stylesheet(node_id);
    }

    /// Load an image button's source, from the cache when it has it.
    pub(crate) fn load_image_input_source(&mut self, target_id: NodeId) {
        // Any new load supersedes the one in flight, even when the new `src`
        // cannot be requested.
        let Some((key, url)) = self.doc.image_request(target_id) else {
            self.doc.current_image_requests.remove(&target_id);
            return;
        };

        if let Some(cached_image) = self.doc.image_cache.get(&key) {
            self.doc.current_image_requests.remove(&target_id);
            let node = &mut self.doc.nodes[target_id];
            let element = node
                .element_data_mut()
                .expect("image request is an element");
            element.form_state.image_input_image = Some(Box::new(cached_image.clone()));
            element.special_data = SpecialElementData::Image(Box::new(cached_image));
            node.clear_layout_cache();
            node.insert_damage(ALL_DAMAGE);
            return;
        }
        self.doc.start_image_fetch(target_id, key, url);
    }

    fn load_iframe(&mut self, target_id: NodeId) {
        if self.doc.embedder_loads_iframes {
            return;
        }
        if self.doc.subdocument_depth >= crate::iframe::MAX_SUBDOCUMENT_DEPTH {
            #[cfg(feature = "tracing")]
            tracing::warn!(
                "Not loading iframe: max sub-document nesting depth ({}) reached",
                crate::iframe::MAX_SUBDOCUMENT_DEPTH
            );
            return;
        }

        let node = &self.doc.nodes[target_id];
        let Some(element) = node.element_data() else {
            return;
        };

        // `srcdoc` takes precedence over `src`
        if let Some(srcdoc) = element.attr(local_name!("srcdoc")) {
            let srcdoc = srcdoc.to_string();
            self.doc.load_iframe_srcdoc(target_id, &srcdoc);
            return;
        }

        let Some(raw_src) = element.attr(local_name!("src")) else {
            return;
        };
        if raw_src.is_empty() {
            return;
        }
        let Some(url) = self.doc.resolve_url(target_id, raw_src) else {
            #[cfg(feature = "tracing")]
            tracing::warn!("Not loading iframe: could not resolve url {raw_src}");
            return;
        };
        self.doc.start_iframe_load(target_id, url);
    }

    fn load_custom_paint_src(&mut self, target_id: NodeId) {
        let node = &mut self.doc.nodes[target_id];
        if let Some(raw_src) = node.attr(local_name!("src")) {
            if let Ok(custom_paint_source_id) = raw_src.parse::<u64>() {
                self.recompute_is_animating = true;
                let canvas_data = SpecialElementData::Canvas(CanvasData {
                    custom_paint_source_id,
                });
                node.element_data_mut().unwrap().special_data = canvas_data;
            }
        }
    }

    fn process_button_input(&mut self, target_id: NodeId) {
        let node = &self.doc.nodes[target_id];
        let Some(data) = node.element_data() else {
            return;
        };

        let tagname = data.name.local.as_ref();
        #[cfg(feature = "file-input")]
        let type_attr = data.attr(local_name!("type"));
        let value = data.attr(local_name!("value"));

        // An input button shows its "value" attribute as a text node child.
        if let Some(value) = value.filter(|_| tagname == "input" && data.is_button()) {
            let value = value.to_string();
            let Ok(id) = self.try_create_text_node(&value) else {
                return;
            };
            self.append_children(target_id, &[id]);
            #[cfg(feature = "file-input")]
            return;
        }
        #[cfg(feature = "file-input")]
        if let ("input", Some("file")) = (tagname, type_attr) {
            // This generated subtree shares the page node budget. Admit all
            // four nodes before creating any of the control representation.
            if self.doc.check_node_allocation(4).is_err() {
                return;
            }
            let button_id = self.create_element(
                qual_name!("button", html),
                vec![
                    Attribute {
                        name: qual_name!("type", html),
                        value: "button".into(),
                    },
                    Attribute {
                        name: qual_name!("tabindex", html),
                        value: "-1".into(),
                    },
                ],
            );
            let label_id = self.create_element(qual_name!("label", html), vec![]);
            let text_id = self.create_text_node("No File Selected");
            let button_text_id = self.create_text_node("Browse");
            self.append_children(target_id, &[button_id, label_id]);
            self.append_children(label_id, &[text_id]);
            self.append_children(button_id, &[button_text_id]);
        }
    }
}

/// Type that allows mutable access to the viewport
/// And syncs it back to stylist on drop.
pub struct ViewportMut<'doc> {
    doc: &'doc mut BaseDocument,
    initial_viewport: Viewport,
}
impl ViewportMut<'_> {
    pub fn new(doc: &mut BaseDocument) -> ViewportMut<'_> {
        let initial_viewport = doc.viewport.clone();
        ViewportMut {
            doc,
            initial_viewport,
        }
    }
}
impl Deref for ViewportMut<'_> {
    type Target = Viewport;

    fn deref(&self) -> &Self::Target {
        &self.doc.viewport
    }
}
impl DerefMut for ViewportMut<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.doc.viewport
    }
}
impl Drop for ViewportMut<'_> {
    fn drop(&mut self) {
        if self.doc.viewport == self.initial_viewport {
            return;
        }

        let changes = DeviceChanges::from_viewports(&self.initial_viewport, &self.doc.viewport);
        self.doc.queue_device_changes(changes);
    }
}

#[cfg(test)]
mod test {
    use style::media_queries::MediaType;
    use style::servo_arc::Arc as ServoArc;
    use style_dom::ElementState;

    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use blitz_traits::shell::{ColorScheme, ShellProvider, Viewport};

    use crate::{Attribute, BaseDocument, DocumentConfig, ElementData, NodeData, qual_name};

    #[test]
    fn media_type_defaults_to_screen() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        assert_eq!(*document.media_type(), MediaType::screen());
        assert_eq!(document.stylist_device().media_type(), MediaType::screen());
    }

    #[test]
    fn media_type_honors_config() {
        let mut document = BaseDocument::new(DocumentConfig {
            media_type: Some(MediaType::print()),
            ..Default::default()
        });
        assert_eq!(*document.media_type(), MediaType::print());
        assert_eq!(document.stylist_device().media_type(), MediaType::print());
    }

    #[test]
    fn set_media_type_updates_stylist_device() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        assert_eq!(document.stylist_device().media_type(), MediaType::screen());

        document.set_media_type(MediaType::print());
        assert_eq!(*document.media_type(), MediaType::print());
        assert_eq!(document.stylist_device().media_type(), MediaType::print());
    }

    #[test]
    fn canvas_dimensions_record_equal_writes_and_existing_removals() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let id = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("canvas", html),
            vec![],
        ))));
        let revision = |doc: &BaseDocument| {
            doc.get_node(id)
                .unwrap()
                .element_data()
                .unwrap()
                .canvas_dimension_revision
        };
        assert_eq!(revision(&document), 0);
        document
            .mutate()
            .set_attribute(id, qual_name!("width"), "4");
        document
            .mutate()
            .set_attribute(id, qual_name!("width"), "4");
        assert_eq!(revision(&document), 2);
        document.mutate().set_attribute(
            id,
            markup5ever::QualName::new(None, "urn:test".into(), "width".into()),
            "8",
        );
        assert_eq!(revision(&document), 2);
        document.mutate().clear_attribute(id, qual_name!("width"));
        assert_eq!(revision(&document), 3);
        document.mutate().clear_attribute(id, qual_name!("width"));
        assert_eq!(revision(&document), 3);
    }

    #[test]
    fn mutator_remove_disabled() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let id = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("button", html),
            vec![Attribute {
                name: qual_name!("disabled"),
                value: "".into(),
            }],
        ))));

        let node = document.get_node(id).unwrap();
        assert!(
            node.element_state().contains(ElementState::DISABLED),
            "form node is disabled"
        );
        assert!(
            !node.element_state().contains(ElementState::ENABLED),
            "form node is not enabled yet"
        );

        let mut mutator = document.mutate();
        mutator.clear_attribute(id, qual_name!("disabled"));
        drop(mutator);

        let node = document.get_node(id).unwrap();
        assert!(
            !node.element_state().contains(ElementState::DISABLED),
            "form node is no longer disabled"
        );
        assert!(
            node.element_state().contains(ElementState::ENABLED),
            "form node is enabled"
        );
    }

    #[test]
    fn mutator_set_disabled() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let id = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("button", html),
            vec![],
        ))));

        let node = document.get_node(id).unwrap();
        assert!(
            !node.element_state().contains(ElementState::DISABLED),
            "form node is not disabled"
        );
        assert!(
            node.element_state().contains(ElementState::ENABLED),
            "form node is enabled"
        );

        let mut mutator = document.mutate();
        mutator.set_attribute(id, qual_name!("disabled"), "");
        drop(mutator);

        let node = document.get_node(id).unwrap();

        assert!(
            node.element_state().contains(ElementState::DISABLED),
            "form node is disabled"
        );
        assert!(
            !node.element_state().contains(ElementState::ENABLED),
            "form node is no longer enabled enabled"
        );
    }

    #[test]
    fn mutator_set_disabled_invalid_node() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let id = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("a"),
            vec![],
        ))));

        let node = document.get_node(id).unwrap();
        assert!(
            !node.element_state().contains(ElementState::DISABLED),
            "form node is not disabled"
        );
        assert!(
            !node.element_state().contains(ElementState::ENABLED),
            "form node is enabled"
        );

        let mut mutator = document.mutate();
        mutator.set_attribute(id, qual_name!("disabled"), "");
        drop(mutator);

        let node = document.get_node(id).unwrap();
        assert!(
            !node.element_state().contains(ElementState::DISABLED),
            "form node is not disabled"
        );
        assert!(
            !node.element_state().contains(ElementState::ENABLED),
            "form node is enabled"
        );
    }

    #[test]
    fn mutator_id_attribute_updates_id_map() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let root_id = document.root_node().id;

        let node_id = {
            let mut mutator = document.mutate();
            let node_id = mutator.create_element(
                qual_name!("div"),
                vec![Attribute {
                    name: qual_name!("id"),
                    value: "old".into(),
                }],
            );
            mutator.append_children(root_id, &[node_id]);
            node_id
        };
        assert_eq!(document.get_element_by_id("old"), Some(node_id));

        {
            let mut mutator = document.mutate();
            mutator.set_attribute(node_id, qual_name!("id"), "new");
        }
        assert_eq!(document.get_element_by_id("new"), Some(node_id));
        assert_eq!(document.get_element_by_id("old"), None);

        {
            let mut mutator = document.mutate();
            mutator.clear_attribute(node_id, qual_name!("id"));
        }
        assert_eq!(document.get_element_by_id("new"), None);
    }

    #[test]
    fn get_element_by_id_duplicate_ids_first_in_tree_order_wins() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let root_id = document.root_node().id;

        let (first_id, second_id) = {
            let mut mutator = document.mutate();
            let first_id = mutator.create_element(qual_name!("div"), vec![]);
            let second_id = mutator.create_element(qual_name!("div"), vec![]);
            mutator.append_children(root_id, &[first_id, second_id]);
            // Assign the id to the later node first so that insertion order
            // differs from tree order
            mutator.set_attribute(second_id, qual_name!("id"), "dup");
            mutator.set_attribute(first_id, qual_name!("id"), "dup");
            (first_id, second_id)
        };
        assert_eq!(document.get_element_by_id("dup"), Some(first_id));

        {
            let mut mutator = document.mutate();
            mutator.remove_node(first_id);
        }
        assert_eq!(document.get_element_by_id("dup"), Some(second_id));
    }

    #[derive(Default)]
    struct RedrawShell {
        redraw_requests: AtomicUsize,
    }

    impl ShellProvider for RedrawShell {
        fn request_redraw(&self) {
            self.redraw_requests.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn mutator_requests_redraw_only_after_mutation() {
        let shell = Arc::new(RedrawShell::default());
        let mut document = BaseDocument::new(DocumentConfig {
            shell_provider: Some(shell.clone()),
            ..Default::default()
        });
        let root_id = document.root_node().id;

        {
            let mut mutator = document.mutate();
            let parent_id = mutator.create_element(qual_name!("div"), vec![]);
            let child_id = mutator.create_element(qual_name!("span"), vec![]);
            mutator.append_children(parent_id, &[child_id]);
            mutator.remove_and_drop_all_children(parent_id);
            mutator.set_attribute(parent_id, qual_name!("id"), "detached");
        }
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 0);

        {
            let mutator = document.mutate();
            assert_eq!(mutator.child_ids(root_id).len(), 0);
        }

        {
            let mut mutator = document.mutate();
            let node_id = mutator.create_element(qual_name!("div"), vec![]);
            mutator.append_children(root_id, &[node_id]);
            mutator.set_attribute(node_id, qual_name!("id"), "in-document");
        }
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 1);

        {
            let mut mutator = document.mutate();
            let parent_id = mutator.create_element(qual_name!("div"), vec![]);
            let child_id = mutator.create_element(qual_name!("span"), vec![]);
            mutator.append_children(root_id, &[parent_id]);
            mutator.append_children(parent_id, &[child_id]);
            mutator.remove_and_drop_all_children(parent_id);
        }
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 2);

        {
            let mut mutator = document.mutate();
            let parent_id = mutator.create_element(qual_name!("div"), vec![]);
            let child_id = mutator.create_element(qual_name!("span"), vec![]);
            let detached_target_id = mutator.create_element(qual_name!("div"), vec![]);
            mutator.append_children(root_id, &[parent_id]);
            mutator.append_children(parent_id, &[child_id]);
            assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 2);
            mutator.append_children(detached_target_id, &[child_id]);
        }
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn moving_subtree_out_of_document_clears_in_document_flag() {
        let shell = Arc::new(RedrawShell::default());
        let mut document = BaseDocument::new(DocumentConfig {
            shell_provider: Some(shell.clone()),
            ..Default::default()
        });
        let root_id = document.root_node().id;
        let (child_id, grandchild_id, detached_parent_id) = {
            let mut mutator = document.mutate();
            let in_document_parent_id = mutator.create_element(qual_name!("div"), vec![]);
            let child_id = mutator.create_element(qual_name!("div"), vec![]);
            let grandchild_id = mutator.create_element(qual_name!("span"), vec![]);
            let detached_parent_id = mutator.create_element(qual_name!("section"), vec![]);
            mutator.append_children(root_id, &[in_document_parent_id]);
            mutator.append_children(in_document_parent_id, &[child_id]);
            mutator.append_children(child_id, &[grandchild_id]);
            (child_id, grandchild_id, detached_parent_id)
        };
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 1);
        assert!(document.get_node(child_id).unwrap().flags.is_in_document());
        assert!(
            document
                .get_node(grandchild_id)
                .unwrap()
                .flags
                .is_in_document()
        );

        {
            let mut mutator = document.mutate();
            mutator.append_children(detached_parent_id, &[child_id]);
        }
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 2);
        assert!(!document.get_node(child_id).unwrap().flags.is_in_document());
        assert!(
            !document
                .get_node(grandchild_id)
                .unwrap()
                .flags
                .is_in_document()
        );

        {
            let mut mutator = document.mutate();
            mutator.set_attribute(child_id, qual_name!("id"), "detached");
        }
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 2);

        {
            let mut mutator = document.mutate();
            mutator.append_children(root_id, &[child_id]);
        }
        assert_eq!(shell.redraw_requests.load(Ordering::Relaxed), 3);
        assert!(document.get_node(child_id).unwrap().flags.is_in_document());
        assert!(
            document
                .get_node(grandchild_id)
                .unwrap()
                .flags
                .is_in_document()
        );
    }

    #[test]
    fn style_property_updates_nested_layout() {
        let mut document = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = document.root_node().id;

        let mover_id = {
            let mut mutator = document.mutate();
            let parent_id = mutator.create_element(qual_name!("div"), vec![]);
            let mover_id = mutator.create_element(qual_name!("div"), vec![]);
            mutator.set_style_property(parent_id, "position", "relative");
            mutator.set_style_property(parent_id, "width", "800px");
            mutator.set_style_property(parent_id, "height", "600px");
            mutator.set_style_property(mover_id, "position", "absolute");
            mutator.set_style_property(mover_id, "left", "0px");
            mutator.set_style_property(mover_id, "top", "0px");
            mutator.append_children(parent_id, &[mover_id]);
            mutator.append_children(root_id, &[parent_id]);
            mover_id
        };

        document.resolve(0.0);
        assert_eq!(
            document
                .get_node(mover_id)
                .unwrap()
                .final_layout()
                .location
                .x,
            0.0
        );

        {
            let mut mutator = document.mutate();
            mutator.set_style_property(mover_id, "left", "120px");
        }

        document.resolve(0.0);
        assert_eq!(
            document
                .get_node(mover_id)
                .unwrap()
                .final_layout()
                .location
                .x,
            120.0
        );
    }

    #[test]
    fn style_property_mutation_copies_blocks_in_rule_tree() {
        let mut document = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = document.root_node().id;

        let div_id = {
            let mut mutator = document.mutate();
            let div_id = mutator.create_element(qual_name!("div"), vec![]);
            mutator.set_style_property(div_id, "width", "100px");
            mutator.set_style_property(div_id, "height", "50px");
            mutator.append_children(root_id, &[div_id]);
            div_id
        };

        let style_block = |document: &BaseDocument| {
            document
                .get_node(div_id)
                .unwrap()
                .element_data()
                .unwrap()
                .style_attribute
                .clone()
                .unwrap()
        };

        let before_resolve = style_block(&document);
        {
            let mut mutator = document.mutate();
            mutator.set_style_property(div_id, "height", "60px");
        }
        // Not yet in the rule tree: mutated in place.
        assert!(ServoArc::ptr_eq(&before_resolve, &style_block(&document)));

        document.resolve(0.0);
        let in_rule_tree = style_block(&document);
        assert!(
            in_rule_tree
                .read_with(&document.guard.read())
                .immutable
                .load(Ordering::Relaxed)
        );

        {
            let mut mutator = document.mutate();
            mutator.set_style_property(div_id, "width", "200px");
        }
        let after_set = style_block(&document);
        assert!(!ServoArc::ptr_eq(&in_rule_tree, &after_set));
        {
            let guard = document.guard.read();
            let old = in_rule_tree.read_with(&guard);
            let new = after_set.read_with(&guard);
            assert_eq!(old.declarations().len(), 2);
            assert_eq!(new.declarations().len(), 2);
            assert_ne!(old, new);
        }

        document.resolve(0.0);
        assert_eq!(
            document.get_node(div_id).unwrap().final_layout().size.width,
            200.0
        );

        let in_rule_tree = style_block(&document);
        {
            let mut mutator = document.mutate();
            mutator.remove_style_property(div_id, "height");
        }
        let after_remove = style_block(&document);
        assert!(!ServoArc::ptr_eq(&in_rule_tree, &after_remove));
        {
            let guard = document.guard.read();
            assert_eq!(in_rule_tree.read_with(&guard).declarations().len(), 2);
            assert_eq!(after_remove.read_with(&guard).declarations().len(), 1);
        }
    }
}

/// Inert, detached and embedded-document titles cannot change the host window.
fn is_window_title(doc: &BaseDocument, id: NodeId) -> bool {
    doc.get_node(id).is_some_and(|node| {
        node.owner_document == doc.root_node_id
            && node.flags.is_in_document()
            && node.element_data().is_some_and(|element| {
                element.name.ns == markup5ever::ns!(html) && element.name.local.as_ref() == "title"
            })
    })
}
