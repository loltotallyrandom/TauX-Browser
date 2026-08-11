const SKIP_TAGS = new Set(['script', 'style', 'noscript', 'nav', 'footer', 'head', 'svg', 'iframe']);
const BLOCK_TAGS = new Set(['p', 'div', 'section', 'article', 'main', 'li', 'br', 'tr', 'h1', 'h2', 'h3', 'h4', 'blockquote']);

export function renderPage(root) {
  const lines = [];
  const links = [];
  let buf = '';

  function flush() {
    const t = buf.replace(/\s+/g, ' ').trim();
    if (t) lines.push('  ' + t);
    buf = '';
  }

  function walk(node) {
    const tag = node.tagName?.toLowerCase();

    if (SKIP_TAGS.has(tag)) return;

    if (node.nodeType === 3) { // text node
      buf += node.text;
      return;
    }

    if (tag === 'a') {
      const href = node.getAttribute('href') ?? '';
      const text = node.text.replace(/\s+/g, ' ').trim();
      if (!text) return;
      const idx = links.length;
      const absHref = resolveHref(href);
      links.push({ href: absHref, text });
      buf += `[${text}](${idx})`;
      return;
    }

    if (tag?.match(/^h[1-4]$/)) {
      flush();
      lines.push('');
      const level = parseInt(tag[1]);
      const prefix = '─'.repeat(Math.max(1, 4 - level));
      buf = prefix + ' ';
      node.childNodes.forEach(walk);
      flush();
      lines.push('');
      return;
    }

    if (BLOCK_TAGS.has(tag)) {
      flush();
      node.childNodes.forEach(walk);
      flush();
      return;
    }

    node.childNodes.forEach(walk);
  }

  const body = root.querySelector('body') ?? root;
  walk(body);
  flush();

  // clean up blank line runs
  const cleaned = [];
  let lastBlank = false;
  for (const l of lines) {
    const blank = l.trim() === '';
    if (blank && lastBlank) continue;
    cleaned.push(l);
    lastBlank = blank;
  }

  return { lines: cleaned, links };
}

function resolveHref(href) {
  if (!href) return '';
  if (href.startsWith('http')) return href;
  if (href.startsWith('//')) return 'https:' + href;
  return href; // relative — caller can resolve if needed
}
