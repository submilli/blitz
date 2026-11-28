//! Submitter overrides remain current when form and button occupy different arenas.
use crate::{BaseDocument, DocumentConfig, NodeId, QualName, ns};
use blitz_traits::navigation::{NavigationOptions, NavigationProvider};
use std::sync::{Arc, Mutex};
#[derive(Default)]
struct Navigation {
    current: Mutex<Vec<NavigationOptions>>,
    targeted: Mutex<Vec<(crate::DomString, NavigationOptions)>>,
}
impl NavigationProvider for Navigation {
    fn navigate_target(&self, target: &crate::DomString, options: NavigationOptions) {
        self.targeted.lock().unwrap().push((target.into(), options));
    }
    fn navigate_to(&self, options: NavigationOptions) {
        self.current.lock().unwrap().push(options);
    }
}
fn element(
    doc: &mut BaseDocument,
    parent: NodeId,
    name: &str,
    attributes: &[(&str, &str)],
) -> NodeId {
    let mut m = doc.mutate();
    let node = m.create_element(QualName::new(None, ns!(html), name.into()), vec![]);
    for (name, value) in attributes {
        m.set_attribute(node, QualName::new(None, ns!(), (*name).into()), *value);
    }
    m.pre_insert(node, parent, None).unwrap();
    node
}
#[test]
fn a_foreign_submitter_controls_action_method_and_encoding_but_not_entry_membership() {
    let navigation = Arc::new(Navigation::default());
    let mut form_doc = BaseDocument::new(DocumentConfig {
        base_url: Some("https://form.test/page".into()),
        navigation_provider: Some(navigation.clone()),
        ..Default::default()
    });
    let root = form_doc.root_node().id;
    let form = element(&mut form_doc, root, "form", &[("action", "/own")]);
    element(
        &mut form_doc,
        form,
        "input",
        &[("name", "field"), ("value", "ok")],
    );
    let mut button_doc = BaseDocument::new(DocumentConfig {
        base_url: Some("https://button.test/page".into()),
        ..Default::default()
    });
    let root = button_doc.root_node().id;
    let button = element(
        &mut button_doc,
        root,
        "button",
        &[
            ("name", "button"),
            ("value", "yes"),
            ("formaction", "/current"),
            ("formmethod", "post"),
            ("formenctype", "text/plain"),
        ],
    );
    let overrides = button_doc.submitter_overrides(button);
    form_doc.submit_form_with_overrides(form, None, &overrides);
    let seen = navigation.current.lock().unwrap();
    let request = &seen[0];
    assert_eq!(request.url.as_str(), "https://button.test/current");
    assert_eq!(request.method.as_str(), "POST");
    assert_eq!(request.content_type.as_deref(), Some("text/plain"));
    let blitz_traits::net::Body::Form(entries) = &request.document_resource else {
        panic!("POST carries form entries")
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name.as_str(), "field");
    assert_eq!(entries[0].value.as_ref(), "ok");
}
#[test]
fn empty_submitter_action_uses_its_document_url_instead_of_the_base() {
    let navigation = Arc::new(Navigation::default());
    let mut doc = BaseDocument::new(DocumentConfig {
        base_url: Some("https://page.test/original".into()),
        navigation_provider: Some(navigation.clone()),
        ..Default::default()
    });
    let root = doc.root_node().id;
    let html = element(&mut doc, root, "html", &[]);
    let head = element(&mut doc, html, "head", &[]);
    element(
        &mut doc,
        head,
        "base",
        &[("href", "https://assets.test/base/")],
    );
    let form = element(&mut doc, html, "form", &[("action", "wrong")]);
    let button = element(&mut doc, form, "button", &[("formaction", "")]);
    doc.submit_form(form, button);
    assert_eq!(
        navigation.current.lock().unwrap()[0].url.as_str(),
        "https://page.test/original?"
    );
}

#[test]
fn malformed_post_action_emits_a_bodyless_blocked_navigation() {
    let navigation = Arc::new(Navigation::default());
    let mut doc = BaseDocument::new(DocumentConfig {
        base_url: Some("https://form.test/page".into()),
        navigation_provider: Some(navigation.clone()),
        ..Default::default()
    });
    let root = doc.root_node().id;
    let form = element(
        &mut doc,
        root,
        "form",
        &[("method", "post"), ("action", "http://[")],
    );
    element(
        &mut doc,
        form,
        "input",
        &[("name", "field"), ("value", "value")],
    );
    doc.submit_form_with_overrides(form, None, &Default::default());
    let seen = navigation.current.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let request = &seen[0];
    assert_eq!(request.source_document, doc.id());
    assert_eq!(request.url.as_str(), "about:blank#blocked");
    assert_eq!(request.method.as_str(), "GET");
    assert!(request.content_type.is_none());
    assert!(matches!(
        request.document_resource,
        blitz_traits::net::Body::Empty
    ));
}

#[test]
fn dialog_method_with_a_malformed_action_does_not_navigate() {
    let navigation = Arc::new(Navigation::default());
    let mut doc = BaseDocument::new(DocumentConfig {
        navigation_provider: Some(navigation.clone()),
        ..Default::default()
    });
    let root = doc.root_node().id;
    let form = element(
        &mut doc,
        root,
        "form",
        &[("method", "dialog"), ("action", "http://[")],
    );
    doc.submit_form_with_overrides(form, None, &Default::default());
    assert!(navigation.current.lock().unwrap().is_empty());
}

#[test]
fn malformed_action_does_not_redirect_the_source_for_another_target() {
    let navigation = Arc::new(Navigation::default());
    let mut doc = BaseDocument::new(DocumentConfig {
        navigation_provider: Some(navigation.clone()),
        ..Default::default()
    });
    let root = doc.root_node().id;
    let html = element(&mut doc, root, "html", &[]);
    let head = element(&mut doc, html, "head", &[]);
    element(&mut doc, head, "base", &[("target", "existing")]);
    let form = element(&mut doc, html, "form", &[("action", "http://[")]);
    doc.submit_form_with_overrides(form, None, &Default::default());
    let button = element(&mut doc, form, "button", &[("formtarget", "_SeLf")]);
    doc.submit_form(form, button);
    assert_eq!(navigation.current.lock().unwrap().len(), 1);
    doc.mutate().set_attribute(
        form,
        QualName::new(None, ns!(), "target".into()),
        "existing",
    );
    doc.submit_form_with_overrides(form, None, &Default::default());
    doc.mutate()
        .set_attribute(form, QualName::new(None, ns!(), "target".into()), "");
    doc.submit_form_with_overrides(form, None, &Default::default());
    doc.mutate()
        .set_attribute(form, QualName::new(None, ns!(), "target".into()), "_self");
    doc.mutate()
        .set_attribute(button, QualName::new(None, ns!(), "formtarget".into()), "");
    doc.submit_form(form, button);
    assert_eq!(navigation.current.lock().unwrap().len(), 1);
    let targeted = navigation.targeted.lock().unwrap();
    assert_eq!(targeted.len(), 4);
    for (name, request) in targeted.iter() {
        assert_eq!(name, "existing");
        assert_eq!(request.source_document, doc.id());
        assert_eq!(request.url.as_str(), "about:blank#blocked");
        assert_eq!(request.method.as_str(), "GET");
        assert!(matches!(
            request.document_resource,
            blitz_traits::net::Body::Empty
        ));
    }
}

#[test]
fn form_target_preserves_unpaired_utf16_units() {
    let navigation = Arc::new(Navigation::default());
    let mut doc = BaseDocument::new(DocumentConfig {
        navigation_provider: Some(navigation.clone()),
        ..Default::default()
    });
    let root = doc.root_node().id;
    let html = element(&mut doc, root, "html", &[]);
    let base = element(&mut doc, html, "base", &[]);
    let form = element(&mut doc, html, "form", &[("action", "http://[")]);
    let button = element(&mut doc, form, "button", &[]);
    for (node, attribute, unit) in [
        (base, "target", 0xd800),
        (form, "target", 0xd801),
        (button, "formtarget", 0xdc00),
    ] {
        doc.mutate().set_attribute(
            node,
            QualName::new(None, ns!(), attribute.into()),
            crate::DomString::from_utf16(vec![unit]),
        );
        doc.submit_form(form, button);
        let targets = navigation.targeted.lock().unwrap();
        assert_eq!(targets.last().unwrap().0.to_utf16().as_ref(), &[unit]);
    }
}
