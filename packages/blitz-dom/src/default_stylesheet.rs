//! Share the built-in UA cascade across documents with matching media.

use crate::{BaseDocument, DEFAULT_CSS};
use selectors::matching::QuirksMode;
use style::media_queries::MediaList;
use style::servo_arc::Arc;
use style::shared_lock::SharedRwLock;
use style::stylesheets::{
    AllowImportRules, DocumentStyleSheet, Origin, Stylesheet, StylesheetContents,
};
use url::Url;

// Stylo keys its UA cascade by parsed contents and media results. Only
// the bundled rules are immutable and independent of document URL and
// loader. The embedded font has an absolute data URL.
thread_local! {
    static CONTENTS: Arc<StylesheetContents> = StylesheetContents::from_str(
        crate::css_limits::bounded(DEFAULT_CSS),
        Url::parse("about:blank").expect("constant UA stylesheet URL").into(),
        Origin::UserAgent,
        &SharedRwLock::read_only(),
        None,
        None,
        QuirksMode::NoQuirks,
        AllowImportRules::No,
        None,
    );
}

impl BaseDocument {
    pub(crate) fn add_default_stylesheet(&mut self) {
        // Each document owns the mutable sheet, media list and enabled state.
        let sheet = DocumentStyleSheet(Arc::new(Stylesheet {
            contents: self.guard.wrap(CONTENTS.with(Arc::clone)),
            shared_lock: self.guard.clone(),
            media: Arc::new(self.guard.wrap(MediaList::empty())),
            disabled: false.into(),
        }));
        self.ua_stylesheets
            .insert(DEFAULT_CSS.to_string(), sheet.clone());
        self.stylist.append_stylesheet(sheet, &self.guard.read());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DocumentConfig, qual_name};

    fn resolved(url: &str) -> BaseDocument {
        let mut doc = BaseDocument::new(DocumentConfig {
            base_url: Some(url.into()),
            font_ctx: Some(crate::test_font_ctx()),
            ..Default::default()
        });
        let root = doc.root_node().id;
        let mut tree = doc.mutate();
        let html = tree.create_element(qual_name!("html", html), vec![]);
        tree.append_children(root, &[html]);
        drop(tree);
        doc.resolve(0.0);
        doc
    }

    #[test]
    fn default_cascade_is_shared_but_sheet_state_is_local() {
        let first = resolved("https://a.example/");
        let second = resolved("https://b.example/");
        assert!(std::ptr::eq(
            first
                .stylist
                .cascade_data()
                .borrow_for_origin(Origin::UserAgent),
            second
                .stylist
                .cascade_data()
                .borrow_for_origin(Origin::UserAgent)
        ));
        let a = &first.ua_stylesheets[DEFAULT_CSS].0;
        let b = &second.ua_stylesheets[DEFAULT_CSS].0;
        assert!(!Arc::ptr_eq(&a.media, &b.media));
        assert!(a.set_disabled(true));
        assert!(!b.disabled());
    }

    #[test]
    fn removing_one_sheet_does_not_change_another_documents_cascade() {
        use style::values::specified::box_::DisplayOutside;
        let mut first = resolved("https://a.example/");
        let mut second = resolved("https://b.example/");
        first.remove_user_agent_stylesheet(DEFAULT_CSS);
        first.resolve(0.0);

        // Add new content so the assertion requires a fresh style computation.
        let html = second.root_element().id;
        let mut tree = second.mutate();
        let body = tree.create_element(qual_name!("body", html), vec![]);
        tree.append_children(html, &[body]);
        drop(tree);
        second.resolve(0.0);
        assert_eq!(
            second.nodes[body].display_style().unwrap().outside(),
            DisplayOutside::Block
        );
    }

    #[test]
    fn configured_user_agent_css_keeps_its_document_base() {
        let css = "body { background-image: url(image.png) }";
        let doc = BaseDocument::new(DocumentConfig {
            base_url: Some("https://example.org/dir/".into()),
            ua_stylesheets: Some(vec![css.into()]),
            font_ctx: Some(crate::test_font_ctx()),
            ..Default::default()
        });
        assert_eq!(doc.ua_stylesheets.len(), 1);
        let sheet = &doc.ua_stylesheets[css].0;
        let guard = doc.guard.read();
        assert_eq!(
            sheet.contents.read_with(&guard).url_data.0.as_str(),
            "https://example.org/dir/"
        );
    }
}
