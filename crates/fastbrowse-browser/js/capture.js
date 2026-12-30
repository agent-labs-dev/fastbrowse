// Complete structured text capture of one frame, as ordered blocks with heading paths.
// Unlike snapshot.js (the viewport, for the driver's action choice) this reads the whole rendered document, on screen or not,
// so the reading path and answer-evidence quotes see everything a user could scroll to.
// Adjacent inline content (text, <strong>, <a>, <span>...) is one block, so a value inside markup stays with its label.
// A dated element (a `time`, or a custom element such as `relative-time`) reads as its shown text followed by its
// `datetime` in brackets, because the exact date a relative time such as "3 weeks ago" stands for is otherwise lost.
// biome-ignore format: CdpPage embeds this function inside an expression, where a semicolon is invalid.
((allowedOrigins = null) => {
  if (!document.body) return null;
  const HEADINGS = { H1: 1, H2: 2, H3: 3, H4: 4, H5: 5, H6: 6 };
  const CONTROL_ROLES = [["button"], ["radio", "checkbox", "switch"]];
  const roleSelector = roles => roles.map(role => `[role="${role}"]`).join(',');
  const SKIP = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'SVG', 'CANVAS', 'IFRAME']);
  const blocks = [];
  // The blocks the walk reads, frames and shadow trees included, in the order it reads them, which is the page's: an
  // element read apart from the text, such as an image, is placed among them by `betweenOf`.
  const reading = [];
  let path = [];
  // The headings a frame stands under: its own headings rank among themselves, so its h1 cannot end them.
  let headingLevels = [];
  let framePath = null;
  let sourcePath = '';
  // Each frame the read cannot see into, as the origin of the address the page gave it, or '' for one with none of
  // its own, as snapshot.js tells them.
  const unread = [];
  // Whether a frame's element covers anything, as the session asks Chrome of it: a box of no size, or one scaled to
  // none, shows nothing.
  const showsSomething = e => {
    const box = e.getBoundingClientRect();
    return e.clientWidth > 0 && e.clientHeight > 0 && box.width > 0 && box.height > 0;
  };
  const frameOrigin = e => {
    try {
      const origin = new URL(e.src).origin;
      return origin === 'null' ? '' : origin;
    } catch {
      return '';
    }
  };
  const imageSource = source => {
    if (!source) return source;
    if (source.startsWith('data:')) {
      const comma = source.indexOf(',');
      return `${source.slice(0, comma < 0 ? 128 : Math.min(comma, 128))},[payload omitted]`;
    }
    if (source.startsWith('blob:')) return 'blob:[identifier omitted]';
    return source;
  };
  const registry = (window.__fastbrowse ||= { ids: new WeakMap(), nodes: new Map(), next: 1 });
  const granted = doc => {
    if (allowedOrigins === null) return true;
    const frame = doc.defaultView.frameElement;
    if (frame) {
      if (frame.hasAttribute('srcdoc') || !frame.getAttribute('src')) return false;
      const source = new URL(frame.src);
      if (!['http:', 'https:'].includes(source.protocol) || !allowedOrigins.includes(source.origin)) return false;
    }
    const url = new URL(doc.URL);
    return ['http:', 'https:'].includes(url.protocol) && allowedOrigins.includes(url.origin);
  };
  const identity = e => {
    if (!registry.ids.has(e)) registry.ids.set(e, registry.next++);
    return registry.ids.get(e);
  };

  const clean = s =>
    s
      .replace(/[ \t\r\f\v]+/g, ' ')
      .replace(/ *\n */g, '\n')
      .replace(/\n{3,}/g, '\n\n')
      .trim();
  const hidden = e => e.hidden || getComputedStyle(e).display === 'none';
  const visible = e => (e.checkVisibility ? e.checkVisibility({ visibilityProperty: true }) : !hidden(e));
  // The `datetime` of `ins` and `del` dates an edit, not the text, so only a `time` or a custom element is dated.
  const datable = e => e.localName === 'time' || e.localName.includes('-');
  const stampOf = e => (datable(e) && visible(e) ? (e.getAttribute('datetime') ?? '').trim() : '');
  // A host that draws its text in its own shadow root, as GitHub's relative-time does, has an empty innerText.
  const shownOf = e => {
    const own = clean(renderedOf(e));
    if (own || !e.shadowRoot) return own;
    const parts = [...e.shadowRoot.childNodes].map(n =>
      n.nodeType === 3 ? n.textContent : n.nodeType === 1 && !SKIP.has(n.tagName) ? (n.innerText ?? '') : '',
    );
    return clean(parts.join(''));
  };
  // The advice code writes after page text, between marks (`fastbrowse_core::page::ADVICE_OPEN`): a block places the
  // advice it holds, so a quote that leaves out words code added still quotes the page. A link's title written beside
  // its label was taken for page text, and a quote of the label and the year after it was refused with both on screen.
  // Found by its words instead, the page's own copy of them was taken for advice too.
  const OPEN = '\uFDD0';
  const CLOSE = '\uFDD1';
  const advised = new Set();
  const advise = words => {
    advised.add(words);
    return `${OPEN} ${words}${CLOSE}`;
  };
  // `text` without its marks, and where its advice sits as code point ranges with the whitespace before each, as
  // `fastbrowse_core::page::unmark_advice` reads them: advice's own space goes where cleanup collapsed it before.
  const unmark = text => {
    const chars = [...text];
    const advice = [];
    let plain = '';
    let length = 0;
    let open = null;
    for (let i = 0; i < chars.length; i++) {
      const ch = chars[i];
      if (ch === OPEN) {
        const kept = plain.replace(/\s+$/u, '');
        if ((kept.length < plain.length || !plain) && chars[i + 1] === ' ') i++;
        open = { at: plain.length, start: [...kept].length };
      } else if (ch === CLOSE) {
        if (open && advised.has(plain.slice(open.at).trimStart())) advice.push([open.start, length]);
        open = null;
      } else {
        plain += ch;
        length++;
      }
    }
    return { text: plain, advice };
  };
  // `text` as `e` reads it, with each dated element's stamp written after the text it shows, in document order.
  const dated = (e, text) => {
    if (!datable(e) && !e.querySelector('[datetime]')) return text;
    let cursor = 0;
    for (const d of [...(datable(e) ? [e] : []), ...e.querySelectorAll('[datetime]')]) {
      const stamp = stampOf(d);
      const shown = stamp ? shownOf(d) : '';
      if (!shown) continue;
      if (d === e && !clean(text)) return shown.includes(stamp) ? shown : `${shown}${advise(`(${stamp})`)}`;
      const at = text.indexOf(shown, cursor);
      if (at < 0) continue;
      cursor = at + shown.length;
      if (shown.includes(stamp)) continue;
      const note = advise(`(${stamp})`);
      text = `${text.slice(0, cursor)}${note}${text.slice(cursor)}`;
      cursor += note.length;
    }
    return text;
  };
  // A footnote reference is a pointer to a note elsewhere on the page, not part of the text it marks: read inline, an
  // infobox cell's `41,798,407[3]` was answered as the population, marker and all (#862). It is told by structure: a
  // link the page names a note reference (`doc-noteref`), or an in-page link whose target links back to exactly that
  // link, as Wikipedia, GitHub and Pandoc footnotes do. A table of contents or a "back to top" link is never answered
  // by a link to itself. The note itself stays, where the page lists it.
  const IN_PAGE = 'a[href^="#"],[role~="doc-noteref"]';
  const fragmentTarget = (root, href) => {
    if (!href?.startsWith('#') || href.length < 2) return null;
    let id = href.slice(1);
    try {
      id = decodeURIComponent(id);
    } catch {
      // An id that is not valid percent-encoding is looked up as written, as a browser does.
    }
    return (root.getElementById ? root : root.ownerDocument ?? document).getElementById(id);
  };
  const noteReferences = new WeakMap();
  const noteReference = e => {
    if (noteReferences.has(e)) return noteReferences.get(e);
    let found = (e.getAttribute('role') ?? '').split(/\s+/).includes('doc-noteref');
    const root = e.getRootNode?.() ?? document;
    const note = found ? null : fragmentTarget(root, e.getAttribute('href'));
    if (note && !note.contains(e)) {
      const marker = clean(e.innerText ?? '');
      // The back link may point at the reference's wrapper, such as Wikipedia's `sup`, which shows the link alone.
      found = [...note.querySelectorAll('a[href^="#"]')].some(back => {
        const target = fragmentTarget(root, back.getAttribute('href'));
        return target && target.contains(e) && clean(target.innerText ?? '') === marker;
      });
    }
    noteReferences.set(e, found);
    return found;
  };
  // `text` as `e` reads it, without the text of each footnote reference in it, removed in document order.
  const unnoted = (e, text) => {
    const references = [...(e.matches(IN_PAGE) ? [e] : []), ...e.querySelectorAll(IN_PAGE)].filter(noteReference);
    let cursor = 0;
    for (const reference of references) {
      const shown = clean(reference.innerText ?? '');
      const at = shown ? text.indexOf(shown, cursor) : -1;
      if (at < 0) continue;
      text = text.slice(0, at) + text.slice(at + shown.length);
      cursor = at;
    }
    return text;
  };
  // A listing may shorten its link text while its native tooltip gives the full name. Keep the advice beside
  // the visible wording, rather than replacing it: a title can explain a label without being that label.
  const titled = (e, text) => {
    if (!e.hasAttribute('title') && !e.querySelector('[title]')) return text;
    const insertions = [];
    let cursor = 0;
    const visit = (node, depth) => {
      if (node.nodeType === 3) {
        const shown = clean(node.textContent ?? '');
        const at = shown ? text.indexOf(shown, cursor) : -1;
        if (at >= 0) cursor = at + shown.length;
        return;
      }
      if (node.nodeType !== 1 || SKIP.has(node.tagName)) return;
      if (!visible(node) && getComputedStyle(node).display !== 'contents') return;
      const reference = node.closest(IN_PAGE);
      if (reference && noteReference(reference)) return;
      const start = cursor;
      const advance = value => {
        const shown = clean(value);
        const at = shown ? text.indexOf(shown, cursor) : -1;
        if (at >= 0) cursor = at + shown.length;
      };
      // Advice follows the complete rendered label, including text drawn after its last DOM text node.
      const [before, after] = generatedOf(node);
      advance(before);
      for (const child of node.childNodes) visit(child, depth + 1);
      advance(after);
      const title = clean(node.getAttribute('title') || '');
      const shown = shownOf(node);
      if (title && shown && title !== shown && cursor > start) {
        insertions.push({ at: cursor, depth, advice: advise(`(title: ${title})`) });
      }
    };
    visit(e, 0);
    // Every visible text node advances the offset, including an earlier copy of a later label (#1247).
    for (const { at, advice } of insertions.sort((a, b) => b.at - a.at || a.depth - b.depth)) {
      text = text.slice(0, at) + advice + text.slice(at);
    }
    return text;
  };
  // innerText omits generated content, so a separator drawn between two names disappears (#1267).
  // CSSOM serializes strings with CSS escapes, not JSON escapes. Counters and images are not resolved text.
  const cssStrings = content => {
    const strings = /"((?:[^"\\]|\\.)*)"\s*/gy;
    let value = '';
    while (strings.lastIndex < content.length) {
      const at = strings.lastIndex;
      const match = strings.exec(content);
      if (!match) {
        // An empty alternative explicitly marks decoration; a named alternative keeps the visible string.
        if (content[at] === '/') return cssStrings(content.slice(at + 1).trim()) ? value : null;
        const token = /[-\w]+/y;
        token.lastIndex = at;
        if (!token.exec(content)) return null;
        let end = token.lastIndex;
        if (content[end] === '(') {
          // CSS functions may contain quoted URLs and nested functions; their arguments are not rendered strings.
          let depth = 0;
          let quote = '';
          do {
            const char = content[end++];
            if (char === '\\') end++;
            else if (quote) {
              if (char === quote) quote = '';
            } else if (char === '"' || char === "'") quote = char;
            else if (char === '(') depth++;
            else if (char === ')') depth--;
          } while (end < content.length && (depth || quote));
          if (depth || quote) return null;
        }
        while (/\s/.test(content[end] ?? '') && end < content.length) end++;
        strings.lastIndex = end;
        continue;
      }
      value += match[1].replace(/\\([\da-fA-F]{1,6}[ \t\r\n\f]?|.)/g, (_, escaped) => {
        if (!/^[\da-fA-F]/.test(escaped)) return escaped;
        const code = parseInt(escaped.trim(), 16);
        return String.fromCodePoint(code === 0 || code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff) ? 0xfffd : code);
      });
    }
    return value;
  };
  const generated = new WeakMap();
  const generatedOf = e => {
    if (generated.has(e)) return generated.get(e);
    const read = pseudo => {
      const style = getComputedStyle(e, pseudo);
      if (style.display === 'none' || style.visibility !== 'visible') return '';
      const value = cssStrings(style.content);
      if (!value) return '';
      // A generated block starts and ends a line even when it has no margins.
      if (!(style.display.startsWith('inline') || style.display === 'contents')) return `\n${value}\n`;
      // A pseudo-element's margins separate its text visually, though neither is present in innerText.
      return `${parseFloat(style.marginInlineStart) > 0 ? ' ' : ''}${value}${parseFloat(style.marginInlineEnd) > 0 ? ' ' : ''}`;
    };
    // A known icon already has a readable glyph name in drawn(); its font character must not replace that name.
    // A modal hides its background from accessibility APIs without hiding its rendered text (#1276).
    const found = e.getAttribute('aria-hidden') === 'true' || iconOf(e) ? ['', ''] : [read('::before'), read('::after')];
    if (found.some(Boolean)) {
      // The generated text's host can carry the gap instead. Ordinary inline margins do not split a word.
      const style = getComputedStyle(e);
      if (parseFloat(style.marginInlineStart) > 0) found[0] = ` ${found[0]}`;
      if (parseFloat(style.marginInlineEnd) > 0) found[1] += ' ';
    }
    generated.set(e, found);
    return found;
  };
  const generatedTrees = new WeakMap();
  const hasGenerated = e => {
    if (generatedTrees.has(e)) return generatedTrees.get(e);
    const found = !SKIP.has(e.tagName) && (visible(e) || getComputedStyle(e).display === 'contents') &&
      (generatedOf(e).some(Boolean) || [...e.children].some(hasGenerated));
    generatedTrees.set(e, found);
    return found;
  };
  const rendered = new WeakMap();
  const renderedOf = e => {
    if (rendered.has(e)) return rendered.get(e);
    let text = e.innerText ?? e.textContent ?? '';
    if (!hasGenerated(e)) {
      rendered.set(e, text);
      return text;
    }
    let cursor = 0;
    const insertions = [];
    const visit = node => {
      if (node.nodeType === 3) {
        const shown = clean(node.textContent ?? '');
        const at = shown ? text.indexOf(shown, cursor) : -1;
        if (at >= 0) cursor = at + shown.length;
        return;
      }
      if (node.nodeType !== 1 || SKIP.has(node.tagName)) return;
      if (!visible(node) && getComputedStyle(node).display !== 'contents') return;
      if (node.matches(IN_PAGE) && noteReference(node)) return;
      const shown = clean(node.innerText ?? '');
      const at = shown ? text.indexOf(shown, cursor) : cursor;
      // Unchanged subtrees need no second walk when their containing card and their own blocks are both read.
      if (!hasGenerated(node)) {
        if (at >= 0) cursor = at + shown.length;
        return;
      }
      const [before, after] = generatedOf(node);
      if (before) insertions.push({ at: at < 0 ? cursor : at, value: before });
      for (const child of node.childNodes) visit(child);
      if (after) insertions.push({ at: cursor, value: after });
    };
    visit(e);
    for (const { at, value } of insertions.reverse()) text = text.slice(0, at) + value + text.slice(at);
    rendered.set(e, text);
    return text;
  };
  const textOf = e => titled(e, clean(dated(e, unnoted(e, renderedOf(e)))));
  // A host whose shadow tree lays out blocks is read as those blocks, not inside a sentence.
  const shadowBlocks = e =>
    !!e.shadowRoot && [...e.shadowRoot.children].some(c => !SKIP.has(c.tagName) && !hidden(c) && hasBlockFlow(c));
  // innerText stops at a shadow root, so an inline host lost its shadow text from its sentence, read later as a block
  // apart: `Price: <span>` holding `pre` in its shadow root read "Price: total", then "pre" (#1275). Inline content is
  // read through each host's shadow tree, a slot as what it shows, and the host is marked so its shadow root is not
  // read as text again.
  const composedHosts = new WeakSet();
  // `hosts`, when given, collects each host read through, for a caller whose text is read as the host's own.
  const composedOf = (node, hosts) => {
    if (node.nodeType === 3) return node.textContent;
    if (node.nodeType !== 1 || SKIP.has(node.tagName)) return '';
    if (!visible(node) && getComputedStyle(node).display !== 'contents') return '';
    const assigned = node.localName === 'slot' ? node.assignedNodes({ flatten: true }) : [];
    const composes = node.shadowRoot
      ? !shadowBlocks(node)
      : assigned.length || [...node.querySelectorAll('*')].some(e => e.shadowRoot && !shadowBlocks(e));
    if (!composes) return renderedOf(node);
    if (node.shadowRoot) hosts?.add(node);
    const [before, after] = generatedOf(node);
    const children = node.shadowRoot?.childNodes ?? (assigned.length ? assigned : node.childNodes);
    // innerText's line and block boundaries hold only within one element, so a composed read puts them back between
    // its parts: a break is a line and a block child is a line of its own.
    let composed = before;
    for (const child of children) {
      const text = composedOf(child, hosts);
      if (child.tagName === 'BR') composed += '\n';
      else if (child.nodeType === 1 && isBlock(child)) composed += `${composed.endsWith('\n') ? '' : '\n'}${text}\n`;
      else composed += text;
    }
    return composed + after;
  };
  const composedText = (e, hosts) => titled(e, clean(dated(e, unnoted(e, composedOf(e, hosts)))));
  const isBlock = e => {
    const display = getComputedStyle(e).display;
    return !(display.startsWith('inline') || display === 'contents') || e.tagName === 'BR';
  };
  // An inline custom element can wrap an entire page of blocks. Reading its innerText as inline prose loses
  // every record and heading inside it, so the walk must reach its rendered block descendants too.
  const blockFlows = new WeakMap();
  const hasBlockFlow = e => {
    if (blockFlows.has(e)) return blockFlows.get(e);
    const block = isBlock(e) || [...e.children].some(
      child => child.tagName !== 'BR' && !SKIP.has(child.tagName) && !hidden(child) && hasBlockFlow(child),
    );
    blockFlows.set(e, block);
    return block;
  };
  const hrefOf = a => {
    const u = new URL(a.href, location.href);
    return u.origin === location.origin ? u.pathname + u.search : u.href;
  };
  // A link's text reads as one with the words around it and says nothing of where it leads: a product name linked
  // inside its list item was taken with the item's price as the name, and asked for a description's hyperlinks, a run
  // had their texts and no address to give. Each link is kept with its block as its text and address, which code
  // places in the block's text. A footnote reference is no part of the text it marks, and a script link leads nowhere.
  const readableLink = a => typeof a.href === 'string' && !a.href.startsWith('javascript:') && !(a.matches(IN_PAGE) && noteReference(a));
  // A host read through its shadow tree in a sentence owns that tree's links too, which querySelectorAll does not reach.
  // They are listed in the order the text shows them, which locates each after the one before it.
  const anchorsIn = node => {
    if (node.nodeType !== 1) return [];
    const assigned = node.localName === 'slot' ? node.assignedNodes({ flatten: true }) : [];
    const children = composedHosts.has(node) ? node.shadowRoot.childNodes : assigned.length ? assigned : node.childNodes;
    return [...(node.matches('a[href]') ? [node] : []), ...[...children].flatMap(anchorsIn)];
  };
  const linksIn = elements =>
    elements
      .flatMap(anchorsIn)
      // An SVG link's `href` is an animated value, not an address.
      .filter(readableLink)
      .map(a => ({ text: composedText(a), href: a.href }))
      .filter(link => link.text);
  const controlOf = nodes => {
    let found = null;
    for (const node of nodes) {
      if (!clean(node.nodeType === 3 ? node.textContent : (node.innerText ?? node.textContent ?? ''))) continue;
      let host = node.nodeType === 1 ? node : node.parentElement;
      while (host && !registry.hoverContexts?.has(host)) host = host.parentElement;
      if (!host?.isConnected || !host.matches(':hover')) return null;
      const binding = registry.hoverContexts.get(host);
      const siblings = [...(host.parentNode?.children || [])];
      const labelAttributes = [host.getAttribute('role'), host.getAttribute('aria-label'),
        host.getAttribute('title'), host.querySelector('img[alt]')?.getAttribute('alt') || null];
      if (host.innerText !== binding.text ||
          labelAttributes.some((value, index) => value !== binding.labelAttributes[index])) return null;
      // A reordered or replaced sibling set invalidates the observed ordinal before the quote is taken.
      if (host.parentNode !== binding.parent || siblings.length !== binding.siblings.length ||
          siblings.some((sibling, index) => sibling !== binding.siblings[index])) return null;
      if (found && found !== host) return null;
      found = host;
    }
    return found ? registry.hoverContexts.get(found).control : null;
  };
  // Whether any of a block's nodes is drawn inside the viewport, by the test the observation applies to its text. A
  // node in a frame is measured in the frame's own coordinates, so it counts as shown rather than being placed wrongly.
  const shownNow = nodes =>
    nodes.some(node => {
      const element = node.nodeType === 1 ? node : node.parentElement;
      if (!element) return false;
      if (element.ownerDocument !== document) return true;
      const r = element.getBoundingClientRect();
      return r.width > 0 && r.height > 0 && r.bottom > 0 && r.top < innerHeight && r.right > 0 && r.left < innerWidth;
    });
  const linkTitles = new WeakSet();
  const push = (kind, text, extra = {}, nodes = []) => {
    if (!text) return;
    const first = nodes[0];
    const link = (first?.nodeType === 1 ? first : first?.parentElement)?.closest('a[href]');
    // A link can wrap a table or a list. Its destination belongs to each block, without flattening their records.
    const inherited = link && readableLink(link) && nodes.every(node => node !== link && link.contains(node));
    const title = inherited && !linkTitles.has(link) ? clean(link.getAttribute('title') || '') : '';
    if (title && title !== shownOf(link)) {
      text = `${text}${advise(`(title: ${title})`)}`;
      linkTitles.add(link);
    }
    const { hosts = hostsOf(nodes), at = first, ...rest } = extra;
    const { text: shown, advice } = unmark(text);
    text = shown;
    const between = kind === 'observation' && at ? betweenOf(at) : null;
    if (kind !== 'observation') reading.push(blocks.length);
    blocks.push({
      kind, text, heading_path: [...path], frame_path: framePath, source_path: sourcePath,
      control_context: controlOf(nodes), ...itemPlace(at), ...itemPath(at), ...(shownNow(nodes) ? { in_viewport: true } : {}), ...rest, ...(hosts.length ? { held: hosts.map(hold) } : {}),
      ...(inherited ? { href: hrefOf(link), links: [{ text, href: link.href }, ...(extra.links ?? [])] } : {}),
      ...(advice.length ? { advice } : {}),
      ...(between ? { between } : {}),
    });
  };
  // An observation is written after the page's text, with no heading, so its element is placed between the blocks
  // read just before and after it: an addon page's header thumbnail read as a gallery's image, and nothing said it sat
  // by the sign-up link rather than in the empty gallery (#1764). Its place is set where the walk first reads the element
  // itself, in the order the page renders (a shadow root's content, a slot's assigned nodes), against the one sequence
  // of the page's blocks: taken from DOM order, from the nearest ancestor the walk reached or from a count kept per
  // shadow tree, an image drawn between two slots, inside an inline label or in an inline shadow root sat before the
  // text it follows or after the page. `count` blocks are read before the element, and `own` leaves out the block
  // that is its own (a table row's).
  const reached = new WeakMap();
  const consumed = new WeakSet();
  const reach = node => {
    if (!reached.has(node)) reached.set(node, { count: reading.length });
  };
  // Places each element in `nodes` and under them, in the order the block numbered `index` reads them: one after text
  // the block writes goes after the block, when it is `written`, any other before it. `seen` says whether the block
  // wrote text before the first node.
  function placeIn(nodes, index, written, seen = false, own = false) {
    const visit = node => {
      if (node.nodeType === 3) {
        seen ||= !!clean(node.textContent ?? '');
        return;
      }
      if (node.nodeType !== 1 || SKIP.has(node.tagName)) return;
      if (!reached.has(node)) reached.set(node, { count: seen && written && !own ? index + 1 : index, own });
      // Hidden text is not written, so it places nothing after it; once text is seen, only the places are left to set.
      const generated = seen ? ['', ''] : generatedOf(node);
      if (!seen && !visible(node) && getComputedStyle(node).display !== 'contents') return;
      seen ||= !!clean(generated[0]);
      const assigned = node.localName === 'slot' ? node.assignedNodes({ flatten: true }) : [];
      for (const child of node.shadowRoot?.childNodes ?? (assigned.length ? assigned : node.childNodes)) visit(child);
      seen ||= !!clean(generated[1]);
    };
    for (const node of nodes) {
      if (consumed.has(node)) continue;
      consumed.add(node);
      visit(node);
    }
  }
  // A block read whole from one element places that element and all it holds. A block of a container's generated text
  // places nothing: the walk still reads what the container holds, and placed with its `::before` text, an image after
  // an inline "Sign up" further in sat before the first heading.
  const pushWhole = (kind, text, extra, el) => {
    placeIn([el], reading.length, !!text);
    push(kind, text, extra, [el]);
  };
  function betweenOf(at) {
    const place = reached.get(at);
    if (!place) return null;
    const before = reading[place.count - 1] ?? null;
    const following = reading[place.own ? place.count + 1 : place.count] ?? null;
    return before === null && following === null ? null : [before, following];
  }

  // A cell can say what it says with an image or an icon alone: a flag marking the winner, a tick for "yes".
  // Its text is then empty and the table reads as if the cell were blank, so name what is drawn there: the
  // image's alt text or label, or failing that the icon font's class, which is how those fonts name a glyph.
  const ICON_CLASS =
    /^(?:icon-tabler|tabler-icon|lucide|glyphicon|fa|fas|far|bi|mdi|icon|ti|la|ri|ion|feather)-([a-z][a-z0-9-]*)$/;
  // Sizes, weights and effects share an icon library's prefix without naming a glyph, as does the library itself.
  const ICON_STYLE =
    /^(?:icon|tabler|solid|regular|light|thin|duotone|brands|xs|sm|lg|xl|\d+x|fw|spin|pulse|border|inverse|stack.*|pull-.*|rotate-.*|flip-.*)$/;
  const iconOf = e => {
    for (const token of e.classList) {
      const glyph = ICON_CLASS.exec(token);
      if (glyph && !ICON_STYLE.test(glyph[1])) return `[${glyph[1].replace(/-/g, ' ')} icon]`;
    }
    return '';
  };
  const drawn = c => {
    for (const e of c.querySelectorAll('img,svg,i,span,[role="img"]')) {
      if (hidden(e)) continue;
      const named =
        e.getAttribute('alt') ||
        e.getAttribute('aria-label') ||
        e.getAttribute('title') ||
        e.querySelector?.(':scope > title')?.textContent;
      if (named?.trim()) return `[${clean(named)}]`;
      const icon = iconOf(e);
      if (icon) return icon;
    }
    return '';
  };
  const cellText = c => composedText(c, composedHosts) || drawn(c);

  // What a form holds is in its controls' values, which no text node carries: a task that asked for dates to be
  // chosen was refused as unanswered because "the dates chosen" had nothing to quote. A filled control reads as
  // "Label: value" after the text around it. Password and agent-typed secret values never leave the page.
  const CONTROLS = new Set(['INPUT', 'SELECT', 'TEXTAREA']);
  // WAI-ARIA 1.2 marks these roles' children presentational, and HTML lets a button hold phrasing content only.
  const ONE_LABEL = `button,${roleSelector(['button', 'tab', 'option', 'radio', 'checkbox', 'switch', 'menuitemradio', 'menuitemcheckbox'])}`;
  const UNFILLED = new Set(['hidden', 'password', 'checkbox', 'radio', 'button', 'submit', 'reset', 'image', 'file']);
  const nameOf = (e, seen = new Set()) => {
    if (!e || seen.has(e)) return '';
    seen.add(e);
    const root = e.getRootNode?.() ?? document;
    const byId = id => (root.getElementById ? root : document).getElementById(id);
    const referenced = (e.getAttribute('aria-labelledby') || '')
      .split(/\s+/)
      .filter(Boolean)
      .map(id => nameOf(byId(id), seen))
      .filter(Boolean)
      .join(' ');
    return clean(
      referenced ||
        e.getAttribute('aria-label') ||
        [...(e.labels || [])]
          .map(l => nameOf(l, seen))
          .filter(Boolean)
          .join(' ') ||
        (CONTROLS.has(e.tagName)
          ? ''
          : [...e.childNodes]
              .map(n =>
                n.nodeType === 3
                  ? n.textContent
                  : n.nodeType === 1 && !SKIP.has(n.tagName) && !CONTROLS.has(n.tagName)
                    ? nameOf(n, seen)
                    : '',
              )
              .join(' ')) ||
        e.getAttribute('title') ||
        e.getAttribute('placeholder') ||
        e.getAttribute('name') ||
        '',
    );
  };
  // designMode makes every element editable, so the body is the host there, as a contenteditable body is.
  const isHost = e =>
    !CONTROLS.has(e.tagName) && e.isContentEditable &&
    (e.ownerDocument.designMode === 'on' ? e === e.ownerDocument.body : !e.parentElement?.isContentEditable);
  const fieldValue = e => {
    if (e.tagName === 'SELECT') return [...e.selectedOptions].map(o => clean(o.label || o.text)).join(', ');
    if (UNFILLED.has(e.type) || e.dataset?.fastbrowseSecret === '1') return '';
    return clean(e.value ?? '');
  };
  // What a field holds is reported with it, in the capture's list of held values: the control as the observation names
  // it, and its value as the page holds it, before the whitespace collapse. A step that typed into a control is told
  // from a read of it by that identity, never by the words.
  const heldValue = e => (CONTROLS.has(e.tagName) ? e.value : (e.innerText ?? ''));
  const held = [];
  const heldAt = new Map();
  const hold = e => {
    if (!heldAt.has(e)) heldAt.set(e, held.push({ element: String(identity(e)), value: heldValue(e) }) - 1);
    return heldAt.get(e);
  };
  // "Name: state", without doubling the colon a label such as "Customer name:" already ends in. The name itself is
  // left as the page wrote it: a secret it echoes is masked by its exact text.
  const labelled = (name, state) => `${name}${/[:\uFF1A]$/.test(name) ? '' : ':'} ${state}`;
  const fields = el =>
    (CONTROLS.has(el.tagName) ? [el] : [...el.querySelectorAll('input,select,textarea')])
      .filter(visible)
      .map(e => [e, nameOf(e), fieldValue(e)])
      .filter(([, , value]) => value)
      .map(([e, name, value]) => ({
        text: name ? labelled(name, value) : value,
        // Code wrote this line from the control's state: no page text reads as it, so no link can point at it.
        from_control: true,
        control_context: { role: e.tagName.toLowerCase(), label: name || '', context: null },
        ...(e.tagName === 'SELECT' ? {} : { hosts: [e] }),
        // The control sits in its own list item, which the block of its value stands in.
        at: e,
      }));
  // Which option is chosen is element state no text node carries, and a page often shows what follows from it in
  // place: a checkout re-rendered one order total per shipping method, and the read could not say which method the
  // total it quoted was for. It is written where the choice stands, so a quote of it is one the driver can make: a
  // bare "Medium" label reads the same with nothing selected. The group's own name says what was chosen from.
  const CHOICES = `input[type="radio"],input[type="checkbox"],${roleSelector(CONTROL_ROLES[1])}`;
  // The group's accessible name, and the elements it was read from.
  const groupOf = e => {
    const group = e.parentElement?.closest('fieldset,[role="radiogroup"],[role="group"]');
    if (!group) return { name: '', nodes: [] };
    const root = group.getRootNode();
    const referenced = (group.getAttribute('aria-labelledby') || '')
      .split(/\s+/)
      .map(id => id && root.getElementById?.(id))
      .filter(Boolean);
    const labelledBy = clean(referenced.map(n => n.innerText ?? '').join(' '));
    if (labelledBy) return { name: labelledBy, nodes: referenced };
    const label = clean(group.getAttribute('aria-label') || '');
    const legend = !label && group.tagName === 'FIELDSET' && group.querySelector(':scope > legend');
    return legend ? { name: clean(legend.innerText ?? ''), nodes: [legend] } : { name: label, nodes: [] };
  };
  const told = new WeakSet();
  // The line that states a selected choice; null for one not selected, not shown, unnamed or already written.
  const choiceLine = e => {
    const native = e.tagName === 'INPUT';
    if (told.has(e) || !(native ? e.checked : e.getAttribute('aria-checked') === 'true')) return null;
    // A widget that wraps its own native input is one choice, which the widget states.
    const widget = native && e.parentElement?.closest(roleSelector(CONTROL_ROLES[1]));
    if (widget && (told.has(widget) || choiceLine(widget))) return null;
    const labels = [...(e.labels || [])];
    // A choice a kit hides is shown by its label, so either being visible counts, and it stands where that is.
    const at = visible(e) ? e : labels.find(visible);
    if (!at) return null;
    const naming = new Set();
    const name = nameOf(e, naming);
    if (!name) return null;
    const group = groupOf(e);
    const text = labelled(name, 'checked');
    return {
      element: e,
      text: group.name ? labelled(group.name, text) : text,
      nodes: [at, ...labels],
      extra: {
        from_control: true,
        control_context: { role: native ? e.type : e.getAttribute('role'), label: name, context: group.name || null },
        // A name read from an editing host is one the run may have typed.
        hosts: hostsOf([...naming, ...group.nodes]),
        at,
      },
    };
  };
  const pushChoice = e => {
    const line = choiceLine(e);
    if (!line) return;
    told.add(line.element);
    push('paragraph', line.text, line.extra, line.nodes);
  };
  // The choices in `root`, shadow trees included, and those a label in it stands for: the label apart from the input
  // a kit hides is where that choice is read.
  const choicesIn = root => [
    ...new Set([
      ...(root.matches?.(CHOICES) ? [root] : []),
      ...flatAll(root, CHOICES),
      ...[root, ...flatAll(root, 'label')]
        .map(n => n.tagName === 'LABEL' && n.control)
        .filter(control => control && control.matches(CHOICES)),
    ]),
  ];
  const pushFields = root => {
    for (const { text, ...control } of fields(root)) push('paragraph', text, control);
    for (const e of choicesIn(root)) pushChoice(e);
  };
  // The editing hosts a block holds or sits in: its text is read in place, as on any page, and the block carries each
  // host's identity and value, so a quote from it is told as possibly typed. A host the capture would not show holds
  // nothing the block reads, so it is not one of them.
  const hostsOf = nodes => {
    const found = new Set();
    for (const node of nodes) {
      const e = node.nodeType === 1 ? node : node.parentElement;
      if (!e) continue;
      for (let p = e.closest('[contenteditable]'); p; p = p.parentElement?.closest('[contenteditable]')) {
        if (isHost(p)) found.add(p);
      }
      for (const h of e.querySelectorAll('[contenteditable]')) if (isHost(h)) found.add(h);
      if (isHost(e.ownerDocument.body)) found.add(e.ownerDocument.body);
    }
    return [...found].filter(visible);
  };

  const renderTable = table => {
    // A table filter hides what it excludes with `hidden`, display or visibility (`collapse` is the one CSS made
    // for rows), and a column toggle hides cells; read as rows, a filtered table answered from rows not shown.
    // Visibility inherits, so the row's own style covers a collapsed section; display does not, so its section
    // is checked too. A cell hidden by visibility still holds its column, so it stays, blank, and the cells
    // after it keep their headers.
    const rows = [
      ...table.querySelectorAll(':scope > tr, :scope > thead > tr, :scope > tbody > tr, :scope > tfoot > tr'),
    ]
      .filter(row => !hidden(row) && getComputedStyle(row).visibility === 'visible' && !hidden(row.parentElement))
      .map(row => ({ row, cells: [...row.querySelectorAll(':scope > th, :scope > td')].filter(c => !hidden(c)) }))
      .filter(({ cells }) => cells.length);
    if (!rows.length) return [];
    let headers = rows.filter(({ row }) => row.parentElement.tagName === 'THEAD');
    if (!headers.length && rows[0].cells.every(c => c.tagName === 'TH')) headers = [rows[0]];
    const line = ({ cells }) => '| ' + cells.map(c => cellText(c).replace(/\|/g, '\\|')).join(' | ') + ' |';
    const divider = headers.length ? '| ' + headers[0].cells.map(() => '---').join(' | ') + ' |' : '';
    // A row block is its text with the links of the rows it writes, in the order it writes them.
    // A block's row is the last it writes, the one it reads; the headers it repeats are not its own.
    const of = (written, headed) => ({
      row: written.at(-1)?.row,
      text: [...(headed ? [...headers.map(line), divider] : []), ...written.map(line)].join('\n'),
      links: linksIn([...(headed ? headers : []), ...written].flatMap(row => row.cells)),
      hosts: hostsOf([...(headed ? headers : []), ...written].flatMap(row => row.cells)),
    });
    // Headerless comparison rows need leading cells for identity and separate source spans for counting.
    if (!headers.length) return rows.map((row, index) => of(index ? [rows[0], row] : [row], false));
    const data = rows.filter(row => !headers.includes(row));
    return data.length ? data.map(row => of([row], true)) : [of([], true)];
  };

  // Whether every word of `nodes` is set heavier than the text around the element that holds them: a line in bold of
  // its own, which titles a section on pages that write no heading element. Compared with its surroundings, so no
  // weight or size has to be picked, and text in a region that is bold throughout is not set apart.
  function setApart(nodes, holder) {
    const around = flatParent(holder);
    if (around?.nodeType !== 1) return false;
    const weight = e => Number(e.ownerDocument.defaultView.getComputedStyle(e).fontWeight);
    const base = weight(around);
    let words = false;
    const heavy = node => {
      if (node.nodeType === 3) {
        if (!node.textContent.trim()) return true;
        words = true;
        return weight(flatParent(node)) > base;
      }
      if (node.nodeType !== 1 || SKIP.has(node.tagName) || hidden(node)) return true;
      return [...(node.shadowRoot ?? node).childNodes].every(heavy);
    };
    return nodes.every(heavy) && words;
  }

  function flush(run, before, after, container) {
    if (!run.length) {
      const text = clean(before + after);
      if (text) push('paragraph', text, {}, [container]);
      return;
    }
    const elements = run.filter(n => n.nodeType === 1);
    const owner = run[0].parentNode;
    const whole = owner?.nodeType === 1 && owner.hasAttribute('title') && [...owner.childNodes].every(node =>
      run.includes(node) || (node.nodeType !== 1 && node.nodeType !== 3) ||
      (node.nodeType === 1 && !FRAMES.has(node.tagName) && (hidden(node) || SKIP.has(node.tagName))),
    );
    // A titled owner is read composed, like any run: read by innerText, an inline shadow label in it was left out of its
    // block and read apart, after the page.
    const pieces = run.map(n => (n.nodeType === 3 ? n.textContent : titled(n, dated(n, unnoted(n, composedOf(n, composedHosts))))));
    let text = whole ? composedText(owner, composedHosts) : clean(before + pieces.join('') + after);
    // A host's own text read in its shadow root is a block apart from its row, which may have read it without it.
    // A frame's nodes come from another realm, so the root is told by its node type rather than `instanceof`.
    const host = run[0].parentNode?.nodeType === 11 ? run[0].parentNode.host : null;
    const stamp = host ? stampOf(host) : '';
    if (text && stamp && !text.includes(stamp)) text = `${text} (${stamp})`;
    const onlyLink =
      elements.length === 1 && elements[0].tagName === 'A' && elements[0].href && composedText(elements[0]) === text;
    const links = linksIn(elements);
    // The run's elements are placed by the text this flush writes before each, which reading the run apart from it
    // could not tell: that read marked shadow hosts as read before a titled owner was read without them.
    let seen = !!clean(before);
    run.forEach((node, i) => {
      placeIn([node], reading.length, !!text, seen);
      seen ||= !!clean(pieces[i]);
    });
    if (onlyLink) push('link', text, { href: hrefOf(elements[0]), links }, run);
    else push('paragraph', text, { links, ...(setApart(run, owner) ? { bold: true } : {}) }, run);
    for (const e of elements) pushFields(e);
    run.length = 0;
  }

  function leaf(el) {
    return ![...el.children].some(c => !SKIP.has(c.tagName) && !hidden(c) && isBlock(c));
  }
  // A list item read as one block: a leaf holding no other item, whose text would otherwise take the outer item's place.
  const wholeItem = el => el.tagName === 'LI' && leaf(el) && !holdsPlaced(el);

  // The runs of a parent's children, keyed once per parent: a card's run is its tag and the one class set it adds
  // state classes to (the current release among the rest). A set two or more siblings carry is its own
  // run. A card whose set is carried once joins the largest such set of its tag inside its own, when no other set of
  // that size does; otherwise it keeps its own set. Only a set two or more siblings carry counts: a set one card carries is not a run to add state to, and a card type that contains it is not a state
  // of it. A classless set counts only for an LI or ARTICLE, the tags `repeated` accepts without classes.
  const runsOfParent = new WeakMap();
  function runsOf(parent) {
    let runs = runsOfParent.get(parent);
    if (runs) return runs;
    const sets = [...parent.children].map(card => ({ card, tag: card.tagName, classes: [...card.classList].sort() }));
    const held = new Map();
    for (const set of sets) {
      const entry = held.get(`${set.tag} ${set.classes.join(' ')}`);
      if (entry) entry.count++;
      else held.set(`${set.tag} ${set.classes.join(' ')}`, { ...set, count: 1 });
    }
    const established = [...held.values()].filter(set => set.count >= 2);
    runs = { keyOf: new Map(), cardsOf: new Map() };
    for (const { card, tag, classes } of sets) {
      const inside = established.filter(
        other => other.tag === tag && (other.classes.length || tag === 'LI' || tag === 'ARTICLE') && other.classes.length < classes.length && other.classes.every(token => classes.includes(token)),
      );
      const most = Math.max(...inside.map(other => other.classes.length));
      const largest = inside.filter(other => other.classes.length === most);
      const own = held.get(`${tag} ${classes.join(' ')}`).count >= 2;
      const key = `${tag} ${(!own && largest.length === 1 ? largest[0].classes : classes).join(' ')}`;
      runs.keyOf.set(card, key);
      if (!runs.cardsOf.has(key)) runs.cardsOf.set(key, []);
      runs.cardsOf.get(key).push(card);
    }
    runsOfParent.set(parent, runs);
    return runs;
  }

  // Whether an item is of a kind (its tag and run's classes) that a list like its own holds three or more of. A page can
  // split one result set into lists: a flight search listed two "Top flights" above 33 "Other flights", the pair was
  // read line by line, a minimum over the records never saw the $489 fare in it, and the run answered $743. The
  // evidence is the page's own markup: it declares both containers lists and the card an item, and builds both lists
  // alike. Classes alone are no evidence, on the card or on its container too: utility classes repeat across unrelated
  // parts, and a lone section styled like three footer columns lost its heading inside one record. An item can add
  // state classes to its run's, as in `runsOf`: the one highlighted result is still a result. A classless run is left
  // out, since every plain list item is of its kind. Kept per root and kind of list, so each is searched for once.
  const kindOf = e => `${e.tagName} ${e.getAttribute('role') ?? ''} ${[...e.classList].sort().join(' ')}`;
  const longRuns = new WeakMap();
  function listedElsewhere(el) {
    const list = el.parentElement;
    if (!el.matches(ITEM) || !list?.matches(LIST)) return false;
    const root = el.getRootNode();
    if (!longRuns.has(root)) longRuns.set(root, new Map());
    const known = longRuns.get(root);
    const kind = kindOf(list);
    if (!known.has(kind)) {
      const alike = [...root.querySelectorAll(LIST)].filter(other => kindOf(other) === kind);
      known.set(kind, alike.flatMap(other => [...runsOf(other).cardsOf])
        .filter(([, cards]) => cards.length >= 3)
        .map(([key]) => key.split(' ').filter(Boolean))
        .filter(([, ...classes]) => classes.length));
    }
    return known.get(kind).some(([tag, ...classes]) => tag === el.tagName && classes.every(c => el.classList.contains(c)));
  }

  // A classless div repeated three times is usually page layout; a record is a styled unit or a semantic item.
  function repeated(el) {
    if (!el.classList.length && el.tagName !== 'ARTICLE' && el.tagName !== 'LI') return false;
    const runs = el.parentNode ? runsOf(el.parentNode) : null;
    const siblings = runs?.cardsOf.get(runs.keyOf.get(el)) ?? [];
    if (siblings.length >= 3 || listedElsewhere(el)) return true;
    // Linked cards can sit inside an unlabelled list wrapper, so distinct destinations establish the pair.
    if (siblings.length === 2 && el.tagName === 'A' && siblings.every(sibling => sibling.hasAttribute('href'))) {
      return new Set(siblings.map(sibling => sibling.href)).size === siblings.length;
    }
    // A styled pair can be a two-column layout, so require a heading outside both items to name their group.
    const section = el.parentElement;
    return (
      siblings.length === 2 &&
      [...(section?.querySelectorAll('h1,h2,h3,h4,h5,h6') ?? [])].some(heading => siblings.every(sibling => !sibling.contains(heading)))
    );
  }

  // A record can state a value only by drawing it: a row of identical icons a class colours has no text, and a capture
  // of the text reads every record as alike. The page's own label or class names it, verbatim, for the reader to judge,
  // with what code knows of it: it shows no text. Named alone, an open replies region with nothing in it read as a
  // label, and "the author has not replied" citing that comment was judged unsupported (#992).
  const LEAVES_OF_THEIR_OWN = 'a,button,img,input,select,textarea,svg';
  function drawnFacts(descendants) {
    const facts = [];
    for (const e of descendants) {
      if (!e.children.length || hidden(e) || textOf(e)) continue;
      if (e.matches(LEAVES_OF_THEIR_OWN) || e.querySelector(LEAVES_OF_THEIR_OWN)) continue;
      if (descendants.includes(e.parentElement) && !textOf(e.parentElement)) continue;
      const name = e.getAttribute('aria-label') || e.getAttribute('title') || [...e.classList].join(' ');
      if (clean(name)) facts.push(`[${clean(name)}: no text]`);
    }
    return facts;
  }

  const records = new WeakMap();
  function recordText(el) {
    if (records.has(el)) return records.get(el);
    records.set(el, null);
    if (!repeated(el) || el.shadowRoot || el.querySelector('table,iframe,frame')) return null;
    const descendants = [...el.querySelectorAll('*')];
    if (descendants.some(c => c.shadowRoot)) return null;
    if (!descendants.some(c => !SKIP.has(c.tagName) && !hidden(c) && isBlock(c))) return null;
    const text = [textOf(el), ...drawnFacts(descendants)].filter(Boolean).join(' ');
    if (!text) return null;
    // A repeated wrapper around another list is a group, so keep the inner records and items separately citable: read
    // whole, a card's list of variants gave none of them its place.
    if (descendants.some(c => c.matches(PLACED) || recordText(c) !== null)) return null;
    records.set(el, text);
    return text;
  }

  function walk(el) {
    const run = [];
    const generated = el.nodeType === 1 ? generatedOf(el) : el.host ? generatedOf(el.host) : ['', ''];
    let before = generated[0];
    // Descending preserves child blocks, but the owner's generated text still surrounds those blocks.
    const flushRun = last => {
      flush(run, before, last ? generated[1] : '', el);
      before = '';
    };
    const assigned = el.localName === 'slot' ? el.assignedNodes({ flatten: true }) : [];
    for (const node of assigned.length ? assigned : el.childNodes) {
      if (node.nodeType === 3) {
        run.push(node);
        continue;
      }
      if (node.nodeType !== 1 || hidden(node) || node.hasAttribute('data-fastbrowse-cursor')) continue;
      if (FRAMES.has(node.tagName)) {
        flushRun(false);
        reach(node);
        enter(node, path);
        continue;
      }
      if (SKIP.has(node.tagName)) continue;
      // A slot's assigned content is rendered in this shadow tree, not among the slot's DOM children.
      if (node.localName === 'slot' && node.assignedNodes({ flatten: true }).length) {
        flushRun(false);
        walk(node);
        continue;
      }
      // A host's generated text surrounds its shadow content, so read both together at the host's position. An inline
      // host is read so in its run.
      if (node.shadowRoot && generatedOf(node).some(Boolean) && (hasBlockFlow(node) || shadowBlocks(node))) {
        flushRun(false);
        enteredShadows.add(node);
        scope(node.shadowRoot, framePath, `${sourcePath}/shadow:${identity(node)}`, path);
        continue;
      }
      if (!node.matches('nav,[role="navigation"]') && !hasBlockFlow(node) && recordText(node) === null) {
        // An inline element holding items is read through, so no block joins two items' text: read in one run, an inner
        // list's first item took its outer item's place. A host holding them in its shadow tree is read there, in place.
        if (holdsPlaced(node)) {
          flushRun(false);
          if (node.shadowRoot) {
            enteredShadows.add(node);
            scope(node.shadowRoot, framePath, `${sourcePath}/shadow:${identity(node)}`, path);
          } else {
            walk(node);
          }
          continue;
        }
        // An inline item has no line break around it, yet it is one place of its list: its text is its own block.
        const inlineItem = node.matches(PLACED);
        if (inlineItem) flushRun(false);
        run.push(node);
        if (inlineItem) flushRun(false);
        continue;
      }
      flushRun(false);
      reach(node);
      block(node);
    }
    flushRun(true);
  }

  function endHeading(level) {
    while (headingLevels.length && headingLevels.at(-1) >= level) {
      headingLevels.pop();
      path.pop();
    }
  }

  // Where an item sits in its list: "the third link" is a place, which neither its text nor the page's text states.
  // A block inside an item (a card's link, an item's paragraph) is a part of that item, so it carries the place of the
  // nearest item around it. The page's own `aria-posinset` and `aria-setsize` say it where it declares them, as a
  // virtualised list must, and a size of -1 says the page does not know its count; otherwise it is the item's place
  // among the rendered items of its list.
  const LIST = 'ul,ol,menu,[role="list"]';
  const ITEM = 'li,[role="listitem"]';
  // What has a place of its own, which no block may share with another.
  const PLACED = `${ITEM},[aria-posinset]`;
  // The DOM's tree walks follow the light DOM: `closest` and `parentElement` end at a shadow root, `querySelectorAll`
  // does not enter one, and neither follows a slot. Where an item sits is where it renders, so it is read on the
  // flattened tree: a host's children are its shadow root's, a slot's are the nodes assigned to it (or its fallback
  // content), and a slotted node's parent is its slot. A card's shadow paragraph is then in the item around the card,
  // and slotted items belong to the list their slots render them in, in the slots' order.
  const flatParent = n => n.assignedSlot ?? n.parentElement ?? n.parentNode?.host ?? null;
  const flatChildren = n => {
    if (n.shadowRoot) return [...n.shadowRoot.childNodes];
    const assigned = n.localName === 'slot' ? n.assignedNodes({ flatten: true }) : [];
    return [...(assigned.length ? assigned : n.childNodes)];
  };
  const flatClosest = (n, selector) => {
    for (let at = n; at; at = flatParent(at)) if (at.nodeType === 1 && at.matches(selector)) return at;
    return null;
  };
  const flatAll = (root, selector) =>
    flatChildren(root).flatMap(n => (n.nodeType === 1 ? [...(n.matches(selector) ? [n] : []), ...flatAll(n, selector)] : []));
  const holdsPlaced = e => flatAll(e, PLACED).length > 0;
  const OWN_BLOCK = `${PLACED},h1,h2,h3,h4,h5,h6,table,iframe,frame,a[href]`;
  // An item's place, or null where it has none: a size of 0 is one the page says it does not know. Read once per item,
  // since every block inside an item, and inside the items nested in it, asks for it.
  const places = new Map();
  function placeOf(el) {
    if (places.has(el)) return places.get(el);
    const declared = Number.parseInt(el.getAttribute('aria-posinset'), 10);
    const unsized = el.getAttribute('aria-setsize')?.trim() === '-1';
    let position;
    let count;
    if (declared > 0) {
      position = declared;
      count = unsized ? 0 : Number.parseInt(el.getAttribute('aria-setsize'), 10) || 0;
    } else {
      // The items its nearest list owns, through any layout wrappers between them, but not those of a list nested in it.
      const list = flatClosest(flatParent(el), LIST);
      const siblings = list ? flatAll(list, ITEM).filter(c => {
        if (flatClosest(flatParent(c), LIST) !== list || hidden(c)) return false;
        if (visible(c)) return true;
        // The capture also reads display:contents items, which have children on screen but no box of their own.
        const style = getComputedStyle(c);
        if (!(style.display === 'contents' && style.visibility === 'visible')) return false;
        // A box-less item still renders only when no ancestor between it and its list is removed from the page.
        for (let a = flatParent(c); a && a !== list; a = flatParent(a)) if (hidden(a)) return false;
        return true;
      }) : [];
      position = siblings.indexOf(el) + 1;
      count = unsized ? 0 : siblings.length;
    }
    const place = position > 0 && (count === 0 || position <= count) ? { position, count } : null;
    places.set(el, place);
    return place;
  }
  // A quote's place is stated only where it tells the item apart: a list of one has no place to state, and a list of
  // unknown size no count.
  function itemPlace(node) {
    const el = node && flatClosest(node, PLACED);
    const place = el && placeOf(el);
    return place?.count > 1 ? { item_place: place } : {};
  }
  // Which item an element is, within this capture: places alone do not tell items apart, since the only items of two
  // one-item lists are both the first of one, and a page that puts each comment in a list of its own read as one
  // comment running on.
  const itemIds = new Map();
  const itemId = el => {
    if (!itemIds.has(el)) itemIds.set(el, String(itemIds.size));
    return itemIds.get(el);
  };
  // Every item a block sits inside, outermost first, lists of one included. Without them the page text ran a reply
  // into the comments around it: CurseForge's "Hide 1 Reply" was followed by the next top-level comment with nothing
  // to say the reply had ended, and a run counting the five newest comments skipped that one as the reply (#1763).
  function itemPath(node) {
    const path = [];
    for (let at = node && flatClosest(node, PLACED); at; at = flatClosest(flatParent(at), PLACED)) {
      const place = placeOf(at);
      if (place) path.unshift({ item: itemId(at), ...place });
    }
    return path.length ? { item_path: path } : {};
  }

  function block(el) {
    if (el.matches('nav,[role="navigation"]')) {
      // Navigation help headings describe their menu, not product facts in the following main content.
      const surrounding = [path, headingLevels];
      path = [...path];
      headingLevels = [...headingLevels];
      walk(el);
      [path, headingLevels] = surrounding;
      return;
    }
    const level = HEADINGS[el.tagName];
    if (level) {
      const text = textOf(el);
      endHeading(level);
      if (text) {
        pushWhole('heading', text, { links: linksIn([el]) }, el);
        path.push(text);
        headingLevels.push(level);
      }
      pushFields(el);
      return;
    }
    // A table or code block holding items is read through: read whole, each item in it would share the place of the
    // item around the block, and a nested list's items would lose their own.
    const atomic = (el.tagName === 'TABLE' || el.tagName === 'PRE') && !holdsPlaced(el);
    if (el.tagName === 'TABLE' && atomic) {
      // An element in a row takes that row's place, its own block left out: every row block is anchored on the table,
      // so an image in a later row was placed before the first.
      // Every row is placed before the first is written, since writing it places what the table holds.
      const rows = renderTable(el);
      // A row's choices are written right after it: after the whole table, "Enabled: checked" named no row.
      let index = reading.length;
      const chosen = rows.map(({ row }) => {
        const choices = row ? choicesIn(row).filter(choiceLine) : [];
        if (row) placeIn([row], index, true, false, true);
        index += 1 + choices.length;
        return choices;
      });
      placeIn([el], reading.length, rows.length > 0);
      rows.forEach(({ text, links, hosts }, i) => {
        push('table', text, { links, hosts }, [el]);
        chosen[i].forEach(pushChoice);
      });
      // A form laid out in a table: its cells render as text, which holds none of the controls' values.
      pushFields(el);
      return;
    }
    if (el.tagName === 'PRE' && atomic) return pushWhole('code', textOf(el), {}, el);
    const record = recordText(el);
    if (wholeItem(el) || record !== null) {
      // A card's heading still ends an earlier sibling's heading, even when the card is read without walking it.
      const heading = [...el.querySelectorAll('h1,h2,h3,h4,h5,h6')].find(visible);
      if (heading) endHeading(HEADINGS[heading.tagName]);
      const links = el.matches('a[href]') ? [el] : el.querySelectorAll('a[href]');
      pushWhole(
        el.tagName === 'LI' ? 'list_item' : 'record',
        record ?? textOf(el),
        {
          ...(links.length === 1 ? { href: hrefOf(links[0]) } : {}),
          links: linksIn([el]),
          // All an item the page repeats renders, its textless parts named: what it does not show, it does not show.
          // A comment is often an `li`, so its kind does not say this (#992).
          ...(record !== null ? { whole_record: true } : {}),
        },
        el,
      );
      pushFields(el);
      return;
    }
    if (CONTROLS.has(el.tagName)) {
      pushFields(el);
      return;
    }
    // A button and the ARIA roles whose children are presentational have one label, however its parts are laid out.
    // A sort tab's "Cheapest" and "from $476" read as two blocks: the value lost what it was the lowest of, Jev judged
    // it no stated minimum, and an answer over a list ranked otherwise went unchecked against it (#1789).
    // Pages nest more than a label in one all the same, and what has a block or a place of its own keeps it: a fare
    // option's repeated perks are records, a link has a destination, and a shadow tree of blocks is read as those.
    const apart = c => c.matches(OWN_BLOCK) || shadowBlocks(c) || recordText(c) !== null;
    if (el.matches(ONE_LABEL) && !shadowBlocks(el) && !flatAll(el, '*').some(apart)) {
      pushWhole('paragraph', composedText(el, composedHosts), { links: linksIn([el]) }, el);
      pushFields(el);
      return;
    }
    walk(el);
  }

  // A same-origin frame is read where it stands, under the headings above it: read after the whole page, an
  // embedded subscription form's heading followed the footer, and the reader, asked for the heading the
  // frame shows, answered with the page's heading over the frame instead.
  const FRAMES = new Set(['IFRAME', 'FRAME']);
  const entered = new WeakSet();
  const enteredShadows = new WeakSet();
  function enter(e, headings) {
    entered.add(e);
    // Reading a cross-origin frame's document can throw.
    let inner = null;
    let body = null;
    try {
      inner = e.contentDocument;
      body = inner?.body;
    } catch {}
    if (!body || !granted(inner)) {
      // A frame of no size shows nothing, as snapshot.js tells it.
      if (showsSomething(e)) unread.push(frameOrigin(e));
      return;
    }
    const child = `${framePath || 'root'}/${identity(e)}`;
    scope(body, child, child, headings);
  }

  // `text` false reads only what the root's elements observe: its text was read in a run around its host.
  function scope(root, frame, source, headings = [], text = true) {
    const previous = [path, headingLevels, framePath, sourcePath];
    path = [...headings];
    headingLevels = [];
    framePath = frame;
    sourcePath = source;
    if (text) walk(root);
    // The values of its controls were not read with the text, so they are read here.
    else pushFields(root);
    path = [...headings];
    headingLevels = [];
    for (const e of [...root.querySelectorAll(`input,select,textarea,button,${roleSelector(CONTROL_ROLES[0])}`)].filter(visible)) {
      // Placeholders suggest input; they do not label a value or prove an empty named field.
      if (CONTROLS.has(e.tagName) && !e.labels?.length && !e.hasAttribute('aria-label') && !e.hasAttribute('aria-labelledby')) continue;
      const name = nameOf(e) || clean(e.innerText ?? '');
      if (!name || e.dataset?.fastbrowseSecret === '1') continue;
      if (CONTROLS.has(e.tagName) && !UNFILLED.has(e.type) && !fieldValue(e)) push('observation', labelled(name, '[empty]'), { at: e });
      if (e.matches(':disabled,[aria-disabled="true"]')) push('observation', labelled(name, 'disabled'), { at: e });
      // The snapshot marks the same controls `no_pointer`; said here, an answer can quote it (#1954).
      else if ([e, ...(['checkbox', 'radio'].includes(e.type) ? e.labels : [])].flatMap(n => [n, ...n.querySelectorAll('*')]).every(n => getComputedStyle(n).pointerEvents === 'none'))
        push('observation', labelled(name, 'takes no clicks'), { at: e });
    }
    // A choice no block stands beside, such as one named by `aria-label` alone.
    for (const e of root.querySelectorAll(CHOICES)) pushChoice(e);
    // The text of the nearest enclosing element that has any, naming the row a textless link sits in, since its
    // observation is not read where the link stands. An empty image paragraph must not borrow another paragraph's text
    // from its enclosing article.
    const near = element => {
      let row = element.parentElement;
      while (row && row !== root && row.tagName !== 'P' && !clean(row.innerText ?? '')) row = row.parentElement;
      return row && row !== root ? textOf(row).replace(/\s+/g, ' ') || null : null;
    };
    // Images carry no innerText, so a text-only capture cannot distinguish their presence from absence. What it can
    // say is kept as data in the one line: a sentence that pixels are not described was cut as a span and quoted as a
    // fact, so a Street View run answered "Pixels are not described" 33 times over a task about what the view shows.
    // The line quotes the item the image sits in too: a gallery's captions were read as text and its image sources as
    // these lines with nothing joining them, so a caption paired with a source by position had no quote joining the
    // two (#929). The item is what this capture reads as one: a list item, a
    // record, or a figure, whose caption HTML defines as its content's. Any nearer ancestor with text would do for a
    // gallery, but an image placed in an article or beside a menu then quoted the whole article or the menu, once
    // per image, for an item it is not part of. A list item counts only when block() reads it as one, a leaf with no
    // item in it: one holding blocks is read as those blocks, and quoting it tied each of its images to every caption
    // inside. An image in no item quotes nothing.
    const isItem = e => wholeItem(e) || e.tagName === 'FIGURE' || recordText(e) !== null;
    const item = element => {
      let e = element.parentElement;
      while (e && e !== root && !isItem(e)) e = e.parentElement;
      if (!e || e === root) return null;
      return (recordText(e) ?? textOf(e)).replace(/\s+/g, ' ') || null;
    };
    for (const image of [...root.querySelectorAll('img')].filter(visible)) {
      // Loading changes without a page edit, so captures report presence rather than transient decode state.
      const metadata = { alt: image.getAttribute('alt') ?? null,
        src: imageSource(image.getAttribute('src') ?? image.getAttribute('srcset')), pixels_described: false,
        near: item(image) };
      push('observation', `Image element DOM metadata: ${JSON.stringify(metadata)}`, { at: image });
    }
    // A player's clock and whether it plays are element state, drawn by native controls the text never holds. Each
    // read records them, so two reads of a playing player are two citable times. Hidden players count: they can play.
    const seconds = value => (Number.isFinite(value) ? Math.round(value * 10) / 10 : null);
    for (const player of root.querySelectorAll('audio,video')) {
      let heading = null;
      for (const h of root.querySelectorAll('h1,h2,h3,h4,h5,h6')) {
        if (!(h.compareDocumentPosition(player) & Node.DOCUMENT_POSITION_FOLLOWING)) break;
        heading = textOf(h) || heading;
      }
      // Its children are fallback text for browsers without players, not its name.
      const named = player.hasAttribute('aria-label') || player.hasAttribute('aria-labelledby');
      const state = {
        label: (named ? nameOf(player) : clean(player.title || '')) || null,
        heading,
        paused: player.paused,
        ended: player.ended,
        muted: player.muted,
        elapsed_seconds: seconds(player.currentTime) ?? 0,
        duration_seconds: seconds(player.duration),
      };
      const kind = player.tagName === 'AUDIO' ? 'Audio' : 'Video';
      push('observation', `${kind} element state: ${JSON.stringify(state)}`, { at: player });
    }
    // A link drawn only as an icon has no text, so its destination, the one thing it says, was nowhere a reader
    // could quote: asked for a release's download URL beside an icon-only download link, a run read every other
    // field of the row and then clicked the link again and again looking for the address. The row's text names
    // which item the link belongs to, since the observation is not read where the link stands.
    for (const link of [...root.querySelectorAll('a[href]')].filter(visible)) {
      if (clean(link.innerText ?? '')) continue;
      // An icon button written as `href="#"` or a script URL runs code here and leads nowhere to report. A bare
      // `#` parses to an empty hash, so the raw attribute says it is a fragment link, not the parsed URL.
      let target;
      try {
        target = new URL(link.getAttribute('href'), location.href);
      } catch {
        // One malformed address must not cost the page its whole capture.
        continue;
      }
      const page = location.href.split('#')[0];
      const fragment = link.getAttribute('href').trim().startsWith('#') || (target.hash && target.href.split('#')[0] === page);
      if (target.protocol === 'javascript:' || fragment) continue;
      const metadata = { label: nameOf(link) || drawn(link) || null, href: imageSource(link.href), near: near(link) };
      push('observation', `Link element DOM metadata: ${JSON.stringify(metadata)}. The link has no text.`, { at: link });
    }
    if (root === document.body) {
      const doc = document.documentElement;
      push('observation', `Observed viewport: Horizontal overflow: ${doc.scrollWidth > doc.clientWidth ? 'yes' : 'no'}`);
    }
    for (const e of root.querySelectorAll('*')) {
      if (e.shadowRoot && !enteredShadows.has(e)) {
        enteredShadows.add(e);
        scope(e.shadowRoot, frame, `${source}/shadow:${identity(e)}`, [], !composedHosts.has(e));
      }
      // A frame the walk never reached (hidden, or inside a record or table read as one block) is still read.
      if (FRAMES.has(e.tagName) && !entered.has(e)) enter(e, []);
    }
    [path, headingLevels, framePath, sourcePath] = previous;
  }

  scope(document.body, null, '');
  // A JSON document is read by its structure, which its rendered blocks do not keep: Chrome shows the served text in
  // the body's first `pre`, so that text is sent with the document's type, and Rust reads it when both are JSON
  // (`fastbrowse_core::page::json`, whose `is_json` this check mirrors only to leave other pages' text unsent).
  const type = document.contentType.toLowerCase();
  const served = document.querySelector('body > pre');
  const json = type === 'application/json' || (type.startsWith('application/') && type.endsWith('+json'));
  // Advice also reaches headings, record names and link labels, read by the same text helpers; only a block's text
  // places it, so every other copy leaves without its marks.
  const result = {
    url: location.href,
    title: document.title,
    blocks,
    unread_frames: unread,
    content_type: document.contentType,
    document_key: String(performance.timeOrigin),
    held,
    ...(json && served ? { json_text: served.textContent } : {}),
  };
  // A deep copy without the marks, written without JSON: a page that adds `Array.prototype.toJSON` (MooTools 1.2) makes
  // JSON.stringify turn every array into one string, so `blocks` arrived as text and the whole capture failed to parse.
  const unmarked = value => {
    if (typeof value === 'string') return value.replace(/[\uFDD0\uFDD1]/g, '');
    if (Array.isArray(value)) return value.map(unmarked);
    if (value && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, unmarked(v)]));
    return value;
  };
  return unmarked(result);
})
