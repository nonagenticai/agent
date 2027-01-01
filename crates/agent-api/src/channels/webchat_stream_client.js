// @ts-nocheck — plain ES5 browser script served by the edge, not a TypeScript module.
/* The web chat widget's conversation event stream.
 *
 * The edge serves this file concatenated before webchat_widget.js (webchat.rs WIDGET_JS), so the widget
 * reads it from the global below; tests import it directly with jsdom.
 *
 * It is a fetch() based SSE client, not EventSource: an EventSource cannot see a 429 or its Retry-After
 * header, so on a full conversation it retried on its own fixed ~3 s timer and flooded the console with
 * 429s. This client reads the status and Retry-After, reconnects with bounded exponential backoff
 * (1 s doubling to 30 s; Retry-After honoured up to 60 s), stops for good on 401/403/404, and sends the
 * last SSE `id:` back as `last_event_id` so core replays deliveries missed while disconnected.
 */
(function (root, factory) {
  var api = factory(root);
  root.NonAgenticWebchatStream = api;
  if (typeof module !== "undefined" && module.exports) module.exports = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function (root) {
  "use strict";

  var MIN_DELAY_MS = 1000;
  var MAX_DELAY_MS = 30000;
  var MAX_RETRY_AFTER_MS = 60000;
  var MAX_SSE_RETRY_MS = 60000;
  var MAX_LAST_EVENT_ID = 512;
  var MAX_BUFFER = 1024 * 1024;

  /* Retry-After as milliseconds: delay-seconds or an HTTP-date. Null when absent or malformed. */
  function parseRetryAfter(value, nowMs) {
    if (typeof value !== "string") return null;
    var v = value.trim();
    if (!v) return null;
    if (/^[0-9]+$/.test(v)) {
      var seconds = Number(v);
      return isFinite(seconds) ? seconds * 1000 : null;
    }
    var when = Date.parse(v);
    if (isNaN(when)) return null;
    var now = typeof nowMs === "number" ? nowMs : Date.now();
    return Math.max(0, when - now);
  }

  /* The wait before reconnecting: max(1 s doubling to 30 s, Retry-After capped at 60 s). */
  function reconnectDelay(attempt, retryAfterMs, opts) {
    var min = opts && typeof opts.minDelayMs === "number" ? opts.minDelayMs : MIN_DELAY_MS;
    var max = opts && typeof opts.maxDelayMs === "number" ? opts.maxDelayMs : MAX_DELAY_MS;
    var cap =
      opts && typeof opts.maxRetryAfterMs === "number" ? opts.maxRetryAfterMs : MAX_RETRY_AFTER_MS;
    var n = Math.max(0, Math.floor(typeof attempt === "number" ? attempt : 0));
    var backoff = Math.min(max, min * Math.pow(2, Math.min(n, 30)));
    var retry =
      typeof retryAfterMs === "number" && isFinite(retryAfterMs) && retryAfterMs > 0
        ? Math.min(retryAfterMs, cap)
        : 0;
    return Math.max(backoff, retry);
  }

  /* One SSE block (without its terminating blank line): {event, data, id, retry, seen}. A comment-only
   * block has data null and seen true (activity for the backoff reset). */
  function parseSseBlock(block) {
    var out = { event: "message", data: null, id: null, retry: null, seen: false };
    var data = [];
    var lines = String(block).split(/\r\n|\n|\r/);
    for (var i = 0; i < lines.length; i++) {
      var line = lines[i];
      if (!line) continue;
      out.seen = true;
      if (line.charAt(0) === ":") continue;
      var idx = line.indexOf(":");
      var field = idx === -1 ? line : line.slice(0, idx);
      var value = idx === -1 ? "" : line.slice(idx + 1);
      if (value.charAt(0) === " ") value = value.slice(1);
      if (field === "event") {
        out.event = value || "message";
      } else if (field === "data") {
        data.push(value);
      } else if (field === "id") {
        if (value.indexOf("\u0000") === -1) out.id = value;
      } else if (field === "retry") {
        if (/^[0-9]+$/.test(value)) {
          var ms = Number(value);
          if (isFinite(ms)) out.retry = Math.min(ms, MAX_SSE_RETRY_MS);
        }
      }
    }
    if (!out.seen) return null;
    if (data.length) out.data = data.join("\n");
    return out;
  }

  /* Open the conversation event stream; returns {close()}. Options:
   *   url: string or function(lastEventId) -> string
   *   headers: function() -> extra request headers, read again on every connect
   *   fetch: fetch implementation (default root.fetch)
   *   onEvent({event, data, id}): one SSE event with data
   *   onFatal(status): 401/403/404; the stream is stopped for good
   *   minDelayMs / maxDelayMs / maxRetryAfterMs: backoff bounds (tests shorten them)
   */
  function open(opts) {
    opts = opts || {};
    var fetchImpl =
      opts.fetch || (typeof root.fetch === "function" ? root.fetch.bind(root) : null);
    if (!fetchImpl) return { close: function () {} };
    var AbortCtor =
      opts.AbortController ||
      root.AbortController ||
      (typeof AbortController !== "undefined" ? AbortController : null);
    var TextDecoderCtor =
      opts.TextDecoder ||
      root.TextDecoder ||
      (typeof TextDecoder !== "undefined" ? TextDecoder : null);
    var timeoutFn = opts.setTimeout || setTimeout;
    var clearFn = opts.clearTimeout || clearTimeout;
    var nowFn = opts.now || Date.now;
    var closed = false;
    var generation = 0;
    var ctrl = null;
    var timer = null;
    var attempt = 0;
    var serverRetryMs = null;
    var lastEventId = "";
    var delays = {
      minDelayMs: opts.minDelayMs,
      maxDelayMs: opts.maxDelayMs,
      maxRetryAfterMs: opts.maxRetryAfterMs
    };

    function quietCancel(target) {
      if (!target || typeof target.cancel !== "function") return;
      try {
        var p = target.cancel();
        if (p && typeof p.catch === "function") p.catch(function () {});
      } catch (e) {
        /* already gone */
      }
    }
    function cancelBody(res) {
      if (res) quietCancel(res.body);
    }
    function clearTimer() {
      if (timer !== null) {
        clearFn(timer);
        timer = null;
      }
    }
    function schedule(retryAfterMs) {
      if (closed) return;
      var delay = reconnectDelay(attempt, retryAfterMs, delays);
      attempt = Math.min(attempt + 1, 30);
      clearTimer();
      timer = timeoutFn(function () {
        timer = null;
        if (!closed) void run();
      }, delay);
    }
    function stop(status) {
      if (closed) return;
      closed = true;
      generation += 1;
      clearTimer();
      if (ctrl) {
        try {
          ctrl.abort();
        } catch (e) {
          /* already closed */
        }
        ctrl = null;
      }
      if (opts.onFatal) {
        try {
          opts.onFatal(status);
        } catch (e) {
          /* widget callback failure must not escape */
        }
      }
    }
    function emit(ev) {
      if (!opts.onEvent) return;
      try {
        opts.onEvent(ev);
      } catch (e) {
        /* a handler failure must not kill the stream */
      }
    }
    function urlFor() {
      if (typeof opts.url === "function") return opts.url(lastEventId);
      var u = String(opts.url || "");
      if (!lastEventId) return u;
      return u + (u.indexOf("?") === -1 ? "?" : "&") + "last_event_id=" + encodeURIComponent(lastEventId);
    }
    function headersFor() {
      var h = typeof opts.headers === "function" ? opts.headers() : {};
      h.accept = "text/event-stream";
      return h;
    }
    function absorb(block) {
      var parsed = parseSseBlock(block);
      if (!parsed) return;
      attempt = 0;
      if (parsed.retry !== null) serverRetryMs = parsed.retry;
      if (parsed.id !== null) {
        if (
          parsed.id.length <= MAX_LAST_EVENT_ID &&
          !/[\u0000-\u001f]/.test(parsed.id)
        ) {
          lastEventId = parsed.id;
        }
      }
      if (parsed.data !== null) {
        emit({
          event: parsed.event || "message",
          data: parsed.data,
          id: parsed.id === null ? lastEventId : parsed.id
        });
      }
    }

    async function run() {
      if (closed) return;
      var mine = ++generation;
      ctrl = AbortCtor ? new AbortCtor() : null;
      var res;
      try {
        res = await fetchImpl(urlFor(), {
          method: "GET",
          mode: "cors",
          credentials: "omit",
          cache: "no-store",
          headers: headersFor(),
          signal: ctrl ? ctrl.signal : undefined
        });
      } catch (e) {
        if (closed || mine !== generation) return;
        ctrl = null;
        schedule(serverRetryMs);
        return;
      }
      if (closed || mine !== generation) {
        cancelBody(res);
        return;
      }
      var status = res && typeof res.status === "number" ? res.status : 0;
      if (status === 401 || status === 403 || status === 404) {
        ctrl = null;
        stop(status);
        return;
      }
      if (!res || !res.ok || status < 200 || status >= 300) {
        var header =
          res && res.headers && typeof res.headers.get === "function"
            ? res.headers.get("retry-after")
            : null;
        var retryAfter = status === 429 || status === 503 ? parseRetryAfter(header, nowFn()) : null;
        cancelBody(res);
        ctrl = null;
        if (closed || mine !== generation) return;
        schedule(retryAfter !== null ? retryAfter : serverRetryMs);
        return;
      }
      if (!res.body || typeof res.body.getReader !== "function" || !TextDecoderCtor) {
        ctrl = null;
        schedule(serverRetryMs);
        return;
      }
      var reader = res.body.getReader();
      var decoder = new TextDecoderCtor();
      var buf = "";
      try {
        for (;;) {
          var chunk = await reader.read();
          if (closed || mine !== generation) {
            quietCancel(reader);
            return;
          }
          if (chunk.done) break;
          buf += decoder.decode(chunk.value, { stream: true });
          var parts = buf.split(/\r?\n\r?\n/);
          buf = parts.pop();
          for (var i = 0; i < parts.length; i++) absorb(parts[i]);
          if (buf.length > MAX_BUFFER) {
            quietCancel(reader);
            break;
          }
        }
        buf += decoder.decode();
        if (buf.trim()) absorb(buf);
      } catch (e) {
        /* network or abort while reading: reconnect below unless closed */
      }
      quietCancel(reader);
      ctrl = null;
      if (closed || mine !== generation) return;
      schedule(serverRetryMs);
    }

    void run();
    return {
      close: function () {
        closed = true;
        generation += 1;
        clearTimer();
        if (ctrl) {
          try {
            ctrl.abort();
          } catch (e) {
            /* already closed */
          }
          ctrl = null;
        }
      }
    };
  }

  return {
    parseRetryAfter: parseRetryAfter,
    reconnectDelay: reconnectDelay,
    parseSseBlock: parseSseBlock,
    open: open
  };
});
