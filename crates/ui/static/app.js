/* Visual states only: tabs, segmented controls, "/" focuses search.
 * Theme boot and the sun/moon toggle live in theme.js. */
(function () {
  document.querySelectorAll('[role="tablist"]').forEach(function (list) {
    var tabs = list.querySelectorAll('[role="tab"]');
    tabs.forEach(function (tab) {
      tab.addEventListener('click', function () {
        tabs.forEach(function (t) {
          var on = t === tab;
          t.setAttribute('aria-selected', on ? 'true' : 'false');
          var panel = document.getElementById(t.getAttribute('aria-controls'));
          if (panel) panel.hidden = !on;
        });
      });
    });
  });

  // Non-theme segmented controls just show state.
  document.querySelectorAll('.seg').forEach(function (seg) {
    seg.querySelectorAll('button').forEach(function (b) {
      b.addEventListener('click', function () {
        seg.querySelectorAll('button').forEach(function (o) {
          o.setAttribute('aria-pressed', o === b ? 'true' : 'false');
        });
      });
    });
  });

  // Whole-table-row links: the row carries data-href and the inner "open"
  // link remains for keyboard users and middle clicks. Handled on the document
  // because live regions replace their rows.
  document.addEventListener('click', function (e) {
    var row = e.target.closest && e.target.closest('tr[data-href]');
    if (!row || e.target.closest('a, button, input, select, textarea, label, form')) return;
    window.location.assign(row.getAttribute('data-href'));
  });
  document.addEventListener('keydown', function (e) {
    if (e.key !== 'Enter' || !e.target.matches || !e.target.matches('tr[data-href]')) return;
    e.preventDefault();
    window.location.assign(e.target.getAttribute('data-href'));
  });

  // Destructive forms carry data-confirm; ask before submitting.
  document.addEventListener('submit', function (e) {
    var message = e.target && e.target.getAttribute && e.target.getAttribute('data-confirm');
    if (message && !window.confirm(message)) e.preventDefault();
  });

  // Slugs derive from their name field until the slug itself is edited.
  document.querySelectorAll('input[data-slug-source]').forEach(function (slug) {
    var source = document.getElementById(slug.getAttribute('data-slug-source'));
    if (!source) return;
    var touched = slug.value.length > 0;
    slug.addEventListener('input', function () {
      touched = slug.value.length > 0;
    });
    source.addEventListener('input', function () {
      if (touched) return;
      slug.value = source.value.toLowerCase()
        .replace(/[^a-z0-9]+/g, '-')
        .replace(/^-+/, '')
        .slice(0, 64)
        .replace(/-+$/, '');
    });
  });

  // Error pages: "Go back" returns to the form that failed when there is history.
  document.addEventListener('click', function (e) {
    var link = e.target && e.target.closest && e.target.closest('[data-history-back]');
    if (link && window.history.length > 1) { e.preventDefault(); window.history.back(); }
  });

  document.addEventListener('keydown', function (e) {
    if (e.key === '/' && !/INPUT|TEXTAREA|SELECT/.test(document.activeElement.tagName)) {
      var s = document.querySelector('.head-search input');
      if (s) { e.preventDefault(); s.focus(); }
    }
  });

  // Crawl progress. While the page has a [data-live-active] element, fetch the
  // same address every few seconds and swap each [data-live-region] in place.
  // A region with data-live-reload reloads the page once when the work is done,
  // for pages whose other parts change with it.
  var LIVE_MS = 3000;
  function liveBusy(region) {
    return region.contains(document.activeElement) || region.querySelector('details[open]');
  }
  function liveUrl() {
    // Without the "queued" note, which only describes the click that made it.
    var url = new URL(window.location.href);
    ['queued', 'state', 'schedule', 'git', 'repo', 'detail'].forEach(function (key) {
      url.searchParams.delete(key);
    });
    return url;
  }
  function liveTick() {
    if (document.hidden) { window.setTimeout(liveTick, LIVE_MS); return; }
    var url = liveUrl();
    fetch(url, { credentials: 'same-origin' }).then(function (response) {
      if (!response.ok) throw new Error('status ' + response.status);
      return response.text();
    }).then(function (text) {
      var next = new DOMParser().parseFromString(text, 'text/html');
      var active = !!next.querySelector('[data-live-active]');
      if (!active && document.querySelector('[data-live-reload]')) {
        if (url.href === window.location.href) window.location.reload();
        else window.location.replace(url.href);
        return;
      }
      var skipped = false;
      document.querySelectorAll('[data-live-region]').forEach(function (region) {
        var fresh = next.getElementById(region.id);
        if (!fresh) return;
        if (liveBusy(region)) skipped = true;
        else region.replaceWith(document.importNode(fresh, true));
      });
      if (active || skipped) window.setTimeout(liveTick, LIVE_MS);
    }).catch(function () { window.setTimeout(liveTick, LIVE_MS * 3); });
  }
  if (document.querySelector('[data-live-active]')) window.setTimeout(liveTick, LIVE_MS);
})();
