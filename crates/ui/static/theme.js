/* Theme boot: runs blocking in <head>, before first paint.
 *
 * Server renders data-theme from the lw_theme cookie (or ?theme=). When no
 * cookie exists the server falls back to light; this script upgrades that to the
 * OS preference before body paints, so there is no flash. The first toggle
 * click pins an explicit choice in the cookie and localStorage.
 */
(function () {
  var d = document.documentElement;
  var key = 'lw_theme';

  function fromCookie() {
    var m = document.cookie.match(/(?:^|;\s*)lw_theme=(light|dark|system)(?:;|$)/);
    return m ? m[1] : null;
  }
  function fromStorage() {
    try {
      var v = localStorage.getItem(key);
      return v === 'light' || v === 'dark' || v === 'system' ? v : null;
    } catch (e) { return null; }
  }
  function resolve(c) {
    if (c === 'light' || c === 'dark') return c;
    return window.matchMedia && matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }
  function paint(t) {
    d.setAttribute('data-theme', t);
    var m = document.querySelector('meta[name="theme-color"]');
    if (m) m.setAttribute('content', getComputedStyle(d).getPropertyValue('--paper-1').trim());
  }

  var override = (location.search.match(/[?&]theme=(light|dark)/) || [])[1] || null;
  var choice = fromCookie() || fromStorage() || 'system';
  paint(override || resolve(choice));

  window.lwTheme = {
    choice: function () { return override || choice; },
    resolve: resolve,
    set: function (c) {
      choice = c;
      override = null;
      try { localStorage.setItem(key, c); } catch (e) {}
      document.cookie = key + '=' + c + '; Path=/; Max-Age=31536000; SameSite=Lax';
      paint(resolve(c));
      syncToggle();
    }
  };

  if (window.matchMedia) {
    matchMedia('(prefers-color-scheme: dark)').addEventListener('change', function () {
      if (!override && choice === 'system') paint(resolve('system'));
    });
  }

  function currentTheme() {
    return d.getAttribute('data-theme') === 'dark' ? 'dark' : 'light';
  }
  function syncToggle() {
    var toggle = document.querySelector('[data-theme-toggle]');
    if (!toggle) return;
    var next = currentTheme() === 'dark' ? 'light' : 'dark';
    var label = 'Switch to ' + next + ' theme';
    toggle.setAttribute('aria-label', label);
    toggle.setAttribute('title', label);
  }

  document.addEventListener('DOMContentLoaded', function () {
    var toggle = document.querySelector('[data-theme-toggle]');
    if (toggle) {
      toggle.addEventListener('click', function () {
        window.lwTheme.set(currentTheme() === 'dark' ? 'light' : 'dark');
      });
    }
    syncToggle();

    var radios = document.querySelectorAll('input[name="theme"]');
    if (radios.length) {
      var cur = window.lwTheme.choice();
      radios.forEach(function (r) {
        r.checked = r.value === cur;
        r.addEventListener('change', function () {
          if (r.checked) window.lwTheme.set(r.value);
        });
      });
    }

    var menus = document.querySelectorAll('details.menu');
    if (menus.length) {
      document.addEventListener('keydown', function (e) {
        if (e.key !== 'Escape') return;
        menus.forEach(function (m) {
          if (!m.open) return;
          m.open = false;
          var s = m.querySelector('summary');
          if (s) s.focus();
        });
      });
      document.addEventListener('click', function (e) {
        menus.forEach(function (m) {
          if (m.open && !m.contains(e.target)) m.open = false;
        });
      });
    }
  });
})();
