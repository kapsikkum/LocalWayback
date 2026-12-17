(function () {
  'use strict';
  var cfg = window.__LW || {};
  var ts = String(cfg.ts || '');
  var prefix = String(cfg.prefix || '/web/');
  var archivedOrigin = String(cfg.origin || '');
  if (!ts) return;
  var modeRe = /^(?:id_|if_|im_|cs_)/;
  function currentOriginal() {
    var path = location.pathname;
    var base = prefix + ts;
    if (path.indexOf(base) === 0) {
      var rest = path.slice(base.length).replace(modeRe, '');
      if (rest.charAt(0) === '/') rest = rest.slice(1);
      try {
        return decodeURIComponent(rest);
      } catch (_) {
        return rest;
      }
    }
    return archivedOrigin ? archivedOrigin + '/' : location.origin + '/';
  }
  function encodeArchived(abs) {
    var out = '';
    for (var i = 0; i < abs.length; i += 1) {
      var ch = abs[i];
      var code = abs.charCodeAt(i);
      if (code > 127 || code < 0x20 || '"<>`? #%{}^|\\'.indexOf(ch) >= 0) {
        out += encodeURIComponent(ch);
      } else {
        out += ch;
      }
    }
    return out;
  }
  function rewriteUrl(input) {
    if (input === null || input === undefined) return input;
    var value;
    if (typeof input === 'string') value = input;
    else if (typeof URL !== 'undefined' && input instanceof URL) value = input.href;
    else if (typeof input === 'object' && typeof input.url === 'string') value = input.url;
    else return input;
    var trimmed = value.trim();
    if (!trimmed || trimmed.charAt(0) === '#') return input;
    var replayPath = trimmed;
    if (location.origin && replayPath.indexOf(location.origin) === 0) {
      replayPath = replayPath.slice(location.origin.length) || '/';
    }
    if (replayPath.indexOf(prefix + ts) === 0) return input;
    if (replayPath.indexOf(prefix) === 0) {
      var after = replayPath.slice(prefix.length);
      if (/^\d{14}/.test(after)) return input;
    }
    if (replayPath !== trimmed) trimmed = replayPath;
    var scheme = /^([a-zA-Z][a-zA-Z0-9+.-]*):/.exec(trimmed);
    if (scheme && !/^https?$/i.test(scheme[1])) return input;
    var abs;
    try {
      abs = new URL(trimmed, currentOriginal()).href;
    } catch (_) {
      return input;
    }
    if (!/^https?:/i.test(abs)) return input;
    return prefix + ts + '/' + encodeArchived(abs);
  }
  function rewriteSrcset(value) {
    if (typeof value !== 'string' || !value) return value;
    return value
      .split(',')
      .map(function (candidate) {
        var trimmed = candidate.trim();
        if (!trimmed) return '';
        var match = /^(\S+)(\s+.*)?$/.exec(trimmed);
        if (!match) return trimmed;
        return rewriteUrl(match[1]) + (match[2] || '');
      })
      .filter(Boolean)
      .join(', ');
  }
  var nativeFetch = window.fetch;
  if (typeof nativeFetch === 'function') {
    window.fetch = function (input, init) {
      if (typeof Request !== 'undefined' && input instanceof Request) {
        var next = rewriteUrl(input.url);
        if (next !== input.url) {
          try {
            input = new Request(next, input);
          } catch (_) {}
        }
      } else {
        input = rewriteUrl(input);
      }
      return nativeFetch.call(this, input, init);
    };
  }
  if (typeof XMLHttpRequest !== 'undefined') {
    var xhrOpen = XMLHttpRequest.prototype.open;
    XMLHttpRequest.prototype.open = function (method, url) {
      var args = Array.prototype.slice.call(arguments);
      args[1] = rewriteUrl(url);
      return xhrOpen.apply(this, args);
    };
  }
  if (typeof Element !== 'undefined') {
    var nativeSetAttribute = Element.prototype.setAttribute;
    Element.prototype.setAttribute = function (name, value) {
      var lower = String(name).toLowerCase();
      if (lower === 'src' || lower === 'href') {
        value = rewriteUrl(value);
      } else if (
        lower === 'srcset' ||
        lower === 'data-srcset' ||
        lower === 'data-lazy-srcset'
      ) {
        value = rewriteSrcset(value);
      }
      return nativeSetAttribute.call(this, name, value);
    };
  }
  function patchProperty(ctor, prop) {
    if (typeof ctor === 'undefined' || !ctor) return;
    var desc = Object.getOwnPropertyDescriptor(ctor.prototype, prop);
    if (!desc || !desc.set || !desc.configurable) return;
    Object.defineProperty(ctor.prototype, prop, {
      configurable: true,
      enumerable: desc.enumerable,
      get: desc.get,
      set: function (value) {
        desc.set.call(this, rewriteUrl(value));
      },
    });
  }
  if (typeof HTMLImageElement !== 'undefined') patchProperty(HTMLImageElement, 'src');
  if (typeof HTMLScriptElement !== 'undefined') patchProperty(HTMLScriptElement, 'src');
  if (typeof HTMLLinkElement !== 'undefined') patchProperty(HTMLLinkElement, 'href');
  var nativeOpen = window.open;
  window.open = function (url) {
    var args = Array.prototype.slice.call(arguments);
    if (args.length > 0) args[0] = rewriteUrl(url);
    return typeof nativeOpen === 'function' ? nativeOpen.apply(window, args) : null;
  };
  ['pushState', 'replaceState'].forEach(function (name) {
    var native = history[name];
    if (typeof native !== 'function') return;
    history[name] = function (state, title, url) {
      if (url !== undefined && url !== null) url = rewriteUrl(String(url));
      return native.call(history, state, title, url);
    };
  });
  var cookieJar = new Map();
  function setCookie(raw) {
    var parts = String(raw).split(';');
    var first = parts.shift() || '';
    var eq = first.indexOf('=');
    if (eq < 0) return;
    var name = first.slice(0, eq).trim();
    if (!name) return;
    var value = first.slice(eq + 1).trim();
    var expired = false;
    parts.forEach(function (part) {
      var attr = part.trim().toLowerCase();
      if (attr.indexOf('max-age=') === 0) {
        var age = Number(attr.slice(8));
        if (!Number.isNaN(age) && age <= 0) expired = true;
      } else if (attr.indexOf('expires=') === 0) {
        var when = Date.parse(attr.slice(8));
        if (!Number.isNaN(when) && when <= Date.now()) expired = true;
      }
    });
    if (expired) cookieJar.delete(name);
    else cookieJar.set(name, value);
  }
  function getCookies() {
    var out = [];
    cookieJar.forEach(function (value, name) {
      out.push(name + '=' + value);
    });
    return out.join('; ');
  }
  try {
    var cookieDesc = Object.getOwnPropertyDescriptor(Document.prototype, 'cookie');
    if (cookieDesc && cookieDesc.configurable) {
      Object.defineProperty(Document.prototype, 'cookie', {
        configurable: true,
        get: getCookies,
        set: setCookie,
      });
    }
  } catch (_) {}
  function memoryStorage() {
    var data = new Map();
    return {
      get length() { return data.size; },
      key: function (index) { return Array.from(data.keys())[index] || null; },
      getItem: function (key) { key = String(key); return data.has(key) ? data.get(key) : null; },
      setItem: function (key, value) { data.set(String(key), String(value)); },
      removeItem: function (key) { data.delete(String(key)); },
      clear: function () { data.clear(); },
    };
  }
  var local = memoryStorage();
  var session = memoryStorage();
  try {
    Object.defineProperty(window, 'localStorage', {
      configurable: true,
      get: function () {
        return local;
      },
    });
  } catch (_) {}
  try {
    Object.defineProperty(window, 'sessionStorage', {
      configurable: true,
      get: function () {
        return session;
      },
    });
  } catch (_) {}
  function blocked(name) {
    return function () {
      throw new Error(name + ' is disabled in archived replay');
    };
  }
  try {
    window.WebSocket = blocked('WebSocket');
  } catch (_) {}
  try {
    window.EventSource = blocked('EventSource');
  } catch (_) {}
  if (typeof navigator !== 'undefined') {
    try {
      navigator.sendBeacon = function () {
        return false;
      };
    } catch (_) {}
    var swStub = {
      register: function () {
        return Promise.reject(new Error('serviceWorker is disabled in archived replay'));
      },
      getRegistration: function () {
        return Promise.resolve(undefined);
      },
      getRegistrations: function () {
        return Promise.resolve([]);
      },
      controller: null,
    };
    try {
      Object.defineProperty(navigator, 'serviceWorker', {
        configurable: true,
        get: function () {
          return swStub;
        },
      });
    } catch (_) {
      try {
        if (navigator.serviceWorker) navigator.serviceWorker.register = swStub.register;
      } catch (_) {}
    }
  }
  try {
    Object.defineProperty(window, 'indexedDB', {
      configurable: true,
      get: function () {
        return undefined;
      },
    });
  } catch (_) {}
  try {
    var cacheStub = {
      open: function () {
        return Promise.reject(new Error('CacheStorage is disabled in archived replay'));
      },
      has: function () {
        return Promise.resolve(false);
      },
      delete: function () {
        return Promise.resolve(false);
      },
      keys: function () {
        return Promise.resolve([]);
      },
      match: function () {
        return Promise.resolve(undefined);
      },
    };
    Object.defineProperty(window, 'caches', {
      configurable: true,
      get: function () {
        return cacheStub;
      },
    });
  } catch (_) {}
})();
