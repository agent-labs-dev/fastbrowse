//! A page read over HTTP has to produce the blocks a browser capture produces, or quotes break. `golden/fetch.json`
//! holds the blocks the reader makes of every fixture page.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fastbrowse_browser::session::CheckAccess;
use fastbrowse_clients::http::{Http, Request, Response, TransportError};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::Operation;
use fastbrowse_core::page::{Action, BlockKind, BrowserError, Observation, Page, Unread};
use fastbrowse_core::py::sha256_hex;
use fastbrowse_run::fetch::cookies::Jar;
use fastbrowse_run::fetch::html::{ELEMENT_HANDLERS, WINDOW_HANDLERS, blocks, scripts};
use fastbrowse_run::fetch::{FetchedPage, NotFetched, eligible, fetch_document};
use serde_json::Value;

const PAGE: &str = r#"<!doctype html>
<html><head><title>Orders report</title>
<script>window.x = {"nested": "\"noise\""}</script>
<style>.a { color: red }</style></head>
<body>
<nav><a href="/">Home</a></nav>
<h1>Orders</h1>
<p>The total of the orders is <strong>251.00</strong>.</p>
<h2>Lines</h2>
<table>
  <thead><tr><th>Item</th><th>Amount</th></tr></thead>
  <tbody>
    <tr><td>Kettle</td><td>34.50</td></tr>
    <tr><td>Cups</td><td>216.50</td></tr>
  </tbody>
</table>
<ul><li>One</li><li>Two</li></ul>
<p>See the <a href="/policy">returns policy</a> for details.</p>
<a href="/download/report.csv">Download the report</a>
</body></html>"#;

fn serving(answer: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Http {
    let answer = Arc::new(answer);
    Http::new(Arc::new(move |request: Request| -> BoxFuture<'static, Result<Response, TransportError>> {
        let response = answer(&request);
        Box::pin(async move { Ok(response) })
    }))
}

fn client(body: &str, status: u16, content_type: &str) -> Http {
    let (body, content_type) = (body.to_string(), content_type.to_string());
    serving(move |_| Response::new(status, body.clone()).with_header("content-type", &content_type))
}

fn html(body: &str) -> Http {
    client(body, 200, "text/html; charset=utf-8")
}

async fn fetched(http: &Http, url: &str) -> Result<fastbrowse_core::page::Capture, NotFetched> {
    fetch_document(http, url, None, 15.0, &Jar::default(), &mut String::new()).await.map(|fetched| fetched.capture)
}

#[test]
fn test_blocks_keep_the_shapes_a_quote_needs() {
    let (_title, found) = blocks(PAGE, "https://shop.example.com/orders");
    let texts: Vec<(BlockKind, &str)> = found.iter().map(|b| (b.kind, b.text.as_str())).collect();
    assert!(texts.contains(&(BlockKind::Heading, "Orders")));
    // A value inside markup stays in the block of its label, which is what names it.
    assert!(texts.contains(&(BlockKind::Paragraph, "The total of the orders is 251.00.")));
    // Scripts state nothing a reader can quote, and a CSS rule is not page text.
    assert!(!texts.iter().any(|(_, text)| text.contains("window.x") || text.contains("color: red")));
    // Each row holds its cells in one line, under the header that names them.
    assert!(texts.contains(&(BlockKind::Table, "| Item | Amount |\n| --- | --- |")));
    assert!(texts.contains(&(BlockKind::Table, "| Kettle | 34.50 |")));
    assert!(texts.contains(&(BlockKind::ListItem, "One")));
    // A link's destination is kept where the link is the whole block.
    assert!(texts.contains(&(BlockKind::Paragraph, "See the returns policy for details.")));
    let links: Vec<(&str, Option<&str>)> =
        found.iter().filter(|b| b.kind == BlockKind::Link).map(|b| (b.text.as_str(), b.href.as_deref())).collect();
    assert_eq!(
        links,
        [
            ("Home", Some("https://shop.example.com/")),
            ("Download the report", Some("https://shop.example.com/download/report.csv")),
        ]
    );
}

#[test]
fn test_a_value_under_a_heading_carries_the_path_that_names_it() {
    let (_title, found) = blocks(PAGE, "https://shop.example.com/orders");
    let row = found.iter().find(|b| b.text == "| Kettle | 34.50 |").expect("row");
    assert_eq!(row.heading_path, ["Orders", "Lines"]);
}

#[tokio::test]
async fn test_a_fetched_page_is_a_capture_with_spans_and_a_hash() {
    let capture = fetched(&html(PAGE), "https://shop.example.com/orders").await.expect("fetched");
    assert_eq!(capture.title, "Orders report");
    for block in &capture.blocks {
        assert!(block.end > block.start);
    }
    assert!(capture.text.contains("The total of the orders is 251.00."));
    // A quote is validated against this hash, so it has to be the hash of exactly this text.
    assert_eq!(capture.sha256, sha256_hex(capture.text.as_bytes()));
}

/// The markup `test_a_link_inside_a_block_keeps_its_text_and_address` in the browser crate's capture tests reads too.
const LINKED: &str = "<p>Support me on <a href=\"https://ko-fi.com/x\">Ko-fi</a> or <a href=\"/sponsor\">GitHub</a>.</p>\
     <table><tr><th>Name</th><th>Price</th></tr><tr><td><a href=\"/p/1\">Mug</a></td><td>8.75</td></tr></table>\
     <p><a href=\"javascript:void(0)\">Menu</a> and <a href=\"/shop\">the shop</a></p>";

/// A link's text says neither where it leads nor where a value the page set apart as its own element ends, so each
/// link inside a block is kept with its text's place in the capture and its address.
#[tokio::test]
async fn test_a_link_inside_a_block_keeps_its_text_and_address() {
    let capture = fetched(&html(LINKED), "https://shop.example.com/about").await.expect("fetched");
    // Each link's text is where its offsets say, so a quote narrowed to it is the link.
    for link in capture.blocks.iter().flat_map(|block| &block.links) {
        let shown: String =
            capture.text.chars().skip(link.start as usize).take((link.end - link.start) as usize).collect();
        assert_eq!(shown, link.text);
    }
    let links: Vec<(&str, &str)> = capture
        .blocks
        .iter()
        .flat_map(|block| &block.links)
        .map(|link| (link.text.as_str(), link.href.as_str()))
        .collect();
    assert_eq!(
        links,
        [
            ("Ko-fi", "https://ko-fi.com/x"),
            ("GitHub", "https://shop.example.com/sponsor"),
            ("Mug", "https://shop.example.com/p/1"),
            ("the shop", "https://shop.example.com/shop"),
        ],
        "a script link leads nowhere"
    );
}

#[tokio::test]
async fn test_plain_text_is_read_as_one_block() {
    let http = client("total,amount\nkettle,34.50\n", 200, "text/plain");
    let capture = fetched(&http, "https://shop.example.com/report.txt").await.expect("fetched");
    assert_eq!(capture.blocks.iter().map(|b| b.kind).collect::<Vec<_>>(), [BlockKind::Paragraph]);
}

#[tokio::test]
async fn test_a_page_that_is_not_html_is_left_to_the_browser() {
    let error =
        fetched(&client("binary", 200, "application/octet-stream"), "https://shop.example.com/api").await.unwrap_err();
    assert!(error.0.contains("not a document read as text"), "{error}");
    let error = fetched(&client("gone", 404, "text/html"), "https://shop.example.com/missing").await.unwrap_err();
    assert!(error.0.contains("HTTP 404"), "{error}");
}

fn quoted(capture: &fastbrowse_core::page::Capture, start: i64, end: i64) -> String {
    capture.text.chars().skip(start as usize).take((end - start) as usize).collect()
}

#[tokio::test]
async fn json_record_fields_keep_exact_selectable_spans() {
    let raw = r#"[{"id":"α","text":"first\r\n\u00a0\r\nlast","author":{"name":"Ada"},"id":"β"}]"#;
    let capture = fetched(&client(raw, 200, "application/json"), "https://example.test/records")
        .await
        .expect("readable response");
    let record = capture.blocks.iter().find(|block| block.kind == BlockKind::Record).unwrap();
    let value = serde_json::to_value(record).unwrap();
    let fields = value["fields"].as_array().expect("record fields retain their producer spans");
    let selected: Vec<_> = fields
        .iter()
        .map(|field| {
            (field["path"].clone(), quoted(&capture, field["start"].as_i64().unwrap(), field["end"].as_i64().unwrap()))
        })
        .collect();
    assert_eq!(
        selected,
        vec![
            (serde_json::json!(["id"]), "α".to_string()),
            (serde_json::json!(["text"]), "first\r\n\u{a0}\r\nlast".to_string()),
            (serde_json::json!(["author", "name"]), "Ada".to_string()),
            (serde_json::json!(["id"]), "β".to_string()),
        ]
    );
}

#[tokio::test]
async fn test_json_responses_keep_their_exact_values_in_citable_spans() {
    let raw =
        "{\"name\":\"A  & B\",\"release\":{\"version\":\"2.1\",\"date\":\"2026-11-12\"},\"count\":9007199254740993}";
    for mime in ["application/json", "application/problem+json; charset=utf-8"] {
        let capture =
            fetched(&client(raw, 200, mime), "https://shop.example.com/api").await.expect("readable response");
        let values: Vec<(String, Vec<String>)> = capture
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Paragraph)
            .map(|block| (quoted(&capture, block.start, block.end), block.heading_path.clone()))
            .collect();
        let at = |parts: &[&str]| parts.iter().map(|part| part.to_string()).collect::<Vec<_>>();
        assert_eq!(
            values,
            [
                ("A  & B".to_string(), at(&["name"])),
                ("2.1".to_string(), at(&["release", "version"])),
                ("2026-11-12".to_string(), at(&["release", "date"])),
                ("9007199254740993".to_string(), at(&["count"])),
            ],
            "{mime}"
        );
    }
    // Delimited text, and a body that only claims to be JSON, are read whole.
    for (body, mime) in [(raw, "text/csv"), ("{\"name\": 1,", "application/json")] {
        let capture = fetched(&client(body, 200, mime), "https://shop.example.com/api").await.expect("readable");
        assert_eq!(capture.blocks.len(), 1, "{mime}");
        assert_eq!(quoted(&capture, capture.blocks[0].start, capture.blocks[0].end), body);
    }
}

#[tokio::test]
async fn a_json_field_is_a_block_of_its_own_with_its_key_path() {
    // #1069: `"name":"httpx"` sat inside one 899 character word of the response, so no quote could be the name alone.
    let raw = r#"{"info":{"description":"An HTTP client.","name":"httpx","version":"0.28.1"},"releases":{"0.1.0":[{"filename":"httpx-0.1.0.tar.gz"}]}}"#;
    let capture = fetched(&client(raw, 200, "application/json"), "https://pypi.org/pypi/httpx/json").await.unwrap();
    let name =
        capture.blocks.iter().find(|block| quoted(&capture, block.start, block.end) == "httpx").expect("the name");
    assert_eq!(name.heading_path, ["info", "name"]);
    // A release file is one whole record under its path, its value a field of its own.
    let file = capture.blocks.iter().find(|block| block.kind == BlockKind::Record).expect("the release file");
    assert!(file.whole_record);
    assert_eq!(quoted(&capture, file.start, file.end), "filename: httpx-0.1.0.tar.gz");
    assert_eq!(file.heading_path, ["releases", "0.1.0", "0"]);
    let field = &file.fields[0];
    assert_eq!(
        (field.path.as_slice(), quoted(&capture, field.start, field.end).as_str()),
        (&["filename".to_string()][..], "httpx-0.1.0.tar.gz")
    );
}

#[tokio::test]
async fn text_and_json_endpoints_can_negotiate_a_supported_response() {
    for mime in ["application/json", "text/csv"] {
        let http = serving(move |request| {
            let ranges: Vec<_> = request
                .header("accept")
                .unwrap_or_default()
                .split(',')
                .map(|part| part.split(';').next().unwrap().trim())
                .collect();
            let accepted = ranges.contains(&mime) || (mime.starts_with("text/") && ranges.contains(&"text/*"));
            Response::new(if accepted { 200 } else { 406 }, "{\"value\":42}").with_header("content-type", mime)
        });
        assert!(fetched(&http, "https://api.example.test/value").await.is_ok(), "{mime}");
    }
}

#[tokio::test]
async fn test_a_shell_or_a_challenge_needs_the_browser_that_renders_it() {
    let shell = format!("<html><body><div id=root></div></body></html>{}", "<script>a=1</script>".repeat(200));
    let error = fetched(&html(&shell), "https://shop.example.com/app").await.unwrap_err();
    assert!(error.0.contains("scripts"), "{error}");
    // A bot check answers with its status, as Cloudflare's 403 and 503 challenges do, so it is never read as the page.
    let wall = "<html><body><h1>Just a moment</h1><p>Checking your browser</p></body></html>";
    for status in [403, 503] {
        let page = FetchedPage::new(client(wall, status, "text/html"), None, None);
        let error = page.navigate("https://shop.example.com/app", None).await.unwrap_err();
        assert!(error.needs_browser() && error.to_string().contains(&format!("HTTP {status}")), "{error}");
    }
}

#[test]
fn test_an_address_is_refused_by_what_it_would_hide() {
    let shop = ["https://shop.example.com".to_string()];
    assert!(eligible("https://user:pass@shop.example.com/orders", None).unwrap_err().0.contains("credentials"));
    assert!(eligible("file:///etc/passwd", None).unwrap_err().0.contains("not an address"));
    assert!(
        eligible("https://elsewhere.example.com/orders", Some(&shop)).unwrap_err().0.contains("outside the origins")
    );
    eligible("https://shop.example.com/orders", Some(&shop)).expect("inside the grant");
}

#[tokio::test]
async fn test_a_redirect_outside_the_grant_is_refused() {
    let http = serving(|request| {
        if request.url.starts_with("https://shop.example.com") {
            Response::new(302, "").with_header("location", "https://elsewhere.example.com/orders")
        } else {
            Response::new(200, "<p>elsewhere</p>").with_header("content-type", "text/html")
        }
    });
    let shop = ["https://shop.example.com".to_string()];
    let error = fetch_document(
        &http,
        "https://shop.example.com/orders",
        Some(&shop),
        15.0,
        &Jar::default(),
        &mut String::new(),
    )
    .await
    .err()
    .expect("refused");
    assert!(error.0.contains("outside the origins"), "{error}");
}

#[tokio::test]
async fn test_a_redirect_inside_the_grant_is_followed() {
    let http = serving(|request| {
        if request.url.ends_with("/old") {
            Response::new(301, "").with_header("location", "/new")
        } else {
            Response::new(200, "<p>moved here</p>").with_header("content-type", "text/html")
        }
    });
    let capture = fetched(&http, "https://shop.example.com/old").await.expect("fetched");
    assert_eq!(capture.url, "https://shop.example.com/new");
    assert_eq!(capture.text, "moved here\n\n");
}

#[tokio::test]
async fn test_a_browser_carries_on_from_the_address_the_read_reached() {
    // Asking for the first address again repeats a request the server answered, which a single-use sign-in link
    // refuses (#1599). The driver sees the page and the start it was given, so it can open the start again.
    let http = serving(|request| {
        if request.url.ends_with("/travel/flights") {
            Response::new(302, "").with_header("location", "/travel/flights/unsupported")
        } else {
            Response::new(200, "<p>Time for an upgrade</p>").with_header("content-type", "text/html")
        }
    });
    let page = FetchedPage::new(http, None, None);
    assert_eq!(page.browser_address(), None);
    page.navigate("https://www.google.com/travel/flights", None).await.unwrap();
    assert_eq!(page.observe().await.unwrap().url, "https://www.google.com/travel/flights/unsupported");
    assert_eq!(page.browser_address().as_deref(), Some("https://www.google.com/travel/flights/unsupported"));
}

#[tokio::test]
async fn test_a_browser_carries_on_from_where_a_failed_read_reached() {
    // The token is spent on the redirect, and the page it leads to is built by scripts, so the read hands the run to a
    // browser, which must not ask for the spent token again (#1599).
    let http = serving(|request| {
        if request.url.ends_with("?gate=once") {
            Response::new(302, "").with_header("location", "/app").with_header("set-cookie", "session=granted")
        } else {
            Response::new(200, "<script>build()</script>").with_header("content-type", "text/html")
        }
    });
    let page = FetchedPage::new(http, None, None);
    let started = page.navigate("https://app.example.com/app?gate=once", None).await;
    assert!(matches!(started, Err(BrowserError::NeedsBrowser(_))));
    assert_eq!(page.browser_address().as_deref(), Some("https://app.example.com/app"));
    let observation = page.observe().await.unwrap();
    assert_eq!((observation.url.as_str(), observation.tabs.len()), ("about:blank", 0));
}

#[tokio::test]
async fn test_a_browser_carries_on_from_a_failed_first_navigation() {
    let http = serving(|_| Response::new(503, ""));
    let allowed = vec!["https://shop.example.com".to_string()];
    let page = FetchedPage::new(http, Some(allowed), None);
    let observation = page.observe().await.unwrap();
    let url = "https://shop.example.com/orders";
    let mut action = Action { url: Some(url.into()), ..Action::new(Operation::Navigate) };
    assert!(matches!(page.act(&action, &observation).await, Err(BrowserError::NeedsBrowser(_))));
    assert_eq!(page.browser_address().as_deref(), Some(url));
    assert_eq!(page.observe().await.unwrap().url, observation.url);

    action.url = Some("https://other.example.com/orders".into());
    assert!(matches!(page.act(&action, &observation).await, Err(BrowserError::NeedsBrowser(_))));
    assert_eq!(page.browser_address().as_deref(), Some(url));
}

#[tokio::test]
async fn test_a_fetched_page_has_no_pixels_without_requiring_a_browser() {
    let page = FetchedPage::new(html(PAGE), None, None);
    page.navigate("https://shop.example.com/orders", None).await.unwrap();
    let error = page.screenshot().await.unwrap_err();
    assert!(matches!(&error, BrowserError::ScreenshotsUnavailable(_)), "{error}");
    assert!(!page.needed_browser());
}

#[tokio::test]
async fn test_a_fetched_page_reads_and_follows_links_but_cannot_act() {
    let page = FetchedPage::new(html(PAGE), None, None);
    page.navigate("https://shop.example.com/orders", None).await.expect("navigate");
    let observation = page.observe().await.expect("observe");
    assert_eq!(observation.url, "https://shop.example.com/orders");
    let labels: Vec<&str> = observation.controls.iter().map(|control| control.label.as_str()).collect();
    assert_eq!(labels, ["Home", "returns policy", "Download the report"]);
    assert!(!observation.viewport_text.is_empty());
    assert_eq!(page.address().await.expect("address"), observation.url);
    assert!(page.capture().await.expect("capture").text.contains("| Kettle | 34.50 |"));
    assert!(!page.document_changed(&observation).await.expect("changed"));
    // A step that would act has nothing to act on, and a run that pretends otherwise answers from a page it never saw.
    let action = Action { target_id: Some("1".into()), ..Action::new(Operation::Click) };
    let error = page.act(&action, &observation).await.unwrap_err();
    assert!(matches!(&error, BrowserError::NeedsBrowser(message) if message.contains("only follow links")), "{error}");
    let error = page.screenshot().await.unwrap_err();
    assert!(
        matches!(&error, BrowserError::ScreenshotsUnavailable(message) if message.contains("no pixels")),
        "{error}"
    );
}

#[tokio::test]
async fn test_a_click_on_a_link_opens_it_and_anything_else_needs_a_browser() {
    let http = serving(|request| {
        let body = if request.url.ends_with("/next") {
            "<h1>Next</h1>"
        } else {
            "<a href='/next'>Next</a><a href='#top'>Top</a><a href='javascript:go()'>Go</a><button>Press</button>\
             <a href='/next' aria-disabled='true'>Later</a>"
        };
        Response::new(200, body).with_header("content-type", "text/html")
    });
    let page = FetchedPage::new(http, None, None);
    page.navigate("https://shop.example.com/", None).await.expect("navigate");
    let observation = page.observe().await.expect("observe");
    // A disabled link offers nothing, and a click on it follows it nowhere.
    for label in ["Top", "Go", "Press", "Later"] {
        let id = observation.controls.iter().find(|control| control.label == label).expect("offered").id.clone();
        let action = Action { target_id: Some(id), ..Action::new(Operation::Click) };
        assert!(page.act(&action, &observation).await.unwrap_err().needs_browser(), "{label}");
    }
    let id = observation.controls[0].id.clone();
    let opened = page.act(&Action { target_id: Some(id), ..Action::new(Operation::Click) }, &observation).await;
    assert!(opened.expect("followed").page_changed);
    assert_eq!(page.address().await.expect("address"), "https://shop.example.com/next");
    assert!(page.observe().await.expect("observe").controls.is_empty());
    // An address the run chose, such as a list's next page read from an earlier page, opens as a link does.
    let observation = page.observe().await.expect("observe");
    let back = Action { url: Some("https://shop.example.com/".into()), ..Action::new(Operation::Navigate) };
    assert!(page.act(&back, &observation).await.expect("navigated").page_changed);
    assert_eq!(page.address().await.expect("address"), "https://shop.example.com/");
}

/// A goto opens any address the driver writes, so what bounds where a run goes is `allowed_origins`: an address off the
/// list is refused before a request leaves, with the reason the driver is told.
#[tokio::test]
async fn test_a_goto_outside_the_allowed_origins_is_refused_and_says_why() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = asked.clone();
    let http = serving(move |_| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Response::new(200, "<h1>Shop</h1>").with_header("content-type", "text/html")
    });
    let page = FetchedPage::new(http, Some(vec!["https://shop.example.com".to_string()]), None);
    page.navigate("https://shop.example.com/", None).await.expect("navigate");
    let observation = page.observe().await.expect("observe");
    let seen = asked.load(std::sync::atomic::Ordering::SeqCst);
    let off =
        Action { url: Some("https://attacker.example.net/?q=page+text".into()), ..Action::new(Operation::Navigate) };
    let refused = page.act(&off, &observation).await.unwrap_err().to_string();
    assert!(refused.contains("https://attacker.example.net is outside the origins this run may read"), "{refused}");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), seen, "no request left for the refused address");
}

#[tokio::test]
async fn test_a_page_that_cannot_be_fetched_needs_the_browser_unless_it_was_a_guess() {
    let page = FetchedPage::new(client("gone", 404, "text/html"), None, None);
    let error = page.navigate("https://shop.example.com/missing", None).await.unwrap_err();
    assert!(error.needs_browser(), "{error}");
    // A guessed address falls back to the start page, as a browser failure does.
    let error = page.navigate("https://shop.example.com/guess", Some("https://shop.example.com/")).await.unwrap_err();
    assert!(matches!(error, BrowserError::Failed(_)), "{error}");
}

#[test]
fn test_an_element_that_hides_itself_is_not_read() {
    let page = r#"<html><body><p>Shown price: 10.00</p><p style="display: none">Old price: 99.00</p>
    <div hidden><p>Template: 0.00</p></div><p class="gone">Note: read</p></body></html>"#;
    let (_title, found) = blocks(page, "https://shop.example.com/orders");
    let texts: Vec<&str> = found.iter().map(|b| b.text.as_str()).collect();
    // What the element itself says is not rendered is not read; a stylesheet's cascade is the browser's to compute.
    assert_eq!(texts, ["Shown price: 10.00", "Note: read"]);
}

#[tokio::test]
async fn test_a_genuinely_short_document_is_read() {
    let page = "<html><body><h1>Status</h1><p>All systems are up.</p></body></html>";
    let capture = fetched(&html(page), "https://status.example.com/").await.expect("fetched");
    assert!(capture.text.contains("All systems are up."));
}

#[tokio::test]
async fn test_a_body_past_the_size_bound_is_refused() {
    let huge = format!("<html><body>{}</body></html>", "a".repeat(6 * 1024 * 1024));
    let error = fetched(&html(&huge), "https://shop.example.com/huge").await.unwrap_err();
    assert!(error.0.contains("past"), "{error}");
}

#[tokio::test]
async fn test_a_charset_is_decoded_by_the_encoding_standard() {
    let served = |content_type: &'static str, body: &'static [u8]| {
        serving(move |_| Response::new(200, body.to_vec()).with_header("content-type", content_type))
    };
    let read =
        |http: Http| async move { fetched(&http, "https://a.example/").await.map(|capture| capture.text).unwrap() };
    assert_eq!(read(html("<p>caf\u{e9}</p>")).await, "caf\u{e9}\n\n");
    // The standard reads ISO-8859-1 and US-ASCII as windows-1252, as every browser does.
    assert_eq!(read(served("text/html; charset=ISO-8859-1", b"<p>caf\xe9 \x80</p>")).await, "caf\u{e9} \u{20ac}\n\n");
    assert_eq!(
        read(served("text/html; charset=\"Shift_JIS\"", b"<p>\x93\xfa\x96\x7b</p>")).await,
        "\u{65e5}\u{672c}\n\n"
    );
    // With no charset in the response, the document's own `<meta>` names it.
    let meta = b"<meta charset=windows-1251><p>\xcf\xf0\xe8</p>";
    assert_eq!(read(served("text/html", meta)).await, "\u{41f}\u{440}\u{438}\n\n");
    // A label the standard does not know is ignored, and the body reads as UTF-8.
    assert_eq!(read(served("text/html; charset=klingon", "<p>caf\u{e9}</p>".as_bytes())).await, "caf\u{e9}\n\n");
}

#[tokio::test]
async fn test_an_address_is_sent_as_whatwg_serializes_it() {
    let http = serving(|request| {
        Response::new(200, format!("<p>{}</p>", request.url)).with_header("content-type", "text/html")
    });
    let capture = fetched(&http, "https://a.example/caf\u{e9} menu").await.expect("fetched");
    assert_eq!(capture.text, "https://a.example/caf%C3%A9%20menu\n\n");
    assert_eq!(capture.url, "https://a.example/caf%C3%A9%20menu");
}

fn gzipped(body: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(body).unwrap();
    encoder.finish().unwrap()
}

fn compressed(coding: &'static str, body: Vec<u8>) -> Http {
    serving(move |request| {
        assert_eq!(request.header("accept-encoding"), Some("gzip, deflate"), "the request asks for what it decodes");
        Response::new(200, body.clone())
            .with_header("content-type", "text/html")
            .with_header("content-encoding", coding)
    })
}

#[tokio::test]
async fn test_a_compressed_body_is_read_as_the_page() {
    // python.org's CDN gzips a response whatever the request asks for, and a refusal left its pages to the browser.
    let page = fetched(&compressed("gzip", gzipped(PAGE.as_bytes())), "https://a.example/").await.expect("fetched");
    assert_eq!(page.blocks, fetched(&html(PAGE), "https://a.example/").await.expect("fetched").blocks);
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(PAGE.as_bytes()).unwrap();
    let page = fetched(&compressed("deflate", zlib.finish().unwrap()), "https://a.example/").await.expect("fetched");
    assert!(page.text.contains("The total of the orders is 251.00."));
}

#[tokio::test]
async fn test_a_compressed_body_is_bounded_by_what_it_decodes_to() {
    // Five megabytes of spaces gzip to a few kilobytes, which the transport's bound on the received body never sees.
    let bomb = gzipped(&vec![b' '; 5 * 1024 * 1024 + 1]);
    let refusal = fetched(&compressed("gzip", bomb), "https://a.example/").await.unwrap_err();
    assert!(refusal.0.contains("bytes"), "{refusal}");
    let refusal = fetched(&compressed("br", vec![0x0b]), "https://a.example/").await.unwrap_err();
    assert!(refusal.0.contains("compression"), "{refusal}");
    let refusal = fetched(&compressed("gzip", vec![0x1f, 0x8b, 0x08]), "https://a.example/").await.unwrap_err();
    assert!(refusal.0.contains("corrupt"), "{refusal}");
}

#[tokio::test]
async fn test_the_request_names_the_client() {
    // A server refuses a client that does not name itself: Wikipedia answers 403 to a request carrying no User-Agent
    // and 200 to one that names it.
    let http = serving(|request| {
        let agent = request.header("user-agent").unwrap_or_default();
        assert!(agent.starts_with("fastbrowse/"), "the request names the client, got {agent:?}");
        Response::new(200, "<p>the page</p>").with_header("content-type", "text/html")
    });
    fetched(&http, "https://a.example/").await.expect("fetched");
}

#[tokio::test]
async fn test_access_withdrawn_after_the_navigation_stops_the_read() {
    let allowed = Arc::new(AtomicBool::new(true));
    let gate = allowed.clone();
    let check: CheckAccess = Arc::new(move || {
        let open = gate.load(Ordering::SeqCst);
        Box::pin(async move { if open { Ok(()) } else { Err("withdrawn".into()) } })
    });
    let page = FetchedPage::new(html(PAGE), None, Some(check));
    page.navigate("https://shop.example.com/orders", None).await.expect("navigate");
    page.observe().await.expect("observe");
    allowed.store(false, Ordering::SeqCst);
    assert!(page.observe().await.unwrap_err().to_string().contains("check_access refused"));
    assert!(page.capture().await.unwrap_err().to_string().contains("check_access refused"));
}

/// Every case in `golden/fetch.json`, or the file `FASTBROWSE_FETCH_GOLDEN` names, read into the blocks it recorded.
/// `FASTBROWSE_UPDATE_GOLDEN=1` records what the reader makes now, after an intended change.
#[test]
fn test_blocks_match_the_recorded_blocks_of_every_fixture_page() {
    let path = std::env::var("FASTBROWSE_FETCH_GOLDEN")
        .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/fetch.json").into());
    let mut cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&path).expect("golden")).expect("json");
    let update = std::env::var("FASTBROWSE_UPDATE_GOLDEN").as_deref() == Ok("1");
    let mut differing = Vec::new();
    for case in &mut cases {
        let (title, found) = blocks(case["html"].as_str().unwrap(), case["url"].as_str().unwrap());
        let got: Vec<Value> = found
            .iter()
            .map(|b| {
                serde_json::json!({
                    "kind": serde_json::to_value(b.kind).unwrap(),
                    "text": b.text,
                    "heading_path": b.heading_path,
                    "href": b.href,
                })
            })
            .collect();
        let expected = case["blocks"].as_array().unwrap();
        if title != case["title"] || got != *expected {
            let first = got.iter().zip(expected).position(|(a, b)| a != b).unwrap_or(got.len().min(expected.len()));
            differing.push(format!(
                "{}: title {title:?} vs {}; block {first}: {:?} vs {:?} ({} vs {} blocks)",
                case["name"],
                case["title"],
                got.get(first),
                expected.get(first),
                got.len(),
                expected.len()
            ));
            case["title"] = Value::from(title);
            case["blocks"] = Value::from(got);
        }
    }
    if update {
        // The committed file's own one-space indent, so a re-record shows only what changed. JSON escapes every newline
        // inside a string, so each line's leading spaces are indentation alone. Every character beyond ASCII is escaped
        // as the committed file has it.
        let mut pretty = String::new();
        for c in serde_json::to_string_pretty(&cases).unwrap().chars() {
            if c.is_ascii() {
                pretty.push(c);
            } else {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    pretty += &format!("\\u{unit:04x}");
                }
            }
        }
        let written: Vec<String> = pretty
            .lines()
            .map(|line| {
                let text = line.trim_start_matches(' ');
                format!("{}{text}", " ".repeat((line.len() - text.len()) / 2))
            })
            .collect();
        std::fs::write(&path, written.join("\n") + "\n").unwrap();
        return;
    }
    assert!(differing.is_empty(), "{} of {} differ:\n{}", differing.len(), cases.len(), differing.join("\n"));
}

#[tokio::test]
async fn test_a_frame_of_the_page_origin_is_read_where_it_stands() {
    let http = serving(|request| {
        let body = if request.url.ends_with("/subscribe") {
            "<h1>Send updates to my inbox</h1><form><input name=email></form>"
        } else {
            "<h2>Internal frame: email</h2><iframe src=/subscribe></iframe><h2>External frame</h2>\
             <iframe src=https://ads.example.net/></iframe><iframe srcdoc='<p>Inline note'></iframe><p>Footer</p>"
        };
        Response::new(200, body.to_string()).with_header("content-type", "text/html")
    });
    let capture = fetched(&http, "https://shop.example.com/frames").await.expect("read");
    let texts: Vec<&str> = capture.blocks.iter().map(|b| &capture.text[b.start as usize..b.end as usize]).collect();
    assert_eq!(texts, ["Internal frame: email", "Send updates to my inbox", "External frame", "Inline note", "Footer"]);
    // A frame's heading stands under the page heading above the frame, and is marked as the frame's: the judge of
    // "the form shows the heading" has only this to tell the form's heading from the page's.
    let form = &capture.blocks[1];
    assert_eq!(form.heading_path, ["Internal frame: email"]);
    assert!(form.frame_id.is_some() && capture.blocks[0].frame_id.is_none());
    assert_eq!(capture.blocks[3].heading_path, ["External frame"]);
    // The other origin's frame was not fetched, so the read says one document is missing.
    assert_eq!(capture.inaccessible_frames, 1);
}

/// A frame read into the page brings its links as controls, each id unique and each address read against the frame's
/// own: a list read in from a frame showed its "Learn more" links as text the run could not follow.
#[tokio::test]
async fn test_a_frame_read_into_the_page_brings_its_links() {
    let http = serving(|request| {
        let body = if request.url.ends_with("/families/") {
            "<h2>Pig-nosed turtle</h2><a href='pig-nosed'>Learn more</a>"
        } else if request.url.ends_with("/families/pig-nosed") {
            "<h1>Pig-nosed turtle</h1>"
        } else {
            "<a href='/about'>About</a><iframe src=/families/></iframe><iframe srcdoc='<a href=/notes>Notes</a>'></iframe>"
        };
        Response::new(200, body.to_string()).with_header("content-type", "text/html")
    });
    let page = FetchedPage::new(http, None, None);
    page.navigate("https://shop.example.com/", None).await.expect("navigate");
    let observation = page.observe().await.expect("observe");
    let labels: Vec<&str> = observation.controls.iter().map(|control| control.label.as_str()).collect();
    assert_eq!(labels, ["About", "Learn more", "Notes"]);
    let ids: std::collections::HashSet<&str> = observation.controls.iter().map(|control| control.id.as_str()).collect();
    assert_eq!(ids.len(), 3);
    let id = observation.controls[1].id.clone();
    let opened = page.act(&Action { target_id: Some(id), ..Action::new(Operation::Click) }, &observation).await;
    assert!(opened.expect("followed").page_changed);
    assert_eq!(page.address().await.expect("address"), "https://shop.example.com/families/pig-nosed");
}

/// A script in a frame read into the page, or an event handler a load fires, can build a link as a `<script>` of the
/// page's own can, so the fetched page records unrun scripts for each (#1380). A frame it never reads, such as one
/// nested in a frame, may hold links too: the page states it unread rather than free of scripts.
#[tokio::test]
async fn test_scripts_a_frame_or_handler_carries_are_unrun_scripts_of_the_page() {
    let http = serving(|request| {
        let body = match request.url.rsplit('/').next().unwrap() {
            "inner" => "<p>Inner note</p><script src=/links.js></script>",
            "framed" => "<p>Outer text</p><iframe src=/inner></iframe>",
            "inline" => "<p>Outer text</p><iframe srcdoc='<p>Note</p><script>add()</script>'></iframe>",
            "handler" => "<body onload=addLink()><p>Outer text</p></body>",
            "nesting" => "<p>Outer text</p><iframe src=/middle></iframe>",
            "middle" => "<p>Middle text</p><iframe src=/deep></iframe>",
            _ => "<p>Outer text</p><iframe srcdoc='<p>Note</p>'></iframe>",
        };
        Response::new(200, body.to_string()).with_header("content-type", "text/html")
    });
    for (path, scripts) in [("framed", true), ("inline", true), ("handler", true), ("plain", false)] {
        let fetched = fetch_document(
            &http,
            &format!("https://docs.example.test/{path}"),
            None,
            15.0,
            &Jar::default(),
            &mut String::new(),
        )
        .await;
        assert_eq!(fetched.expect("read").scripts, scripts, "{path}");
    }
    let unread = |page: FetchedPage, path: &'static str| async move {
        page.navigate(&format!("https://docs.example.test/{path}"), None).await.unwrap();
        page.unread()
    };
    let page = || FetchedPage::new(http.clone(), None, None);
    let nested = Unread { scripts: false, frames: 1, browser: true };
    assert_eq!(unread(page(), "nesting").await, Some(nested));
    assert_eq!(unread(page().without_browser(), "nesting").await, Some(Unread { browser: false, ..nested }));
    assert_eq!(unread(page(), "plain").await, None);
}

#[tokio::test]
async fn a_fetched_document_title_is_citable_separately_from_its_heading() {
    let capture =
        fetched(&html("<title>東京 reference</title><h1>Account settings</h1><p>Body.</p>"), "https://docs.test/")
            .await
            .expect("fetched");
    let title = capture.blocks.iter().find(|block| block.source_id == "document/title").expect("title evidence");
    assert_eq!(capture.block_text(title), "東京 reference");
    assert_eq!(title.kind, fastbrowse_core::page::BlockKind::DocumentTitle);
    assert!(title.heading_path.is_empty());
    assert!(capture.blocks.iter().any(|block| block.kind == fastbrowse_core::page::BlockKind::Heading
        && capture.block_text(block) == "Account settings"));
    assert_eq!(capture.sha256, sha256_hex(capture.text.as_bytes()));
    let shell = fetched(&html("<title>Script shell</title><script>render()</script>"), "https://docs.test/").await;
    assert!(shell.is_err(), "metadata does not establish that a script-rendered body was read");
}

/// A handler attribute from a spec that extends `GlobalEventHandlers`, not from the HTML standard's own table, still
/// runs script: a CSS animation fires `onanimationstart` after load with no step taken. Missing them told Jev a page
/// whose handler adds a link led nowhere (#1380).
#[test]
fn test_standard_css_and_pointer_handler_attributes_count_as_scripts() {
    let mut missing = Vec::new();
    for handler in [
        "onanimationstart",
        "onanimationiteration",
        "onanimationend",
        "onanimationcancel",
        "ontransitionrun",
        "ontransitionstart",
        "ontransitionend",
        "ontransitioncancel",
        "onpointerover",
        "onpointerenter",
        "onpointerdown",
        "onpointermove",
        "onpointerrawupdate",
        "onpointerup",
        "onpointercancel",
        "onpointerout",
        "onpointerleave",
        "ongotpointercapture",
        "onlostpointercapture",
    ] {
        if scripts(&format!("<p {handler}=\"this.append('More')\">Text</p>")) != 1 {
            missing.push(handler);
        }
    }
    assert!(missing.is_empty(), "standard handlers left uncounted: {missing:?}");
}

/// A CSS animation fires this handler after load, so its link is missing from an HTTP read (#1380).
#[tokio::test]
async fn test_an_animation_handler_is_an_unrun_script_of_the_page() {
    let markup = "<style>@keyframes show { from { opacity: 0 } to { opacity: 1 } } \
                  p { animation: show 0.01s }</style>\
                  <p onanimationstart=\"this.insertAdjacentHTML('afterend', \
                  '<a href=/next>Learn more</a>')\">An introduction</p>";
    let http = Http::new(Arc::new(move |_: Request| -> BoxFuture<'static, Result<Response, TransportError>> {
        Box::pin(async move { Ok(Response::new(200, markup).with_header("content-type", "text/html")) })
    }));
    let page = FetchedPage::new(http, None, None);
    page.navigate("https://docs.example.test/", None).await.unwrap();
    assert!(page.observe().await.unwrap().controls.is_empty());
    assert_eq!(page.unread(), Some(Unread { scripts: true, frames: 0, browser: true }));
}

/// The handler lists are the names `golden/event_handlers.json` records from each spec's IDL and from Chrome, no
/// more and no fewer, and each counts on HTML, SVG and MathML elements alike, as each includes `GlobalEventHandlers`.
#[test]
fn test_the_handler_lists_are_every_spec_and_chrome_handler() {
    let golden: Value =
        serde_json::from_str(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/event_handlers.json")))
            .unwrap();
    let names = |kind: &str| {
        let mut names: Vec<String> = golden[kind]["specs"].as_object().unwrap().keys().cloned().collect();
        names.extend(golden[kind]["chrome"].as_array().unwrap().iter().map(|name| name.as_str().unwrap().to_owned()));
        names.sort();
        names.dedup();
        names
    };
    assert_eq!(names("element"), ELEMENT_HANDLERS);
    assert_eq!(names("window"), WINDOW_HANDLERS);
    for handler in ELEMENT_HANDLERS {
        for markup in [
            format!("<p {handler}=go()>Text</p>"),
            format!("<svg><circle {handler}=go() r=1></circle></svg>"),
            format!("<math><mi {handler}=go()>x</mi></math>"),
        ] {
            assert_eq!(scripts(&markup), 1, "{markup}");
        }
    }
    for handler in WINDOW_HANDLERS {
        assert_eq!(scripts(&format!("<body {handler}=go()><p>Text</p></body>")), 1, "{handler}");
        assert_eq!(scripts(&format!("<p {handler}=go()>Text</p><svg {handler}=go()></svg>")), 0, "{handler}");
    }
}

#[tokio::test]
async fn test_a_read_keeps_the_cookie_a_redirect_grants() {
    // A single-use sign-in link answers a cookie and a redirect once; the page it redirects to is shown only with the
    // cookie, so a read that dropped it landed on the denial (#1599).
    let used = Arc::new(AtomicBool::new(false));
    let http = serving(move |request| {
        if request.url.ends_with("?gate=once") && !used.swap(true, Ordering::SeqCst) {
            Response::new(302, "")
                .with_header("location", "/app")
                .with_header("set-cookie", "session=granted; HttpOnly; Path=/; Secure; SameSite=None; Partitioned")
        } else if request.header("cookie") == Some("session=granted") {
            Response::new(200, "<p>Welcome back</p>").with_header("content-type", "text/html")
        } else {
            Response::new(200, "<p>Access denied</p>").with_header("content-type", "text/html")
        }
    });
    let page = FetchedPage::new(http, None, None);
    page.navigate("https://app.example.com/app?gate=once", None).await.unwrap();
    assert_eq!(page.observe().await.unwrap().viewport_text, "Welcome back\n\n");
    let cookies = page.cookies();
    assert_eq!(cookies.len(), 1);
    assert_eq!(
        cookies[0].cdp(),
        serde_json::json!({
            "name": "session", "value": "granted", "url": "https://app.example.com/", "path": "/", "secure": true,
            "httpOnly": true, "sameSite": "None",
            "partitionKey": {"topLevelSite": "https://example.com", "hasCrossSiteAncestor": false},
        })
    );
}

#[test]
fn test_the_jar_keeps_cookies_as_a_browser_does() {
    let jar = Jar::default();
    jar.store(
        "https://login.example.com/account/sign-in",
        [
            "site=1; Domain=.example.com; Path=/",
            "here=2",
            "everyone=3; Domain=com",
            "other=4; Domain=elsewhere.org",
            "insecure=5; Secure",
            "__Host-bad=6; Secure; Domain=example.com; Path=/",
            "__Host-good=7; Secure; Path=/",
            "gone=8; Max-Age=0",
        ],
    );
    jar.store("http://login.example.com/", ["plain=9; Secure"]);
    // A host under the domain gets the domain cookie only; the setting host gets its own too, by path.
    assert_eq!(jar.header("https://www.example.com/").as_deref(), Some("site=1"));
    assert_eq!(
        jar.header("https://login.example.com/account/x").as_deref(),
        Some("here=2; insecure=5; site=1; __Host-good=7")
    );
    assert_eq!(jar.header("https://login.example.com/accounts").as_deref(), Some("site=1; __Host-good=7"));
    assert_eq!(jar.header("http://login.example.com/").as_deref(), Some("site=1"));
    jar.store("https://login.example.com/", ["site=; Domain=example.com; Max-Age=0"]);
    assert_eq!(jar.header("https://www.example.com/"), None);
}

/// Strict secure cookies (RFC 6265bis section 5.7): a plain HTTP response within a Secure cookie's scope neither
/// replaces nor deletes it, so a network attacker cannot swap the HTTPS session a read and its browser carry.
#[test]
fn test_an_http_response_cannot_replace_or_delete_a_secure_cookie() {
    let jar = Jar::default();
    jar.store("https://account.example.com/", ["session=authenticated; Secure; Path=/"]);
    jar.store("http://account.example.com/", ["session=attacker; Path=/"]);
    jar.store("http://www.account.example.com/app", ["session=attacker; Domain=account.example.com; Path=/app"]);
    jar.store("http://account.example.com/", ["session=; Max-Age=0"]);
    assert_eq!(jar.header("https://account.example.com/").as_deref(), Some("session=authenticated"));
    // A name no Secure cookie holds, or a scope none overlaps, is still the insecure response's to set.
    jar.store("http://account.example.com/", ["theme=dark"]);
    jar.store("http://other.example.com/", ["session=elsewhere"]);
    assert_eq!(jar.header("http://account.example.com/").as_deref(), Some("theme=dark"));
    assert_eq!(jar.header("http://other.example.com/").as_deref(), Some("session=elsewhere"));
}

/// A fetched page had no viewport, so the driver was sent all of a Hacker News thread every turn, 222k tokens (#1768):
/// its blocks and controls are placed on screens of its reading order, as a browser places them where it draws them,
/// and its first screen is its viewport.
#[tokio::test]
async fn test_a_fetched_page_is_placed_on_screens_with_its_first_as_the_viewport() {
    let paragraphs =
        |word: &str| (0..40).map(|n| format!("<p>{word} {n} {}</p>", "text ".repeat(35))).collect::<String>();
    let body = format!(
        "<a href=/top>Top</a>{}<iframe srcdoc='<a href=/framed>Framed</a>'></iframe>{}<a href=/bottom>Bottom</a>",
        paragraphs("Early"),
        paragraphs("Late")
    );
    let page = FetchedPage::new(html(&body), None, None);
    page.navigate("https://shop.example.com/", None).await.expect("navigate");
    let observation = page.observe().await.expect("observe");
    let placed: Vec<(&str, i32, bool)> = observation
        .controls
        .iter()
        .map(|control| (control.label.as_str(), control.screen, control.offscreen))
        .collect();
    // A frame's controls follow the page's own in the list, each placed where its frame stands in the text.
    assert_eq!(placed, [("Top", 0, false), ("Bottom", 4, true), ("Framed", 2, true)]);
    let capture = page.capture().await.expect("capture");
    let text = |block: &fastbrowse_core::page::Block| &capture.text[block.start as usize..block.end as usize];
    let shown: Vec<&str> = capture.blocks.iter().filter(|block| block.in_viewport).map(text).collect();
    assert!(shown.first().is_some_and(|first| first.starts_with("Top")), "{shown:?}");
    assert!(shown.iter().all(|block| !block.starts_with("Late")), "{shown:?}");
    assert!(capture.blocks.iter().any(|block| !block.in_viewport));
}

/// The driver of a windowed fetched page is told that scroll moves the viewport, so a scroll moves it a screen of the
/// reading order: refused, it sent the run to a browser it did not need (#1768).
#[tokio::test]
async fn test_a_scroll_on_a_fetched_page_moves_its_viewport_without_a_browser() {
    let paragraphs =
        |word: &str| (0..40).map(|n| format!("<p>{word} {n} {}</p>", "text ".repeat(35))).collect::<String>();
    let body = format!("<a href=/top>Top</a>{}<a href=/bottom>Bottom</a>", paragraphs("Early"));
    let page = FetchedPage::new(html(&body), None, None);
    page.navigate("https://shop.example.com/", None).await.expect("navigate");
    let screens = |observation: &Observation| -> Vec<(i32, bool)> {
        observation.controls.iter().map(|control| (control.screen, control.offscreen)).collect()
    };
    let first = page.observe().await.expect("observe");
    assert_eq!(screens(&first), [(0, false), (2, true)]);
    let down = page.act(&Action::new(Operation::Scroll), &first).await.expect("scrolled");
    assert!(down.page_changed && !down.moved);
    let second = page.observe().await.expect("observe");
    assert_eq!(screens(&second), [(-1, true), (1, true)]);
    assert_ne!(second.viewport_key, first.viewport_key);
    let capture = page.capture().await.expect("capture");
    let shown = capture.blocks.iter().filter(|block| block.in_viewport).collect::<Vec<_>>();
    assert!(shown.iter().all(|block| block.start < 7200 && block.end > 3600), "{shown:?}");
    page.act(&Action::new(Operation::Scroll), &second).await.expect("scrolled");
    // At the end of the page a scroll moves nothing, as a wheel at a browser page's bottom does.
    let last = page.observe().await.expect("observe");
    assert_eq!(screens(&last), [(-2, true), (0, false)]);
    assert!(!page.act(&Action::new(Operation::Scroll), &last).await.expect("scrolled").page_changed);
    let up = page.act(&Action::new(Operation::ScrollUp), &last).await.expect("scrolled up");
    assert!(up.page_changed);
    assert_eq!(screens(&page.observe().await.expect("observe")), [(-1, true), (1, true)]);
    assert!(!page.needed_browser());
}
