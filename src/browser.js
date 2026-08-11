import { parse } from 'node-html-parser';
import fetch from 'node-fetch';
import readline from 'readline';
import { renderPage } from './renderer.js';
import { drawUI } from './ui.js';

const state = {
  tabs: [{ url: 'https://example.com', title: 'example.com', content: null, links: [] }],
  activeTab: 0,
  focusedLink: -1,
  status: 'ready',
};

async function navigate(url) {
  if (!url.startsWith('http')) url = 'https://' + url;
  const tab = state.tabs[state.activeTab];
  tab.url = url;
  tab.title = new URL(url).hostname;
  state.status = 'loading...';
  drawUI(state);

  try {
    const res = await fetch(url, {
      headers: { 'User-Agent': 'termsurf/0.1' },
      redirect: 'follow',
    });
    const html = await res.text();
    const root = parse(html);
    const { lines, links } = renderPage(root);
    tab.content = lines;
    tab.links = links;
    tab.title = root.querySelector('title')?.text?.trim().slice(0, 20) ?? tab.title;
    state.status = `${res.status} OK`;
    state.focusedLink = -1;
  } catch (e) {
    tab.content = [`  error: ${e.message}`];
    tab.links = [];
    state.status = 'error';
  }

  drawUI(state);
}

function newTab(url = '') {
  state.tabs.push({ url, title: url || 'new tab', content: url ? null : ['  type a url and press enter'], links: [] });
  state.activeTab = state.tabs.length - 1;
  state.focusedLink = -1;
  drawUI(state);
  if (url) navigate(url);
}

function switchTab(i) {
  if (i >= 0 && i < state.tabs.length) {
    state.activeTab = i;
    state.focusedLink = -1;
    drawUI(state);
  }
}

function cycleLinks(dir = 1) {
  const tab = state.tabs[state.activeTab];
  if (!tab.links.length) return;
  state.focusedLink = (state.focusedLink + dir + tab.links.length) % tab.links.length;
  drawUI(state);
}

// --- input handling ---
readline.emitKeypressEvents(process.stdin);
if (process.stdin.isTTY) process.stdin.setRawMode(true);

let urlInput = '';
let inputMode = false;

process.stdin.on('keypress', async (str, key) => {
  if (key.ctrl && key.name === 'c') process.exit();

  if (inputMode) {
    if (key.name === 'return') {
      inputMode = false;
      const url = urlInput.trim();
      urlInput = '';
      if (url) await navigate(url);
      else drawUI(state);
    } else if (key.name === 'backspace') {
      urlInput = urlInput.slice(0, -1);
      drawUI(state, urlInput);
    } else if (str && !key.ctrl) {
      urlInput += str;
      drawUI(state, urlInput);
    }
    return;
  }

  // normal mode keybinds
  if (str === 'g') { inputMode = true; urlInput = ''; drawUI(state, ''); }
  else if (str === 't') newTab();
  else if (str === 'w') {
    if (state.tabs.length > 1) {
      state.tabs.splice(state.activeTab, 1);
      state.activeTab = Math.min(state.activeTab, state.tabs.length - 1);
      drawUI(state);
    }
  }
  else if (key.name === 'tab') cycleLinks(1);
  else if (key.shift && key.name === 'tab') cycleLinks(-1);
  else if (key.name === 'return') {
    const tab = state.tabs[state.activeTab];
    if (state.focusedLink >= 0 && tab.links[state.focusedLink]) {
      await navigate(tab.links[state.focusedLink].href);
    }
  }
  else if (str === '1') switchTab(0);
  else if (str === '2') switchTab(1);
  else if (str === '3') switchTab(2);
  else if (str === '4') switchTab(3);
  else if (str === 'q') process.exit();
});

// boot
await navigate('https://example.com');
