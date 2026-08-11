// ANSI helpers
const C = {
  reset:   '\x1b[0m',
  dim:     '\x1b[2m',
  bold:    '\x1b[1m',
  green:   '\x1b[32m',
  blue:    '\x1b[34m',
  cyan:    '\x1b[36m',
  yellow:  '\x1b[33m',
  white:   '\x1b[37m',
  bgGray:  '\x1b[48;5;235m',
  bgDark:  '\x1b[48;5;233m',
  clear:   '\x1b[2J\x1b[H',
};

const W = process.stdout.columns || 80;
const H = process.stdout.rows || 24;

function pad(str, len) {
  const visible = stripAnsi(str);
  return str + ' '.repeat(Math.max(0, len - visible.length));
}

function stripAnsi(str) {
  return str.replace(/\x1b\[[0-9;]*m/g, '');
}

function line(content = '', bg = '') {
  const visible = stripAnsi(content);
  const padded = content + ' '.repeat(Math.max(0, W - visible.length));
  process.stdout.write(bg + padded + C.reset + '\n');
}

export function drawUI(state, urlInput = null) {
  process.stdout.write(C.clear);

  const tab = state.tabs[state.activeTab];

  // ── tabs row ──
  let tabsRow = ' ';
  state.tabs.forEach((t, i) => {
    const label = t.title.slice(0, 16);
    if (i === state.activeTab) {
      tabsRow += C.bold + C.white + label + C.reset;
    } else {
      tabsRow += C.dim + label + C.reset;
    }
    if (i < state.tabs.length - 1) tabsRow += C.dim + ' | ' + C.reset;
  });
  tabsRow += C.dim + ' | +' + C.reset;
  line(tabsRow, C.bgDark);

  // ── url bar ──
  const displayUrl = urlInput !== null
    ? C.yellow + '> ' + urlInput + '█' + C.reset
    : C.dim + 'url: ' + C.reset + C.green + 'https://' + C.reset + (tab.url.replace(/^https?:\/\//, '') || '');
  line(' ' + displayUrl, C.bgGray);

  // ── divider ──
  process.stdout.write(C.dim + '─'.repeat(W) + C.reset + '\n');

  // ── page content ──
  const contentLines = H - 5; // tabs + url + divider + statusbar + 1 padding
  const lines = tab.content ?? [`  ${C.dim}loading...${C.reset}`];

  // highlight focused link
  const focusedIdx = state.focusedLink;
  const rendered = lines.map(l => {
    return l.replace(/\[(.+?)\]\((\d+)\)/g, (_, text, idx) => {
      const i = parseInt(idx);
      if (i === focusedIdx) return C.bgGray + C.cyan + C.bold + text + C.reset;
      return C.blue + text + C.reset;
    });
  });

  for (let i = 0; i < contentLines; i++) {
    const l = rendered[i] ?? '';
    line(l);
  }

  // ── status bar ──
  const left = C.dim + state.status + C.reset;
  const right = C.dim + 'g:url  t:new  w:close  tab:links  enter:go  q:quit' + C.reset;
  const rightLen = stripAnsi(right).length;
  const leftPart = ' ' + left;
  const gap = ' '.repeat(Math.max(1, W - stripAnsi(leftPart).length - rightLen - 1));
  process.stdout.write(C.bgDark + leftPart + gap + right + ' ' + C.reset + '\n');
}
