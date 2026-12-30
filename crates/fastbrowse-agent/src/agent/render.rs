//! The page as the chat driver reads it: one line per control, `[id] role "label" = "value" states`, then the page's
//! visible text. A `*` before an id marks a control that was not on the page the driver last looked at, so it sees
//! what its last action showed: a date field's popup appears as new ids, where a fresh per-step question saw only the
//! controls that exist and matched the task's words to the wrong calendar's Next (#1538).

use std::collections::HashSet;

use fastbrowse_core::models::Evidence;
use fastbrowse_core::page::{Block, BlockKind, Capture, Control, Observation, PathItem};
use fastbrowse_core::py::text;
use unicode_segmentation::UnicodeSegmentation;

/// The lines of the page text a viewport window shows, as indexes into the text's lines, both included.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(super) struct Window {
    first: usize,
    last: usize,
    /// Where the window starts in its first line and ends in its last, as byte offsets into each: a line longer than a
    /// screen is shown in part. `to` is None when the last line is shown to its end.
    from: usize,
    to: Option<usize>,
}

impl Window {
    /// What the window shows of `lines`, the lines of the page text.
    pub(super) fn shown(self, lines: &[&str]) -> String {
        let mut shown = lines[self.first..=self.last].to_vec();
        if let (Some(to), Some(last)) = (self.to, shown.last_mut()) {
            *last = &last[..to];
        }
        shown[0] = &shown[0][self.from..];
        shown.join("\n")
    }

    /// What the window leaves out of `lines`, as sentences without the last full stop.
    pub(super) fn left_out(self, lines: &[&str]) -> String {
        let mut said = match (self.first, lines.len() - 1 - self.last) {
            (0, 0) => Vec::new(),
            (0, below) => vec![format!("The last {below} lines are not shown")],
            (above, 0) => vec![format!("The first {above} lines are not shown")],
            (above, below) => vec![format!("The first {above} lines and the last {below} are not shown")],
        };
        for (at, line) in lines.iter().enumerate().take(self.last + 1).skip(self.first) {
            let from = if at == self.first { self.from } else { 0 };
            let to = self.to.filter(|_| at == self.last).unwrap_or(line.len());
            if from > 0 || to < line.len() {
                said.push(format!(
                    "Line {} is shown only from its character {} to {} of {}",
                    at + 1,
                    text::len(&line[..from]) + 1,
                    text::len(&line[..to]),
                    text::len(line)
                ));
            }
        }
        said.join(". ")
    }
}

/// Where in `page_text(capture)` the viewport is, with the screen above and below it. A scroll moves the page by one
/// viewport, so the viewport and one screen each side hold what the driver reaches by one scroll, and the rest is
/// named and read by `read_text`. The browser reports which blocks it drew inside the viewport when it captured the
/// page, so the place is the span of those blocks' lines. A capture that reports none has no place, and the page goes
/// whole; a window that reaches both ends of the text is the whole page.
pub(super) fn window_of(capture: &Capture) -> Option<Window> {
    if let Some(viewport) = capture.viewport {
        return window_at(capture, viewport);
    }
    let mut line = 0;
    let mut span: Option<(usize, usize)> = None;
    for (block, shown) in shown_blocks(capture) {
        let lines = shown.split('\n').count();
        if block.in_viewport {
            span = Some((span.map_or(line, |(first, _)| first), line + lines - 1));
        }
        // Blocks are joined by a blank line.
        line += lines + 1;
    }
    let (first, last) = span?;
    let total = line - 1;
    let screen = last - first + 1;
    let window =
        Window { first: first.saturating_sub(screen), last: (last + screen).min(total - 1), ..Window::default() };
    (window.first > 0 || window.last + 1 < total).then_some(window)
}

/// `window_of` for a capture that says which code points of its text the viewport shows. Counted in lines, a paragraph
/// of several screens was one line, so the first request held all of it and a scroll into it found no viewport and sent
/// the whole page. A line that fits a screen is shown whole, so only a longer one is cut.
fn window_at(capture: &Capture, (start, end): (i64, i64)) -> Option<Window> {
    let screen = (end - start) as usize;
    let mut page = String::new();
    let mut at = 0;
    let mut span: Option<(usize, usize)> = None;
    for (block, shown) in shown_blocks(capture) {
        if at > 0 {
            page.push_str("\n\n");
            at += 2;
        }
        let end_at = at + text::len(&shown);
        if block.start < end && block.end > start {
            // The marks come before the block's own text.
            let own = end_at - (block.end - block.start) as usize;
            let from = own + (start - block.start).max(0) as usize;
            let to = own + (end.min(block.end) - block.start) as usize;
            span = Some((span.map_or(from, |(first, _)| first), to));
        }
        page.push_str(&shown);
        at = end_at;
    }
    let (from, to) = span?;
    let (from, to) = (from.saturating_sub(screen), to + screen);
    let mut window: Option<Window> = None;
    let mut at = 0;
    let mut total = 0;
    for (index, line) in page.split('\n').enumerate() {
        let end_at = at + text::len(line);
        if at < to && end_at > from {
            let long = end_at - at > screen;
            let window = window.get_or_insert_with(|| Window {
                first: index,
                from: if long && at < from { word_before(line, from - at) } else { 0 },
                ..Window::default()
            });
            window.last = index;
            window.to = (long && end_at > to).then(|| word_after(line, to - at)).filter(|to| *to < line.len());
        }
        at = end_at + 1;
        total = index + 1;
    }
    window.filter(|window| window.first > 0 || window.last + 1 < total || window.from > 0 || window.to.is_some())
}

/// The byte offset in `line` of the start of the word its `chars`th code point is in: cut inside one, "1200" would read
/// as "200".
fn word_before(line: &str, chars: usize) -> usize {
    let at = text::prefix(line, chars).len();
    line.split_word_bound_indices().map(|(start, _)| start).take_while(|start| *start <= at).last().unwrap_or(0)
}

/// The byte offset in `line` of the end of the word its `chars`th code point is in.
fn word_after(line: &str, chars: usize) -> usize {
    let at = text::prefix(line, chars).len();
    line.split_word_bound_indices().map(|(start, _)| start).find(|start| *start >= at).unwrap_or(line.len())
}

/// Whether a windowed page lists `control`: it is in the viewport or the screen each side, as the window's text is.
/// Listed by the viewport alone, a login form one screen down was named in the text with no ids to type into, and the
/// driver spent a turn on `read_controls` to find them (practice-login).
pub(super) fn in_window(control: &Control) -> bool {
    control.screen.abs() <= 1
}

/// The page with its controls and text cut to `window` when given. A turn that can fit only the visible text
/// still knows the structure of the full capture.
pub(super) fn render_view(
    observation: &Observation,
    seen: &HashSet<String>,
    text: Option<&str>,
    window: Option<Window>,
    capture: &Capture,
) -> String {
    let mut out = format!("Page: {}\nDocument title: {}\n", observation.url, q(&observation.title));
    // A title alone was quoted as a heading. Check the whole capture since a heading can be outside the window.
    if !capture.blocks.iter().any(|block| block.kind == BlockKind::Heading) {
        out +=
            "No headings are marked in the captured text. A section title may still appear as ordinary or bold text.\n";
    } else if text.is_none() {
        out += "The page has marked headings, but this plain text view omits the marks. Use read_text to see them.\n";
    }
    if let Some(modal) = observation.modal.as_deref().filter(|modal| !modal.is_empty()) {
        out += &format!("A modal is open: {}. Controls behind it are not listed.\n", q(modal));
    }
    if let Some(dialog) = &observation.dialog {
        out += &format!("A {} dialog is open: {}\n", dialog.kind, q(&dialog.message));
    }
    if observation.tabs.len() > 1 {
        out += "Tabs:\n";
        for tab in &observation.tabs {
            let active = if tab.active { " (this tab)" } else { "" };
            out += &format!("  tab {} {} {}{active}\n", tab.id, q(&tab.title), tab.url);
        }
    }
    // A popup a page appends to `<body>` comes last in reading order, under the section that ends the page: listed
    // among the page's controls, a datepicker's popup read as the inline calendar beside it (#1538).
    let mut layers: Vec<u32> = observation.controls.iter().filter_map(|control| control.layer).collect();
    layers.sort_unstable();
    layers.dedup();
    for (heading, layer) in std::iter::once(("Controls:".to_string(), None))
        .chain(layers.into_iter().map(|layer| ("Controls in a layer drawn over the page:".to_string(), Some(layer))))
    {
        out += &heading;
        out.push('\n');
        for control in observation.controls.iter().filter(|control| control.layer == layer) {
            if window.is_some() && !in_window(control) {
                continue;
            }
            out += &line(control, !seen.is_empty() && !seen.contains(&control.id));
            out.push('\n');
        }
    }
    let outside = observation.controls.iter().filter(|control| !in_window(control)).count();
    // Told only how many were left out, the driver passed a control's id as `from` and was refused until it scrolled.
    if window.is_some() && outside > 0 {
        out += &format!(
            "{outside} more controls are further than a screen from the viewport: read_controls(from, count) lists \
             them in reading order, from the `from`th of them (1 to {outside}), and scroll brings them into view.\n"
        );
    }
    // The driver reads the text its quotes are checked against. Shown the visible text, a table came as one cell a
    // line with its icons left out, so the flag marking the Best Picture winner never reached it and every quote it
    // took of the row failed against the captured "| Argo | 7 | 3 | [flag icon] |".
    if let Some(text) = text {
        out += &text_view(text, window);
    } else {
        out += "Visible text:\n";
        out += &observation.viewport_text;
        if !observation.offscreen_text.is_empty() {
            out += "\nText outside the viewport:\n";
            out += &observation.offscreen_text;
        }
    }
    if let Some(frames) = observation.unread_frames() {
        out += &format!("\n(not the page's text: {frames})");
    }
    out
}

/// The page `text` as the driver is shown it: the lines of `window` with what they leave out, or all of it.
pub(super) fn text_view(text: &str, window: Option<Window>) -> String {
    let Some(window) = window else { return format!("Page text:\n{text}") };
    let lines: Vec<&str> = text.lines().collect();
    format!(
        "Page text, lines {} to {} of {}: the viewport and the screen above and below it:\n{}\n({}: read_text(null, from, lines, null) reads any lines of the page, read_text(null, 1, lines, text) lists the lines holding text under their numbers, and scroll moves the viewport.)",
        window.first + 1,
        window.last + 1,
        lines.len(),
        window.shown(&lines),
        window.left_out(&lines)
    )
}

/// What the driver reads of `capture`: every block but the capture's own observations and its title. Observations
/// describe elements the control list already gives, links and fields with their values, or images the driver was never
/// shown; with them a Google Flights page sent its ten city images' 200-character addresses every turn, and a run's
/// input doubled. The document title is already shown beside the page address.
///
/// A heading starts `# `: given the page's lines unmarked, a run asked for a new window's heading answered with its
/// title, "Example of a new window", over the `h1` "Example of a new window page for Automation Testing Practice".
/// A block in bold type is written `**so**`: asked for a page's sections, a run searched for `# ` and left out
/// "Known limitations", a bold paragraph (#1884).
///
/// Blocks are cut through one offset table: `Capture::block_text` walks the text from its start for each block, and a
/// fetched page of 30000 rows spent four minutes in this function before the driver's first turn.
pub(super) fn page_text(capture: &Capture) -> String {
    shown_blocks(capture).into_iter().map(|(_, shown)| shown).collect::<Vec<_>>().join("\n\n")
}

/// Each block `page_text` shows, as it shows it: a heading marked, and the line `item_mark` writes above a block where
/// the items around it change.
fn shown_blocks(capture: &Capture) -> Vec<(&Block, String)> {
    let page = crate::retrieval::text::Page::new(capture);
    let mut items: &[PathItem] = &[];
    let mut shown = Vec::new();
    for block in read_blocks(capture) {
        let text = page.slice(block.start, block.end);
        let text = match block.kind {
            BlockKind::Heading => format!("# {text}"),
            // Line by line, as a quote may hold any of the lines and is unmarked line by line.
            _ if block.bold => {
                let marked = |line: &str| if line.is_empty() { String::new() } else { format!("**{line}**") };
                text.split('\n').map(marked).collect::<Vec<_>>().join("\n")
            }
            _ => text.to_string(),
        };
        let text = match item_mark(items, &block.item_path) {
            Some(mark) => format!("{mark}\n{text}"),
            None => text,
        };
        items = &block.item_path;
        shown.push((block, text));
    }
    shown
}

/// The blocks the driver reads: every block but the capture's own observations and its title.
fn read_blocks(capture: &Capture) -> impl Iterator<Item = &Block> {
    capture.blocks.iter().filter(|block| !matches!(block.kind, BlockKind::Observation | BlockKind::DocumentTitle))
}

/// The line that says where list items start and end, between a block read inside the items `before` and one read
/// inside `now`, both outermost first; None when they are the same items. Shown items one after another with nothing
/// between them, a run on CurseForge read a reply as the top-level comment after it and left that comment out of the
/// five newest (#1763). An item nested in another names the items around it, since a window can start inside one.
/// Items are told apart by which item they are, not their places: the only items of two one-item lists have equal
/// places, and compared by place a page that puts each comment in a list of its own ran them together.
fn item_mark(before: &[PathItem], now: &[PathItem]) -> Option<String> {
    if before == now {
        return None;
    }
    if now.is_empty() {
        return Some("(end of list)".to_string());
    }
    let place = |item: &PathItem| match item.count {
        0 => format!("item {}", item.position),
        count => format!("item {} of {count}", item.position),
    };
    let places: Vec<String> = now.iter().rev().map(place).collect();
    let places = places.join(", in ");
    // Back from an item nested in it, the block is more of an item already begun.
    Some(if before.starts_with(now) { format!("({places}, continued)") } else { format!("({places})") })
}

/// `quote` without the marks `page_text` adds to the page's words, as the page itself has it, or None when it has none:
/// the `# ` before a heading, the `**` around a bold block, and the lines `item_mark` writes, of which `marks` are those this page's text holds. The
/// marking is code's own, so a quote copied with it is the page's words all the same: a run read "# 15.5.20. 421
/// Misdirected Request" off the page it was shown, quoted it so, and was refused four times with the section on screen.
fn unmarked(quote: &str, marks: &HashSet<String>) -> Option<String> {
    let plain: Vec<&str> = quote
        .split('\n')
        .filter(|line| !marks.contains(*line))
        .map(|line| line.strip_prefix("# ").unwrap_or(line))
        .map(|line| line.strip_prefix("**").and_then(|rest| rest.strip_suffix("**")).unwrap_or(line))
        .collect();
    let plain = plain.join("\n");
    (plain != quote).then_some(plain)
}

/// The evidence `quote` has in `capture`: the words as written, else as the page has them without code's marks. A
/// `draft`, the run's own typing, is given only when the page shows the words nowhere else.
pub(super) fn quoted_in(capture: &Capture, quote: &str, draft: &dyn Fn(&Evidence) -> bool) -> Option<Evidence> {
    crate::retrieval::quoted(capture, quote, draft).or_else(|| {
        let mut items: &[PathItem] = &[];
        let mut marks = HashSet::new();
        for block in read_blocks(capture) {
            marks.extend(item_mark(items, &block.item_path));
            items = &block.item_path;
        }
        unmarked(quote, &marks).and_then(|plain| crate::retrieval::quoted(capture, &plain, draft))
    })
}

/// One control: what it is, what it holds, and the states that decide what acting on it does.
pub(super) fn line(control: &Control, new: bool) -> String {
    let mut out = format!("{}[{}] {} {}", if new { "*" } else { "" }, control.id, control.role, q(&control.label));
    if let Some(value) = control.value.as_deref().filter(|value| !value.is_empty()) {
        out += &format!(" = {}", q(value));
    }
    if let Some(context) = &control.context {
        out += &format!(" in {}", q(context));
    }
    let mut states = Vec::new();
    for (on, name) in [
        (control.checked, "checked"),
        (control.selected, "selected"),
        (control.focused, "focused"),
        (control.required, "required"),
        (control.invalid, "invalid"),
        // A disabled Save left out of the list read as no Save: the driver pressed Enter in a bio field to submit it
        // and typed a newline into the bio (#1561).
        (control.disabled, "disabled"),
        // A size swatch styled out was listed as any other, and the driver clicked it again and again (#1954).
        (control.no_pointer, "takes no clicks"),
    ] {
        if on == Some(true) {
            states.push(name.to_string());
        }
    }
    match control.expanded {
        Some(true) => states.push("expanded".into()),
        Some(false) => states.push("collapsed".into()),
        None => {}
    }
    // A readonly date field is opened by a click, not typed in: told only that it can be clicked, a chooser saw no
    // reason to open it before acting on the calendar beside it.
    if control.read_only {
        states.push("readonly".into());
    }
    // A native date input keeps only its ISO form: told nothing of it, the driver typed "11/30/2026" into a date
    // range's fields, saw both fills refused, and ended stuck pressing keys at a picker the page never drew.
    if let Some(form) = control.input_type.as_deref().and_then(fastbrowse_core::page::native_date_form) {
        states.push(format!("takes {form}"));
    }
    // A drag on a drawn surface follows a path drawn from a screenshot; told nothing of it, the driver could not tell
    // a canvas from a slider handle that needs a control to drop on.
    if control.drawn == Some(true) {
        states.push("drawn".into());
    }
    if control.offscreen {
        states.push("offscreen".into());
    }
    // The page's own `rel="next"` mark, stated as a fact: the driver opens the next page itself, by click or goto.
    if fastbrowse_core::page::pager_link(control) {
        states.push("leads to the next page of a list".into());
    }
    if control.already_read == Some(true) {
        states.push("leads to a page already read".into());
    }
    // Shown only an href, a run checking a page followed its store button off the site and ended at that store's
    // security check (#1137).
    if control.other_site == Some(true) {
        states.push("leads to another site".into());
    }
    if let Some(message) = &control.validation_message {
        states.push(format!("refused: {}", q(message)));
    }
    if let Some(description) = &control.description {
        states.push(format!("described {}", q(description)));
    }
    if let (Some(position), Some(count)) = (control.item_position, control.item_count) {
        states.push(format!("item {position} of {count}"));
    }
    if !states.is_empty() {
        out += &format!(" ({})", states.join(", "));
    }
    // A disabled control offers nothing, and its line says so by naming no operation.
    if !control.operations.is_empty() {
        let operations: Vec<String> = control.operations.iter().map(|operation| operation.to_string()).collect();
        out += &format!(" can {}", operations.join("/"));
    }
    if !control.options.is_empty() {
        let options: Vec<String> = control.options.iter().map(|option| q(option)).collect();
        out += &format!(" options {}", options.join(" | "));
    }
    if let Some(href) = &control.href {
        out += &format!(" -> {href}");
    }
    out
}

/// `value` quoted as JSON writes a string, which escapes the quotes and line breaks a label can hold.
fn q(value: &str) -> String {
    serde_json::to_string(value).expect("a string serializes")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_quote_copied_with_the_bold_mark_is_the_page_s_words() {
        assert_eq!(
            super::unmarked("**Known**\n**limitations**", &Default::default()).as_deref(),
            Some("Known\nlimitations")
        );
    }

    use super::*;
    use fastbrowse_core::models::Operation;

    #[test]
    fn a_control_new_since_the_last_look_is_starred() {
        let date =
            Control { value: Some("11/23/2026".into()), ..Control::new("7", "textbox", "Date", [Operation::Fill]) };
        let next = Control::new("9", "link", "Next", [Operation::Click]);
        assert_eq!(line(&date, false), r#"[7] textbox "Date" = "11/23/2026" can fill"#);
        assert_eq!(line(&next, true), r#"*[9] link "Next" can click"#);
    }

    #[test]
    fn a_native_date_input_names_the_form_it_keeps() {
        let date =
            Control { input_type: Some("date".into()), ..Control::new("7", "textbox", "Start", [Operation::Fill]) };
        assert_eq!(line(&date, false), r#"[7] textbox "Start" (takes YYYY-MM-DD, such as 2026-11-16) can fill"#);
    }

    /// Written as a last line of the page's text, the count of unread frames was taken for the page's own words: a run
    /// asked how many images a gallery holds answered 22 from "22 frames could not be read." (#1764). A page read over
    /// HTTP knows only the count.
    #[test]
    fn the_unread_frames_are_told_apart_from_the_pages_text() {
        let observation: Observation = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "page_key": "k", "document_key": "d",
            "controls": [], "captured_at": "2026-12-17T00:00:00Z", "viewport_text": "", "inaccessible_frames": 22, "tabs": []
        }))
        .unwrap();
        let shown = render_view(&observation, &HashSet::new(), Some("Gallery"), None, &capture_of(1, &[], &[]));
        assert!(
            shown.ends_with(
                "Gallery\n(not the page's text: frames of this page whose content was not read, so is not shown: 22)"
            ),
            "{shown}"
        );
    }

    /// Told only how many frames went unread, a driver on an addon page with an empty gallery took its advert frames
    /// for what the gallery might hold and answered that its image count could not be determined (#1764).
    #[test]
    fn the_unread_frames_are_told_by_the_origin_of_their_address() {
        let observation: Observation = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "page_key": "k", "document_key": "d",
            "controls": [], "captured_at": "2026-12-17T00:00:00Z", "viewport_text": "", "tabs": [],
            "inaccessible_frames": 4,
            "inaccessible_frame_origins": ["https://ads.test", "", "https://cdn.test", "https://ads.test"]
        }))
        .unwrap();
        let shown = render_view(&observation, &HashSet::new(), Some("Gallery"), None, &capture_of(1, &[], &[]));
        assert!(
            shown.ends_with(
                "Gallery\n(not the page's text: frames of this page whose content was not read, so is not shown: 4, \
                 from https://ads.test (2), no address of their own (1), https://cdn.test (1))"
            ),
            "{shown}"
        );
    }

    #[test]
    fn a_layers_controls_are_listed_under_their_own_heading() {
        let field = Control::new("1", "textbox", "Date", [Operation::Click]);
        let day = Control { layer: Some(1), ..Control::new("2", "link", "4", [Operation::Click]) };
        let observation: Observation = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "page_key": "k", "document_key": "d",
            "captured_at": "2026-11-18T00:00:00Z", "viewport_text": "", "tabs": [],
            "controls": [day, field]
        }))
        .unwrap();
        let text = render_view(&observation, &HashSet::new(), None, None, &capture_of(1, &[], &[]));
        assert!(text.contains("No headings are marked"));
        let page = text.find(r#"[1] textbox "Date""#).unwrap();
        let layer = text.find("Controls in a layer drawn over the page:\n[2] link \"4\"").unwrap();
        assert!(page < layer, "{text}");
    }

    /// `count` one-line blocks named by their number, the `flagged` ones drawn inside the viewport.
    fn capture_of(count: usize, flagged: &[usize], names: &[(usize, &str)]) -> Capture {
        let parts: Vec<String> = (0..count)
            .map(|n| {
                names.iter().find(|(at, _)| *at == n).map_or_else(|| format!("line {n}"), |(_, name)| name.to_string())
            })
            .collect();
        let parts: Vec<(BlockKind, &str)> = parts.iter().map(|part| (BlockKind::Paragraph, part.as_str())).collect();
        let mut capture = crate::retrieval::testing::capture(&parts);
        for at in flagged {
            capture.blocks[*at].in_viewport = true;
        }
        capture
    }

    #[test]
    fn the_window_is_the_viewport_and_one_screen_each_side() {
        // Blocks are joined by a blank line, so block n is line 2n: the viewport is lines 16 to 20.
        let window = window_of(&capture_of(20, &[8, 9, 10], &[])).unwrap();
        assert_eq!(window, Window { first: 11, last: 25, ..Window::default() });
    }

    #[test]
    fn a_repeated_label_is_placed_by_the_browsers_report_not_by_its_text() {
        let capture = capture_of(60, &[30, 31, 32], &[(0, "Add"), (30, "Add")]);
        assert_eq!(window_of(&capture), Some(Window { first: 55, last: 69, ..Window::default() }));
    }

    /// A CurseForge-like thread: comment 3 of 20 with one reply nested in it, then comment 4 and the page's footer.
    fn thread() -> Capture {
        let place = |item: &str, position, count| PathItem { item: item.into(), position, count };
        let mut capture = crate::retrieval::testing::capture(&[
            (BlockKind::Paragraph, "user_wa1 2 days ago Does it work in caves?"),
            (BlockKind::Paragraph, "cjber 1 day ago Yes."),
            (BlockKind::Paragraph, "Report"),
            (BlockKind::Paragraph, "linda535 1 day ago Thanks!"),
            (BlockKind::Paragraph, "Terms of service"),
        ]);
        let paths = [
            vec![place("c3", 3, 20)],
            vec![place("c3", 3, 20), place("r1", 1, 1)],
            vec![place("c3", 3, 20)],
            vec![place("c4", 4, 20)],
            vec![],
        ];
        for (block, path) in capture.blocks.iter_mut().zip(paths) {
            block.item_path = path;
        }
        capture
    }

    #[test]
    fn the_page_text_says_where_each_list_item_starts_and_ends() {
        assert_eq!(
            page_text(&thread()),
            "(item 3 of 20)\nuser_wa1 2 days ago Does it work in caves?\n\n\
             (item 1 of 1, in item 3 of 20)\ncjber 1 day ago Yes.\n\n\
             (item 3 of 20, continued)\nReport\n\n\
             (item 4 of 20)\nlinda535 1 day ago Thanks!\n\n\
             (end of list)\nTerms of service"
        );
        let unknown = PathItem { item: "u".into(), position: 41, count: 0 };
        assert_eq!(item_mark(&[], std::slice::from_ref(&unknown)).as_deref(), Some("(item 41)"));
        assert_eq!(item_mark(std::slice::from_ref(&unknown), std::slice::from_ref(&unknown)), None);
    }

    /// A page that wraps each comment in a list of its own: `<ul><li>A</li></ul><ul><li>B</li></ul>`. Both items are
    /// the first of one, so compared by place nothing marked where A ended and B began.
    #[test]
    fn the_only_items_of_two_lists_are_marked_apart() {
        let mut capture = crate::retrieval::testing::capture(&[
            (BlockKind::ListItem, "alice Great mod."),
            (BlockKind::ListItem, "bob Crashes on load."),
        ]);
        for (block, item) in capture.blocks.iter_mut().zip(["a", "b"]) {
            block.item_path = vec![PathItem { item: item.into(), position: 1, count: 1 }];
        }
        assert_eq!(page_text(&capture), "(item 1 of 1)\nalice Great mod.\n\n(item 1 of 1)\nbob Crashes on load.");
    }

    #[test]
    fn a_quote_copied_across_item_marks_is_the_pages_words() {
        let capture = thread();
        let evidence =
            quoted_in(&capture, "Report\n\n(item 4 of 20)\nlinda535 1 day ago Thanks!", &|_| false).expect("as shown");
        assert_eq!(evidence.quote, "Report\n\nlinda535 1 day ago Thanks!");
        assert!(
            quoted_in(&capture, "Report\n\n(item 5 of 20)\nlinda535", &|_| false).is_none(),
            "a mark the page lacks"
        );
    }

    #[test]
    fn the_window_counts_the_item_marks_it_shows() {
        let mut capture = thread();
        capture.blocks[3].in_viewport = true;
        let text = page_text(&capture);
        let lines: Vec<&str> = text.lines().collect();
        // The viewport is comment 4 with its mark, lines 9 and 10, and a screen is two lines each side of it.
        assert_eq!(lines[9..=10], ["(item 4 of 20)", "linda535 1 day ago Thanks!"]);
        assert_eq!(window_of(&capture), Some(Window { first: 7, last: 12, ..Window::default() }));
    }

    #[test]
    fn a_page_the_window_covers_or_cannot_place_goes_whole() {
        assert_eq!(window_of(&capture_of(3, &[0, 1, 2], &[])), None, "the window covers the page");
        assert_eq!(window_of(&capture_of(20, &[], &[])), None, "no block reports the viewport");
    }

    /// A paragraph of many screens is one line: placed by lines alone, all of it was in every window (#1774 review).
    #[test]
    fn a_line_longer_than_a_screen_is_shown_in_part_and_says_which_part() {
        let long = (0..100).map(|n| format!("word{n:02}")).collect::<Vec<_>>().join(" ");
        let mut capture = crate::retrieval::testing::capture(&[
            (BlockKind::Heading, "Title"),
            (BlockKind::Paragraph, &long),
            (BlockKind::Paragraph, "Footer"),
        ]);
        // Screens of 50 code points; the paragraph starts at 7. Each bound is widened to the word it falls in.
        capture.viewport = Some((100, 150));
        let text = page_text(&capture);
        let lines: Vec<&str> = text.lines().collect();
        let window = window_of(&capture).unwrap();
        let shown = window.shown(&lines);
        assert!(shown.starts_with("word06 ") && shown.ends_with(" word27"), "{shown}");
        assert_eq!(
            window.left_out(&lines),
            "The first 2 lines and the last 2 are not shown. Line 3 is shown only from its character 43 to 195 of 699"
        );
        capture.viewport = Some((0, 50));
        let window = window_of(&capture).unwrap();
        assert!(window.shown(&lines).starts_with("# Title\n\nword00 "));
        assert!(
            window
                .left_out(&lines)
                .starts_with("The last 2 lines are not shown. Line 3 is shown only from its character 1 ")
        );
        capture.viewport = Some((700, 750));
        let window = window_of(&capture).unwrap();
        assert!(window.shown(&lines).ends_with(" word99\n\nFooter"));
        capture.viewport = Some((0, 5000));
        assert_eq!(window_of(&capture), None, "the window covers the page");
    }

    #[test]
    fn a_window_names_the_lines_and_controls_it_leaves_out() {
        let near = Control::new("1", "link", "Near", [Operation::Click]);
        let below = Control { offscreen: true, screen: 1, ..Control::new("3", "link", "Below", [Operation::Click]) };
        let far = Control { offscreen: true, screen: 2, ..Control::new("2", "link", "Far", [Operation::Click]) };
        let observation: Observation = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "page_key": "k", "document_key": "d",
            "captured_at": "2026-11-18T00:00:00Z", "viewport_text": "line 9", "tabs": [],
            "controls": [near, below, far]
        }))
        .unwrap();
        let mut capture = capture_of(20, &[8], &[]);
        capture.blocks[0].kind = BlockKind::Heading;
        let text = page_text(&capture);
        let shown = render_view(&observation, &HashSet::new(), Some(&text), window_of(&capture), &capture);
        assert!(!shown.contains("No headings"), "the heading is outside the window: {shown}");
        let plain = render_view(&observation, &HashSet::new(), None, None, &capture);
        assert!(plain.contains("this plain text view omits the marks"), "{plain}");
        assert!(shown.contains("Page text, lines 16 to 18 of 39"), "{shown}");
        assert!(
            shown.contains("The first 15 lines and the last 21 are not shown: read_text(null, from, lines, null)"),
            "{shown}"
        );
        assert!(
            shown.contains("1 more controls are further than a screen from the viewport: read_controls(from, count)"),
            "{shown}"
        );
        // The screen below is one scroll away, as the window's text is, so its controls are listed with it.
        assert!(shown.contains("Near") && shown.contains("Below") && !shown.contains("Far"), "{shown}");
    }

    #[test]
    fn the_page_text_is_the_captured_text_quotes_are_checked_against() {
        let observation: Observation = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/", "title": "t", "page_key": "k", "document_key": "d",
            "captured_at": "2026-11-18T00:00:00Z", "viewport_text": "Argo\n7\n3", "tabs": [], "controls": []
        }))
        .unwrap();
        let capture = crate::retrieval::testing::capture(&[(BlockKind::Table, "| Argo | 7 | 3 | [flag icon] |")]);
        let text = render_view(&observation, &HashSet::new(), Some(&page_text(&capture)), None, &capture);
        assert!(text.contains(
            "No headings are marked in the captured text. A section title may still appear as ordinary or bold text."
        ));
        assert!(text.starts_with("Page: https://example.test/\nDocument title: \"t\"\n"), "{text}");
        assert!(text.ends_with("Page text:\n| Argo | 7 | 3 | [flag icon] |"), "{text}");
        assert!(!text.contains("Visible text"), "{text}");
    }

    #[test]
    fn the_page_text_leaves_out_what_the_controls_and_images_describe() {
        let capture = crate::retrieval::testing::capture(&[
            (BlockKind::Table, "| Argo | 7 | 3 | [flag icon] |"),
            (BlockKind::Observation, "Where to?: [empty]"),
        ]);
        assert_eq!(page_text(&capture), "| Argo | 7 | 3 | [flag icon] |");
    }

    #[test]
    fn a_heading_is_marked_and_the_document_title_stays_out_of_the_body() {
        let capture = crate::retrieval::testing::capture(&[
            (BlockKind::Heading, "Example of a new window page for Automation Testing Practice"),
            (BlockKind::Paragraph, "Body"),
            (BlockKind::DocumentTitle, "Example of a new window"),
        ]);
        assert_eq!(page_text(&capture), "# Example of a new window page for Automation Testing Practice\n\nBody");
    }

    #[test]
    fn a_quote_copied_with_a_headings_mark_is_the_pages_words() {
        let capture = crate::retrieval::testing::capture(&[
            (BlockKind::Heading, "15.5.20. 421 Misdirected Request"),
            (BlockKind::Paragraph, "The 421 status code indicates."),
        ]);
        let shown = page_text(&capture);
        assert!(shown.starts_with("# 15.5.20."), "{shown}");
        let evidence =
            quoted_in(&capture, "# 15.5.20. 421 Misdirected Request", &|_| false).expect("the heading as shown");
        assert_eq!(evidence.quote, "15.5.20. 421 Misdirected Request");
        assert!(quoted_in(&capture, "# 15.5.21. 422", &|_| false).is_none(), "words the page lacks stay refused");
        let none = HashSet::new();
        assert_eq!(unmarked("The 421 status\n# 15.5.20. x", &none), Some("The 421 status\n15.5.20. x".into()));
        assert_eq!(unmarked("a # b", &none), None);
    }

    #[test]
    fn a_links_fragment_is_shown() {
        let link = Control {
            href: Some("/rfc/rfc9110.html#section-15.5.20".into()),
            ..Control::new("1", "link", "421", [Operation::Click])
        };
        assert!(line(&link, false).ends_with("-> /rfc/rfc9110.html#section-15.5.20"));
    }

    #[test]
    fn states_and_options_are_shown() {
        let select = Control {
            options: vec!["Jan".into(), "Feb".into()],
            expanded: Some(false),
            required: Some(true),
            ..Control::new("3", "combobox", "Month", [Operation::Select])
        };
        assert_eq!(
            line(&select, false),
            r#"[3] combobox "Month" (required, collapsed) can select options "Jan" | "Feb""#
        );
    }

    #[test]
    fn a_disabled_control_is_listed_as_disabled_offering_nothing() {
        let save = Control { disabled: Some(true), ..Control::new("5", "button", "Save", []) };
        assert_eq!(line(&save, false), r#"[5] button "Save" (disabled)"#);
    }

    #[test]
    fn a_control_no_pointer_reaches_is_listed_as_taking_no_clicks() {
        let size = Control { no_pointer: Some(true), ..Control::new("13", "button", "1024", []) };
        assert_eq!(line(&size, false), r#"[13] button "1024" (takes no clicks)"#);
    }
}
