(function () {
  if (window.top !== window) return;
  var u; try { u = new URL(location.href); } catch (e) { return; }
  var rid = u.searchParams.get('qb_rid');
  var target = 1, cur = 1;
  function clearState() {
    try { window.name = ''; } catch (e) {}
    try { sessionStorage.removeItem('qbscrape'); } catch (e) {}
  }
  function saveState(o) {
    var j = JSON.stringify(o);
    try { window.name = 'qbscrape:' + j; } catch (e) {}
    try { sessionStorage.setItem('qbscrape', j); } catch (e) {}
  }
  function loadState() {
    try { var a = sessionStorage.getItem('qbscrape'); if (a) return JSON.parse(a); } catch (e) {}
    try { if (window.name && window.name.indexOf('qbscrape:') === 0) return JSON.parse(window.name.slice(9)); } catch (e) {}
    return null;
  }
  if (rid) {
    target = parseInt(u.searchParams.get('qb_page') || '1', 10) || 1;
    clearState();
  } else {
    // Arrived via DDG's own POST "Next" form: pick the walk back up from saved state.
    var st = loadState();
    if (st) { rid = String(st.rid); target = st.target; cur = st.cur; }
  }
  if (!rid) return;
  var host = u.hostname;
  function send(obj) {
    obj.rid = rid;
    location.href = 'quarkscrape://r?d=' + encodeURIComponent(JSON.stringify(obj));
  }
  function txt(n) { return ((n && n.textContent) || '').trim(); }
  function unwrap(h) {
    try { var x = new URL(h, location.href); return x.searchParams.get('uddg') || x.href; }
    catch (e) { return h; }
  }
  function isChallenge() {
    var body = (document.body && document.body.innerText) || '';
    return /bots use DuckDuckGo|anomaly/i.test(body) || !!document.querySelector('.anomaly-modal');
  }
  function scrapeHtml() {
    if (cur < target) {
      var nf = null;
      document.querySelectorAll('.nav-link form').forEach(function (f) {
        var b = f.querySelector('input[type=submit]');
        if (b && /next/i.test(b.value)) nf = f;
      });
      if (!nf) return send({ error: isChallenge() ? 'challenge' : 'no next page' });
      saveState({ rid: rid, target: target, cur: cur + 1 });
      return nf.submit();
    }
    clearState();
    var out = [];
    document.querySelectorAll('div.result:not(.result--ad)').forEach(function (el) {
      if (out.length >= 40) return;
      var a = el.querySelector('a.result__a'); if (!a) return;
      var url = unwrap(a.getAttribute('href') || a.href);
      if (!/^https?:/.test(url) || url.indexOf('duckduckgo.com/y.js') >= 0) return;
      out.push({ title: txt(a).slice(0, 200), url: url, snippet: txt(el.querySelector('.result__snippet')).slice(0, 400) });
    });
    if (out.length) return send({ items: out });
    send({ error: isChallenge() ? 'challenge' : (target > 1 ? 'no next page' : 'no results parsed') });
  }
  var BLOCK_RE = /captcha|unusual traffic|verify you are human|are you a robot|automated queries|access denied|ip address has been blocked|too many requests/i;
  function blocked() { return BLOCK_RE.test(((document.body && document.body.innerText) || '').slice(0, 2000)); }
  function wait(fn, ms, cb) {
    var t0 = Date.now();
    (function tick() {
      var r = fn();
      if (r || Date.now() - t0 > ms) return cb();
      setTimeout(tick, 200);
    })();
  }
  function scrapeMojeek() {
    var BAD = /(^|\.)mojeek\.(com|co\.uk|org)$/;
    function add(out, seen, a, snippetEl) {
      var h; try { h = new URL(a.href); } catch (e) { return; }
      if (!/^https?:/.test(a.href) || BAD.test(h.hostname)) return;
      var title = txt(a);
      if (title.length < 3) return;
      var key = h.hostname + h.pathname;
      if (seen[key]) return;
      seen[key] = 1;
      out.push({ title: title.slice(0, 200), url: a.href, snippet: txt(snippetEl).slice(0, 400) });
    }
    function extract() {
      var out = [], seen = {};
      // Primary: Mojeek's result list items.
      document.querySelectorAll('ul.results-standard > li, ul[class*="results"] > li, li.result').forEach(function (li) {
        if (out.length >= 40) return;
        var a = li.querySelector('a.title') || li.querySelector('h2 a') || li.querySelector('a[href^="http"]');
        if (a) add(out, seen, a, li.querySelector('p.s') || li.querySelector('p'));
      });
      if (out.length) return out;
      // Fallback if the markup changed: any external link inside a heading in the main content.
      var root = document.querySelector('main') || document.body;
      root.querySelectorAll('h2 a[href^="http"], h3 a[href^="http"]').forEach(function (a) {
        if (out.length >= 40) return;
        var box = a.closest('li, article, div');
        add(out, seen, a, box && box.querySelector('p'));
      });
      return out;
    }
    wait(function () {
      return document.querySelector('ul.results-standard li, h2 a[href^="http"], h3 a[href^="http"]') || blocked();
    }, 6000, function () {
      var out = extract();
      var dbg = 'url=' + location.pathname + location.search.slice(0, 40) +
        ' title=' + (document.title || '').slice(0, 40) +
        ' lis=' + document.querySelectorAll('li').length +
        ' body=' + ((document.body && document.body.innerText) || '').slice(0, 120).replace(/\s+/g, ' ');
      finish(out, dbg);
    });
  }
  function finish(items, dbg) {
  if (items && items.length) return send({ items: items });
  var why = blocked() ? 'challenge' : (target > 1 ? 'no next page' : 'no results parsed');
  send({ error: why + (dbg ? ' [' + dbg + ']' : '') });
}

function scrapeBrave() {
  var BAD = /(^|\.)brave\.com$|(^|\.)bravesoftware\.com$/;
  function extract() {
    var out = [], seen = {};
    var root = document.querySelector('#results') || document.querySelector('main') || document.body;
    var anchors = root.querySelectorAll('a[href^="http"]');
    for (var i = 0; i < anchors.length && out.length < 40; i++) {
      var a = anchors[i], h;
      try { h = new URL(a.href); } catch (e) { continue; }
      if (BAD.test(h.hostname)) continue;
      // skip nav/footer/ad/sidebar-ish links
      if (a.closest('nav, footer, header, aside, [class*="ad-"], [data-type="ad"]')) continue;
      // result title = a heading or title-ish element inside the link, else the link text
      var t = a.querySelector('h1,h2,h3,h4,[class*="title"]');
      var title = txt(t || a);
      if (title.length < 8) continue;
      var key = h.hostname + h.pathname;
      if (seen[key]) continue;
      seen[key] = 1;
      // snippet = text of the closest container that holds more than just the link
      var box = a.closest('[data-type="web"], .snippet, li, article') || a.parentElement;
      var desc = box.querySelector('[class*="description"], [class*="content"], p');
      var snippet = desc ? txt(desc) : txt(box).replace(title, '');
      out.push({ title: title.slice(0, 200), url: a.href, snippet: snippet.trim().slice(0, 400) });
    }
    return out;
  }
  wait(function () {
    return document.querySelectorAll('#results a[href^="http"], main a[href^="http"]').length > 5 || blocked();
  }, 6000, function () {
    var out = extract();
    var dbg = 'url=' + location.pathname + location.search.slice(0, 40) +
      ' title=' + (document.title || '').slice(0, 40) +
      ' anchors=' + document.querySelectorAll('a[href^="http"]').length +
      ' hasResults=' + !!document.querySelector('#results') +
      ' body=' + ((document.body && document.body.innerText) || '').slice(0, 120).replace(/\s+/g, ' ');
    finish(out, dbg);
  });
}

  // ---- Shared helpers for plain "list of results" engines (Bing, Yahoo, Startpage) ----
  function dbgInfo() {
    return 'url=' + location.pathname + location.search.slice(0, 40) +
      ' title=' + (document.title || '').slice(0, 40) +
      ' lis=' + document.querySelectorAll('li').length +
      ' body=' + ((document.body && document.body.innerText) || '').slice(0, 120).replace(/\s+/g, ' ');
  }
  // cfg: items (selector for one result), link (selector inside item), snippet (selector inside item),
  //      bad (RegExp of the engine's own hostnames to ignore), fix (optional href -> real url)
  function scrapeList(cfg) {
    function add(out, seen, a, snippetEl) {
      var url = cfg.fix ? cfg.fix(a.href) : a.href;
      if (!url || !/^https?:/.test(url)) return;
      var h; try { h = new URL(url); } catch (e) { return; }
      if (cfg.bad && cfg.bad.test(h.hostname)) return;
      var title = txt(a);
      if (title.length < 3) return;
      var key = h.hostname + h.pathname;
      if (seen[key]) return;
      seen[key] = 1;
      out.push({ title: title.slice(0, 200), url: url, snippet: txt(snippetEl).slice(0, 400) });
    }
    function extract() {
      var out = [], seen = {};
      document.querySelectorAll(cfg.items).forEach(function (el) {
        if (out.length >= 40) return;
        var a = el.querySelector(cfg.link);
        if (a) add(out, seen, a, el.querySelector(cfg.snippet));
      });
      if (out.length) return out;
      // Fallback if the markup changed: external links inside headings in the main content.
      var root = document.querySelector('main') || document.body;
      root.querySelectorAll('h2 a[href^="http"], h3 a[href^="http"]').forEach(function (a) {
        if (out.length >= 40) return;
        var box = a.closest('li, article, div');
        add(out, seen, a, box && box.querySelector('p'));
      });
      return out;
    }
    wait(function () {
      return document.querySelector(cfg.items) || document.querySelector('h2 a[href^="http"], h3 a[href^="http"]') || blocked();
    }, 6000, function () { finish(extract(), dbgInfo()); });
  }
  // Bing wraps result links as bing.com/ck/a?...&u=a1<base64url of the real URL>
  function bingUrl(h) {
    try {
      var x = new URL(h);
      if (/(^|\.)bing\.com$/.test(x.hostname) && x.pathname.indexOf('/ck/a') === 0) {
        var u = x.searchParams.get('u') || '';
        if (u.indexOf('a1') === 0) {
          var b = u.slice(2).replace(/-/g, '+').replace(/_/g, '/');
          while (b.length % 4) b += '=';
          return decodeURIComponent(escape(atob(b)));
        }
      }
    } catch (e) {}
    return h;
  }
  // Yahoo wraps result links as r.search.yahoo.com/.../RU=<encoded real URL>/RK=...
  function yahooUrl(h) {
    try {
      var m = /\/RU=([^\/]+)\/R[KS]=/.exec(h);
      if (m) return decodeURIComponent(m[1]);
    } catch (e) {}
    return h;
  }
  function scrapeBing() {
    scrapeList({ items: 'li.b_algo', link: 'h2 a', snippet: '.b_caption p, p', bad: /(^|\.)bing\.com$/, fix: bingUrl });
  }
  function scrapeYahoo() {
    scrapeList({ items: 'div.algo-sr, div.dd.algo, #web li', link: 'h3 a, a.d-ib', snippet: '.compText p, p', bad: /(^|\.)yahoo\.com$/, fix: yahooUrl });
  }
  function scrapeStartpage() {
    scrapeList({ items: 'div.result, div.w-gl__result', link: 'a.result-title, a.result-link, h2 a, h3 a', snippet: 'p.description, p', bad: /(^|\.)startpage\.com$/ });
  }
  function scrapeImages() {
    var tries = 0;
    (function tick() {
      var m = document.documentElement.innerHTML.match(/vqd=["']?([0-9-]{10,})/);
      if (!m) { if (++tries > 40) return send({ error: 'no vqd token' }); return setTimeout(tick, 250); }
      var q = u.searchParams.get('q') || '';
      var off = parseInt(u.searchParams.get('qb_off') || '0', 10) || 0;
      fetch('/i.js?l=us-en&o=json&q=' + encodeURIComponent(q) + '&vqd=' + m[1] + '&f=,,,,,&p=1&s=' + off, {
        credentials: 'include',
        headers: { 'Accept': 'application/json, text/javascript, */*; q=0.01', 'X-Requested-With': 'XMLHttpRequest' }
      }).then(function (r) { if (!r.ok) throw new Error('HTTP ' + r.status); return r.json(); })
        .then(function (j) {
          var out = [];
          (j.results || []).slice(0, 40).forEach(function (it) {
            if (!it.image) return;
            out.push({ title: it.title || '', url: it.url || '', img_src: it.image, thumbnail_src: it.thumbnail || it.image });
          });
          send(out.length ? { items: out } : { error: 'no images' });
        })
        .catch(function (e) { send({ error: String(e) }); });
    })();
  }
  function start() {
    if (host === 'html.duckduckgo.com') scrapeHtml();
    else if (host === 'search.brave.com') scrapeBrave();
    else if (host === 'www.mojeek.com' || host === 'mojeek.com') scrapeMojeek();
    else if (/(^|\.)bing\.com$/.test(host)) scrapeBing();
    else if (host === 'search.yahoo.com') scrapeYahoo();
    else if (/(^|\.)startpage\.com$/.test(host)) scrapeStartpage();
    else if (host === 'duckduckgo.com' && u.searchParams.get('iax') === 'images') scrapeImages();
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start); else start();
})();
