/* Visual states only: tabs, segmented controls, theme toggle, "/" focuses search. */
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
        seg.querySelectorAll('button').forEach(function (o) { o.setAttribute('aria-pressed', o === b ? 'true' : 'false'); });
      });
    });
  });

  // Theme: one sun/moon toggle. No stored choice means "follow the system";
  // the first click pins an explicit choice and the icon shows the next one.
  var toggle = document.querySelector('[data-theme-toggle]');
  function currentTheme() {
    return document.documentElement.getAttribute('data-theme') === 'dark' ? 'dark' : 'light';
  }
  function syncToggle() {
    if (!toggle) return;
    var next = currentTheme() === 'dark' ? 'light' : 'dark';
    var label = 'Switch to ' + next + ' theme';
    toggle.setAttribute('aria-label', label);
    toggle.setAttribute('title', label);
  }
  if (toggle) {
    toggle.addEventListener('click', function () {
      var next = currentTheme() === 'dark' ? 'light' : 'dark';
      if (window.lwTheme && window.lwTheme.set) window.lwTheme.set(next);
      syncToggle();
    });
    syncToggle();
  }

  // Preferences: Light / Dark / System radios. This is the only place "system" can be chosen again.
  var radios = document.querySelectorAll('input[name="theme"]');
  if (radios.length && window.lwTheme) {
    var cur = window.lwTheme.choice();
    radios.forEach(function (r) {
      r.checked = r.value === cur;
      r.addEventListener('change', function () {
        if (r.checked) { window.lwTheme.set(r.value); syncToggle(); }
      });
    });
  }

  document.addEventListener('keydown', function (e) {
    if (e.key === '/' && !/INPUT|TEXTAREA|SELECT/.test(document.activeElement.tagName)) {
      var s = document.querySelector('.head-search input');
      if (s) { e.preventDefault(); s.focus(); }
    }
  });
})();
