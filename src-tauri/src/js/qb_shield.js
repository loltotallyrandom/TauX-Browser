// Quark shield (page side). Injected at document start into every tab, main world.
//  1. Element hiding: rules come from the Rust engine over Tauri IPC (no filter data lives in the page).
//  2. YouTube: strip ad data out of the player response *before* the player reads it, instead of blocking
//     requests or hiding ad UI. Detection looks for ad slots that loaded but never played, so removing the
//     data is the quietest approach. YouTube changes this regularly; set window.__qbShieldDebug = true in
//     the console to see what is being touched.
(() => {
  'use strict';
  if (window.__qbShield) return;
  const proto = location.protocol, host = location.hostname;
  if ((proto !== 'http:' && proto !== 'https:') || host === 'localhost' || host === '127.0.0.1' || host.endsWith('.localhost')) return;
  try { Object.defineProperty(window, '__qbShield', { value: true }); } catch (_) { window.__qbShield = true; }

  const dbg = (...a) => { if (window.__qbShieldDebug) console.info('[quark-shield]', ...a); };

  // ---------------------------------------------------------------- IPC
  const ipc = () =>
    (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) ||
    (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke) || null;
  function call(cmd, args) {
    return new Promise((resolve, reject) => {
      let tries = 0;
      const go = () => {
        const inv = ipc();
        if (inv) { inv(cmd, args).then(resolve, reject); return; }
        if (++tries > 80) { reject(new Error('no ipc')); return; }
        setTimeout(go, 50);
      };
      go();
    });
  }

  // ---------------------------------------------------------------- element hiding (top frame only)
  function hide(selectors) {
    if (!selectors || !selectors.length) return;
    try {
      const sheet = new CSSStyleSheet();
      for (const s of selectors) {
        // An invalid selector throws here and is skipped, so one bad rule never takes the others down.
        try { sheet.insertRule(s + '{display:none!important}', sheet.cssRules.length); } catch (_) {}
      }
      document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
    } catch (_) {
      const st = document.createElement('style');
      st.textContent = selectors.map((s) => s + '{display:none!important}').join('\n');
      (document.head || document.documentElement).appendChild(st);
    }
    dbg('hiding', selectors.length, 'selectors');
  }

  if (window === window.top) {
    let exceptions = [];
    const seenC = new Set(), seenI = new Set();
    let pendC = new Set(), pendI = new Set(), timer = 0;

    const collect = (el) => {
      if (el.id && !seenI.has(el.id)) { seenI.add(el.id); pendI.add(el.id); }
      const cl = el.classList;
      if (cl) for (let i = 0; i < cl.length; i++) { const c = cl[i]; if (!seenC.has(c)) { seenC.add(c); pendC.add(c); } }
    };
    const scan = (root) => {
      if (!root || root.nodeType !== 1) return;
      collect(root);
      const all = root.querySelectorAll('[class],[id]');
      for (let i = 0; i < all.length; i++) collect(all[i]);
    };
    const flush = () => {
      timer = 0;
      if (!pendC.size && !pendI.size) return;
      const classes = [...pendC], ids = [...pendI];
      pendC = new Set(); pendI = new Set();
      call('shield_generic', { classes, ids, exceptions }).then(hide).catch(() => {});
    };
    const schedule = () => { if (!timer) timer = setTimeout(flush, 300); };

    const startGeneric = () => {
      const begin = () => {
        if (!document.documentElement) return;
        scan(document.documentElement);
        schedule();
        new MutationObserver((muts) => {
          for (const m of muts) {
            if (m.type === 'childList') m.addedNodes.forEach(scan); else collect(m.target);
          }
          schedule();
        }).observe(document.documentElement, { childList: true, subtree: true, attributes: true, attributeFilter: ['class', 'id'] });
      };
      if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', begin, { once: true });
      else begin();
    };

    call('shield_cosmetic', { url: location.href }).then((r) => {
      hide(r.selectors);
      exceptions = r.exceptions || [];
      if (!r.generichide) startGeneric();
    }).catch((e) => dbg('cosmetic unavailable', e && e.message));
  }

  // ---------------------------------------------------------------- YouTube
  if (/(^|\.)youtube(-nocookie)?\.com$/.test(host)) {
    const AD_KEYS = ['adPlacements', 'playerAds', 'adSlots'];
    let announced = false;

    // Object form (ytInitialPlayerResponse, parsed JSON): delete the ad keys.
    const prune = (o) => {
      if (!o || typeof o !== 'object') return o;
      let hit = false;
      for (const k of AD_KEYS) {
        if (k in o) { try { delete o[k]; hit = true; } catch (_) {} }
        const pr = o.playerResponse;
        if (pr && typeof pr === 'object' && k in pr) { try { delete pr[k]; hit = true; } catch (_) {} }
      }
      if (hit && !announced) { announced = true; dbg('removed ad data from a player response'); }
      return o;
    };

    // 1) The player response embedded in the watch page.
    try {
      let current;
      Object.defineProperty(window, 'ytInitialPlayerResponse', {
        configurable: true,
        get() { return current; },
        set(v) { current = prune(v); },
      });
    } catch (_) {}

    // 2) The player response fetched while navigating inside YouTube: rename the ad keys in the JSON text
    //    so the player finds no ad slots (same effect as uBO's / AdGuard's replace-fetch-response filters).
    const nativeFetch = window.fetch;
    const AD_RE = /"(adPlacements|adSlots|playerAds)"\s*:/g;
    const PLAYER_URL = /\/youtubei\/v1\/(player|get_watch|reel\/reel_item_watch)/;
    const wrapped = function fetch(input, init) {
      const p = nativeFetch.apply(this, arguments);
      let url = '';
      try { url = typeof input === 'string' ? input : (input && input.url) || String(input); } catch (_) {}
      if (!PLAYER_URL.test(url)) return p;
      return p.then(async (res) => {
        try {
          const text = await res.clone().text();
          AD_RE.lastIndex = 0;
          if (!AD_RE.test(text)) return res;
          AD_RE.lastIndex = 0;
          const out = new Response(text.replace(AD_RE, '"no_ads":'), { status: res.status, statusText: res.statusText, headers: res.headers });
          try { Object.defineProperty(out, 'url', { value: res.url }); } catch (_) {}
          if (!announced) { announced = true; dbg('rewrote a player fetch response'); }
          return out;
        } catch (_) { return res; }
      });
    };
    try { Object.defineProperty(wrapped, 'toString', { value: () => nativeFetch.toString() }); } catch (_) {}
    window.fetch = wrapped;

    // 3) Anything the page JSON.parse()s that looks like a player response.
    const nativeParse = JSON.parse;
    JSON.parse = function parse(text, reviver) {
      const v = nativeParse.call(this, text, reviver);
      try { if (v && typeof v === 'object' && ('adPlacements' in v || 'playerAds' in v || (v.playerResponse && 'adPlacements' in v.playerResponse))) prune(v); } catch (_) {}
      return v;
    };
    try { Object.defineProperty(JSON.parse, 'toString', { value: () => nativeParse.toString() }); } catch (_) {}
  }
})();
