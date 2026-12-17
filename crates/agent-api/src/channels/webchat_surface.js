// @ts-nocheck — plain ES5 browser script served by the edge, not a TypeScript module.
/* A2UI 1.0 surface renderer for the public web chat widget.
 *
 * Surfaces arrive on the customer SSE stream as `kind:"surface"` message frames carrying the cumulative
 * envelope list of one surface (createSurface, updateComponents, updateDataModel, deleteSurface). This module
 * keeps the per-conversation surface state and renders the Basic Catalog components the server validates
 * (crates/agent-api/assets/a2ui/basic-v1.catalog.json) as DOM nodes only: every dynamic string goes in through
 * textContent, never innerHTML; URLs are literal https(s) only; `@path` bindings resolve against the surface's
 * dataModel. A Button's agent action is resolved (event context paths substituted) and handed to the widget,
 * which posts it back to /api/webchat/messages as `action`.
 *
 * The edge serves this file concatenated before webchat_widget.js (webchat.rs WIDGET_JS); tests import it with
 * jsdom. The server's interaction/a2ui.rs owns the same envelope and action shape.
 */
(function (root, factory) {
  var api = factory();
  root.NonAgenticWebchatSurface = api;
  if (typeof module !== "undefined" && module.exports) module.exports = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  function isObject(v) {
    return !!v && typeof v === "object" && !Array.isArray(v);
  }

  /* JSON-pointer (/slot, /a/b, array index) into the data model. */
  function pointer(path, model) {
    if (typeof path !== "string") return undefined;
    if (path === "" || path === "/") return model;
    if (path.charAt(0) !== "/") return undefined;
    var parts = path.slice(1).split("/");
    var cur = model;
    for (var i = 0; i < parts.length; i++) {
      var key = parts[i].replace(/~1/g, "/").replace(/~0/g, "~");
      if (cur == null) return undefined;
      if (Array.isArray(cur)) {
        var idx = Number(key);
        if (!isFinite(idx) || idx < 0) return undefined;
        cur = cur[idx];
      } else if (typeof cur === "object") {
        cur = cur[key];
      } else {
        return undefined;
      }
    }
    return cur;
  }

  /* A DynamicValue: {"@path": "/slot"} resolves against the data model; a function call is refused (v1 renderer
     functions are not evaluated by this widget). Anything else is a literal. */
  function resolve(value, model) {
    if (isObject(value)) {
      if (typeof value["@path"] === "string") return pointer(value["@path"], model);
      if (typeof value["@call"] === "string") return undefined;
    }
    return value;
  }

  function textOf(value, model) {
    var v = resolve(value, model);
    if (v == null) return "";
    if (typeof v === "string") return v;
    if (typeof v === "number" || typeof v === "boolean") return String(v);
    return "";
  }

  function newSurface() {
    return { components: {}, dataModel: {}, root: null };
  }

  /* Components arrive as an array of {id, component, …} objects or as an id-keyed map. */
  function indexComponents(raw) {
    var out = {};
    var root = null;
    if (Array.isArray(raw)) {
      for (var i = 0; i < raw.length; i++) {
        var c = raw[i];
        if (isObject(c) && typeof c.id === "string" && c.id) {
          out[c.id] = c;
          if (c.id === "root") root = "root";
        }
      }
    } else if (isObject(raw)) {
      for (var k in raw) {
        if (Object.prototype.hasOwnProperty.call(raw, k) && isObject(raw[k])) {
          var copy = {};
          for (var f in raw[k]) if (Object.prototype.hasOwnProperty.call(raw[k], f)) copy[f] = raw[k][f];
          if (!copy.id) copy.id = k;
          out[k] = copy;
          if (k === "root") root = "root";
        }
      }
    }
    if (!root && out.root) root = "root";
    if (!root) {
      for (var id in out) {
        if (Object.prototype.hasOwnProperty.call(out, id)) {
          root = id;
          break;
        }
      }
    }
    return { components: out, root: root };
  }

  /* Apply one frame's envelope list to the conversation's surface map. A repeated createSurface replaces the
     surface (the server's surface.show semantics); updateComponents merges by id; updateDataModel accepts both
     the A2UI 1.0 {path, value} form and the server's {data} form; deleteSurface removes. Returns true when any
     surface changed. */
  function applyEnvelopes(surfaces, envelopes) {
    if (!isObject(surfaces) || !Array.isArray(envelopes)) return false;
    var changed = false;
    for (var i = 0; i < envelopes.length; i++) {
      var entry = envelopes[i];
      if (!isObject(entry)) continue;
      if (isObject(entry.createSurface)) {
        var created = entry.createSurface;
        var sid = typeof created.surfaceId === "string" ? created.surfaceId : "";
        if (!sid) continue;
        var idx = indexComponents(created.components);
        var data = created.dataModel != null ? created.dataModel : created.data;
        surfaces[sid] = {
          components: idx.components,
          root: idx.root,
          dataModel: isObject(data) ? data : {}
        };
        changed = true;
      } else if (isObject(entry.updateComponents)) {
        var upd = entry.updateComponents;
        var usid = typeof upd.surfaceId === "string" ? upd.surfaceId : "";
        var target = surfaces[usid];
        if (!target) continue;
        var next = indexComponents(upd.components);
        for (var cid in next.components) {
          if (Object.prototype.hasOwnProperty.call(next.components, cid)) {
            target.components[cid] = next.components[cid];
          }
        }
        if (upd.components && upd.components.root) target.root = "root";
        if (!target.root && next.root) target.root = next.root;
        changed = true;
      } else if (isObject(entry.updateDataModel)) {
        var dm = entry.updateDataModel;
        var dsid = typeof dm.surfaceId === "string" ? dm.surfaceId : "";
        var dst = surfaces[dsid];
        if (!dst) continue;
        if (typeof dm.path === "string" && dm.path) {
          setPointer(dst.dataModel, dm.path, dm.value);
        } else if (isObject(dm.data)) {
          merge(dst.dataModel, dm.data);
        } else if (isObject(dm.value)) {
          merge(dst.dataModel, dm.value);
        }
        changed = true;
      } else if (isObject(entry.deleteSurface)) {
        var del = entry.deleteSurface;
        var did = typeof del.surfaceId === "string" ? del.surfaceId : "";
        if (did && surfaces[did]) {
          delete surfaces[did];
          changed = true;
        }
      }
    }
    return changed;
  }

  function merge(dst, src) {
    for (var k in src) {
      if (Object.prototype.hasOwnProperty.call(src, k)) dst[k] = src[k];
    }
  }

  /* Set a value at a JSON pointer (creating intermediate objects) and write the value through when the pointer
     names a bound component property; used by input components so a Button's context sees the latest values. */
  function setPointer(model, path, value) {
    if (typeof path !== "string" || path.charAt(0) !== "/") return;
    var parts = path.slice(1).split("/");
    var cur = model;
    for (var i = 0; i < parts.length - 1; i++) {
      var key = parts[i].replace(/~1/g, "/").replace(/~0/g, "~");
      if (!isObject(cur[key]) && !Array.isArray(cur[key])) cur[key] = {};
      cur = cur[key];
    }
    var last = parts[parts.length - 1].replace(/~1/g, "/").replace(/~0/g, "~");
    cur[last] = value;
  }

  function el(doc, tag, cls) {
    var n = doc.createElement(tag);
    if (cls) n.className = cls;
    return n;
  }

  function safeUrl(value) {
    if (typeof value !== "string") return "";
    if (/^https?:\/\//i.test(value)) return value;
    return "";
  }

  function childrenOf(component) {
    if (Array.isArray(component.children)) return component.children;
    if (isObject(component.children) && typeof component.children.componentId === "string") {
      return [component.children.componentId];
    }
    return [];
  }

  /* Render one surface into `container` (cleared first). opts: { onAction(action), onDataChange() }. */
  function render(doc, container, surfaceId, surface, opts) {
    opts = opts || {};
    while (container.firstChild) container.removeChild(container.firstChild);
    if (!isObject(surface)) return container;
    var wrapper = el(doc, "div", "surface");
    wrapper.setAttribute("data-surface-id", surfaceId);
    var seen = {};
    var tabsState = {};

    function renderComponent(id, depth) {
      if (typeof id !== "string" || !id) return null;
      if (seen[id] || depth > 24) return null;
      var c = surface.components[id];
      if (!isObject(c)) return null;
      seen[id] = true;
      try {
        return build(c, id, depth);
      } finally {
        delete seen[id];
      }
    }

    function childNode(c, depth) {
      return typeof c.child === "string" ? renderComponent(c.child, depth + 1) : null;
    }

    function build(c, id, depth) {
      var model = surface.dataModel || {};
      var kind = c.component;
      var node;
      if (kind === "Card") {
        node = el(doc, "div", "a2ui-card");
        var body = childNode(c, depth);
        if (body) node.appendChild(body);
        return node;
      }
      if (kind === "Column" || kind === "List") {
        node = el(doc, "div", kind === "List" && c.direction === "horizontal" ? "a2ui-row" : "a2ui-col");
        if (c.justify) node.setAttribute("data-justify", String(c.justify));
        appendChildren(node, c, depth);
        return node;
      }
      if (kind === "Row") {
        node = el(doc, "div", "a2ui-row");
        appendChildren(node, c, depth);
        return node;
      }
      if (kind === "Text") {
        node = el(doc, "div", "a2ui-text" + (c.variant === "caption" ? " a2ui-caption" : ""));
        node.textContent = textOf(c.text, model);
        return node;
      }
      if (kind === "Button") {
        node = el(doc, "button", "a2ui-btn" + (c.variant === "primary" ? " a2ui-primary" : c.variant === "borderless" ? " a2ui-borderless" : ""));
        node.setAttribute("type", "button");
        var label = childNode(c, depth);
        if (label) node.appendChild(label);
        var event = isObject(c.action) && isObject(c.action.event) ? c.action.event : null;
        if (event && typeof event.name === "string" && event.name) {
          node.addEventListener("click", function () {
            var context = {};
            if (isObject(event.context)) {
              for (var k in event.context) {
                if (Object.prototype.hasOwnProperty.call(event.context, k)) {
                  context[k] = resolve(event.context[k], model);
                }
              }
            }
            var userMessage = typeof event.userMessage !== "undefined" ? textOf(event.userMessage, model) : "";
            if (typeof opts.onAction === "function") {
              opts.onAction({
                surfaceId: surfaceId,
                name: event.name,
                sourceComponentId: id,
                context: context,
                userMessage: userMessage
              });
            }
          });
        } else {
          node.disabled = true;
        }
        return node;
      }
      if (kind === "Image") {
        var url = safeUrl(textOf(c.url, model));
        if (!url) return null;
        node = el(doc, "img", "a2ui-img");
        node.setAttribute("src", url);
        node.setAttribute("alt", textOf(c.description, model));
        node.setAttribute("loading", "lazy");
        node.setAttribute("referrerpolicy", "no-referrer");
        if (c.fit) node.setAttribute("data-fit", String(c.fit));
        return node;
      }
      if (kind === "Icon") {
        node = el(doc, "span", "a2ui-icon");
        node.setAttribute("aria-hidden", "true");
        node.textContent = typeof c.name === "string" ? c.name : "";
        return node;
      }
      if (kind === "Divider") {
        node = el(doc, "div", "a2ui-divider" + (c.axis === "vertical" ? " a2ui-divider-v" : ""));
        node.setAttribute("role", "separator");
        return node;
      }
      if (kind === "TextField") {
        node = el(doc, "label", "a2ui-field");
        var flabel = el(doc, "span", "a2ui-label");
        flabel.textContent = textOf(c.label, model);
        node.appendChild(flabel);
        var input = c.variant === "longText" ? el(doc, "textarea", "a2ui-input") : el(doc, "input", "a2ui-input");
        if (c.variant !== "longText") {
          input.setAttribute("type", c.variant === "number" ? "number" : c.variant === "obscured" ? "password" : "text");
        }
        var cur = textOf(c.value, model);
        input.value = cur;
        if (typeof c.placeholder === "undefined" || c.placeholder === null) input.setAttribute("placeholder", "");
        else input.setAttribute("placeholder", textOf(c.placeholder, model));
        if (isObject(c.value) && typeof c.value["@path"] === "string") {
          var tpath = c.value["@path"];
          input.addEventListener("input", function () {
            setPointer(model, tpath, input.value);
            if (typeof opts.onDataChange === "function") opts.onDataChange(surfaceId);
          });
        }
        node.appendChild(input);
        return node;
      }
      if (kind === "CheckBox") {
        node = el(doc, "label", "a2ui-check");
        var cb = el(doc, "input");
        cb.setAttribute("type", "checkbox");
        cb.checked = resolve(c.value, model) === true;
        if (isObject(c.value) && typeof c.value["@path"] === "string") {
          var bpath = c.value["@path"];
          cb.addEventListener("change", function () {
            setPointer(model, bpath, cb.checked);
            if (typeof opts.onDataChange === "function") opts.onDataChange(surfaceId);
          });
        }
        node.appendChild(cb);
        var cbtext = el(doc, "span");
        cbtext.textContent = textOf(c.label, model);
        node.appendChild(cbtext);
        return node;
      }
      if (kind === "ChoicePicker") {
        node = el(doc, "div", "a2ui-choice");
        var clabel = el(doc, "div", "a2ui-label");
        clabel.textContent = textOf(c.label, model);
        node.appendChild(clabel);
        var multiple = c.variant === "multipleSelection";
        var options = Array.isArray(c.options) ? c.options : [];
        var current = resolve(c.value, model);
        for (var oi = 0; oi < options.length; oi++) {
          (function (opt) {
            var row = el(doc, "label", "a2ui-check");
            var inp = el(doc, "input");
            inp.setAttribute("type", multiple ? "checkbox" : "radio");
            inp.setAttribute("name", "a2ui-" + surfaceId + "-" + id);
            var val = isObject(opt) ? opt.value : undefined;
            inp.value = typeof val === "string" ? val : "";
            inp.checked = multiple
              ? Array.isArray(current) && current.indexOf(inp.value) >= 0
              : current === inp.value;
            if (isObject(c.value) && typeof c.value["@path"] === "string") {
              var opath = c.value["@path"];
              inp.addEventListener("change", function () {
                if (multiple) {
                  var arr = Array.isArray(resolve(c.value, model)) ? resolve(c.value, model).slice() : [];
                  var at = arr.indexOf(inp.value);
                  if (inp.checked && at < 0) arr.push(inp.value);
                  if (!inp.checked && at >= 0) arr.splice(at, 1);
                  setPointer(model, opath, arr);
                } else {
                  setPointer(model, opath, inp.value);
                }
                if (typeof opts.onDataChange === "function") opts.onDataChange(surfaceId);
              });
            }
            row.appendChild(inp);
            var txt = el(doc, "span");
            txt.textContent = isObject(opt) ? textOf(opt.label, model) : String(opt == null ? "" : opt);
            row.appendChild(txt);
            node.appendChild(row);
          })(options[oi]);
        }
        return node;
      }
      if (kind === "Slider") {
        node = el(doc, "label", "a2ui-field");
        var slabel = el(doc, "span", "a2ui-label");
        slabel.textContent = textOf(c.label, model);
        node.appendChild(slabel);
        var slider = el(doc, "input", "a2ui-slider");
        slider.setAttribute("type", "range");
        slider.setAttribute("min", String(typeof c.min === "number" ? c.min : 0));
        slider.setAttribute("max", String(typeof c.max === "number" ? c.max : 100));
        if (typeof c.steps === "number" && c.steps > 0) {
          slider.setAttribute("step", String((Number(slider.max) - Number(slider.min)) / c.steps));
        }
        var sv = resolve(c.value, model);
        slider.value = typeof sv === "number" ? String(sv) : "0";
        if (isObject(c.value) && typeof c.value["@path"] === "string") {
          var spath = c.value["@path"];
          slider.addEventListener("input", function () {
            setPointer(model, spath, Number(slider.value));
            if (typeof opts.onDataChange === "function") opts.onDataChange(surfaceId);
          });
        }
        node.appendChild(slider);
        return node;
      }
      if (kind === "Tabs") {
        node = el(doc, "div", "a2ui-tabs");
        var tabs = Array.isArray(c.tabs) ? c.tabs : [];
        if (!tabs.length) return node;
        if (typeof tabsState[id] !== "number") tabsState[id] = 0;
        var bar = el(doc, "div", "a2ui-tabbar");
        var bodyBox = el(doc, "div", "a2ui-tabbody");
        var buttons = [];
        for (var ti = 0; ti < tabs.length; ti++) {
          (function (index) {
            var tb = el(doc, "button", "a2ui-tab");
            tb.setAttribute("type", "button");
            tb.textContent = textOf(tabs[index].title, model);
            tb.addEventListener("click", function () {
              tabsState[id] = index;
              paint();
            });
            buttons.push(tb);
            bar.appendChild(tb);
          })(ti);
        }
        function paint() {
          while (bodyBox.firstChild) bodyBox.removeChild(bodyBox.firstChild);
          for (var b = 0; b < buttons.length; b++) {
            buttons[b].setAttribute("aria-selected", b === tabsState[id] ? "true" : "false");
          }
          var active = tabs[tabsState[id]] || tabs[0];
          var content = renderComponent(active.child, depth + 1);
          if (content) bodyBox.appendChild(content);
        }
        node.appendChild(bar);
        node.appendChild(bodyBox);
        paint();
        return node;
      }
      if (kind === "Modal") {
        node = el(doc, "div", "a2ui-card a2ui-modal");
        appendChildren(node, c, depth);
        return node;
      }
      /* Unknown component: render its child/children if it has any, else omit it. */
      if (typeof c.child === "string") return childNode(c, depth);
      var kids = childrenOf(c);
      if (kids.length) {
        node = el(doc, "div", "a2ui-col");
        appendChildren(node, c, depth);
        return node;
      }
      return null;
    }

    function appendChildren(parent, c, depth) {
      var ids = childrenOf(c);
      for (var i = 0; i < ids.length; i++) {
        var n = renderComponent(ids[i], depth + 1);
        if (n) parent.appendChild(n);
      }
    }

    var root = surface.root || "root";
    var node = renderComponent(root, 0);
    if (node) {
      wrapper.appendChild(node);
      container.appendChild(wrapper);
    }
    return container;
  }

  return {
    applyEnvelopes: applyEnvelopes,
    render: render,
    resolve: resolve,
    pointer: pointer
  };
});
