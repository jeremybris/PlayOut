// The page side of playout_ui::dom (see dom.rs). The UI's code runs natively; this script is what it reaches the DOM
// through. It is installed once per window by dom::install() and is idempotent. Everything is under window.__po.
//
// Rust -> page: document::eval("return window.__po.run([...calls])") and friends.
// page -> Rust, asynchronous: po.post(id, data) over the eval channel dom::install() attaches (po.attach).
// page -> Rust, synchronous: po.sync(id, data), an XMLHttpRequest the window's "__po" asset handler answers at once
// (how Dioxus' own events work on desktop), so a Rust listener can call preventDefault() in time.
(() => {
  if (window.__po) return;
  const po = (window.__po = { version: 1 });

  // ---- channel to Rust ---------------------------------------------------------------------------------------
  let chan = null;
  const backlog = [];
  po.attach = (channel) => {
    chan = channel; // kept referenced: the channel is dropped on the Rust side when the page collects it
    for (const message of backlog.splice(0)) chan.send(message);
  };
  po.post = (id, data) => {
    const message = [id, data === undefined ? null : data];
    if (chan) chan.send(message);
    else backlog.push(message);
  };
  const base64 = (text) => {
    const bytes = new TextEncoder().encode(text);
    let binary = '';
    for (let i = 0; i < bytes.length; i += 0x8000)
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
    return btoa(binary);
  };
  po.sync = (id, data) => {
    try {
      const xhr = new XMLHttpRequest();
      xhr.open('POST', '/__po/sync', false);
      // In a header, as Dioxus sends its own events: some platforms' custom protocols drop request bodies.
      xhr.setRequestHeader('po-data', base64(JSON.stringify([id, data === undefined ? null : data])));
      xhr.send();
      return xhr.status === 200 && xhr.responseText ? JSON.parse(xhr.responseText) : {};
    } catch (err) {
      console.warn('[playout:dom] sync call failed', err);
      return {};
    }
  };

  // ---- the style attribute -------------------------------------------------------------------------------------
  // Dioxus writes a new `style` string and then puts back every declaration the element had and the string lacks. In
  // React a declaration that a render no longer has is gone: without this, a menu that is drawn with "opacity: 0"
  // until it is measured would stay unseen. So what an earlier string declared and the newest does not is removed as
  // soon as the running batch of edits is done. Declarations set with el.style.setProperty are left alone.
  const declared = new WeakMap(); // element -> the properties its newest style string declares
  const setAttribute = Element.prototype.setAttribute;
  Element.prototype.setAttribute = function (name, value) {
    if (name !== 'style' || !this.style) return setAttribute.call(this, name, value);
    setAttribute.call(this, name, value);
    const before = declared.get(this);
    declared.set(this, new Set(this.style));
    if (!before) return;
    queueMicrotask(() => {
      const now = declared.get(this);
      for (const property of before) if (!now.has(property)) this.style.removeProperty(property);
    });
  };

  // ---- elements ----------------------------------------------------------------------------------------------
  // Elements Rust was told about (an event's target), by number, so it can act on them later.
  const handles = new Map();
  let nextHandle = 1;
  po.handleOf = (el) => {
    if (!(el instanceof Element)) return 0;
    let handle = el.__poHandle;
    if (!handle) {
      handle = el.__poHandle = nextHandle++;
      handles.set(handle, new WeakRef(el));
      if (handles.size > 2048)
        for (const [key, ref] of handles) {
          const kept = ref.deref();
          if (!kept || !kept.isConnected) handles.delete(key);
        }
    } else if (!handles.has(handle)) handles.set(handle, new WeakRef(el));
    return handle;
  };

  // A target descriptor (dom.rs NodeRef): { b: base, p: [[op, arg], ...] }.
  po.node = (target) => {
    if (!target) return null;
    const base = target.b;
    let el = null;
    if (base === 'w') el = window;
    else if (base === 'd') el = document;
    else if (base === 'h') el = document.documentElement;
    else if (base === 'b') el = document.body;
    else if (base === 'a') el = document.activeElement;
    else if (base && base.r !== undefined) el = document.querySelector('[data-ref="' + base.r + '"]');
    else if (base && base.h !== undefined) {
      const ref = handles.get(base.h);
      el = ref ? ref.deref() || null : null;
    } else if (base && base.q !== undefined) el = document.querySelector(base.q);
    for (const [op, arg] of target.p || []) {
      if (!el) return null;
      if (op === 'q') el = el.querySelector ? el.querySelector(arg) : null;
      else if (op === 'c') el = el.closest ? el.closest(arg) : null;
      else if (op === 'p') el = el.parentElement || null;
    }
    return el || null;
  };

  const rectOf = (el) => {
    if (el === window || el === document)
      return { x: 0, y: 0, width: window.innerWidth, height: window.innerHeight, top: 0, left: 0, right: window.innerWidth, bottom: window.innerHeight };
    const r = el.getBoundingClientRect();
    return { x: r.x, y: r.y, width: r.width, height: r.height, top: r.top, left: r.left, right: r.right, bottom: r.bottom };
  };
  const metricsOf = (el) => {
    if (el === window || el === document) el = document.documentElement;
    const style = getComputedStyle(el);
    const px = (value) => Number.parseFloat(value) || 0;
    return {
      rect: rectOf(el),
      clientWidth: el.clientWidth, clientHeight: el.clientHeight,
      offsetWidth: el.offsetWidth || 0, offsetHeight: el.offsetHeight || 0,
      offsetLeft: el.offsetLeft || 0, offsetTop: el.offsetTop || 0,
      scrollWidth: el.scrollWidth, scrollHeight: el.scrollHeight,
      scrollLeft: el.scrollLeft, scrollTop: el.scrollTop,
      marginLeft: px(style.marginLeft), marginRight: px(style.marginRight),
      marginTop: px(style.marginTop), marginBottom: px(style.marginBottom),
      paddingLeft: px(style.paddingLeft), paddingRight: px(style.paddingRight),
      paddingTop: px(style.paddingTop), paddingBottom: px(style.paddingBottom),
      columnGap: px(style.columnGap), rowGap: px(style.rowGap),
      className: typeof el.className === 'string' ? el.className : '',
      tag: el.tagName ? el.tagName.toLowerCase() : '',
      data: el.dataset ? Object.assign({}, el.dataset) : {},
      nodeRef: el.getAttribute ? el.getAttribute('data-ref') : null,
      focusKey: el.getAttribute ? el.getAttribute('data-focus-key') : null,
    };
  };

  // One operation on one element. Reads answer null when the element is not there; writes do nothing then.
  const ops = {
    // reads
    exists: () => true,
    rect: (el) => rectOf(el),
    metrics: (el) => metricsOf(el),
    childrenMetrics: (el) => Array.from(el.children || []).map(metricsOf),
    queryAllMetrics: (el, a) => Array.from(el.querySelectorAll(a.selector)).map(metricsOf),
    count: (el, a) => el.querySelectorAll(a.selector).length,
    style: (el, a) => {
      const style = getComputedStyle(el === window || el === document ? document.documentElement : el);
      return a.props.map((prop) => style.getPropertyValue(prop));
    },
    connected: (el) => (el === window || el === document ? true : !!el.isConnected),
    isActive: (el) => document.activeElement === el,
    containsActive: (el) => !!document.activeElement && el.contains(document.activeElement),
    contains: (el, a) => {
      const other = po.node(a.other);
      return !!other && el.contains(other);
    },
    matches: (el, a) => !!el.matches && el.matches(a.selector),
    hasClass: (el, a) => !!el.classList && el.classList.contains(a.name),
    attr: (el, a) => (el.getAttribute ? el.getAttribute(a.name) : null),
    value: (el) => (el.value === undefined ? null : String(el.value)),
    text: (el) => el.textContent,
    hasPointerCapture: (el, a) => !!el.hasPointerCapture && el.hasPointerCapture(a.id),
    handle: (el) => po.handleOf(el),
    // writes
    focus: (el, a) => { if (el.focus) el.focus({ preventScroll: !!(a && a.preventScroll) }); },
    blur: (el) => { if (el.blur) el.blur(); },
    click: (el) => { if (el.click) el.click(); },
    scrollIntoView: (el, a) => { if (el.scrollIntoView) el.scrollIntoView(a || {}); },
    scrollTo: (el, a) => { el.scrollTo(a); },
    scrollBy: (el, a) => { el.scrollBy(a); },
    setScroll: (el, a) => {
      if (el === window || el === document) el = document.scrollingElement || document.documentElement;
      if (a.left !== undefined && a.left !== null) el.scrollLeft = a.left;
      if (a.top !== undefined && a.top !== null) el.scrollTop = a.top;
    },
    addScroll: (el, a) => {
      if (el === window || el === document) el = document.scrollingElement || document.documentElement;
      if (a.left) el.scrollLeft += a.left;
      if (a.top) el.scrollTop += a.top;
    },
    addClass: (el, a) => { el.classList.add(...a.names); },
    removeClass: (el, a) => { el.classList.remove(...a.names); },
    toggleClass: (el, a) => { el.classList.toggle(a.name, !!a.on); },
    setAttr: (el, a) => { el.setAttribute(a.name, a.value); },
    removeAttr: (el, a) => { el.removeAttribute(a.name); },
    setData: (el, a) => {
      if (a.value === null || a.value === undefined) delete el.dataset[a.name];
      else el.dataset[a.name] = a.value;
    },
    setStyle: (el, a) => {
      if (a.value === null || a.value === undefined) el.style.removeProperty(a.name);
      else el.style.setProperty(a.name, a.value);
    },
    setValue: (el, a) => { el.value = a.value; },
    select: (el) => { if (el.select) el.select(); },
    setPointerCapture: (el, a) => { try { el.setPointerCapture(a.id); } catch (err) { /* the pointer is gone */ } },
    releasePointerCapture: (el, a) => {
      try { if (el.hasPointerCapture(a.id)) el.releasePointerCapture(a.id); } catch (err) { /* the pointer is gone */ }
    },
  };

  // Portals (portal.rs): the layer is the last child of the element Dioxus renders into, so the page's delegated
  // listeners still hear events from inside it, and it is outside every transformed or clipping ancestor.
  po.portalLayer = () => {
    let layer = document.getElementById('po-portals');
    if (!layer) {
      layer = document.createElement('div');
      layer.id = 'po-portals';
      layer.style.display = 'contents';
      (document.getElementById('root') || document.getElementById('main') || document.body).appendChild(layer);
    }
    return layer;
  };
  ops.portalIn = (el) => { po.portalLayer().appendChild(el); };
  ops.portalOut = (el) => { if (el.parentElement && el.parentElement.id === 'po-portals') el.remove(); };

  // calls: [[target, op, args], ...] -> one result per call, all in this one task (no paint in between).
  po.run = (calls) =>
    calls.map(([target, op, args]) => {
      const el = po.node(target);
      if (!el) return null;
      try {
        const result = ops[op](el, args);
        return result === undefined ? null : result;
      } catch (err) {
        console.warn('[playout:dom] ' + op + ' failed', err);
        return null;
      }
    });

  // ---- events ------------------------------------------------------------------------------------------------
  const NOT_TEXT = ['button', 'checkbox', 'radio', 'range', 'submit', 'reset', 'file', 'color'];
  const targetInfo = (t) => {
    if (t === window) return { tag: '#window' };
    if (t === document) return { tag: '#document' };
    if (!(t instanceof Element)) return { tag: '' };
    const tag = t.tagName.toLowerCase();
    const inputType = tag === 'input' ? t.type || 'text' : '';
    const ref = t.closest('[data-ref]');
    const key = t.closest('[data-focus-key]');
    return {
      tag,
      inputType,
      // input/keyboard.ts isEditable
      editable: (tag === 'input' && !NOT_TEXT.includes(inputType)) || tag === 'textarea' || !!t.isContentEditable,
      handle: po.handleOf(t),
      nodeRef: ref ? ref.getAttribute('data-ref') : null,
      focusKey: key ? key.getAttribute('data-focus-key') : null,
      id: t.id || '',
      className: typeof t.className === 'string' ? t.className : '',
      inDialog: !!t.closest('[role="dialog"]'),
    };
  };
  const EVENT_FIELDS = [
    'type', 'key', 'code', 'repeat', 'ctrlKey', 'shiftKey', 'altKey', 'metaKey', 'isComposing',
    'button', 'buttons', 'clientX', 'clientY', 'pageX', 'pageY', 'screenX', 'screenY', 'movementX', 'movementY',
    'offsetX', 'offsetY', 'pointerType', 'pointerId', 'isPrimary', 'pressure',
    'deltaX', 'deltaY', 'deltaMode', 'timeStamp', 'matches', 'animationName', 'propertyName', 'elapsedTime',
    'persisted', 'detail',
  ];
  const serialize = (e) => {
    const out = {};
    for (const field of EVENT_FIELDS) {
      const value = e[field];
      if (value !== undefined && typeof value !== 'object' && typeof value !== 'function') out[field] = value;
    }
    out.target = targetInfo(e.target);
    out.currentIsTarget = e.target === e.currentTarget;
    out.hasFocus = document.hasFocus();
    out.hidden = document.visibilityState === 'hidden';
    if (e.gamepad) out.gamepad = { index: e.gamepad.index, id: e.gamepad.id, mapping: e.gamepad.mapping };
    return out;
  };

  // Everything started for Rust, by its id: what po.stop(id) undoes.
  const live = new Map();
  po.stop = (id) => {
    const stop = live.get(id);
    if (stop) {
      live.delete(id);
      try { stop(); } catch (err) { console.warn('[playout:dom] stop failed', err); }
    }
  };

  // options: { capture, passive, once, sync, selfOnly, frame }
  po.listen = (id, target, type, options) => {
    const el = po.node(target);
    if (!el) {
      console.warn('[playout:dom] listen("' + type + '"): the element is not in the page', target);
      return false;
    }
    const o = options || {};
    let pending = null;
    let frame = 0;
    const handler = (e) => {
      if (o.selfOnly && e.target !== e.currentTarget) return;
      if (o.sync) {
        const reply = po.sync(id, serialize(e));
        if (reply.p) e.preventDefault();
        if (reply.s) e.stopPropagation();
        return;
      }
      if (o.frame) {
        // At most one a frame, the newest: scroll, resize and pointer moves arrive faster than they are used.
        pending = serialize(e);
        if (!frame)
          frame = requestAnimationFrame(() => {
            frame = 0;
            const data = pending;
            pending = null;
            if (data) po.post(id, data);
          });
        return;
      }
      po.post(id, serialize(e));
    };
    const listenerOptions = { capture: !!o.capture, passive: o.sync ? false : o.passive !== false, once: !!o.once };
    el.addEventListener(type, handler, listenerOptions);
    live.set(id, () => {
      el.removeEventListener(type, handler, listenerOptions);
      if (frame) cancelAnimationFrame(frame);
    });
    return true;
  };

  // ---- observers, media queries, frames ----------------------------------------------------------------------
  po.observeResize = (id, target, selector) => {
    const el = po.node(target);
    if (!el || typeof ResizeObserver === 'undefined') return false;
    const observer = new ResizeObserver((entries) => {
      po.post(id, entries.map((entry) => {
        const box = entry.borderBoxSize && entry.borderBoxSize[0];
        return {
          width: entry.contentRect.width,
          height: entry.contentRect.height,
          borderWidth: box ? box.inlineSize : entry.contentRect.width,
          borderHeight: box ? box.blockSize : entry.contentRect.height,
          nodeRef: entry.target.getAttribute('data-ref'),
          data: Object.assign({}, entry.target.dataset),
        };
      }));
    });
    if (selector) for (const child of el.querySelectorAll(selector)) observer.observe(child);
    else observer.observe(el);
    live.set(id, () => observer.disconnect());
    return true;
  };

  po.media = (id, query) => {
    const list = window.matchMedia(query);
    const handler = (e) => po.post(id, { matches: e.matches });
    list.addEventListener('change', handler);
    live.set(id, () => list.removeEventListener('change', handler));
    return list.matches;
  };

  po.pads = () => {
    const out = [];
    const list = typeof navigator.getGamepads === 'function' ? navigator.getGamepads() : [];
    for (const pad of list)
      out.push(
        pad
          ? {
              index: pad.index,
              id: pad.id,
              connected: pad.connected,
              mapping: pad.mapping,
              timestamp: pad.timestamp,
              buttons: pad.buttons.map((b) => ({ pressed: b.pressed, value: b.value })),
              axes: Array.from(pad.axes),
              canRumble: !!(pad.vibrationActuator && typeof pad.vibrationActuator.playEffect === 'function'),
            }
          : null
      );
    return out;
  };
  po.rumble = (index, duration, weak, strong) => {
    const list = typeof navigator.getGamepads === 'function' ? navigator.getGamepads() : [];
    const actuator = list[index] && list[index].vibrationActuator;
    if (!actuator || typeof actuator.playEffect !== 'function') return;
    actuator
      .playEffect('dual-rumble', { duration, startDelay: 0, strongMagnitude: strong, weakMagnitude: weak })
      .catch((err) => console.warn('[playout:gamepad] rumble failed', err));
  };

  // options: { pads: bool, interval: ms | 0 (0 = every animation frame), once: bool }
  po.frames = (id, options) => {
    const o = options || {};
    let handle = 0;
    let stopped = false;
    const tick = (now) => {
      if (stopped) return;
      const data = { now, hasFocus: document.hasFocus(), hidden: document.visibilityState === 'hidden' };
      if (o.pads) data.pads = po.pads();
      po.post(id, data);
      if (o.once) live.delete(id);
      else if (!o.interval) handle = requestAnimationFrame(tick);
    };
    if (o.interval) handle = setInterval(() => tick(performance.now()), o.interval);
    else handle = requestAnimationFrame(tick);
    live.set(id, () => {
      stopped = true;
      if (o.interval) clearInterval(handle);
      else cancelAnimationFrame(handle);
    });
    return true;
  };

  po.battery = (id) => {
    if (typeof navigator.getBattery !== 'function') return false;
    let manager = null;
    let stopped = false;
    const report = () => { if (manager && !stopped) po.post(id, { level: manager.level, charging: manager.charging }); };
    navigator.getBattery().then((found) => {
      if (stopped) return;
      manager = found;
      manager.addEventListener('levelchange', report);
      manager.addEventListener('chargingchange', report);
      report();
    }).catch((err) => console.warn('[playout:system] navigator.getBattery unavailable', err));
    live.set(id, () => {
      stopped = true;
      if (manager) {
        manager.removeEventListener('levelchange', report);
        manager.removeEventListener('chargingchange', report);
      }
    });
    return true;
  };

  po.windowInfo = () => ({
    innerWidth: window.innerWidth,
    innerHeight: window.innerHeight,
    devicePixelRatio: window.devicePixelRatio,
    hasFocus: document.hasFocus(),
    hidden: document.visibilityState === 'hidden',
    userAgent: navigator.userAgent,
    language: navigator.language,
    scrollX: window.scrollX,
    scrollY: window.scrollY,
  });
})();
