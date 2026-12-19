//! Normalized option text admission must count actual output, not raw subtrees.
use crate::{BaseDocument, DomString, NodeId, QualName, ns};

fn element(doc: &mut BaseDocument, tag: &str) -> NodeId {
    doc.mutate()
        .try_create_element(QualName::new(None, ns!(html), tag.into()), vec![])
        .expect("test document admits fixed element")
}
fn text(doc: &mut BaseDocument, parent: NodeId, text: impl Into<DomString>) -> NodeId {
    let text = doc
        .mutate()
        .try_create_text_node(text)
        .expect("test document admits text");
    doc.mutate()
        .pre_insert(text, parent, None)
        .expect("test text can be appended");
    text
}
#[test]
fn normalized_text_admission_checks_exact_output_including_pending_space() {
    let mut doc = BaseDocument::new(Default::default());
    let option = element(&mut doc, "option");
    text(&mut doc, option, " \tfirst\r\n");
    let span = element(&mut doc, "span");
    doc.mutate()
        .pre_insert(span, option, None)
        .expect("test span can be appended");
    text(&mut doc, span, " \u{000c}second \t");
    assert_eq!(
        doc.option_text_with_limit(option, 12)
            .unwrap()
            .as_str_lossy(),
        "first second"
    );
    assert!(doc.option_text_with_limit(option, 11).is_none());
    assert!(doc.option_text_with_limit(option, 5).is_none());
    assert_eq!(doc.option_text(option).as_str_lossy(), "first second");
}
#[test]
fn ignored_scripts_and_whitespace_admit_without_raw_subtree_overrejection() {
    let mut doc = BaseDocument::new(Default::default());
    let option = element(&mut doc, "option");
    text(&mut doc, option, " \t\r\n".repeat(30_000));
    let script = element(&mut doc, "script");
    doc.mutate()
        .pre_insert(script, option, None)
        .expect("test script can be appended");
    text(&mut doc, script, "ignored".repeat(30_000));
    assert!(doc.option_text_with_limit(option, 0).unwrap().is_empty());
    text(&mut doc, option, "x  ");
    assert_eq!(
        doc.option_text_with_limit(option, 1)
            .unwrap()
            .as_str_lossy(),
        "x"
    );
    assert!(doc.option_text_with_limit(option, 0).is_none());
}
#[test]
fn surrogate_pairs_and_lone_surrogates_are_admitted_as_code_units() {
    let mut doc = BaseDocument::new(Default::default());
    let option = element(&mut doc, "option");
    text(
        &mut doc,
        option,
        DomString::from_utf16(vec![0xd800, 0x20, 0xd83d]),
    );
    text(
        &mut doc,
        option,
        DomString::from_utf16(vec![0xde00, 0x20, 0xdc00]),
    );
    let expected = [0xd800, 0x20, 0xd83d, 0xde00, 0x20, 0xdc00];
    assert_eq!(
        &*doc.option_text_with_limit(option, 6).unwrap().to_utf16(),
        &expected
    );
    assert!(doc.option_text_with_limit(option, 5).is_none());
    assert_eq!(&*doc.option_text(option).to_utf16(), &expected);
}
#[test]
fn zero_and_large_limits_handle_empty_and_non_html_space() {
    let mut doc = BaseDocument::new(Default::default());
    let option = element(&mut doc, "option");
    assert!(doc.option_text_with_limit(option, 0).unwrap().is_empty());
    text(&mut doc, option, "\u{a0} \u{2003}");
    assert_eq!(
        doc.option_text_with_limit(option, usize::MAX)
            .unwrap()
            .as_str_lossy(),
        "\u{a0} \u{2003}"
    );
    assert!(doc.option_text_with_limit(option, 2).is_none());
    assert_eq!(
        doc.option_text_with_limit(option, 3)
            .unwrap()
            .as_str_lossy(),
        "\u{a0} \u{2003}"
    );
}

#[test]
fn html_aware_text_excludes_svg_scripts_and_image_descendants() {
    let mut doc = BaseDocument::new(Default::default());
    let option = element(&mut doc, "option");
    text(&mut doc, option, "a");
    let svg_script = doc
        .mutate()
        .try_create_element(QualName::new(None, ns!(svg), "script".into()), vec![])
        .expect("test SVG script admission");
    let image = element(&mut doc, "img");
    doc.mutate()
        .pre_insert(svg_script, option, None)
        .expect("test SVG script placement");
    doc.mutate()
        .pre_insert(image, option, None)
        .expect("test image placement");
    text(&mut doc, svg_script, "ignored SVG");
    text(&mut doc, image, "ignored image child");
    text(&mut doc, option, "b");
    assert_eq!(
        doc.option_text_with_limit(option, 2)
            .expect("exact normalized limit")
            .as_str_lossy(),
        "ab"
    );
    assert_eq!(doc.option_text(option).as_str_lossy(), "ab");
    assert!(doc.option_text_with_limit(option, 1).is_none());
}

fn select_with_values(doc: &mut BaseDocument, values: &[DomString]) -> (NodeId, Vec<NodeId>) {
    let select = element(doc, "select");
    let mut options = Vec::new();
    for value in values {
        let option = element(doc, "option");
        doc.mutate()
            .set_attribute(option, QualName::new(None, ns!(), "value".into()), value);
        doc.mutate()
            .pre_insert(option, select, None)
            .expect("test option placement");
        options.push(option);
    }
    (select, options)
}

#[test]
fn scalar_select_values_do_not_alias_isolated_surrogates() {
    let mut doc = BaseDocument::new(Default::default());
    let (select, options) = select_with_values(
        &mut doc,
        &[
            DomString::from_utf16(vec![0xd800]),
            DomString::from("\u{fffd}"),
        ],
    );
    doc.mutate().set_select_value(select, "\u{fffd}");
    assert_eq!(doc.selected_option(select), Some(options[1]));
    assert!(!doc.option_selectedness(options[0]));
}

#[test]
fn dom_select_values_match_exact_utf16_and_only_the_first_option() {
    let mut doc = BaseDocument::new(Default::default());
    let high = DomString::from_utf16(vec![0xd800]);
    let low = DomString::from_utf16(vec![0xdc00]);
    let (select, options) = select_with_values(
        &mut doc,
        &[
            high.clone(),
            low.clone(),
            high.clone(),
            DomString::from("\u{fffd}"),
        ],
    );
    doc.mutate().set_attribute(
        select,
        QualName::new(None, ns!(), "multiple".into()),
        &DomString::from(""),
    );
    doc.mutate().set_select_value_dom(select, &low);
    assert_eq!(doc.selected_options(select), vec![options[1]]);
    doc.mutate().set_select_value_dom(select, &high);
    assert_eq!(doc.selected_options(select), vec![options[0]]);
    assert_eq!(doc.form_value_dom(select).as_ref(), Some(&high));
    doc.mutate()
        .set_select_value_dom(select, &DomString::from_utf16(vec![0xd801]));
    assert!(doc.selected_options(select).is_empty());
}

#[test]
fn inserted_options_follow_tree_order_across_roots_and_descendants() {
    let mut doc = BaseDocument::new(Default::default());
    let select = element(&mut doc, "select");
    let group = element(&mut doc, "optgroup");
    let nested = element(&mut doc, "option");
    let last = element(&mut doc, "option");
    doc.mutate().append_children(group, &[nested]);
    doc.mutate().set_option_selectedness(nested, true);
    doc.mutate().set_option_selectedness(last, true);
    doc.mutate().append_children(select, &[group, last]);
    assert_eq!(doc.selected_options(select), [last]);
    assert_eq!(doc.nodes[nested].select_owner, Some(select));

    doc.mutate().remove_node(group);
    assert_eq!(doc.nodes[nested].select_owner, None);
    doc.mutate().set_option_selectedness(nested, true);
    doc.mutate().insert_nodes_before(last, &[group]);
    assert_eq!(doc.selected_options(select), [nested]);
}

#[test]
fn only_html_select_boundaries_change_inherited_ownership() {
    let mut doc = BaseDocument::new(Default::default());
    let outer = element(&mut doc, "select");
    for tag in ["select", "option", "datalist", "hr"] {
        let html = element(&mut doc, tag);
        let svg = doc
            .mutate()
            .try_create_element(QualName::new(None, ns!(svg), tag.into()), vec![])
            .expect("test document admits fixed SVG element");
        doc.mutate().append_children(outer, &[html, svg]);
        let inner = element(&mut doc, "option");
        let inherited = element(&mut doc, "option");
        doc.mutate().append_children(html, &[inner]);
        assert_eq!(doc.option_select(inner), (tag == "select").then_some(html));
        // An HTML option parent is itself eligible for outer selection.
        doc.mutate().remove_node(html);
        doc.mutate().append_children(svg, &[inherited]);
        assert_eq!(doc.option_select(inherited), Some(outer));
        assert_eq!(doc.selected_option(outer), Some(inherited));
        doc.mutate().remove_node(svg);
        assert_eq!(doc.option_select(inherited), None);
        assert_eq!(doc.selected_option(outer), None);
    }
}

#[test]
fn detaching_an_ownerless_group_preserves_nested_selection() {
    let mut doc = BaseDocument::new(Default::default());
    let parent = element(&mut doc, "div");
    let group = element(&mut doc, "section");
    let select = element(&mut doc, "select");
    let option = element(&mut doc, "option");
    doc.mutate().append_children(parent, &[group]);
    doc.mutate().append_children(group, &[select]);
    doc.mutate().append_children(select, &[option]);
    doc.mutate().remove_node(group);
    assert_eq!(doc.option_select(option), Some(select));
    assert_eq!(doc.selected_option(select), Some(option));
}
