// Progressive enhancement for /upload. No inline handlers, no DOM injection of
// server strings: every message goes through textContent.
(function () {
  "use strict";

  const form = document.getElementById("upload-form");
  if (!form) return;

  const fileInput = document.getElementById("file");
  const statusPanel = document.getElementById("upload-status");
  const progress = document.getElementById("upload-progress");
  const percent = document.getElementById("upload-percent");
  const detail = document.getElementById("upload-detail");
  const result = document.getElementById("upload-result");
  const submit = document.getElementById("upload-submit");
  const mode = form.dataset.uploadMode || "files";
  const chunkSize = Number(form.dataset.chunkSize) || 4 * 1024 * 1024;
  const storageKey = "lw-upload-resume-" + mode;

  function show(message, tone) {
    if (!result) return;
    result.replaceChildren();
    const line = document.createElement("div");
    line.className = "alert " + (tone === "bad" ? "s-bad-box" : "s-info-box");
    line.textContent = message;
    result.appendChild(line);
    result.hidden = false;
  }

  function setProgress(received, total) {
    const pct = total > 0 ? Math.min(100, Math.floor((received / total) * 100)) : 0;
    progress.value = pct;
    progress.textContent = pct + "%";
    percent.textContent = pct + "%";
    detail.textContent = received + " / " + total + " bytes";
  }

  async function json(response) {
    const body = await response.json().catch(function () { return {}; });
    if (!response.ok) {
      const message = body.detail || body.title || ("HTTP " + response.status);
      throw new Error(message);
    }
    return body;
  }

  function tags() {
    const input = document.getElementById("tags");
    if (!input) return [];
    return input.value
      .split(",")
      .map(function (tag) { return tag.trim(); })
      .filter(function (tag) { return tag.length > 0; });
  }

  function csrf() {
    const match = document.cookie.match(/(?:^|; )lw_csrf=([^;]+)/);
    return match ? decodeURIComponent(match[1]) : "";
  }

  function mutationHeaders(extra) {
    const headers = Object.assign({}, extra || {});
    const token = csrf();
    if (token) headers["x-csrf-token"] = token;
    return headers;
  }

  function remembered(file) {
    try {
      const saved = JSON.parse(sessionStorage.getItem(storageKey) || "null");
      if (
        saved &&
        saved.name === file.name &&
        saved.size === file.size &&
        saved.lastModified === file.lastModified &&
        saved.id &&
        saved.received < file.size
      ) {
        return saved;
      }
    } catch (_) {
      // Ignore a corrupt resume record.
    }
    return null;
  }

  function remember(file, id, received) {
    try {
      sessionStorage.setItem(
        storageKey,
        JSON.stringify({
          name: file.name,
          size: file.size,
          lastModified: file.lastModified,
          id: id,
          received: received
        })
      );
    } catch (_) {
      // Private mode may refuse storage; resuming is optional.
    }
  }

  function forget() {
    try {
      sessionStorage.removeItem(storageKey);
    } catch (_) {
      // Ignore.
    }
  }

  async function startUpload(file) {
    const collectionInput = document.getElementById("collection");
    const response = await fetch("/api/v1/uploads", {
      method: "POST",
      headers: mutationHeaders({ "content-type": "application/json" }),
      body: JSON.stringify({
        filename: file.name,
        size_hint: file.size,
        claimed_mime: file.type || null,
        chunk_size: chunkSize,
        collection: (collectionInput && collectionInput.value) || null,
        tags: tags()
      })
    });
    return json(response);
  }

  async function resumeUpload(file, saved) {
    const response = await fetch("/api/v1/uploads/" + encodeURIComponent(saved.id));
    if (!response.ok) return null;
    const upload = await json(response);
    if (upload.state !== "open" || !upload.received_bytes) return null;
    return upload;
  }

  async function sendChunk(id, file, start) {
    const end = Math.min(file.size, start + chunkSize);
    const response = await fetch("/api/v1/uploads/" + encodeURIComponent(id), {
      method: "PATCH",
      headers: mutationHeaders({
        "content-range": "bytes " + start + "-" + (end - 1) + "/" + file.size
      }),
      body: file.slice(start, end)
    });
    return json(response);
  }

  async function complete(id) {
    const response = await fetch("/api/v1/uploads/" + encodeURIComponent(id) + "/complete", {
      method: "POST",
      headers: mutationHeaders()
    });
    return json(response);
  }

  async function indexWarc(id) {
    const response = await fetch("/api/v1/uploads/" + encodeURIComponent(id) + "/warc", {
      method: "POST",
      headers: mutationHeaders({ "content-type": "application/json" }),
      body: "{}"
    });
    return json(response);
  }

  async function warcStatus(id) {
    const response = await fetch("/api/v1/uploads/" + encodeURIComponent(id) + "/warc");
    return json(response);
  }

  function wait(ms) {
    return new Promise(function (resolve) { setTimeout(resolve, ms); });
  }

  async function waitForWarc(id) {
    for (;;) {
      const status = await warcStatus(id);
      if (status.status === "succeeded") return status;
      if (
        status.status === "failed" ||
        status.status === "dead" ||
        status.status === "cancelled"
      ) {
        throw new Error(status.error || "WARC indexing failed");
      }
      if (status.progress && typeof status.progress.records === "number") {
        detail.textContent = "Indexed " + status.progress.records + " records so far…";
      }
      await wait(500);
    }
  }

  form.addEventListener("submit", async function (event) {
    const file = fileInput.files && fileInput.files[0];
    if (!file) return;
    event.preventDefault();

    statusPanel.hidden = false;
    result.hidden = true;
    submit.disabled = true;
    detail.textContent = "Hashing and storing on the server…";
    let stage = "upload";

    try {
      let upload = null;
      const saved = remembered(file);
      if (saved) {
        upload = await resumeUpload(file, saved);
        if (upload) {
          detail.textContent = "Resuming at " + upload.received_bytes + " bytes";
        }
      }
      if (!upload) {
        upload = await startUpload(file);
      }
      if (!upload || !upload.upload_id) throw new Error("the server did not return an upload id");

      const id = upload.upload_id;
      let received = Number(upload.received_bytes) || 0;
      remember(file, id, received);
      setProgress(received, file.size);

      while (received < file.size) {
        const chunk = await sendChunk(id, file, received);
        received = Number(chunk.received_bytes);
        remember(file, id, received);
        setProgress(received, file.size);
      }

      const done = mode === "warc" ? null : await complete(id);
      forget();
      setProgress(file.size, file.size);
      let link;
      if (mode === "warc") {
        stage = "index";
        detail.textContent = "Queueing WARC indexing…";
        await indexWarc(id);
        detail.textContent = "Indexing WARC records…";
        const report = await waitForWarc(id);
        detail.textContent =
          "Indexed " + report.records + " records (" + report.responses + " responses).";
        show("WARC imported.", "ok");
        link = document.createElement("a");
        link.className = "btn btn-primary";
        link.href = "/items/" + encodeURIComponent(report.item_id);
        link.textContent = "Open the item";
      } else {
        detail.textContent = done.deduplicated
          ? "Identical content already stored; a new item now points at the existing copy."
          : "Stored and hashed.";
        show("Uploaded.", "ok");
        link = document.createElement("a");
        link.className = "btn btn-primary";
        link.href = "/items/" + encodeURIComponent(done.item_id);
        link.textContent = "Open the item";
      }
      result.appendChild(link);
    } catch (error) {
      detail.textContent = stage === "index" ? "Indexing failed." : "Upload stopped.";
      show(error && error.message ? error.message : String(error), "bad");
    } finally {
      submit.disabled = false;
    }
  });
})();
