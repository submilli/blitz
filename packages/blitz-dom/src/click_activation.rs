//! A script click's activation behaviour: the checkable activation, or else
//! the form control activation, that runs after the click's listeners
//! ([DOM § 2.9](https://dom.spec.whatwg.org/#concept-event-dispatch), steps
//! on the activation target). It runs where its node lives then; see
//! [`crate::Placement`].

use crate::{BaseDocument, CheckableActivation, FormAction, NodeId, NodeLease};

/// A script click's activation behaviour, saved before its listeners run.
pub struct ClickActivation {
    checkable: Option<CheckableActivation>,
    form_target: Option<(NodeId, NodeLease)>,
    canceled: bool,
    coordinates: Option<(f64, f64)>,
}

/// What a click's activation did, for the embedder to complete: fire `input`
/// and `change` at a checkable input, and run a form action.
pub struct Activated {
    pub checkable: Option<NodeId>,
    pub form: Option<FormAction>,
    _form_leases: Vec<NodeLease>,
}

impl ClickActivation {
    pub(crate) fn new(
        checkable: Option<CheckableActivation>,
        form_target: Option<(NodeId, NodeLease)>,
        canceled: bool,
        coordinates: Option<(f64, f64)>,
    ) -> Self {
        Self {
            checkable,
            form_target,
            canceled,
            coordinates,
        }
    }

    /// The node whose placement decides where the activation runs.
    pub fn node(&self) -> Option<NodeId> {
        self.checkable
            .as_ref()
            .map(CheckableActivation::target)
            .or(self.form_target.as_ref().map(|&(id, _)| id))
    }

    /// This activation in `doc`. `map` gives a node's ID in `doc`, or `None`
    /// when the node is not there; a step whose node is not there is dropped.
    pub fn relocate(
        self,
        doc: &BaseDocument,
        mut map: impl FnMut(NodeId) -> Option<NodeId>,
    ) -> Self {
        let checkable = self
            .checkable
            .and_then(|activation| activation.relocate(doc, &mut map));
        let form_target = self
            .form_target
            .and_then(|(id, _)| map(id))
            .map(|id| (id, doc.lease_node(id)));
        Self {
            checkable,
            form_target,
            ..self
        }
    }

    /// Finish the checkable activation, or else activate the form control,
    /// in `doc`, where the activation's nodes live.
    pub fn run(self, doc: &mut BaseDocument) -> Activated {
        let checkable = self
            .checkable
            .and_then(|activation| activation.finish(doc, self.canceled));
        let form = if !self.canceled && checkable.is_none() {
            self.form_target
                .and_then(|(id, _)| doc.activate_form_control(id, self.coordinates))
        } else {
            None
        };
        let form_leases = form
            .into_iter()
            .flat_map(FormAction::nodes)
            .map(|id| doc.lease_node(id))
            .collect();
        Activated {
            checkable,
            form,
            _form_leases: form_leases,
        }
    }
}

/// A hyperlink default evaluated after listeners in the node's current document.
pub enum HyperlinkActivation {
    Unhandled,
    InvalidUrl,
    Fragment(url::Url),
    Navigation,
}

impl BaseDocument {
    /// Follow the anchor's current href and policy after click listeners have run.
    /// Return fragments to the caller so its history owner can commit them.
    pub fn activate_hyperlink(&self, id: NodeId) -> HyperlinkActivation {
        use markup5ever::local_name;
        let Some(element) = self.get_node(id).and_then(|node| node.element_data()) else {
            return HyperlinkActivation::Unhandled;
        };
        if self.node_document(id) != self.root_node().id
            || !matches!(&*element.name.local, "a" | "area")
        {
            return HyperlinkActivation::Unhandled;
        }
        if element.name.local == local_name!("area")
            && (element.name.ns != markup5ever::ns!(html) || !self.is_connected(id))
        {
            return HyperlinkActivation::Unhandled;
        }
        let Some(href) = element.attr(local_name!("href")) else {
            return HyperlinkActivation::Unhandled;
        };
        let Some(url) = self.resolve_url(id, href) else {
            return HyperlinkActivation::InvalidUrl;
        };
        if url.fragment().is_some() && self.url.is_same_document(&url) {
            return HyperlinkActivation::Fragment(url);
        }
        let policy = if element.name.ns != markup5ever::ns!(html) {
            ""
        } else if element
            .attr_dom(local_name!("rel"))
            .is_some_and(|rel| rel.contains_ascii_token("noreferrer"))
        {
            "no-referrer"
        } else {
            element.referrer_policy()
        };
        self.navigation_provider.navigate_link(
            blitz_traits::navigation::NavigationOptions::new(url, None, self.id()),
            policy,
        );
        HyperlinkActivation::Navigation
    }
}
