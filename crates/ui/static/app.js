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
  // link remains for keyboard users and middle clicks.
  document.querySelectorAll('tr[data-href]').forEach(function (tr) {
    var go = function () {
      var href = tr.getAttribute('data-href');
      if (href) window.location.assign(href);
    };
    tr.addEventListener('click', function (e) {
      if (e.target.closest('a, button, input, select, textarea, label, form')) return;
      go();
    });
    tr.addEventListener('keydown', function (e) {
      if (e.key === 'Enter' && e.target === tr) { e.preventDefault(); go(); }
    });
  });

  // Destructive forms carry data-confirm; ask before submitting.
  document.addEventListener('submit', function (e) {
    var message = e.target && e.target.getAttribute && e.target.getAttribute('data-confirm');
    if (message && !window.confirm(message)) e.preventDefault();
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
})();
