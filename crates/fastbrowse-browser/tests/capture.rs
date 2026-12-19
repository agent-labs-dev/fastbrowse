mod common;
mod misc_support;

use std::collections::HashSet;

use common::{Harness, eval_active, harness, sites, wait_until};
use fastbrowse_core::page::BlockKind;
use misc_support::{content_capture, path, set_body, text_of, texts};

#[tokio::test(flavor = "multi_thread")]
async fn document_title_is_citable_without_a_body_heading() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    for body in ["<p>Body content.</p>", ""] {
        set_body(&h.session, body).await;
        eval_active(&h.session, "document.title = '東京 reference'").await;
        let capture = h.page.capture().await.expect("capture");
        let title = capture.blocks.iter().find(|block| block.source_id == "document/title").expect("title evidence");
        assert_eq!(capture.block_text(title), "東京 reference");
        assert_eq!(title.kind, BlockKind::DocumentTitle);
        assert!(title.heading_path.is_empty());
        assert!(!capture.blocks.iter().any(|block| block.kind == BlockKind::Heading));
        assert_eq!(capture.sha256, fastbrowse_core::py::sha256_hex(capture.text.as_bytes()));
    }
    eval_active(&h.session, "document.title = ''").await;
    let capture = h.page.capture().await.expect("capture");
    assert!(!capture.blocks.iter().any(|block| block.source_id == "document/title"));
    h.close().await;
}

// -- test_capture.py: capture blocks preserve the records a reader needs to cite together -----------------------

/// An inline shadow host was left out of its sentence and its shadow text read later as a block apart, so
/// `Price: <span>` holding `pre` in its shadow root read "Price: total" and "pre" (#1275). Its shadow text is read
/// where the host stands, once, with what it slots and nests, and its controls are still observed.
#[tokio::test(flavor = "multi_thread")]
async fn inline_shadow_text_stays_in_its_sentence() {
    let Some(h) = harness().await else { return };
    h.page.navigate("about:blank", None).await.expect("navigate");
    let cases: &[(&str, &str, &str, &str)] = &[
        ("plain", "<p>Price: <span id=host></span> total</p>", "root.textContent = 'pre'", "Price: pre total"),
        (
            "generated",
            "<style>#host::after{content:'fix'}</style><p>Price: <span id=host></span> total</p>",
            "root.textContent = 'pre'",
            "Price: prefix total",
        ),
        (
            "slotted",
            "<p>Price: <span id=host><b>slotted</b></span> total</p>",
            "root.innerHTML = 'pre <slot></slot>'",
            "Price: pre slotted total",
        ),
        (
            "nested",
            "<p>Price: <span id=host></span> total</p>",
            "root.innerHTML = 'pre <span id=inner></span>'; root.querySelector('#inner').attachShadow({mode:'open'}).textContent = 'deep'",
            "Price: pre deep total",
        ),
        (
            "control",
            "<p>Price: <span id=host></span> total</p>",
            "root.innerHTML = 'pre <input aria-label=Quantity>'",
            "Price: pre total",
        ),
        (
            "link",
            "<p><a href=https://example.test/target>Before <span id=host></span></a></p>",
            "root.textContent = 'Label'",
            "Before Label",
        ),
        (
            "cell",
            "<table><tr><td>Price: <span id=host></span> total</td></tr></table>",
            "root.textContent = 'pre'",
            "| Price: pre total |",
        ),
    ];
    for (name, body, shadow, expected) in cases {
        set_body(&h.session, body).await;
        eval_active(
            &h.session,
            &format!("{{ const root = document.querySelector('#host').attachShadow({{mode:'open'}}); {shadow} }}"),
        )
        .await;
        let capture = h.page.capture().await.expect("capture");
        let read: Vec<_> =
            capture.blocks.iter().filter(|b| b.kind != BlockKind::Observation).map(|b| text_of(&capture, b)).collect();
        assert_eq!(read, [*expected], "{name}");
        if *name == "link" {
            let link = capture.blocks.iter().find(|b| b.kind != BlockKind::Observation).unwrap();
            assert_eq!(link.href.as_deref(), Some("https://example.test/target"));
        }
        if *name == "control" {
            assert!(texts(&capture).contains(&"Quantity: [empty]".to_owned()), "{:?}", texts(&capture));
        }
    }
    h.close().await;
}

/// Reading an inline host's shadow text in its sentence must keep what the skipped shadow walk supplied: a filled
/// control's value and a link's destination, and the line and block boundaries innerText holds within an element.
#[tokio::test(flavor = "multi_thread")]
async fn composed_shadow_text_keeps_values_destinations_and_boundaries() {
    let Some(h) = harness().await else { return };
    h.page.navigate("about:blank", None).await.expect("navigate");
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "field",
            "<p>Before <span id=host></span> after</p>",
            "root.innerHTML = '<input aria-label=Quantity value=42>'",
            "Quantity: 42",
        ),
        (
            "link-break",
            "<p><a href=https://example.test/target>One<br>Two <span id=host></span></a></p>",
            "root.textContent = 'Label'",
            "One\nTwo Label",
        ),
        (
            "cell-blocks",
            "<table><tr><td><div>First</div><div>Price: <span id=host></span> total</div></td></tr></table>",
            "root.textContent = 'pre'",
            "First\nPrice: pre total",
        ),
        (
            "one-label",
            "<button style='display:flex'><span>Cheapest from</span><span id=host></span></button>",
            "root.textContent = '$476'",
            "Cheapest from\n$476",
        ),
        (
            "one-label-blocks",
            "<button style='display:flex'><span>Cheapest from</span><span id=host></span></button>",
            "root.innerHTML = '<div>$476</div><div>nonstop</div>'",
            "nonstop",
        ),
    ];
    for (name, body, shadow, expected) in cases {
        set_body(&h.session, body).await;
        eval_active(
            &h.session,
            &format!("{{ const root = document.querySelector('#host').attachShadow({{mode:'open'}}); {shadow} }}"),
        )
        .await;
        let capture = h.page.capture().await.expect("capture");
        let all: Vec<_> = capture.blocks.iter().map(|b| text_of(&capture, b)).collect();
        assert!(all.iter().any(|t| t.contains(expected)), "{name}: {all:?}");
    }
    set_body(&h.session, "<p>Before <span id=host></span> after</p>").await;
    eval_active(
        &h.session,
        "document.querySelector('#host').attachShadow({mode:'open'}).innerHTML = '<a href=https://example.test/docs>Docs</a>'",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let hrefs: Vec<_> = capture.blocks.iter().flat_map(|b| b.links.iter().map(|l| l.href.clone())).collect();
    assert!(hrefs.iter().any(|href| href == "https://example.test/docs"), "{hrefs:?}");
    // A block's links are listed in the order its text shows them.
    let ordered: &[(&str, &str, &str, [&str; 2])] = &[
        (
            "<p>Before <span id=host><a href=https://example.test/slotted>Slotted</a></span> after</p>",
            "<slot></slot><a href=https://example.test/inside>Inside</a>",
            "slotted-host",
            ["https://example.test/slotted", "https://example.test/inside"],
        ),
        (
            "<p><span><span id=host></span><a href=https://example.test/after>After</a></span></p>",
            "<a href=https://example.test/inside>Inside</a>",
            "descendant-host",
            ["https://example.test/inside", "https://example.test/after"],
        ),
        (
            "<table><tr><td><span id=host></span><a href=https://example.test/after>After</a></td></tr></table>",
            "<a href=https://example.test/inside>Inside</a>",
            "cell-host",
            ["https://example.test/inside", "https://example.test/after"],
        ),
    ];
    for (body, shadow, name, expected) in ordered {
        set_body(&h.session, body).await;
        eval_active(
            &h.session,
            &format!("document.querySelector('#host').attachShadow({{mode:'open'}}).innerHTML = '{shadow}'"),
        )
        .await;
        let capture = h.page.capture().await.expect("capture");
        let block = capture.blocks.iter().find(|b| b.kind != BlockKind::Observation).unwrap();
        let hrefs: Vec<_> = block.links.iter().map(|l| l.href.as_str()).collect();
        assert_eq!(hrefs, expected, "{name}");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_separators_preserve_inline_boundaries() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<style>.separator { margin: 0 4px; } .separator::before { content: '\00b7'; }</style>
        <ul><li><div><span>JetBlue</span><span class="separator" aria-label=" "></span><span>Tap Air Portugal</span></div></li>
        <li><div><span>British Airways</span><span class="separator" aria-label=" "></span><span>American, Iberia, Finnair</span></div></li>
        <li><div><span>JetBlue</span></div></li></ul>
        <p><span>JetBlue</span><span class="separator" aria-label=" "></span><span>Tap Air Portugal</span></p>
        <p><span>Jet</span><span>Blue</span></p>
        <p><span>Jet</span><span hidden aria-label=" "></span><span>Blue</span></p>
        <table><tr><td><span>JetBlue</span><span class="separator" aria-label=" "></span><span>Tap Air Portugal</span></td></tr></table>"#,
    )
    .await;
    let capture = content_capture(&h.page).await;
    assert!(capture.text.contains("JetBlue \u{b7} Tap Air Portugal"), "{}", capture.text);
    assert!(!capture.text.contains("JetBlueTap Air Portugal"), "{}", capture.text);
    assert!(capture.text.contains("British Airways \u{b7} American, Iberia, Finnair"), "{}", capture.text);
    assert!(capture.text.contains("| JetBlue \u{b7} Tap Air Portugal |"), "{}", capture.text);
    assert_eq!(texts(&capture).iter().filter(|text| **text == "JetBlue").count(), 3);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_text_survives_accessibility_hidden_ancestors() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<style>.separator::before { content: ' / '; } .suffix::after { content: ' end'; }</style>
        <main><ul><li><span>Alpha</span><span class="separator"></span><span>Beta</span></li></ul>
        <p><span>Gamma</span><span class="separator"></span><span>Delta</span></p>
        <p class="suffix">Text</p></main>"#,
    )
    .await;
    for hidden in [true, false, true, false] {
        eval_active(&h.session, &format!("document.querySelector('main').setAttribute('aria-hidden', '{hidden}')"))
            .await;
        let capture = content_capture(&h.page).await;
        for expected in ["Alpha / Beta", "Gamma / Delta", "Text end"] {
            assert!(capture.text.contains(expected), "aria-hidden={hidden}: {}", capture.text);
        }
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_text_preserves_css_strings_without_decorative_noise() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<style>
        .prefix::before { content: 'pre'; }
        .suffix::after { content: 'fix'; }
        .escaped::before { content: '\22 quoted\22 \a line\\'; }
        .attribute::after { content: attr(data-unit); }
        .icon::before { content: '\e000'; }
        .counter::before { content: counter(item); }
        .decorative::before { content: '\e001' / ''; }
        .alternative::before { content: 'Required ' / 'required field'; }
        .mixed::before { content: 'Chapter ' counter(chapter) ' topic '; }
        .image::before { content: 'New ' url('data:image/svg+xml,<svg xmlns="http://www.w3.org/2000/svg"/>'); }
        .hidden::before { content: 'not shown'; display: none; }
        </style>
        <p><span class="prefix">fix</span></p>
        <p><span class="suffix">pre</span></p>
        <p><span class="escaped"></span></p>
        <p><span class="attribute" data-unit="kg">10</span></p>
        <p><span class="alternative">value</span></p>
        <p><span class="mixed">value</span></p>
        <p><span class="image">value</span></p>
        <p><span>Jet</span><span class="icon" aria-hidden="true"></span><span>Blue</span></p>
        <p><span>Jet</span><span class="counter"></span><span>Blue</span></p>
        <p><span>Jet</span><span class="decorative"></span><span>Blue</span></p>
        <p><span>Jet</span><span class="hidden"></span><span>Blue</span></p>
        <p><span style="margin-inline: 4px">J</span>etBlue</p>
        <p><span class="prefix" hidden>not shown</span>Visible</p>"#,
    )
    .await;
    let capture = content_capture(&h.page).await;
    let read = texts(&capture);
    assert_eq!(read.iter().filter(|text| text.as_str() == "prefix").count(), 2, "{read:?}");
    assert!(read.iter().any(|text| text == "\"quoted\"\nline\\"), "{read:?}");
    assert!(read.iter().any(|text| text == "10kg"), "{read:?}");
    assert!(read.iter().any(|text| text == "Required value"), "{read:?}");
    assert!(read.iter().any(|text| text == "Chapter topic value"), "{read:?}");
    assert!(read.iter().any(|text| text == "New value"), "{read:?}");
    assert_eq!(read.iter().filter(|text| text.as_str() == "JetBlue").count(), 5, "{read:?}");
    assert!(read.iter().any(|text| text == "Visible"), "{read:?}");
    assert!(!capture.text.contains("not shown"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_blocks_preserve_line_boundaries() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<style>
        .before::before { content: 'Note'; display: block; }
        .after::after { content: 'End'; display: block; }
        .inline::before { content: 'pre'; display: inline-block; }
        </style>
        <p><span class="before">Details</span></p>
        <p><span class="after">Details</span></p>
        <p><span class="inline">fix</span></p>"#,
    )
    .await;
    let capture = content_capture(&h.page).await;
    let read = texts(&capture);
    assert!(read.iter().any(|text| text == "Note\nDetails"), "{read:?}");
    assert!(read.iter().any(|text| text == "Details\nEnd"), "{read:?}");
    assert!(read.iter().any(|text| text == "prefix"), "{read:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn annotations_follow_generated_suffixes() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<style>.suffix::after { content: 'fix'; }</style>
        <p><span class="suffix" title="Full">pre</span></p>
        <p><time class="suffix" datetime="2026-12-16">pre</time></p>"#,
    )
    .await;
    let capture = content_capture(&h.page).await;
    let read = texts(&capture);
    assert!(read.iter().any(|text| text == "prefix (title: Full)"), "{read:?}");
    assert!(read.iter().any(|text| text == "prefix (2026-12-16)"), "{read:?}");
    // Code's advice is marked with the space before it, so a quote that leaves it out still quotes the page.
    let advice: Vec<String> = capture
        .advice
        .iter()
        .map(|(start, end)| capture.text.chars().skip(*start as usize).take((end - start) as usize).collect())
        .collect();
    assert_eq!(advice, [" (title: Full)", " (2026-12-16)"]);
    h.close().await;
}

/// The page's own copy of the words a title wrote stays page text: found by its words, the second "(title: Tokyo)"
/// was taken for advice, and a quote that left it out passed as quoting the page.
#[tokio::test(flavor = "multi_thread")]
async fn page_text_that_repeats_title_advice_is_not_advice() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(&h.session, r#"<p><span title="Tokyo">東京</span>, 1887 and 東京 (title: Tokyo)</p>"#).await;
    let capture = content_capture(&h.page).await;
    let at = capture.text.find("東京 (title: Tokyo), 1887 and 東京 (title: Tokyo)").expect("the paragraph");
    let start = capture.text[..at].chars().count() as i64;
    assert_eq!(capture.advice, [(start + 2, start + 17)]);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn descended_containers_keep_their_generated_boundaries() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<style>.notice::before { content: 'Notice'; } .notice::after { content: 'End'; }</style>
        <div class="notice"><p>Details</p></div>
        <p class="notice">Details</p>
        <p class="notice" title="Advice">Details</p>"#,
    )
    .await;
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), ["Notice", "Details", "End", "NoticeDetailsEnd", "NoticeDetailsEnd (title: Advice)"]);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_text_attachment_matrix() {
    let Some(h) = harness().await else { return };
    h.page.navigate("about:blank", None).await.expect("navigate");
    let style =
        "<style>.suffix::after{content:'fix'}.notice::before{content:'Notice'}.notice::after{content:'End'}</style>";
    let cases: &[(&str, &str, &[&str])] = &[
        ("leaf", "<span class=suffix>pre</span>", &["prefix"]),
        ("inline run", "<p><span>pre</span><span class=suffix></span></p>", &["prefix"]),
        ("walked container", "<div class=notice><p>Details</p></div>", &["Notice", "Details", "End"]),
        ("owner boundary", "<p class=notice>Details</p>", &["NoticeDetailsEnd"]),
        ("title", "<p><span class=suffix title=Full>pre</span></p>", &["prefix (title: Full)"]),
        ("date", "<p><time class=suffix datetime=2026-12-16>pre</time></p>", &["prefix (2026-12-16)"]),
        ("table cell", "<table><tr><td class=suffix>pre</td></tr></table>", &["| prefix |"]),
        ("shadow host", "<div id=host class=notice></div>", &["Notice", "Details", "End"]),
        ("slotted host", "<div id=host class=notice><p>Details</p></div>", &["Notice", "Details", "End"]),
        ("frame", "<iframe srcdoc='<p class=suffix>pre</p>'></iframe>", &["prefix"]),
    ];
    for (name, body, expected) in cases {
        set_body(&h.session, &format!("{style}{body}")).await;
        if *name == "shadow host" {
            eval_active(
                &h.session,
                "document.querySelector('#host').attachShadow({mode:'open'}).innerHTML='<p>Details</p>'",
            )
            .await;
        }
        if *name == "slotted host" {
            eval_active(
                &h.session,
                "document.querySelector('#host').attachShadow({mode:'open'}).innerHTML='<slot></slot>'",
            )
            .await;
        }
        if *name == "frame" {
            let session = &h.session;
            wait_until(
                || async move {
                    eval_active(
                        session,
                        "Boolean(document.querySelector('iframe')?.contentDocument?.querySelector('p'))",
                    )
                    .await
                        == true
                },
                5.0,
            )
            .await;
            eval_active(&h.session, "document.querySelector('iframe').contentDocument.head.innerHTML=\"<style>.suffix::after{content:'fix'}</style>\"").await;
        }
        let capture = content_capture(&h.page).await;
        assert_eq!(texts(&capture), *expected, "{name}");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn title_advice_stays_with_its_record_and_visible_text() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<ul>
        <li><h3>First...: <a href="/first" title="The Complete First Volume">First...</a></h3><p>GBP 54.81</p></li>
        <li><h3><a href="/second" title="A Different Volume">Second...</a></h3><p>GBP 53.90</p></li>
        <li><h3>Third Volume</h3><p>GBP 10</p></li>
        </ul>
        <p><a title="Outer advice"><span title="Inner advice">Nested</span> label</a> GBP 5</p>
        <p><a title="Outer repeated"><span title="Inner repeated">First</span> Volume</a> <b title="Sibling repeated">Volume</b></p>
        <p>Volume 2: <a title="Volume 2: The Full Name">Volume 2</a></p>
        <p title="Full block label">Short block...</p>
        <p>The <abbr title="World Wide Web">WWW</abbr> reference.</p>
        <table><tr><th>Name</th><th>Price</th></tr><tr><td><span title="Full Table Name">Short</span></td><td>GBP 10</td></tr></table>
        <p><span title="Same">Same</span><span hidden title="Hidden advice">Hidden</span></p>"#,
    )
    .await;
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|block| block.kind == BlockKind::ListItem).collect();
    assert_eq!(records.len(), 3);
    let first = text_of(&capture, records[0]);
    assert!(first.contains("First... (title: The Complete First Volume)"), "{first}");
    assert!(first.contains("First...: First... (title: The Complete First Volume)"), "{first}");
    assert!(first.contains("GBP 54.81"));
    assert!(!first.contains("A Different Volume"));
    let second = text_of(&capture, records[1]);
    assert!(second.contains("Second... (title: A Different Volume)"), "{second}");
    assert!(capture.text.contains("WWW (title: World Wide Web)"), "{}", capture.text);
    assert!(capture.text.contains("Short (title: Full Table Name)"));
    assert!(
        capture.text.contains("Nested (title: Inner advice) label (title: Outer advice) GBP 5"),
        "{}",
        capture.text
    );
    assert!(
        capture
            .text
            .contains("First (title: Inner repeated) Volume (title: Outer repeated) Volume (title: Sibling repeated)"),
        "{}",
        capture.text
    );
    assert!(capture.text.contains("Volume 2: Volume 2 (title: Volume 2: The Full Name)"), "{}", capture.text);
    assert!(capture.text.contains("Short block... (title: Full block label)"), "{}", capture.text);
    assert!(!capture.text.contains("Hidden advice"));
    assert!(!capture.text.contains("Same (title: Same)"));
    h.close().await;
}

/// This binary registers no PDF helper, as a Rust program that never calls `run_if_requested` does not. The PDF is
/// still kept, and the run is told its text went unread instead of seeing a file that seems to hold nothing.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_pdf_with_no_helper_to_read_it_is_kept_and_said_unread() {
    let Some(h) = harness().await else { return };
    h.goto("/map.pdf").await;
    let url = format!("{}/map.pdf", sites().main);
    let glance = h.page.glance().await.expect("PDF safety reading");
    assert!(!glance.viewport_text.contains("The file was kept, but its text was not read"));
    let text = h.observe().await.viewport_text;
    let notice = format!(
        "[Downloaded file: map.pdf from {url}] The file was kept, but its text was not read: this program has no document \
         reader set up."
    );
    assert!(text.contains(&notice), "{text}");
    assert!(!text.contains("Fairbanks Wind"), "{text}");
    assert!(h.sink.artifacts.lock().unwrap().iter().any(|artifact| artifact.name == "map.pdf"));
    h.close().await;
}

/// A PDF served `inline` with a filename is still shown, not aborted as a download: Chrome reads the disposition's type.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_inline_pdf_with_a_filename_is_continued_to_the_viewer() {
    let Some(h) = harness().await else { return };
    h.goto("/map.pdf?inline").await;
    let url = format!("{}/map.pdf?inline", sites().main);
    let text = h.observe().await.viewport_text;
    assert!(text.contains(&format!("[Downloaded file: map.pdf from {url}]")), "{text}");
    h.close().await;
}

const PACKAGE_JSON: &str =
    r#"{"info":{"name":"httpx","version":"0.28.1"},"urls":[{"filename":"httpx-0.28.1.tar.gz"}]}"#;

/// A JSON document is read by its structure, as a browserless fetch reads it, so a single value is its own block (#1070).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_json_document_reads_each_value_under_its_keys() {
    let Some(h) = harness().await else { return };
    h.goto("/package.json").await;
    let capture = content_capture(&h.page).await;
    let read: Vec<_> = capture.blocks.iter().map(|b| (b.kind, text_of(&capture, b), path(b).join("/"))).collect();
    let (heading, paragraph) = (BlockKind::Heading, BlockKind::Paragraph);
    assert_eq!(
        read,
        [
            (heading, "info".into(), String::new()),
            (heading, "name".into(), "info".into()),
            (paragraph, "httpx".into(), "info/name".into()),
            (heading, "version".into(), "info".into()),
            (paragraph, "0.28.1".into(), "info/version".into()),
            (heading, "urls".into(), String::new()),
            (BlockKind::Record, "filename: httpx-0.28.1.tar.gz".into(), "urls/0".into()),
        ]
    );
    assert!(capture.blocks.iter().all(|b| b.source_id.starts_with("main/json:") && b.frame_id.is_none()));
    assert!(capture.blocks.last().unwrap().whole_record);
    let field = &capture.blocks.last().unwrap().fields[0];
    assert_eq!(field.path, ["filename"]);
    assert_eq!(
        capture.text.chars().skip(field.start as usize).take((field.end - field.start) as usize).collect::<String>(),
        "httpx-0.28.1.tar.gz"
    );
    h.close().await;
}

/// A JSON document is shown as it is read, so a value quoted off the page is in the capture a done check reads.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_json_document_shows_the_text_its_capture_reads() {
    let Some(h) = harness().await else { return };
    h.goto("/package.json").await;
    let observation = h.observe().await;
    let capture = content_capture(&h.page).await;
    assert_eq!(observation.viewport_text, capture.text.trim_end());
    assert!(observation.offscreen_text.is_empty());
    assert!(!observation.viewport_text.contains(r#""name""#), "{}", observation.viewport_text);
    h.close().await;
}

/// Text served as JSON that does not all parse is read as Chrome renders it, so none of it is lost.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_json_typed_document_that_does_not_parse_is_read_as_rendered() {
    let Some(h) = harness().await else { return };
    h.goto("/package.json?broken").await;
    let capture = content_capture(&h.page).await;
    let code: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Code).collect();
    assert_eq!(code.iter().map(|b| text_of(&capture, b)).collect::<Vec<_>>(), [r#"{"info":{"name":"httpx"}"#]);
    assert!(capture.blocks.iter().all(|b| !b.source_id.contains("/json:")));
    h.close().await;
}

/// A JSON example inside an HTML page is the page's code, not a JSON document.
#[tokio::test(flavor = "multi_thread")]
async fn test_json_in_an_html_pre_stays_one_code_block() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(&h.session, &format!("<pre>{PACKAGE_JSON}</pre>")).await;
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), [PACKAGE_JSON]);
    assert_eq!(capture.blocks[0].kind, BlockKind::Code);
    h.close().await;
}

/// "The third link" is a place the link's text does not state; the page's own `aria-posinset` wins where it declares one,
/// as a virtualised list must, and a list of one has no place to state (#1108).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_list_item_block_carries_its_place_in_the_list() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<h2>Available Examples</h2><ul>\
         <li><a href='/abtest'>A/B Testing</a></li>\
         <li hidden><a href='/hidden'>Hidden</a></li>\
         <li style='visibility:hidden'><a href='/invisible'>Invisible</a></li>\
         <li><a href='/accessibility'>Accessibility Issues</a></li>\
         <li><a href='/add'>Add/Remove Elements</a></li></ul>\
         <ul><li>Alone</li></ul>\
         <ul><li aria-posinset='41' aria-setsize='90'>Forty-first</li><li>Next</li></ul>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    let place = |text: &str| {
        let block = capture.blocks.iter().find(|b| text_of(&capture, b) == text).unwrap();
        block.item_place.map(|place| (place.position, place.count))
    };
    assert_eq!(place("A/B Testing"), Some((1, 3)));
    assert_eq!(place("Accessibility Issues"), Some((2, 3)), "a hidden item takes no place");
    assert_eq!(place("Add/Remove Elements"), Some((3, 3)));
    assert_eq!(place("Alone"), None);
    assert_eq!(place("Forty-first"), Some((41, 90)));
    h.close().await;
}

/// A block names every item it sits inside, a reply in a list of one included: told only the nearest item's place, a
/// run read CurseForge's lone reply as the top-level comment after it (#1763).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_block_carries_every_item_it_sits_inside() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<ul><li><p>user_wa1 asks</p><ul><li><p>cjber replies</p></li></ul><p>Report</p></li>\
         <li><p>linda535 thanks</p></li></ul><p>Footer</p>\
         <div role='list'><div role='listitem' aria-posinset='5' aria-setsize='-1'>Unsized</div></div>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    let path = |text: &str| {
        let block = capture.blocks.iter().find(|b| text_of(&capture, b) == text).unwrap();
        block.item_path.iter().map(|place| (place.position, place.count)).collect::<Vec<_>>()
    };
    assert_eq!(path("user_wa1 asks"), [(1, 2)]);
    assert_eq!(path("cjber replies"), [(1, 2), (1, 1)]);
    assert_eq!(path("Report"), [(1, 2)]);
    assert_eq!(path("linda535 thanks"), [(2, 2)]);
    assert_eq!(path("Footer"), []);
    assert_eq!(path("Unsized"), [(5, 0)]);
    h.close().await;
}

/// The only items of two one-item lists have equal places, so each step of a path names which item it is: compared by
/// place, a page that puts each comment in a list of its own read as one comment running on.
#[tokio::test(flavor = "multi_thread")]
async fn test_the_only_items_of_two_lists_are_different_items() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(&h.session, "<ul><li><p>alice Great mod.</p></li></ul><ul><li><p>bob Crashes on load.</p></li></ul>")
        .await;
    let capture = content_capture(&h.page).await;
    let path = |text: &str| capture.blocks.iter().find(|b| text_of(&capture, b) == text).unwrap().item_path.clone();
    let (alice, bob) = (path("alice Great mod."), path("bob Crashes on load."));
    assert_eq!((alice[0].position, alice[0].count, bob[0].position, bob[0].count), (1, 1, 1, 1));
    assert_ne!(alice, bob);
    h.close().await;
}

/// A block inside an item is a part of it: a card item that is not a leaf, or an ARIA list item, gives its place to the
/// blocks read inside it, and a declared size of -1 is an unknown count, not the rendered one.
#[tokio::test(flavor = "multi_thread")]
async fn test_blocks_inside_a_list_item_carry_its_place() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<ul><li><h3>First card</h3><p>First body</p></li><li style='display:contents'><h3>Second card</h3><p>Second body</p></li></ul>\
         <div role='list'><div role='listitem'><p>One</p></div><div role='listitem'><p>Two</p></div></div>\
         <ul><li aria-posinset='5' aria-setsize='-1'>Unsized</li><li aria-posinset='6' aria-setsize='-1'>Also</li></ul>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    let place = |text: &str| {
        let block = capture.blocks.iter().find(|b| text_of(&capture, b) == text).unwrap();
        block.item_place.map(|place| (place.position, place.count))
    };
    assert_eq!(place("Second body"), Some((2, 2)));
    assert_eq!(place("Two"), Some((2, 2)));
    assert_eq!(place("Unsized"), None);
    h.close().await;
}

/// An item belongs to its nearest list through layout wrappers, and the block of a field's value stands in the item
/// its control is in.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wrapped_item_and_a_field_value_carry_their_place() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<div role='list'><div><div role='listitem'><p>First</p></div></div>\
         <div><div role='listitem'><p>Second</p></div></div></div>\
         <ul><li><label>Name <input value='alpha'></label></li>\
         <li><label>Other <input value='beta'></label></li></ul>\
         <div role='list'><span role='listitem'>Inline first</span> <span role='listitem'>Inline second</span></div>\
         <div role='list'><span><a href='/w1' role='listitem'>Wrapped first</a> <a href='/w2' role='listitem'>Wrapped second</a></span></div>\
         <ul><div style='display:none'><li style='display:contents'>Hidden</li></div><li>Visible one</li><li>Visible two</li></ul>\
         <ul><li style='display:inline'><a href='/n1'>Native first</a></li><li style='display:inline'><a href='/n2'>Native second</a></li></ul>\
         <div role='list'><div role='listitem' aria-setsize='-1'>Unsized one</div><div role='listitem' aria-setsize='-1'>Unsized two</div></div>\
         <ul><li>Row one</li><li><img src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width='20' height='20' alt='Second pic'></li></ul>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    let place = |text: &str| {
        let block = capture.blocks.iter().find(|b| text_of(&capture, b) == text).unwrap();
        block.item_place.map(|place| (place.position, place.count))
    };
    assert_eq!(place("First"), Some((1, 2)));
    assert_eq!(place("Second"), Some((2, 2)));
    assert_eq!(place("Other: beta"), Some((2, 2)));
    assert_eq!(place("Inline first"), Some((1, 2)));
    assert_eq!(place("Inline second"), Some((2, 2)));
    assert_eq!(place("Wrapped first"), Some((1, 2)));
    assert_eq!(place("Wrapped second"), Some((2, 2)));
    assert_eq!(place("Visible one"), Some((1, 2)));
    assert_eq!(place("Visible two"), Some((2, 2)));
    assert_eq!(place("Unsized one"), None);
    assert_eq!(place("Unsized two"), None);
    assert_eq!(place("Native first"), Some((1, 2)));
    assert_eq!(place("Native second"), Some((2, 2)));
    let full = h.page.capture().await.expect("capture");
    let image = full.blocks.iter().find(|b| text_of(&full, b).starts_with("Image element DOM metadata")).unwrap();
    assert_eq!(image.item_place.map(|place| (place.position, place.count)), Some((2, 2)));
    h.close().await;
}

/// An image is read apart from the page text, after it and with no heading, so it is placed between the blocks read
/// just before and after it: an addon header's thumbnail was taken for an image of the empty gallery below it, and
/// nothing said it sat by the sign-up link (#1764).
#[tokio::test(flavor = "multi_thread")]
async fn test_an_image_is_placed_between_the_blocks_around_it() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<header><p>Sign up</p><img alt='Thumbnail' src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width=20 height=20>\
         <h1>Shortest Path</h1></header><main><h2>Gallery</h2><p>No images yet.</p>\
         <img alt='Last' src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width=20 height=20></main>",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let named = |id: &Option<String>| {
        id.as_ref().map(|id| text_of(&capture, capture.blocks.iter().find(|b| &b.source_id == id).unwrap()))
    };
    let between = |alt: &str| {
        let image =
            capture.blocks.iter().find(|b| text_of(&capture, b).contains(&format!("\"alt\":\"{alt}\""))).unwrap();
        let between = image.between.as_ref().expect("an image is placed");
        (named(&between.before), named(&between.after))
    };
    assert_eq!(between("Thumbnail"), (Some("Sign up".into()), Some("Shortest Path".into())));
    assert_eq!(between("Last").0, Some("No images yet.".into()));
    assert!(capture.blocks.iter().filter(|b| b.kind != BlockKind::Observation).all(|b| b.between.is_none()));
    h.close().await;
}

/// An element is placed by the order the page renders, not the order of its DOM: a shadow root showing a slot, an
/// image and a second slot over two light headings had the image placed after both headings, since by DOM order the
/// image in the shadow tree follows neither.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_slotted_image_is_placed_between_the_blocks_rendered_around_it() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(&h.session, "<div id='host'><h2 slot='before'>Header</h2><h2 slot='after'>Gallery</h2></div>").await;
    eval_active(
        &h.session,
        "document.querySelector('#host').attachShadow({mode:'open'}).innerHTML = \
         \"<slot name=before></slot><img alt=Thumbnail src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width=20 height=20>\
         <slot name=after></slot>\"",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let named = |id: &Option<String>| {
        id.as_ref().map(|id| text_of(&capture, capture.blocks.iter().find(|b| &b.source_id == id).unwrap()))
    };
    let image =
        capture.blocks.iter().find(|b| text_of(&capture, b).contains("\"alt\":\"Thumbnail\"")).expect("the image");
    let between = image.between.as_ref().expect("an image is placed");
    assert_eq!((named(&between.before), named(&between.after)), (Some("Header".into()), Some("Gallery".into())));
    h.close().await;
}

/// An element after inline text is placed after that text's block: the text is read into a block only when its run
/// ends, so an image after an inline "Sign up" was placed before it, whether the label is the span's own text, its
/// shadow root's or its generated content.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_image_after_inline_text_is_placed_after_that_text() {
    let Some(h) = harness().await else { return };
    let image = "<img alt='Thumbnail' src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width=20 height=20>";
    for (label, script) in [
        ("<span>Sign up</span>", None),
        (
            "<span id='label'></span>",
            Some("document.querySelector('#label').attachShadow({mode:'open'}).textContent = 'Sign up'"),
        ),
        ("<style>.label::before { content: 'Sign up' }</style><span class='label'></span>", None),
    ] {
        h.page.navigate(&sites().main, None).await.expect("navigate");
        set_body(&h.session, &format!("<h1>Header</h1>{label}{image}<h2>Gallery</h2>")).await;
        if let Some(script) = script {
            eval_active(&h.session, script).await;
        }
        let capture = h.page.capture().await.expect("capture");
        let named = |id: &Option<String>| {
            id.as_ref().map(|id| text_of(&capture, capture.blocks.iter().find(|b| &b.source_id == id).unwrap()))
        };
        let image =
            capture.blocks.iter().find(|b| text_of(&capture, b).contains("\"alt\":\"Thumbnail\"")).expect("the image");
        let between = image.between.as_ref().expect("an image is placed");
        assert_eq!(
            (named(&between.before), named(&between.after)),
            (Some("Sign up".into()), Some("Gallery".into())),
            "{label}"
        );
    }
    h.close().await;
}

/// An image inside an inline label, or inside the shadow root of an inline host, is placed after the label's text: placed
/// by the label's start, the image sat before "Sign up", and placed by a count kept per shadow tree, after the page.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_image_inside_an_inline_label_is_placed_after_its_text() {
    let Some(h) = harness().await else { return };
    let image = "<img alt='Thumbnail' src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width=20 height=20>";
    for shadow in [false, true] {
        h.page.navigate(&sites().main, None).await.expect("navigate");
        let label = if shadow { String::new() } else { format!("Sign up{image}") };
        set_body(&h.session, &format!("<h1>Header</h1><span id='label'>{label}</span><h2>Gallery</h2>")).await;
        if shadow {
            eval_active(
                &h.session,
                &format!(
                    "document.querySelector('#label').attachShadow({{mode:'open'}}).innerHTML = \"Sign up{image}\""
                ),
            )
            .await;
        }
        let capture = h.page.capture().await.expect("capture");
        let named = |id: &Option<String>| {
            id.as_ref().map(|id| text_of(&capture, capture.blocks.iter().find(|b| &b.source_id == id).unwrap()))
        };
        let image =
            capture.blocks.iter().find(|b| text_of(&capture, b).contains("\"alt\":\"Thumbnail\"")).expect("the image");
        let between = image.between.as_ref().expect("an image is placed");
        assert_eq!(
            (named(&between.before), named(&between.after)),
            (Some("Sign up".into()), Some("Gallery".into())),
            "shadow: {shadow}"
        );
    }
    h.close().await;
}

/// Reading a run to place an element must not change what the run reads: read for the place, an inline shadow host
/// in a titled block was marked as read, so the titled block, read without its shadow text, lost the label.
#[tokio::test(flavor = "multi_thread")]
async fn test_placing_an_image_in_a_titled_block_keeps_its_shadow_label() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<h1>Header</h1><div title='Account'><span id='label'></span><img alt='Thumbnail' \
         src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width=20 height=20></div><h2>Gallery</h2>",
    )
    .await;
    eval_active(&h.session, "document.querySelector('#label').attachShadow({mode:'open'}).textContent = 'Sign up'")
        .await;
    let capture = h.page.capture().await.expect("capture");
    let named = |id: &Option<String>| {
        id.as_ref().map(|id| text_of(&capture, capture.blocks.iter().find(|b| &b.source_id == id).unwrap()))
    };
    let image =
        capture.blocks.iter().find(|b| text_of(&capture, b).contains("\"alt\":\"Thumbnail\"")).expect("the image");
    let between = image.between.as_ref().expect("an image is placed");
    let before = named(&between.before).expect("a block before");
    assert!(before.contains("Sign up"), "{before}");
    assert_eq!(named(&between.after), Some("Gallery".into()));
    h.close().await;
}

/// An element in a table row takes that row's place: the table is read as one block per row, each anchored on the
/// table, so an image in the second row was placed before the table's first row.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_image_in_a_table_row_is_placed_between_the_rows_around_it() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<h2>Rows</h2><table><thead><tr><th>Name</th></tr></thead><tbody><tr><td>Alpha</td></tr>\
         <tr><td>Beta <img alt='Badge' src='data:image/gif;base64,R0lGODlhAQABAAAAACw=' width=20 height=20></td></tr>\
         <tr><td>Gamma</td></tr></tbody></table><p>After</p>",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let named = |id: &Option<String>| {
        id.as_ref().map(|id| text_of(&capture, capture.blocks.iter().find(|b| &b.source_id == id).unwrap()))
    };
    let image = capture.blocks.iter().find(|b| text_of(&capture, b).contains("\"alt\":\"Badge\"")).expect("the image");
    let between = image.between.as_ref().expect("an image is placed");
    let (before, after) = (named(&between.before).expect("a row before"), named(&between.after).expect("a row after"));
    assert!(before.ends_with("| Alpha |"), "{before}");
    assert!(after.ends_with("| Gamma |"), "{after}");
    h.close().await;
}

/// A block holds one item's text: an inner list in an item, inline tabs that declare their own places, and a list inside
/// a repeated card each give every quote the place of its own item, never another item's or none.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_block_never_spans_two_items() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<ul><li>First outer</li><li>Second outer <span role='list'>\
         <span role='listitem'>Inner first</span> <span role='listitem'>Inner second</span></span></li></ul>\
         <div role='tablist'><span role='tab' aria-posinset='1' aria-setsize='3'>First tab</span> \
         <span role='tab' aria-posinset='2' aria-setsize='3'>Second tab</span></div>\
         <h1>Products</h1><div class='card'><h2>Product A</h2><div role='list'>\
         <span role='listitem'>Red</span> <span role='listitem'>Blue</span></div></div>\
         <div class='card'><h2>Product B</h2><div role='list'>\
         <span role='listitem'>Green</span> <span role='listitem'>Yellow</span></div></div>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    let place = |text: &str| {
        let block = capture.blocks.iter().find(|b| text_of(&capture, b).contains(text)).unwrap();
        block.item_place.map(|place| (place.position, place.count))
    };
    assert_eq!(place("Second outer"), Some((2, 2)));
    assert_eq!(place("Inner first"), Some((1, 2)));
    assert_eq!(place("Inner second"), Some((2, 2)));
    assert_eq!(place("First tab"), Some((1, 3)));
    assert_eq!(place("Second tab"), Some((2, 3)));
    for (text, position) in [("Red", 1), ("Blue", 2), ("Green", 1), ("Yellow", 2)] {
        assert_eq!(place(text), Some((position, 2)), "{text}");
    }
    h.close().await;
}

/// A shadow tree is part of the item around its host, and its items are items of the list around it: text a card
/// renders in its shadow tree, in an element or directly under the root, keeps the item's place; tabs an inline host
/// renders keep their own places; and items each host renders count among their list's items.
#[tokio::test(flavor = "multi_thread")]
async fn test_shadow_content_keeps_item_places() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<ul><li><div id='first'></div></li><li><div id='second'></div></li></ul>\
         <ul><li><div id='third'></div></li><li><div id='fourth'></div></li></ul>\
         <ul><li>First outer</li><li><p>Choices: <span id='tabs'></span></p></li></ul>\
         <div role='list'><div class='host'></div><div class='host'></div></div>",
    )
    .await;
    eval_active(
        &h.session,
        "const attach = (selector, html) => (document.querySelector(selector).attachShadow({mode:'open'}).innerHTML = html); \
         attach('#first', '<p>First card</p>'); attach('#second', '<p>Second card</p>'); \
         attach('#third', 'Third card<p>Third details</p>'); attach('#fourth', 'Fourth card<p>Fourth details</p>'); \
         attach('#tabs', '<span role=tab aria-posinset=1 aria-setsize=3>First tab</span> \
         <span role=tab aria-posinset=2 aria-setsize=3>Second tab</span>'); \
         document.querySelectorAll('.host').forEach((host, i) => \
           host.attachShadow({mode:'open'}).innerHTML = `<div role=listitem><p>Hosted ${i + 1}</p></div>`)",
    )
    .await;
    let capture = content_capture(&h.page).await;
    let place = |text: &str| {
        let block = capture.blocks.iter().find(|b| text_of(&capture, b) == text).unwrap_or_else(|| panic!("{text}"));
        block.item_place.map(|place| (place.position, place.count))
    };
    assert_eq!(place("First card"), Some((1, 2)));
    assert_eq!(place("Second card"), Some((2, 2)));
    assert_eq!(place("Third card"), Some((1, 2)), "text directly under a shadow root");
    assert_eq!(place("Fourth card"), Some((2, 2)), "text directly under a shadow root");
    assert_eq!(place("First tab"), Some((1, 3)));
    assert_eq!(place("Second tab"), Some((2, 3)));
    assert_eq!(place("Hosted 1"), Some((1, 2)));
    assert_eq!(place("Hosted 2"), Some((2, 2)));
    h.close().await;
}

/// Slotted items sit where their slots render them: their list, their order and their count are the rendered tree's,
/// not the light DOM's, and their text is kept. Each layout puts the items in the light DOM in the opposite order.
#[tokio::test(flavor = "multi_thread")]
async fn test_slotted_items_keep_their_rendered_places() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    let host = "<span id='host'><a href='/two' role='listitem' slot='two'>Two</a>\
                <a href='/one' role='listitem' slot='one'>One</a></span>";
    let slots = "<slot name=one></slot><slot name=two></slot>";
    let shadow_list = format!("<span role=list>{slots}</span>");
    for (layout, body, shadow) in [
        ("shadow list", host.to_string(), shadow_list.clone()),
        ("host list", host.replace("<span id='host'>", "<span id='host' role='list'>"), slots.to_string()),
        ("inline host", format!("<ul><li>Outer first</li><li>{host}</li></ul>"), shadow_list.clone()),
    ] {
        set_body(&h.session, &body).await;
        eval_active(
            &h.session,
            &format!("document.querySelector('#host').attachShadow({{mode:'open'}}).innerHTML = '{shadow}'"),
        )
        .await;
        let capture = content_capture(&h.page).await;
        let place = |text: &str| {
            let block = capture.blocks.iter().find(|b| text_of(&capture, b) == text);
            block.map(|block| block.item_place.map(|place| (place.position, place.count)))
        };
        assert_eq!(place("One"), Some(Some((1, 2))), "{layout}");
        assert_eq!(place("Two"), Some(Some((2, 2))), "{layout}");
        if layout == "inline host" {
            assert_eq!(place("Outer first"), Some(Some((1, 2))), "{layout}");
        }
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_quote_cards_are_whole_records_with_local_titles() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    let capture = content_capture(&h.page).await;
    let quotations = vec!["Fastbrowse fixture", "Quotations"];
    let records: Vec<_> =
        capture.blocks.iter().filter(|b| b.kind == BlockKind::Record && path(b) == quotations).collect();
    let expected = [
        ("Measure twice, cut once.", "by Ada (about)", "craft care"),
        ("Leave room for a second idea.", "by Grace (about)", "ideas work"),
        ("Ask what the evidence says.", "by Katherine (about)", "science care"),
    ];
    assert_eq!(records.len(), expected.len());
    for (block, (quotation, author, tags)) in records.iter().zip(expected) {
        let text = text_of(&capture, block);
        assert!(text.contains(&format!("{quotation}\n")) && text.contains(&format!("{author}\nTags: {tags}")));
        assert_eq!(path(block), quotations);
        assert!(block.frame_id.is_none() && block.source_id.starts_with("main/:"));
        assert!(block.href.is_none());
        assert_eq!(capture.text.matches(quotation).count(), 1);
        assert_eq!(capture.text.matches(author).count(), 1);
    }
    assert!(text_of(&capture, records.last().unwrap()).contains("A thought for today"));
    let after = capture.blocks.iter().find(|b| text_of(&capture, b) == "After the quotations.").unwrap();
    assert_eq!(path(after), quotations);
    let standalone: Vec<_> = capture.blocks.iter().filter(|b| text_of(&capture, b).contains("A standalone")).collect();
    assert_eq!(
        standalone.iter().map(|b| text_of(&capture, b)).collect::<Vec<_>>(),
        ["A standalone first paragraph.", "A standalone second paragraph."]
    );
    assert!(standalone.iter().all(|b| b.kind == BlockKind::Paragraph));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inline_container_preserves_nested_record_boundaries() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    for display in ["inline", "contents", "inline-block"] {
        set_body(&h.session, &format!("<app-root style='display:{display}'>Pending</app-root>")).await;
        assert_eq!(texts(&content_capture(&h.page).await), ["Pending"]);
        eval_active(
            &h.session,
            &format!(
                "document.querySelector('app-root').innerHTML = {}",
                common::js(
                    "<h1>Departures</h1><ul>\
                 <li class='trip'><div>North Air</div><div>$120</div></li>\
                 <li class='trip'><div>West Air</div><div>$140</div></li>\
                 <li class='trip'><div>East Air</div><div>$160</div></li>\
                 </ul><p>Prices include <strong>taxes</strong>.</p>"
                )
            ),
        )
        .await;
        let capture = content_capture(&h.page).await;
        let records: Vec<_> = capture.blocks.iter().filter(|block| block.whole_record).collect();
        assert_eq!(records.len(), 3, "{display}: {:?}", texts(&capture));
        for (block, expected) in records.iter().zip(["North Air\n$120", "West Air\n$140", "East Air\n$160"]) {
            assert_eq!(text_of(&capture, block), expected, "{display}");
            assert_eq!(path(block), ["Departures"], "{display}");
        }
        assert_eq!(texts(&capture).last().unwrap(), "Prices include taxes.");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inline_line_breaks_keep_labels_with_values() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<p>Address: <strong>1 Main St<br>Springfield</strong></p>\
         <ul><li>Price <span>$5<br>incl. tax</span></li></ul>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), ["Address: 1 Main St\nSpringfield", "Price $5\nincl. tax"]);
    assert_eq!(capture.blocks[1].kind, BlockKind::ListItem);
    h.close().await;
}

/// #1789: a sort tab laid out as two blocks, "Cheapest" over "from $476", was read as two notes, and the value alone
/// no longer said it was the lowest across the list. A button, and a role whose children are presentational, is one
/// label; a plain region laid out the same way still reads block by block.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_laid_out_in_blocks_reads_as_one_label() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(
        &h.session,
        "<div role='tablist'><div role='tab'><div>Best</div></div>\
         <div role='tab'><div>Cheapest</div><div>from $476</div></div></div>\
         <button><span style='display:block'>Sort</span><span style='display:block'>by price</span></button>\
         <div><div>Plain</div><div>region</div></div>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), ["Best", "Cheapest\nfrom $476", "Sort\nby price", "Plain", "region"]);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_link_wrapping_blocks_keeps_its_destination() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    set_body(&h.session, "<a href='/trip/1'><div>North Air</div><div>$120</div></a>").await;
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), ["North Air", "$120"]);
    for block in &capture.blocks {
        assert_eq!(block.href.as_deref(), Some("/trip/1"));
        assert_eq!(block.links.len(), 1);
        assert_eq!(block.links[0].text, text_of(&capture, block));
    }
    set_body(
        &h.session,
        "<h2>Departures</h2><h3>Earlier</h3>\
         <a href='/trip/1' style='display:block'><h3>North Air</h3><p>$120</p></a><p>After</p>",
    )
    .await;
    let capture = content_capture(&h.page).await;
    assert_eq!(path(capture.blocks.last().unwrap()), ["Departures", "North Air"]);
    set_body(&h.session, "<a href='/x' title='Full title'><div>Short</div><div>Details</div></a>").await;
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), ["Short (title: Full title)", "Details"]);
    assert_eq!(capture.blocks[0].links[0].text, "Short (title: Full title)");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_link_wrapping_structured_content_preserves_source_boundaries() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    for (content, kind, count) in [
        (
            "<table><tr><th>Airline</th><th>Price</th></tr><tr><td>North Air</td><td>$120</td></tr>\
             <tr><td>West Air</td><td>$140</td></tr></table>",
            BlockKind::Table,
            2,
        ),
        (
            "<ul><li><div>North Air</div><div>$120</div></li>\
             <li><div>West Air</div><div>$140</div></li>\
             <li><div>East Air</div><div>$160</div></li></ul>",
            BlockKind::ListItem,
            3,
        ),
    ] {
        set_body(&h.session, &format!("<a href='/trips'>{content}</a>")).await;
        let capture = content_capture(&h.page).await;
        assert_eq!(capture.blocks.len(), count, "{:?}", texts(&capture));
        assert!(capture.blocks.iter().all(|block| block.kind == kind));
        for block in &capture.blocks {
            assert_eq!(block.href.as_deref(), Some("/trips"));
            assert_eq!(block.links.len(), 1);
        }
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_each_table_row_repeats_its_header() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    let capture = content_capture(&h.page).await;
    let tables: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Table).collect();
    assert_eq!(
        tables.iter().map(|b| text_of(&capture, b)).collect::<Vec<_>>(),
        [
            "| Name | Score |\n| --- | --- |\n| Ada | 10 |",
            "| Name | Score |\n| --- | --- |\n| Grace | 9 |",
            "| Team | Points |\n| --- | --- |\n| North | 12 |",
            "| Team | Points |\n| --- | --- |\n| East | 11 |",
            "| Team | Points |\n| --- | --- |\n| West | 10 |",
        ]
    );
    assert_eq!(
        tables.iter().map(|b| path(b)).collect::<Vec<_>>(),
        [
            ["Fastbrowse fixture", "Table"],
            ["Fastbrowse fixture", "Table"],
            ["Fastbrowse fixture", "Rankings"],
            ["Fastbrowse fixture", "Rankings"],
            ["Fastbrowse fixture", "Rankings"],
        ]
    );
    assert_eq!(tables.iter().map(|b| &b.source_id).collect::<HashSet<_>>().len(), 5);
    h.close().await;
}

/// `page.navigate(f"{main_site}/icons.html")`, then `document.body.innerHTML = markup`.
async fn icons_with(markup: &str) -> Option<Harness> {
    let h = harness().await?;
    h.goto("/icons.html").await;
    set_body(&h.session, markup).await;
    Some(h)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_table_header_variants() {
    let cases: [(&str, &str, &[&str]); 12] = [
        (
            "multiple-header-rows",
            "<thead><tr><td>Group</td></tr><tr><th>Name</th></tr></thead>\
             <tbody><tr><td>A | B</td></tr><tr><td>C</td></tr></tbody>",
            &["| Group |\n| Name |\n| --- |\n| A \\| B |", "| Group |\n| Name |\n| --- |\n| C |"],
        ),
        (
            "no-header",
            "<tr><td>A</td><td>1</td></tr><tr><th>B</th><td>2</td></tr>",
            &["| A | 1 |", "| A | 1 |\n| B | 2 |"],
        ),
        (
            "headerless-comparison",
            "<tr><td>Feature</td><td>Device Alpha</td><td>Device Beta</td></tr>\
             <tr><td>USB-C ports</td><td>1</td><td>3</td></tr>\
             <tr><td>USB-A ports</td><td>2</td><td>1</td></tr>",
            &[
                "| Feature | Device Alpha | Device Beta |",
                "| Feature | Device Alpha | Device Beta |\n| USB-C ports | 1 | 3 |",
                "| Feature | Device Alpha | Device Beta |\n| USB-A ports | 2 | 1 |",
            ],
        ),
        (
            "header-only",
            "<thead><tr><th>Name</th></tr><tr><th>Person</th></tr></thead>",
            &["| Name |\n| Person |\n| --- |"],
        ),
        ("leading-header-only", "<tr><th>Name | alias</th></tr>", &["| Name \\| alias |\n| --- |"]),
        (
            "hidden-rows",
            "<thead><tr hidden><th>Group</th></tr><tr><th>Name</th></tr></thead>\
             <tbody><tr style='display:none'><td>X</td></tr><tr><td>A</td></tr>\
             <tr style='visibility:collapse'><td>Y</td></tr></tbody>\
             <tfoot><tr style='visibility:hidden'><td>Z</td></tr><tr><td>Total</td></tr></tfoot>",
            &["| Name |\n| --- |\n| A |", "| Name |\n| --- |\n| Total |"],
        ),
        (
            "hidden-sections",
            "<thead style='display:none'><tr><th>Name</th></tr></thead><tbody><tr><td>A</td></tr></tbody>\
             <tfoot style='visibility:collapse'><tr><td>Total</td></tr></tfoot>",
            &["| A |"],
        ),
        (
            "every-data-row-hidden",
            "<tr><th>Name</th></tr><tr hidden><td>Ada</td></tr><tr style='display:none'><td>Grace</td></tr>",
            &["| Name |\n| --- |"],
        ),
        ("every-row-hidden", "<tr hidden><td>Ada</td></tr>", &[]),
        (
            "hidden-column",
            "<tr><th>Name</th><th style='display:none'>Id</th></tr>\
             <tr><td>Ada</td><td style='display:none'>7</td></tr>",
            &["| Name |\n| --- |\n| Ada |"],
        ),
        (
            "icon-library-only-the-snapshot-knew",
            "<tr><th>Name</th><th>Ok</th></tr><tr><td>Ada</td><td><i class='lucide lucide-check'></i></td></tr>",
            &["| Name | Ok |\n| --- | --- |\n| Ada | [check icon] |"],
        ),
        (
            "invisible-cell-keeps-its-column",
            "<tr><th>Name</th><th>Id</th><th>Team</th></tr>\
             <tr><td>Ada</td><td style='visibility:hidden'>7</td><td>North</td></tr>",
            &["| Name | Id | Team |\n| --- | --- | --- |\n| Ada |  | North |"],
        ),
    ];
    for (id, rows, expected) in cases {
        let Some(h) = icons_with(&format!("<table>{rows}</table>")).await else { return };
        let capture = content_capture(&h.page).await;
        assert_eq!(texts(&capture), expected, "{id}");
        assert!(capture.blocks.iter().all(|b| b.kind == BlockKind::Table), "{id}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_table_rows_below_the_viewport_are_captured() {
    let Some(h) = icons_with(r#"<table style="margin-top:200vh"><tr><td>Below the viewport</td></tr></table>"#).await
    else {
        return;
    };
    assert_eq!(
        eval_active(&h.session, "document.querySelector('tr').getBoundingClientRect().top > innerHeight").await,
        true
    );
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), ["| Below the viewport |"]);
    assert!(capture.blocks.iter().all(|b| b.kind == BlockKind::Table));
    h.close().await;
}

/// The capture says which blocks are drawn in the viewport, so a window is placed by the browser's report, and a label
/// repeated far below does not stand for the one on screen.
#[tokio::test(flavor = "multi_thread")]
async fn test_blocks_drawn_in_the_viewport_say_so() {
    let Some(h) =
        icons_with(r#"<p>Add</p><p>On screen</p><p style="margin-top:200vh">Add</p><p>Below the viewport</p>"#).await
    else {
        return;
    };
    let capture = content_capture(&h.page).await;
    let shown: Vec<(&str, bool)> =
        capture.blocks.iter().map(|b| (&capture.text[b.start as usize..b.end as usize], b.in_viewport)).collect();
    assert_eq!(shown, [("Add", true), ("On screen", true), ("Add", false), ("Below the viewport", false)]);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_records_keep_single_links_whatever_their_length() {
    for (tag, kind) in [("div", BlockKind::Record), ("li", BlockKind::ListItem)] {
        let cards: String = [40, 40, 5000]
            .iter()
            .map(|length| {
                format!(r#"<{tag} class="card"><div>{}</div><a href="/author">Author</a></{tag}>"#, "x".repeat(*length))
            })
            .collect();
        let Some(h) = icons_with(&format!("<ul>{cards}</ul>")).await else { return };
        let capture = content_capture(&h.page).await;
        assert_eq!(capture.blocks.iter().map(|b| b.kind).collect::<Vec<_>>(), [kind, kind, kind], "{tag}");
        assert!(capture.blocks.iter().all(|b| b.href.as_deref() == Some("/author")), "{tag}");
        h.close().await;
    }
}

/// #992: CurseForge renders each comment as an `li` holding its text, its actions and an open replies region with nothing
/// in it. The comment is a `list_item` read whole, and the capture marks it so; a plain list item is not marked.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_list_item_record_is_marked_whole() {
    let comment = |name: &str, body: &str| {
        format!(
            "<li class='comment'><div class='meta'><a href='/m/{name}'>{name}</a><span>2 minutes ago</span></div>\
             <div class='body'><p>{body}</p></div><div class='actions'><button>Reply</button></div>\
             <div class='replies-collapse expanded'><ul class='comments-list'></ul></div></li>"
        )
    };
    let comments = [comment("ada", "it broke"), comment("bob", "thanks"), comment("cy", "nice")].concat();
    let markup = format!("<ul class='comments-list'>{comments}</ul><ul><li>Plain</li><li>Items</li></ul>");
    let Some(h) = icons_with(&markup).await else { return };
    let capture = content_capture(&h.page).await;
    let marked: Vec<_> =
        capture.blocks.iter().filter(|b| b.whole_record).map(|b| (b.kind, text_of(&capture, b))).collect();
    assert_eq!(marked.len(), 3, "{:?}", capture.blocks);
    assert!(marked.iter().all(|(kind, _)| *kind == BlockKind::ListItem), "{marked:?}");
    assert!(marked[0].1.ends_with("[replies-collapse expanded: no text]"), "{marked:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_non_records_fall_back_to_the_walk() {
    let cases = [
        ("two-siblings", "<div class='card'><p>First</p><p>Second</p></div>".repeat(2)),
        (
            "different-classes",
            r#"<div class="one"><p>First</p></div><div class="two"><p>Second</p></div><div class="one two"><p>Third</p></div>"#
                .to_owned(),
        ),
        (
            "different-tags",
            "<div><p>First</p></div><section><p>Second</p></section><article><p>Third</p></article>".to_owned(),
        ),
        ("inline-only", "<div class='card'><span>Inline only</span></div>".repeat(3)),
        ("table", "<div class='card'><p>Outside</p><table><tr><td>Inside</td></tr></table></div>".repeat(3)),
        ("list", "<div class='card'><p>Outside</p><ul><li>Inside</li><li>Another</li><li>Last</li></ul></div>".repeat(3)),
        ("classless", "<div><p>Layout</p><p>column</p></div>".repeat(3)),
        ("two-headed-columns", "<div class=column><h3>Column</h3><p>Content</p></div>".repeat(2)),
    ];
    for (id, cards) in cases {
        let Some(h) = icons_with(&cards).await else { return };
        let capture = content_capture(&h.page).await;
        assert!(!capture.blocks.is_empty(), "{id}");
        assert!(capture.blocks.iter().all(|b| b.kind != BlockKind::Record), "{id}");
        h.close().await;
    }
}

/// A card a state class marks, such as the current release among the rest, is still one of its run.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_card_a_state_class_marks_is_still_one_of_its_run() {
    let row = |version: &str, classes: &str| {
        format!("<div class='{classes}'><h3><a href='/p/{version}/'>{version}</a></h3><p>Released {version}</p></div>")
    };
    let cards = [
        ("1.0.dev7", "release release--pre release--yanked"),
        ("1.0.dev6", "release release--pre"),
        ("0.29.0", "release release--current"),
        ("0.28.1", "release"),
        ("0.28.0", "release"),
    ]
    .iter()
    .map(|(version, classes)| row(version, classes))
    .collect::<String>();
    let Some(h) = icons_with(&cards).await else { return };
    let capture = content_capture(&h.page).await;
    let records: Vec<_> =
        capture.blocks.iter().filter(|b| b.kind == BlockKind::Record).map(|b| text_of(&capture, b)).collect();
    assert_eq!(records.len(), 5, "{records:?}");
    assert!(records.iter().any(|text| text.starts_with("0.29.0")), "{records:?}");
    h.close().await;
}

/// A list item a state class marks among classless items is still one of their run.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_marked_item_among_classless_list_items_is_still_one_of_its_run() {
    let item = |name: &str, class: &str| format!("<li{class}><h3>{name}</h3><p>{name} step</p></li>");
    let items = [item("One", ""), item("Two", ""), item("Three", ""), item("Four", " class='current'")].concat();
    let Some(h) = icons_with(&format!("<ul>{items}</ul>")).await else { return };
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|b| b.whole_record).map(|b| text_of(&capture, b)).collect();
    assert_eq!(records.len(), 4, "{records:?}");
    assert!(records.iter().any(|text| text.starts_with("Four")), "{records:?}");
    h.close().await;
}

/// A product card states its price and its name each under a heading, and read as separate blocks the price was in
/// neither the record's text nor its name's block, so a maximum over prices found no price on any laptop.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_repeated_card_with_two_headings_is_one_whole_record() {
    let cards: String = (0..3)
        .map(|n| {
            format!("<div class='card'><h4>${n}99</h4><h4><a href='/p{n}'>Item {n}</a></h4><p>Detail {n}</p></div>")
        })
        .collect();
    let Some(h) = icons_with(&cards).await else { return };
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Record).collect();
    assert_eq!(
        records.iter().map(|b| text_of(&capture, b)).collect::<Vec<_>>(),
        (0..3).map(|n| format!("${n}99\nItem {n}\n\nDetail {n}")).collect::<Vec<_>>()
    );
    assert!(records.iter().all(|b| b.whole_record));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_two_item_styled_sections_keep_child_records_and_parent_headings() {
    for groups in [2, 3, 4] {
        for wrapped_heading in [false, true] {
            let mut markup = String::new();
            for group in 0..groups {
                let mut heading = format!("<h2>Section {group}</h2>");
                if wrapped_heading {
                    heading = format!("<div>{heading}<p>2 items</p></div>");
                }
                let children: String = (0..2)
                    .map(|item| {
                        format!(r#"<div class="item"><p>Item {group}.{item}</p><p>Detail {group}.{item}</p></div>"#)
                    })
                    .collect();
                markup.push_str(&format!(r#"<section class="section">{heading}{children}</section>"#));
            }
            let Some(h) = icons_with(&markup).await else { return };
            let capture = content_capture(&h.page).await;
            let records: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Record).collect();
            let expected: Vec<String> = (0..groups)
                .flat_map(|group| (0..2).map(move |item| format!("Item {group}.{item}\n\nDetail {group}.{item}")))
                .collect();
            assert_eq!(records.iter().map(|b| text_of(&capture, b)).collect::<Vec<_>>(), expected);
            let headings: Vec<String> =
                (0..groups).flat_map(|group| (0..2).map(move |_| format!("Section {group}"))).collect();
            assert_eq!(records.iter().map(|b| b.heading_path.last().unwrap().clone()).collect::<Vec<_>>(), headings);
            h.close().await;
        }
    }
}

/// #1789: a results page split one set into two "Top flights" above a longer list of the same item. The pair was read
/// line by line, so a minimum over the records never saw the fare in it. A short list's cards are records when a list
/// of the same kind holds a longer run of their kind; two short lists with no such run stay layout.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_short_list_of_a_kind_the_page_lists_at_length_is_read_as_records() {
    let card = |name: &str, price: u32| format!("<li class='result'><div>{name}</div><div>${price}</div></li>");
    let list = |cards: &[(&str, u32)]| {
        format!("<ul>{}</ul>", cards.iter().map(|(name, price)| card(name, *price)).collect::<String>())
    };
    let top = list(&[("Alpha", 298), ("Beta", 489)]);
    let other = list(&[("Gamma", 743), ("Delta", 974), ("Epsilon", 988)]);
    let Some(h) = icons_with(&format!("<h2>Top</h2>{top}<h2>Other</h2>{other}")).await else { return };
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|b| b.whole_record).map(|b| text_of(&capture, b)).collect();
    assert_eq!(records, ["Alpha\n$298", "Beta\n$489", "Gamma\n$743", "Delta\n$974", "Epsilon\n$988"]);
    h.close().await;

    let pair = list(&[("Alpha", 298), ("Beta", 489)]);
    let Some(h) = icons_with(&format!("<div>{pair}</div><div>{pair}</div>")).await else { return };
    let capture = content_capture(&h.page).await;
    assert!(capture.blocks.iter().all(|b| !b.whole_record), "{:?}", capture.blocks);
    h.close().await;
}

/// Classes alone do not make a lone card one of a list elsewhere, on the card or its container: utility classes repeat
/// across unrelated parts. A lone section styled like three footer columns kept its heading and read block by block, not as a record.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_lone_card_sharing_classes_with_an_unrelated_run_is_not_a_record() {
    let column = |name: &str| format!("<div class='flex flex-col'><div>{name}</div><div>Links</div></div>");
    let markup = format!(
        "<main class='grid'><div class='flex flex-col'><h2>Specifications</h2><div>Weight 2 kg</div><div>Width 30 cm</div></div></main>\
         <main class='grid'>{}{}{}</main>",
        column("Company"),
        column("Support"),
        column("Legal"),
    );
    let Some(h) = icons_with(&markup).await else { return };
    let capture = content_capture(&h.page).await;
    let heading = capture.blocks.iter().find(|b| text_of(&capture, b) == "Specifications").expect("heading");
    assert_eq!(heading.kind, BlockKind::Heading);
    let weight = capture.blocks.iter().find(|b| text_of(&capture, b) == "Weight 2 kg").expect("own block");
    assert!(!weight.whole_record && path(weight) == ["Specifications"], "{weight:?}");
    h.close().await;
}

/// A short list is part of a long one when it is the same list: a container of the long list's kind holding cards
/// of its kind. A lone highlighted card carries a state class the long list's cards do not, and is still one of them.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_lone_highlighted_card_in_a_list_like_a_long_one_is_a_record() {
    let list = |cards: &[(&str, &str)]| {
        let items: String = cards
            .iter()
            .map(|(class, name)| format!("<li class='{class}'><div>{name}</div><div>$100</div></li>"))
            .collect();
        format!("<ul class='results'>{items}</ul>")
    };
    let top = list(&[("result selected", "Alpha")]);
    let other = list(&[("result", "Gamma"), ("result", "Delta"), ("result", "Epsilon")]);
    let Some(h) = icons_with(&format!("<h2>Best</h2>{top}<h2>Other</h2>{other}")).await else { return };
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|b| b.whole_record).map(|b| text_of(&capture, b)).collect();
    assert_eq!(records, ["Alpha\n$100", "Gamma\n$100", "Delta\n$100", "Epsilon\n$100"]);
    h.close().await;
}

/// A one-label control still keeps what is its own inside it: a fare option's perks are records of their own, and a
/// button wrapping a link keeps the link's destination.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_one_label_control_keeps_records_and_links_inside_it() {
    let perk = |name: &str| format!("<div class='perk'><div>{name}</div><div>Included</div></div>");
    let markup = format!(
        "<div role='radiogroup'><div role='radio' aria-checked='false'><div>Basic</div>{}{}{}</div></div>\
         <div role='button'><a href='/next'>Next page</a></div>",
        perk("Seat"),
        perk("Bag"),
        perk("Meal"),
    );
    let Some(h) = icons_with(&markup).await else { return };
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|b| b.whole_record).map(|b| text_of(&capture, b)).collect();
    assert_eq!(records, ["Seat\nIncluded", "Bag\nIncluded", "Meal\nIncluded"]);
    let link = capture.blocks.iter().find(|b| text_of(&capture, b) == "Next page").expect("link block");
    assert_eq!(link.kind, BlockKind::Link);
    assert!(link.href.as_deref().is_some_and(|href| href.ends_with("/next")), "{link:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_two_linked_cards_inside_unlabelled_wrappers_remain_separate_records() {
    let markup = concat!(
        "<section><div><h2>Group</h2></div><div><div>",
        r#"<a class="card" href="/one"><div><p>First item</p><span>Type</span></div></a>"#,
        r#"<a class="card" href="/two"><div><p>Second item</p><span>Type</span></div></a>"#,
        "</div></div></section>",
    );
    let Some(h) = icons_with(markup).await else { return };
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Record).collect();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records.iter().map(|b| text_of(&capture, b)).collect::<Vec<_>>(),
        ["First item\n\nType", "Second item\n\nType"]
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_sibling_records_do_not_inherit_an_earlier_records_heading() {
    for level in [3, 5] {
        let markup = include_str!("fixtures/sibling-record-headings.html")
            .replace("<h3>", &format!("<h{level}>"))
            .replace("</h3>", &format!("</h{level}>"));
        let Some(h) = icons_with(&markup).await else {
            return;
        };
        let capture = content_capture(&h.page).await;
        let records: Vec<_> = capture.blocks.iter().filter(|block| block.whole_record).collect();
        assert_eq!(records.len(), 4);
        for (record, version) in records.iter().zip(["4.0", "3.0", "2.0", "1.0"]) {
            assert!(text_of(&capture, record).contains(&format!("Version {version}")));
            assert_eq!(path(record), ["Package", "Release history"]);
        }
        let after = capture.blocks.iter().find(|block| text_of(&capture, block) == "After the releases.").unwrap();
        assert_eq!(path(after), ["Package", "Release history"]);
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_record_heading_boundaries_follow_visible_heading_ranks() {
    let cases = [
        ("<h2>Group</h2><h3>Earlier</h3><h3></h3><p>After</p>".to_string(), vec!["Group"]),
        (format!("<h2>Group</h2>{}<p>After</p>", "<div class='card'><h2></h2><p>Value</p></div>".repeat(3)), vec![]),
        ("<h2>Group</h2><h4>Earlier</h4><h3>Later</h3><p>After</p>".to_string(), vec!["Group", "Later"]),
        (
            format!("<h2>Group</h2>{}<p>After</p>", "<div class='card'><h2>Item</h2><p>Value</p></div>".repeat(3)),
            vec![],
        ),
        (
            format!(
                "<h2>Group</h2>{}<p>After</p>",
                "<div class='card'><span hidden><h2>Hidden</h2></span><p>Value</p></div>".repeat(3)
            ),
            vec!["Group"],
        ),
    ];
    for (markup, expected) in cases {
        let Some(h) = icons_with(&markup).await else { return };
        let capture = content_capture(&h.page).await;
        let after = capture.blocks.iter().find(|block| text_of(&capture, block) == "After").unwrap();
        assert_eq!(path(after), expected, "{markup}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_nested_record_lists_keep_the_inner_records() {
    let Some(h) = harness().await else { return };
    h.page.navigate("about:blank", None).await.expect("navigate");
    let cards = "<article><p>Quotation</p><p>by Author</p></article>".repeat(3);
    set_body(&h.session, &format!("<div><p>Collection</p><section>{cards}</section></div>").repeat(3)).await;
    let capture = content_capture(&h.page).await;
    let records: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Record).collect();
    assert_eq!(records.len(), 9);
    assert!(records.iter().all(|b| text_of(&capture, b) == "Quotation\n\nby Author"));
    h.close().await;
}

/// A footnote reference points at a note elsewhere, so the cell it marks reads without it (#862). An in-page link
/// whose target does not link back to it, such as a table of contents entry, is page text and stays.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_footnote_reference_is_not_read_as_part_of_the_text_it_marks() {
    let Some(h) = harness().await else { return };
    h.page.navigate("about:blank", None).await.expect("navigate");
    let markup = r##"<div id="top"><p><a href="#history">[History]</a></p>
        <table><tr><th>Population</th>
        <td>41,798,407<sup id="cite_ref-3" class="reference"><a href="#cite_note-3"><span>[</span>3<span>]</span></a></sup> (<a href="/rank">37th</a>)</td></tr>
        <tr><th>Completed</th><td>31 March 1889<sup id="cite_ref-:0_1-0"><a href="#cite_note-:0-1">[1]</a></sup></td></tr></table>
        <p>Dune is a novel.<sup><a href="#fn1" role="doc-noteref">2</a></sup> It sold well.</p></div>
        <h2 id="history">History</h2><p><a href="#top">Back to top</a></p>
        <ol><li id="cite_note-3"><a href="#cite_ref-3">^</a> Statistics Canada.</li>
        <li id="cite_note-:0-1"><a href="#cite_ref-:0_1-0"><sup>a</sup></a> Tour Eiffel.</li></ol>"##;
    set_body(&h.session, markup).await;
    let read = texts(&content_capture(&h.page).await);
    assert!(read.contains(&"| Population | 41,798,407 (37th) |".to_string()), "{read:?}");
    assert!(read.iter().any(|text| text.ends_with("\n| Completed | 31 March 1889 |")), "{read:?}");
    assert!(read.contains(&"Dune is a novel. It sold well.".to_string()), "{read:?}");
    assert!(read.contains(&"[History]".to_string()) && read.contains(&"Back to top".to_string()), "{read:?}");
    assert!(read.iter().any(|text| text.contains("Statistics Canada.")), "{read:?}");
    h.close().await;
}

/// A link's text says neither where it leads nor where a value the page set apart as its own element ends, so each
/// link inside a block is kept with its text's place in the capture and its address, as a fetched page's are.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_link_inside_a_block_keeps_its_text_and_address() {
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    let markup = "<p>Support me on <a href=\"https://ko-fi.com/x\">Ko-fi</a> or <a href=\"/sponsor\">GitHub</a>.</p>\
         <table><tr><th>Name</th><th>Price</th></tr><tr><td><a href=\"/p/1\">Mug</a></td><td>8.75</td></tr></table>\
         <p><a href=\"javascript:void(0)\">Menu</a> and <a href=\"/shop\">the shop</a></p>\
         <ul><li><a href=\"/product/7\">Paper Filters</a> - GBP 4.60</li><li><a href=\"/product/8\">Bar Cloth</a> - GBP 6.20</li>\
         <li><a href=\"/product/9\">Drip Tray</a> - GBP 9.95</li></ul>";
    set_body(&h.session, markup).await;
    let capture = content_capture(&h.page).await;
    let origin = capture.url.split("/icons.html").next().unwrap().to_string();
    for link in capture.blocks.iter().flat_map(|block| &block.links) {
        let shown: String =
            capture.text.chars().skip(link.start as usize).take((link.end - link.start) as usize).collect();
        assert_eq!(shown, link.text, "a link's offsets are where its text is");
    }
    let links: Vec<(&str, String)> = capture
        .blocks
        .iter()
        .flat_map(|block| &block.links)
        .map(|link| (link.text.as_str(), link.href.replace(&origin, "")))
        .collect();
    assert_eq!(
        links,
        [
            ("Ko-fi", "https://ko-fi.com/x".to_string()),
            ("GitHub", "/sponsor".to_string()),
            ("Mug", "/p/1".to_string()),
            ("the shop", "/shop".to_string()),
            ("Paper Filters", "/product/7".to_string()),
            ("Bar Cloth", "/product/8".to_string()),
            ("Drip Tray", "/product/9".to_string()),
        ],
        "a script link leads nowhere"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_record_candidates_preserve_frame_and_shadow_boundaries() {
    for boundary in ["iframe", "shadow-host", "shadow-descendant"] {
        let Some(h) = harness().await else { return };
        h.page.navigate("about:blank", None).await.expect("navigate");
        eval_active(
            &h.session,
            &format!(
                "document.body.innerHTML = '<article><p>Outer first</p><p>Outer second</p></article>'.repeat(3);
        for (const card of document.querySelectorAll('article')) {{
            const boundary = {};
            const text = '<p>Inner first</p><p>Inner second</p>';
            if (boundary === 'iframe') {{
                const frame = document.createElement('iframe');
                frame.srcdoc = text;
                card.append(frame);
            }} else {{
                const host = boundary === 'shadow-host' ? card : card.appendChild(document.createElement('div'));
                host.attachShadow({{mode: 'open'}}).innerHTML = '<slot></slot>' + text;
            }}
        }}",
                common::js(boundary)
            ),
        )
        .await;
        let session = &h.session;
        wait_until(
            || async move {
                eval_active(
                    session,
                    "[...document.querySelectorAll('iframe')].every(\
                     f => f.contentDocument?.body?.innerText.includes('Inner first'))",
                )
                .await
                    == true
            },
            5.0,
        )
        .await;
        let capture = content_capture(&h.page).await;
        assert_eq!(capture.inaccessible_frames, 0, "{boundary}");
        assert!(capture.blocks.iter().all(|b| b.kind == BlockKind::Paragraph), "{boundary}");
        let inner: Vec<_> = capture.blocks.iter().filter(|b| text_of(&capture, b) == "Inner first").collect();
        assert_eq!(inner.len(), 3, "{boundary}");
        if boundary == "iframe" {
            assert!(inner.iter().all(|b| b.frame_id.as_deref().is_some_and(|f| !f.is_empty())));
            assert_eq!(inner.iter().map(|b| &b.frame_id).collect::<HashSet<_>>().len(), 3);
        } else {
            assert!(inner.iter().all(|b| b.frame_id.is_none() && b.source_id.contains("/shadow:")), "{boundary}");
            assert_eq!(
                inner.iter().map(|b| b.source_id.rsplit_once(':').unwrap().0).collect::<HashSet<_>>().len(),
                3,
                "{boundary}"
            );
        }
        h.close().await;
    }
}

/// Read after the whole page, a subscription form's heading followed the footer, and the reader gave the page's
/// heading above the frame as the heading the form shows. The form's own h1 stays under the page's headings above the
/// frame: ranked against them, it ended them, and its note no longer said which form it heads.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_same_origin_frame_is_read_where_it_stands() {
    let Some(h) = harness().await else { return };
    h.page.navigate("about:blank", None).await.expect("navigate");
    eval_active(
        &h.session,
        "document.body.innerHTML = '<h1>Frames</h1><h2>Email Subscription</h2><iframe></iframe><p>Footer</p>';
        document.querySelector('iframe').srcdoc = '<h1>Send updates to my inbox</h1><p>Your email</p>';",
    )
    .await;
    let session = &h.session;
    wait_until(
        || async move {
            eval_active(
                session,
                "!!document.querySelector('iframe').contentDocument?.body?.innerText.includes('Send updates')",
            )
            .await
                == true
        },
        5.0,
    )
    .await;
    let capture = content_capture(&h.page).await;
    assert_eq!(texts(&capture), ["Frames", "Email Subscription", "Send updates to my inbox", "Your email", "Footer"]);
    let inside = &capture.blocks[2];
    assert!(inside.frame_id.as_deref().is_some_and(|f| !f.is_empty()));
    assert_eq!(path(inside), ["Frames", "Email Subscription"]);
    assert_eq!(path(&capture.blocks[3]), ["Frames", "Email Subscription", "Send updates to my inbox"]);
    assert_eq!(path(&capture.blocks[4]), ["Frames", "Email Subscription"]);
    assert_eq!(capture.inaccessible_frames, 0);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_navigation_headings_do_not_identify_main_content() {
    for navigation in ["nav", r#"div role="navigation""#] {
        let close = navigation.split(' ').next().unwrap();
        let markup = format!(
            "<h1>Catalog</h1><{navigation}><h2>Keyboard help</h2><p>Use arrow keys.</p></{close}>\
             <main><p>Atlas costs 12.</p></main>"
        );
        let Some(h) = icons_with(&markup).await else { return };
        let capture = content_capture(&h.page).await;
        let price = capture.blocks.iter().find(|b| text_of(&capture, b) == "Atlas costs 12.").unwrap();
        let help_text = capture.blocks.iter().find(|b| text_of(&capture, b) == "Use arrow keys.").unwrap();
        assert_eq!(path(price), ["Catalog"], "{navigation}");
        assert_eq!(path(help_text), ["Catalog", "Keyboard help"], "{navigation}");
        h.close().await;
    }
}

// -- snapshot.js output on fixed pages, against the JSON it produced when last reviewed ----------------------------
//
// A speedup to snapshot.js has to leave every byte the snapshot reports alone, and these files are where a change in
// what it reports shows up as a diff. After an intended change, rewrite benchmarks/golden and review the diff:
// `FASTBROWSE_UPDATE_GOLDEN=1 cargo test -p fastbrowse-browser --test capture test_snapshot_matches_golden`.

mod benchmark {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::thread;

    use fastbrowse_browser::page::CdpPage;
    use fastbrowse_browser::testing::misc::{fingerprint_js, page_js};
    use serde_json::Value;

    pub fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks")
    }

    /// Page name to (golden n, benchmark n), as benchmarks/fixtures.py's `PAGES`.
    pub const PAGES: [(&str, u32); 5] = [("links", 40), ("cards", 8), ("calendar", 2), ("forms", 4), ("frames", 6)];

    /// Every frame has finished loading, so the snapshot sees the same-origin frame's controls.
    const LOADED_JS: &str = "new Promise(resolve => { const poll = () => [document, ...[...document.querySelectorAll('iframe')]\
        .map(f => f.contentDocument)].every(d => d?.readyState === 'complete') ? resolve(true) : setTimeout(poll, 10); \
        poll(); })";

    /// `serve()`: benchmarks/sites on a local port, typed by extension as `SimpleHTTPRequestHandler` types them, since
    /// Chrome ignores a stylesheet served as HTML and the snapshot would see another layout.
    pub fn origin() -> &'static str {
        static ORIGIN: OnceLock<String> = OnceLock::new();
        ORIGIN.get_or_init(|| {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let sites = root().join("sites");
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let sites = sites.clone();
                    thread::spawn(move || {
                        let mut stream = stream;
                        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                        let mut request = String::new();
                        if reader.read_line(&mut request).is_err() {
                            return;
                        }
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                        }
                        let target = request.split_whitespace().nth(1).unwrap_or("/");
                        let file = sites.join(target.split('?').next().unwrap_or("/").trim_start_matches('/'));
                        let mime = match file.extension().and_then(|e| e.to_str()) {
                            Some("css") => "text/css",
                            Some("js") => "text/javascript",
                            _ => "text/html",
                        };
                        let (status, body) = match std::fs::read(&file) {
                            Ok(body) if file.is_file() => ("200 OK", body),
                            _ => ("404 Not Found", vec![]),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                    });
                }
            });
            format!("http://127.0.0.1:{port}")
        })
    }

    async fn evaluate(page: &CdpPage, expression: &str) -> Value {
        let session_id = page.session().active_session_id().expect("active tab");
        page.evaluate(&session_id, expression).await.expect("evaluate")
    }

    pub async fn open_page(page: &CdpPage, origin: &str, name: &str, n: u32) {
        page.navigate(&format!("{origin}/{name}.html?n={n}"), None).await.expect("navigate");
        evaluate(page, LOADED_JS).await;
    }

    pub async fn snapshot(page: &CdpPage) -> Value {
        evaluate(page, &format!("{}('snapshot')", page_js(page))).await
    }

    /// The guards themselves, which the snapshot sends to Python only as digests.
    pub async fn guards(page: &CdpPage, ids: &[Value]) -> Value {
        let ids = serde_json::to_string(ids).unwrap();
        evaluate(
            page,
            &format!("(r => Object.fromEntries({ids}.map(id => [id, r.guard(r.nodes.get(id))])))(window.__fastbrowse)"),
        )
        .await
    }

    pub async fn fingerprint(page: &CdpPage) -> Value {
        evaluate(page, fingerprint_js(page)).await
    }

    /// What a run on another port or at another moment would equally produce.
    fn normalize(value: Value, origin: &str) -> Value {
        match value {
            Value::String(s) => Value::String(s.replace(origin, "http://fixture")),
            Value::Array(items) => Value::Array(items.into_iter().map(|v| normalize(v, origin)).collect()),
            Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, normalize(v, origin))).collect()),
            other => other,
        }
    }

    /// The snapshot as the golden file records it. The document's time origin is a clock reading, and the digests
    /// hash the fixture server's port, so the guards are recorded whole in their place.
    /// `view` as the golden files are written: one-space indents and sorted keys, ending in a newline.
    pub fn write_golden(path: &Path, view: &Value) {
        fn sorted(value: &Value) -> Value {
            match value {
                Value::Object(map) => {
                    let mut keys: Vec<_> = map.keys().collect();
                    keys.sort();
                    Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&map[k]))).collect())
                }
                Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
                other => other.clone(),
            }
        }
        let mut written = Vec::new();
        let mut serializer =
            serde_json::Serializer::with_formatter(&mut written, serde_json::ser::PrettyFormatter::with_indent(b" "));
        serde::Serialize::serialize(&sorted(view), &mut serializer).expect("golden JSON");
        written.push(b'\n');
        std::fs::write(path, written).expect("golden file");
    }

    pub fn golden_view(result: Value, guards: Value, fingerprint: Value, origin: &str) -> Value {
        let Value::Object(mut view) = result else { panic!("snapshot is not an object: {result}") };
        for digest in ["document_key", "page_key", "viewport_key", "retarget_keys", "read"] {
            view.remove(digest);
        }
        if let Some(Value::Array(controls)) = view.get_mut("controls") {
            for control in controls {
                // Inlined iframe document keys are clock readings too.
                if let Some(control) = control.as_object_mut() {
                    control.remove("frame_document_key");
                }
            }
        }
        // A guard holds its document's `performance.timeOrigin` at index 16.
        let Value::Object(guards) = guards else { panic!("guards are not an object: {guards}") };
        let guards = guards
            .into_iter()
            .map(|(k, g)| {
                let g = match g {
                    Value::Array(items) => {
                        let mut kept: Vec<Value> = items.iter().take(16).cloned().collect();
                        kept.push(Value::Null);
                        kept.extend(items.into_iter().skip(17));
                        Value::Array(kept)
                    }
                    other => other,
                };
                (k, g)
            })
            .collect();
        view.insert("guards".into(), Value::Object(guards));
        view.insert("fingerprint".into(), fingerprint);
        normalize(Value::Object(view), origin)
    }

    /// Python's `==` on parsed JSON: 1 equals 1.0, which serde_json's `Value` keeps apart.
    pub fn same(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
            (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y)),
            (Value::Object(x), Value::Object(y)) => {
                x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
            }
            _ => a == b,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_snapshot_matches_golden() {
    for (name, n) in benchmark::PAGES {
        let Some(h) = harness().await else { return };
        let origin = benchmark::origin();
        benchmark::open_page(&h.page, origin, name, n).await;
        let result = benchmark::snapshot(&h.page).await;
        let ids: Vec<_> = result["controls"].as_array().unwrap().iter().map(|c| c["id"].clone()).collect();
        let raw = benchmark::guards(&h.page, &ids).await;
        let fingerprint = benchmark::fingerprint(&h.page).await;
        let view = benchmark::golden_view(result, raw, fingerprint, origin);
        let golden_path = benchmark::root().join("golden").join(format!("{name}.json"));
        if std::env::var("FASTBROWSE_UPDATE_GOLDEN").as_deref() == Ok("1") {
            benchmark::write_golden(&golden_path, &view);
        }
        let golden: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&golden_path).expect("golden file")).expect("golden JSON");
        assert!(
            benchmark::same(&view, &golden),
            "{name}: snapshot differs from {}\n{}",
            golden_path.display(),
            serde_json::to_string_pretty(&view).unwrap()
        );
        h.close().await;
    }
}

// -- test_snapshot_reuse.py: snapshot.js reuses what it reads within one call; a guard read in a later call sees the
// page as it is then ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn test_a_guard_after_the_snapshot_reads_the_changed_page() {
    for change in ["label", "card"] {
        let Some(h) = harness().await else { return };
        benchmark::open_page(&h.page, benchmark::origin(), "cards", 4).await;
        let result = benchmark::snapshot(&h.page).await;
        let target = result["controls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["label"] == "Details" && c["context"] == "Product 1")
            .unwrap()
            .clone();
        // The label is read through the reused label, and the card's text through the reused innerText.
        let edit = if change == "label" {
            "e.textContent = 'More'"
        } else {
            "e.closest('.card').querySelector('.price').textContent = '$1.00'"
        };
        let id = &target["id"];
        let session_id = h.session.active_session_id().unwrap();
        let changed = h
            .page
            .evaluate(
                &session_id,
                &format!(
                    "(() => {{ const r = window.__fastbrowse; const e = r.nodes.get({id}); {edit}; \
                     return r.guardKey(e) !== r.observed.get({id}); }})()"
                ),
            )
            .await
            .expect("evaluate");
        assert_eq!(changed, true, "{change}: {target}");
        h.close().await;
    }
}

// -- test_snapshot_install.py: snapshot.js is compiled once per document, and a document that never installed it
// still gets observed ----------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn test_a_new_document_installs_snapshot_as_it_starts() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    let installed = eval_active(&h.session, "Object.keys(globalThis.__fastbrowseScripts || {}).length").await;
    assert_eq!(installed, serde_json::json!(1));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_document_without_snapshot_installs_it_on_the_first_call() {
    let Some(h) = harness().await else { return };
    h.page.navigate(&sites().main, None).await.expect("navigate");
    // As a document older than the session would be, or one whose script removed the global.
    eval_active(&h.session, "delete globalThis.__fastbrowseScripts").await;
    let observation = h.observe().await;
    assert!(!observation.controls.is_empty());
    assert_eq!(eval_active(&h.session, "!!globalThis.__fastbrowseScripts").await, serde_json::json!(true));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_kept_capture_goes_to_the_sessions_artifact_sink() {
    use fastbrowse_core::models::ArtifactKind;
    use fastbrowse_core::page::Page;
    let Some(h) = harness().await else { return };
    h.goto("/index.html").await;
    let capture = h.page.capture().await.expect("capture");
    let kept = Page::keep_capture(&h.page, "capture-index.txt", &capture.text).await.expect("kept").expect("a sink");
    assert_eq!((kept.kind, kept.size_bytes), (ArtifactKind::Capture, capture.text.len() as i64));
    assert_eq!(kept.sha256, fastbrowse_core::py::sha256_hex(capture.text.as_bytes()));
    assert!(h.sink.artifacts.lock().unwrap().contains(&kept));
    h.close().await;
}

/// A native field's value is reported with the control's identity as the observation names it, so a step that typed
/// into a control and a read of its value name the same control without comparing words (#1398).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_field_value_names_the_control_the_observation_gives_it() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<label>Notes <textarea>first draft</textarea></label>
        <label>Notes <textarea>second draft</textarea></label>"#,
    )
    .await;
    let observed = h.observe().await;
    let named: Vec<_> = observed.controls.iter().filter(|c| c.label == "Notes").collect();
    assert_eq!(named.len(), 2);
    let capture = h.page.capture().await.expect("capture");
    for control in named {
        let value = control.value.as_deref().expect("value");
        let block =
            capture.blocks.iter().find(|b| capture.block_text(b) == format!("Notes: {value}")).expect("field block");
        let reported = block.control_context.as_ref().and_then(|context| context.held.first());
        assert_eq!(reported.map(|held| held.element.as_str()), Some(control.id.as_str()), "{value}");
        let document = block.control_context.as_ref().and_then(|context| context.document.as_deref());
        assert_eq!(document, Some(observed.document_key.as_str()), "{value}");
    }
    h.close().await;
}

/// A fill reports the control that holds its text as the focused editable when the typing ended, the same identity
/// and document the capture then gives that field, so a later read of it is told apart as the run's own typing.
#[tokio::test(flavor = "multi_thread")]
async fn a_fill_reports_the_field_the_capture_names() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(&h.session, r#"<label>Notes <textarea></textarea></label><label>Other <textarea></textarea></label>"#)
        .await;
    let observed = h.observe().await;
    let notes = observed.controls.iter().find(|c| c.label == "Notes").expect("notes field");
    let act = fastbrowse_core::page::Action {
        target_id: Some(notes.id.clone()),
        text: Some("typed words".into()),
        ..fastbrowse_core::page::Action::new(fastbrowse_core::models::Operation::Fill)
    };
    let result = h.page.act(&act, &observed).await.expect("fill");
    assert_eq!(result.landed.as_ref().map(|receiver| receiver.element.as_str()), Some(notes.id.as_str()));
    let capture = h.page.capture().await.expect("capture");
    let block =
        capture.blocks.iter().find(|b| capture.block_text(b) == "Notes: typed words").expect("typed field block");
    let control = block.control_context.as_ref().expect("control");
    assert_eq!(
        control.held.first().map(|held| &held.element),
        result.landed.as_ref().map(|receiver| &receiver.element)
    );
    assert_eq!(control.document.as_deref(), Some(observed.document_key.as_str()));
    h.close().await;
}

/// A field's capture carries the value exactly as the page holds it, beside the block's whitespace-collapsed text, so
/// typing "A  B" is told from a site that replaced it with "A B".
#[tokio::test(flavor = "multi_thread")]
async fn test_a_field_reports_its_value_uncollapsed() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(&h.session, r#"<label>Notes <textarea>A  B</textarea></label>"#).await;
    let capture = h.page.capture().await.expect("capture");
    let block = capture.blocks.iter().find(|b| capture.block_text(b) == "Notes: A B").expect("field block");
    assert_eq!(block.control_context.as_ref().and_then(|c| c.held.first()).map(|held| &*held.value), Some("A  B"));
    h.close().await;
}

/// The reported control is the editable focused as the text went in: a handler that moves focus on input names no
/// later field.
#[tokio::test(flavor = "multi_thread")]
async fn a_fill_reports_the_field_that_took_the_text_not_the_one_focus_moved_to() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<label>Notes <textarea id=a></textarea></label><label>Next <textarea id=b></textarea></label>"#,
    )
    .await;
    eval_active(
        &h.session,
        "document.getElementById('a').addEventListener('input', () => document.getElementById('b').focus())",
    )
    .await;
    let observed = h.observe().await;
    let notes = observed.controls.iter().find(|c| c.label == "Notes").expect("notes field");
    let act = fastbrowse_core::page::Action {
        target_id: Some(notes.id.clone()),
        text: Some("typed words".into()),
        ..fastbrowse_core::page::Action::new(fastbrowse_core::models::Operation::Fill)
    };
    let result = h.page.act(&act, &observed).await.expect("fill");
    assert_eq!(result.landed.as_ref().map(|receiver| receiver.element.as_str()), Some(notes.id.as_str()));
    h.close().await;
}

/// A field inside a same-origin frame is reported by its own identity, not as the frame element holding it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fill_in_a_same_origin_frame_reports_the_field_inside_it() {
    let Some(h) = harness().await else { return };
    h.page.navigate("about:blank", None).await.expect("navigate");
    eval_active(
        &h.session,
        "document.body.innerHTML = '<iframe srcdoc=\"<label>Notes <textarea></textarea></label>\"></iframe>'",
    )
    .await;
    let session = &h.session;
    wait_until(
        || async move {
            eval_active(
                session,
                "Boolean(document.querySelector('iframe')?.contentDocument?.querySelector('textarea'))",
            )
            .await
                == true
        },
        5.0,
    )
    .await;
    let observed = h.observe().await;
    let notes = observed.controls.iter().find(|c| c.label == "Notes").expect("framed field");
    let act = fastbrowse_core::page::Action {
        target_id: Some(notes.id.clone()),
        text: Some("typed words".into()),
        ..fastbrowse_core::page::Action::new(fastbrowse_core::models::Operation::Fill)
    };
    let result = h.page.act(&act, &observed).await.expect("fill");
    assert_eq!(result.landed.as_ref().map(|receiver| receiver.element.as_str()), Some(notes.id.as_str()));
    h.close().await;
}

/// A contenteditable host is a field the capture names as it names a native one: the same identity and document as the
/// fill reports for it, and its text as the raw value, carried by the block that reads it, so a report typed into it is
/// told as the run's own typing.
#[tokio::test(flavor = "multi_thread")]
async fn a_fill_into_a_contenteditable_reports_the_host_the_capture_names() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(&h.session, r#"<div contenteditable="true" aria-label="Report"></div>"#).await;
    let observed = h.observe().await;
    let report = observed.controls.iter().find(|c| c.label == "Report").expect("editable host");
    let act = fastbrowse_core::page::Action {
        target_id: Some(report.id.clone()),
        text: Some("typed words".into()),
        ..fastbrowse_core::page::Action::new(fastbrowse_core::models::Operation::Fill)
    };
    let result = h.page.act(&act, &observed).await.expect("fill");
    assert_eq!(result.landed.as_ref().map(|receiver| receiver.element.as_str()), Some(report.id.as_str()));
    let capture = h.page.capture().await.expect("capture");
    let block = capture.blocks.iter().find(|b| capture.block_text(b) == "typed words").expect("host block");
    let control = block.control_context.as_ref().expect("control");
    assert_eq!(control.held.len(), 1);
    assert_eq!(Some(&control.held[0].element), result.landed.as_ref().map(|receiver| &receiver.element));
    assert_eq!(control.document.as_deref(), Some(observed.document_key.as_str()));
    assert_eq!(&*control.held[0].value, "typed words");
    h.close().await;
}

/// A filled contenteditable is read once, in place, as the block holding it reads without it being an editor: a
/// paragraph, a heading, a table row (with its header and its generated text) and a designMode body each keep their own
/// text, and carry the host's identity and value, so a quote from the block is told as possibly typed.
#[tokio::test(flavor = "multi_thread")]
async fn an_editing_host_is_read_once_in_place_with_provenance_on_its_block() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(
        &h.session,
        r#"<style>td.price::before { content: "$"; }</style>
<p>Summary: <span contenteditable="true" aria-label="Status">Order shipped</span></p>
<h2>Plan <span contenteditable="true">Quarterly</span></h2>
<table><tr><th>Item</th><th>Price</th></tr>
<tr><td>Widget</td><td class="price" contenteditable="true">25</td></tr>
<tr><td>Gadget</td><td class="price">30</td></tr></table>"#,
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let held_by = |words: &str| {
        let holding: Vec<_> = capture.blocks.iter().filter(|b| capture.block_text(b).contains(words)).collect();
        assert_eq!(holding.len(), 1, "{words} is read once: {:?}", capture.text);
        holding[0]
    };
    let paragraph = held_by("Order shipped");
    assert_eq!(capture.block_text(paragraph), "Summary: Order shipped");
    assert_eq!(paragraph.control_context.as_ref().expect("provenance").held[0].value.as_ref(), "Order shipped");
    let heading = held_by("Quarterly");
    assert_eq!(heading.kind, BlockKind::Heading);
    assert!(heading.control_context.as_ref().is_some_and(|c| c.held.len() == 1));
    let row = held_by("Widget");
    assert!(capture.block_text(row).contains("| Widget | $25 |"), "{}", capture.block_text(row));
    assert!(capture.block_text(row).contains("| Item | Price |"), "{}", capture.block_text(row));
    assert_eq!(row.control_context.as_ref().expect("row provenance").held[0].value.as_ref(), "25");
    assert!(held_by("Gadget").control_context.is_none(), "another row does not carry the cell's provenance");

    crate::common::eval_active(
        &h.session,
        "document.body.innerHTML = '<p>First</p><p>Second</p>'; document.designMode = 'on'",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let first: Vec<_> = capture.blocks.iter().filter(|b| capture.block_text(b).contains("First")).collect();
    assert_eq!(first.len(), 1);
    assert!(first[0].control_context.as_ref().is_some_and(|c| c.held.len() == 1), "the body is the host");
    h.close().await;
}

/// A host hidden after a fill is not read, so the visible block that contains it does not carry its value: server
/// text in that block is not told as typed.
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_editing_host_gives_its_block_no_provenance() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(&h.session, r#"<p>Server note <span contenteditable="true" style="display:none">typed words</span></p>"#)
        .await;
    let capture = h.page.capture().await.expect("capture");
    let block = capture.blocks.iter().find(|b| capture.block_text(b).contains("Server note")).expect("block");
    assert!(block.control_context.is_none(), "{:?}", block.control_context);
    h.close().await;
}

/// A native date or time fill returns before the typing path, and reports its field all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_native_date_fill_reports_the_field() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    set_body(&h.session, r#"<label>Day <input type="date"></label>"#).await;
    let observed = h.observe().await;
    let day = observed.controls.iter().find(|c| c.label == "Day").expect("date field");
    let act = fastbrowse_core::page::Action {
        target_id: Some(day.id.clone()),
        text: Some("2026-11-22".into()),
        ..fastbrowse_core::page::Action::new(fastbrowse_core::models::Operation::Fill)
    };
    let result = h.page.act(&act, &observed).await.expect("fill");
    assert_eq!(result.landed.as_ref().map(|receiver| receiver.element.as_str()), Some(day.id.as_str()));
    h.close().await;
}

/// MooTools 1.2 gives every array a `toJSON` that returns a string, so a capture handed back through
/// `JSON.stringify` arrived with `blocks` as text and failed to parse on dia.govt.nz.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_adds_array_to_json_is_still_captured() {
    let Some(h) = harness().await else { return };
    h.goto("/token.html").await;
    eval_active(&h.session, "Array.prototype.toJSON = function () { return JSON.stringify(Array.from(this)); }").await;
    set_body(&h.session, "<h1>Department</h1><p>Counter services are by appointment only.</p>").await;
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("Counter services are by appointment only."));
    h.close().await;
}
