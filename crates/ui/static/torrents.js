// Magnet copy buttons. The URI is already escaped by Askama in the data
// attribute; this script only writes it to the clipboard.
(function () {
  "use strict";

  function copy(text) {
    if (navigator.clipboard && window.isSecureContext) {
      return navigator.clipboard.writeText(text);
    }
    var area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.className = "visually-hidden";
    document.body.appendChild(area);
    area.select();
    try {
      document.execCommand("copy");
    } finally {
      document.body.removeChild(area);
    }
    return Promise.resolve();
  }

  document.addEventListener("click", function (event) {
    var button = event.target.closest("[data-copy-magnet]");
    if (!button) {
      return;
    }
    var magnet = button.getAttribute("data-magnet") || "";
    if (!magnet) {
      return;
    }
    copy(magnet).then(function () {
      var original = button.innerHTML;
      button.innerHTML = "Copied";
      window.setTimeout(function () {
        button.innerHTML = original;
      }, 1500);
    });
  });
})();
