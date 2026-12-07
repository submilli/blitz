//! Synchronous event propagation with an explicit return point between listeners.
use super::*;

/// Dispatch state owned by the embedder until the last listener returns.
/// The embedder keeps its event, path bindings and node leases live until completion.
#[must_use = "finish or abort this dispatch with the same host"]
pub struct Dispatch {
    path: Vec<PathEntry>,
    closed_parents: HashMap<NodeId, Option<NodeId>>,
    outside: EventTargetId,
    outside_related: Option<EventTargetId>,
    activation: Option<crate::CheckableActivation>,
    form_target: Option<NodeId>,
    links: Vec<NodeId>,
    before_form: usize,
    visits: Visits,
    listeners: Option<Invocation>,
}

enum Visits {
    Capture(usize),
    Bubble(usize),
    Done,
}

struct Invocation {
    target: EventTargetId,
    capture: bool,
    event_type: String,
    listeners: std::vec::IntoIter<Rc<Listener>>,
    in_callback: bool,
}

impl Dispatch {
    /// Snapshot the propagation path and run legacy preactivation.
    pub fn begin(host: &mut dyn DispatchHost, target: EventTargetId) -> Self {
        let related = host.related_target();
        let (path, closed_parents, outside, outside_related) = {
            let doc = host.document();
            let path: Vec<PathEntry> = doc
                .composed_event_path(target, host.composed())
                .into_iter()
                .map(|current| PathEntry {
                    current,
                    target: doc.retarget(target, current),
                    related: related.map(|r| doc.retarget(r, current)),
                    closed_root: doc.closest_closed_root(current),
                })
                .filter(|entry| entry.related != Some(entry.target))
                .collect();
            let parents = closed_ancestors(&doc, &path);
            (
                path,
                parents,
                doc.retarget(target, EventTargetId::Window),
                related.map(|r| doc.retarget(r, EventTargetId::Window)),
            )
        };
        let form_target = if host.handles_click_activation() {
            let doc = host.document();
            path.iter()
                .take(if host.bubbles() { path.len() } else { 1 })
                .filter_map(|entry| match entry.current {
                    EventTargetId::Node(id) => Some(id),
                    _ => None,
                })
                .find(|&id| {
                    doc.get_node(id)
                        .and_then(|n| n.element_data())
                        .is_some_and(|e| {
                            e.name.ns == crate::ns!(html)
                                && matches!(&*e.name.local, "input" | "button")
                        })
                })
        } else {
            None
        };
        let (links, before_form) = hyperlink_candidates(host, &path, form_target);
        let activation = if host.handles_click_activation() {
            let mut doc = host.document_mut();
            let activation_target = path
                .iter()
                .take(if host.bubbles() { path.len() } else { 1 })
                .filter_map(|entry| match entry.current {
                    EventTargetId::Node(id) => Some(id),
                    _ => None,
                })
                .find(|&id| doc.is_checkable_input(id));
            activation_target.and_then(|id| doc.begin_checkable_activation(id))
        } else {
            None
        };
        if let Some(previous) = activation
            .as_ref()
            .and_then(crate::CheckableActivation::previous)
        {
            host.follow(previous);
        }
        host.set_target(Some(target));

        Self {
            visits: Visits::Capture(path.len()),
            path,
            closed_parents,
            outside,
            outside_related,
            activation,
            form_target,
            links,
            before_form,
            listeners: None,
        }
    }

    /// Return the next listener. Call again after invocation (including a reported
    /// exception) to clear passive state and observe listener removals and stop flags.
    pub fn next_listener(&mut self, host: &mut dyn DispatchHost) -> Option<Rc<Listener>> {
        loop {
            if let Some(invocation) = &mut self.listeners {
                if let Some(listener) = invocation.next(host) {
                    return Some(listener);
                }
                host.set_event_type(&invocation.event_type);
                self.listeners = None;
            }
            if host.propagation_stopped() {
                self.visits = Visits::Done;
                return None;
            }
            let (index, capture) = self.next_visit()?;
            let entry = &self.path[index];
            let at_target = entry.target == entry.current;
            if index != 0
                && ((!capture && !at_target && !host.bubbles())
                    || !has_listeners(host, entry.current, capture))
            {
                continue;
            }
            if index != 0 || capture {
                let phase = if index == 0 || at_target {
                    EventPhase::AtTarget
                } else if capture {
                    EventPhase::Capturing
                } else {
                    EventPhase::Bubbling
                };
                prepare_entry(host, &self.path, entry, phase, &self.closed_parents);
            }
            let event_type = host.event_type();
            let selected = listener_event_type(host, entry.current);
            let listeners = host.listeners(entry.current, &selected).into_iter();
            host.set_event_type(&selected);
            self.listeners = Some(Invocation {
                target: entry.current,
                capture,
                event_type,
                listeners,
                in_callback: false,
            });
        }
    }

    fn next_visit(&mut self) -> Option<(usize, bool)> {
        match &mut self.visits {
            Visits::Capture(0) => {
                self.visits = Visits::Bubble(0);
                self.next_visit()
            }
            Visits::Capture(remaining) => {
                *remaining -= 1;
                Some((*remaining, true))
            }
            Visits::Bubble(index) if *index < self.path.len() => {
                let current = *index;
                *index += 1;
                Some((current, false))
            }
            Visits::Bubble(_) => {
                self.visits = Visits::Done;
                None
            }
            Visits::Done => None,
        }
    }

    fn clear_event(&self, host: &mut dyn DispatchHost) {
        if let Some(invocation) = &self.listeners {
            host.set_in_passive_listener(false);
            host.set_event_type(&invocation.event_type);
        }
        host.set_target(Some(self.outside));
        host.set_related_target(self.outside_related);
        host.set_composed_path(Vec::new());
        host.set_phase(EventPhase::None, None);
        host.clear_propagation_flags();
        host.dispatch_finished();
    }

    /// Unwind an interrupted dispatch. A checkable input may already have moved
    /// into another document, so roll back at its current placement.
    pub fn abort(self, host: &mut dyn DispatchHost) {
        self.clear_event(host);
        if self.activation.is_some() {
            finish_click(
                host,
                crate::ClickActivation::new(self.activation, None, true, None),
            );
        }
    }

    /// Complete normal activation after exhausting the listeners. An early
    /// finish aborts the dispatch and returns false.
    pub fn finish(self, host: &mut dyn DispatchHost) -> bool {
        if !matches!(self.visits, Visits::Done) {
            self.abort(host);
            return false;
        }
        self.clear_event(host);
        let Self {
            activation,
            form_target,
            links,
            before_form,
            ..
        } = self;
        let checkable = activation.is_some();
        let (inner, outer) = links.split_at(before_form);
        if !checkable && !host.canceled() && inner.iter().any(|&id| host.activate_hyperlink(id)) {
            return true;
        }
        let form_target = form_target.map(|id| (id, host.document().lease_node(id)));
        let activation = crate::ClickActivation::new(
            activation,
            form_target,
            host.canceled(),
            host.activation_coordinates(),
        );
        let handled = finish_click(host, activation);
        if !checkable && !handled && !host.canceled() {
            for &id in outer {
                if host.activate_hyperlink(id) {
                    break;
                }
            }
        }
        !host.canceled()
    }
}

impl Invocation {
    fn next(&mut self, host: &mut dyn DispatchHost) -> Option<Rc<Listener>> {
        if self.in_callback {
            host.set_in_passive_listener(false);
            if host.immediate_propagation_stopped() {
                return None;
            }
        }
        let listener = self
            .listeners
            .find(|l| !l.removed.get() && l.capture == self.capture)?;
        if listener.once {
            host.remove_listener(self.target, &listener);
        }
        host.set_in_passive_listener(listener.passive);
        self.in_callback = true;
        Some(listener)
    }
}
