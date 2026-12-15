// @ts-nocheck — plain ES5 browser script served by the edge, not a TypeScript module.
/* Shared CSP-safe Markdown subset for the agent web chat widget.
 *
 * Parsed into a plain node tree (parseInline / parseMarkdown) and rendered with DOM nodes only
 * (renderMarkdown): every piece of message text goes in through createTextNode or textContent,
 * links are https-only with rel="noopener noreferrer" target="_blank", and raw HTML or images in
 * the text stay text. A bare known host (nonagentic.ai/blog/…) is linked through https, unless it
 * is the address part of an email.
 *
 * Subset: paragraphs with single-newline breaks, `#`–`####` headings, `-`/`*`/`•` and `1.` lists,
 * fenced code blocks, `---` rules, `>` blockquotes, GFM pipe tables, **bold**, *italic* and
 * _italic_, ~~strike~~, `code`, [label](https://…) and bare https links.
 *
 * The edge serves this file concatenated before webchat_widget.js (webchat.rs WIDGET_JS), so the
 * widget reads it from the global below; tests import it directly with jsdom.
 */
(function (root, factory) {
  var api = factory();
  root.NonAgenticWebchatMarkdown = api;
  if (typeof module !== "undefined" && module.exports) module.exports = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  var BARE = String.raw`((?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+(?:com|net|org|io|ai|dev|app|co|nl|de|be|uk|eu|info|me|xyz|cloud|shop|so|gg)(?![a-z0-9-])(?:\/[^\s<>()]*[^\s<>().,;:!?'"])?)`;
  var INLINE = new RegExp(
    String.raw`\*\*([^\s*](?:[^*]*[^\s*])?)\*\*` + // 1 strong
      String.raw`|~~([^\s~](?:[^~]*[^\s~])?)~~` + // 2 strike
      String.raw`|\x60([^\x60\n]+)\x60` + // 3 code
      String.raw`|\[([^\]\n]+)\]\((https:\/\/[^\s()]+)\)` + // 4 label, 5 href
      String.raw`|(https:\/\/[^\s<>()]*[^\s<>().,;:!?'"])` + // 6 bare https
      String.raw`|\*([^\s*](?:[^*]*[^\s*])?)\*` + // 7 em *
      String.raw`|(^|[^A-Za-z0-9_])_([^\s_](?:[^_]*[^\s_])?)_(?![A-Za-z0-9])` + // 8 prefix, 9 em _
      "|" +
      BARE, // 10 bare host
    "gi"
  );

  /** The URL when it is a well-formed https URL, else null. */
  function safeHref(raw) {
    try {
      var u = new URL(raw);
      return u.protocol === "https:" ? u.href : null;
    } catch (e) {
      return null;
    }
  }

  function parseInline(s) {
    var out = [];
    function text(v) {
      if (!v) return;
      var last = out[out.length - 1];
      if (last && last.t === "text") last.v += v;
      else out.push({ t: "text", v: v });
    }
    var at = 0;
    var re = new RegExp(INLINE.source, "gi");
    var m, href;
    while ((m = re.exec(s))) {
      if (m.index > at) text(s.slice(at, m.index));
      at = m.index + m[0].length;
      if (m[1] != null) out.push({ t: "strong", c: parseInline(m[1]) });
      else if (m[2] != null) out.push({ t: "strike", c: parseInline(m[2]) });
      else if (m[3] != null) out.push({ t: "code", v: m[3] });
      else if (m[4] != null) {
        href = safeHref(m[5]);
        if (href) out.push({ t: "link", href: href, c: parseInline(m[4]) });
        else text(m[0]);
      } else if (m[6] != null) {
        href = safeHref(m[6]);
        if (href) out.push({ t: "link", href: href, c: [{ t: "text", v: m[6] }] });
        else text(m[0]);
      } else if (m[7] != null) out.push({ t: "em", c: parseInline(m[7]) });
      else if (m[9] != null) {
        if (m[8]) text(m[8]);
        out.push({ t: "em", c: parseInline(m[9]) });
      } else if (m[10] != null) {
        // A bare host becomes a link only when it is a host, not the domain part of an address or a longer token.
        var before = m.index > 0 ? s.charAt(m.index - 1) : "";
        if (!/[@\w.-]/.test(before)) {
          href = safeHref("https://" + m[10]);
          if (href) out.push({ t: "link", href: href, c: [{ t: "text", v: m[10] }] });
          else text(m[0]);
        } else text(m[0]);
      }
    }
    if (at < s.length) text(s.slice(at));
    return out;
  }

  var FENCE = /^\s*(`{3,}|~{3,})\s*([\w+.#-]*)\s*$/;
  var HR = /^\s*([-*_])(?:\s*\1){2,}\s*$/;
  var HEADING = /^\s*(#{1,6})\s+(.*?)\s*#*\s*$/;
  var BQ = /^\s*>\s?(.*)$/;
  var UL = /^\s*[-*•]\s+(.*)$/;
  var OL = /^\s*(\d{1,4})[.)]\s+(.*)$/;
  var SEP_CELL = /^:?-+:?$/;

  /** Split one pipe-table row into trimmed cells; `\|` stays a literal pipe. */
  function splitRow(line) {
    var s = line.trim();
    if (s.charAt(0) === "|") s = s.slice(1);
    if (s.charAt(s.length - 1) === "|") s = s.slice(0, -1);
    var cells = [];
    var cur = "";
    for (var i = 0; i < s.length; i++) {
      var ch = s.charAt(i);
      if (ch === "\\" && s.charAt(i + 1) === "|") {
        cur += "|";
        i++;
      } else if (ch === "|") {
        cells.push(cur.trim());
        cur = "";
      } else {
        cur += ch;
      }
    }
    cells.push(cur.trim());
    return cells;
  }

  function alignOf(cell) {
    var l = cell.charAt(0) === ":";
    var r = cell.charAt(cell.length - 1) === ":";
    return l && r ? "center" : r ? "right" : l ? "left" : null;
  }

  /** The table block starting at `i`, or null when the two lines are not a header + separator pair. */
  function tableAt(lines, i) {
    if (i + 1 >= lines.length) return null;
    if (lines[i].indexOf("|") < 0 || lines[i + 1].indexOf("|") < 0) return null;
    var header = splitRow(lines[i]);
    var sep = splitRow(lines[i + 1]);
    if (!header.length || header.length !== sep.length) return null;
    var align = [];
    for (var c = 0; c < sep.length; c++) {
      if (!SEP_CELL.test(sep[c])) return null;
      align.push(alignOf(sep[c]));
    }
    var rows = [];
    var j = i + 2;
    while (j < lines.length && lines[j].trim() && lines[j].indexOf("|") >= 0) {
      var cells = splitRow(lines[j]);
      var row = [];
      for (var k = 0; k < header.length; k++) row.push(parseInline(cells[k] || ""));
      rows.push(row);
      j++;
    }
    return {
      block: {
        t: "table",
        align: align,
        header: header.map(function (h) {
          return parseInline(h);
        }),
        rows: rows,
      },
      next: j,
    };
  }

  function startsBlock(lines, i) {
    var line = lines[i];
    return (
      FENCE.test(line) ||
      HR.test(line) ||
      HEADING.test(line) ||
      BQ.test(line) ||
      UL.test(line) ||
      OL.test(line) ||
      tableAt(lines, i) !== null
    );
  }

  function parseMarkdown(src) {
    var lines = String(src == null ? "" : src)
      .replace(/\r\n?/g, "\n")
      .split("\n");
    var blocks = [];
    var i = 0;
    while (i < lines.length) {
      var line = lines[i];
      if (!line.trim()) {
        i++;
        continue;
      }
      var fm = FENCE.exec(line);
      if (fm) {
        var ch = fm[1].charAt(0);
        var close = new RegExp("^\\s*" + (ch === "`" ? "`" : "~") + "{" + fm[1].length + ",}\\s*$");
        var buf = [];
        i++;
        while (i < lines.length) {
          if (close.test(lines[i])) {
            i++;
            break;
          }
          buf.push(lines[i]);
          i++;
        }
        blocks.push({ t: "code", lang: fm[2] || "", text: buf.join("\n") });
        continue;
      }
      if (HR.test(line)) {
        blocks.push({ t: "hr" });
        i++;
        continue;
      }
      var hm = HEADING.exec(line);
      if (hm) {
        blocks.push({ t: "heading", level: Math.min(hm[1].length, 4), c: parseInline(hm[2]) });
        i++;
        continue;
      }
      var tb = tableAt(lines, i);
      if (tb) {
        blocks.push(tb.block);
        i = tb.next;
        continue;
      }
      if (BQ.test(line)) {
        var quoted = [];
        while (i < lines.length && BQ.test(lines[i])) {
          quoted.push(BQ.exec(lines[i])[1]);
          i++;
        }
        blocks.push({ t: "quote", blocks: parseMarkdown(quoted.join("\n")) });
        continue;
      }
      var ul = UL.exec(line);
      var ol = ul ? null : OL.exec(line);
      if (ul || ol) {
        var ordered = !!ol;
        var start = ordered ? Number(ol[1]) : 1;
        var items = [];
        while (i < lines.length) {
          var u2 = ordered ? null : UL.exec(lines[i]);
          var o2 = ordered ? OL.exec(lines[i]) : null;
          if (ordered ? !o2 : !u2) break;
          items.push(parseInline(ordered ? o2[2] : u2[1]));
          i++;
        }
        blocks.push(ordered ? { t: "ol", start: start, items: items } : { t: "ul", items: items });
        continue;
      }
      var plines = [];
      do {
        plines.push(parseInline(lines[i]));
        i++;
      } while (i < lines.length && lines[i].trim() && !startsBlock(lines, i));
      blocks.push({ t: "p", lines: plines });
    }
    return blocks;
  }

  function make(doc, tag, cls) {
    var n = doc.createElement(tag);
    if (cls) n.className = cls;
    return n;
  }

  function renderInline(doc, parent, nodes) {
    for (var i = 0; i < nodes.length; i++) {
      var n = nodes[i];
      if (n.t === "text") {
        parent.appendChild(doc.createTextNode(n.v));
      } else if (n.t === "strong" || n.t === "em" || n.t === "strike") {
        var tag = n.t === "strong" ? "strong" : n.t === "em" ? "em" : "del";
        var wrap = make(doc, tag);
        renderInline(doc, wrap, n.c);
        parent.appendChild(wrap);
      } else if (n.t === "code") {
        var code = make(doc, "code");
        code.textContent = n.v;
        parent.appendChild(code);
      } else if (n.t === "link") {
        var a = make(doc, "a");
        a.setAttribute("href", n.href);
        a.setAttribute("target", "_blank");
        a.setAttribute("rel", "noopener noreferrer");
        renderInline(doc, a, n.c);
        parent.appendChild(a);
      }
    }
  }

  function renderLines(doc, parent, lines) {
    for (var j = 0; j < lines.length; j++) {
      if (j > 0) parent.appendChild(make(doc, "br"));
      renderInline(doc, parent, lines[j]);
    }
  }

  function renderBlock(doc, box, b) {
    if (b.t === "p") {
      var p = make(doc, "p");
      renderLines(doc, p, b.lines);
      box.appendChild(p);
    } else if (b.t === "heading") {
      var h = make(doc, "h" + b.level);
      renderInline(doc, h, b.c);
      box.appendChild(h);
    } else if (b.t === "ul" || b.t === "ol") {
      var list = make(doc, b.t);
      if (b.t === "ol" && b.start !== 1) list.setAttribute("start", String(b.start));
      for (var i = 0; i < b.items.length; i++) {
        var li = make(doc, "li");
        renderInline(doc, li, b.items[i]);
        list.appendChild(li);
      }
      box.appendChild(list);
    } else if (b.t === "code") {
      var pre = make(doc, "pre");
      var code = make(doc, "code");
      if (b.lang && /^[a-z0-9+#.-]+$/i.test(b.lang)) code.className = "lang-" + b.lang;
      code.textContent = b.text;
      pre.appendChild(code);
      box.appendChild(pre);
    } else if (b.t === "quote") {
      var q = make(doc, "blockquote");
      for (var qb = 0; qb < b.blocks.length; qb++) renderBlock(doc, q, b.blocks[qb]);
      box.appendChild(q);
    } else if (b.t === "hr") {
      box.appendChild(make(doc, "hr"));
    } else if (b.t === "table") {
      var wrap = make(doc, "div", "table-wrap");
      var table = make(doc, "table");
      var thead = make(doc, "thead");
      var htr = make(doc, "tr");
      var head = b.header;
      var align = b.align || [];
      for (var c = 0; c < head.length; c++) {
        var th = make(doc, "th", align[c] ? "al-" + align[c] : "");
        renderInline(doc, th, head[c]);
        htr.appendChild(th);
      }
      thead.appendChild(htr);
      table.appendChild(thead);
      if (b.rows.length) {
        var tbody = make(doc, "tbody");
        for (var r = 0; r < b.rows.length; r++) {
          var tr = make(doc, "tr");
          for (var cell = 0; cell < head.length; cell++) {
            var td = make(doc, "td", align[cell] ? "al-" + align[cell] : "");
            renderInline(doc, td, b.rows[r][cell] || []);
            tr.appendChild(td);
          }
          tbody.appendChild(tr);
        }
        table.appendChild(tbody);
      }
      wrap.appendChild(table);
      box.appendChild(wrap);
    }
  }

  function renderMarkdown(doc, box, text) {
    while (box.firstChild) box.removeChild(box.firstChild);
    var blocks = parseMarkdown(text);
    for (var i = 0; i < blocks.length; i++) renderBlock(doc, box, blocks[i]);
    return box;
  }

  return {
    safeHref: safeHref,
    parseInline: parseInline,
    parseMarkdown: parseMarkdown,
    renderMarkdown: renderMarkdown,
  };
});
