//! 注入到内置浏览器页面里的辅助脚本：
//! - 采集 `console.error` / `console.warn` / 未捕获异常（循环缓冲最近 100 条）；
//! - 生成精简 DOM/无障碍快照，为可见可交互元素分配短期编号 `[eabc-1]`、`[eabc-2]`…；
//! - 提供按编号或 CSS 选择器执行的点击、输入、下拉选择、滚动与按键动作；
//! - 内置输入动作：拒绝向 `input[type="password"]` 写入文本。

/// 页面文档开始加载前注入的初始化脚本（幂等）。
// l10n:ignore
pub const INIT_SCRIPT: &str = r##"(function() {
  if (window.__djg_browser_installed) return;
  window.__djg_browser_installed = true;

  if (window === window.top) {
    const changed = () => window.ipc?.postMessage('djg-location');
    window.addEventListener('popstate', changed);
    window.addEventListener('hashchange', changed);
  }
  var MAX_LOGS = 100;
  var logs = [];
  function pushLog(level, args) {
    try {
      var parts = [];
      for (var i = 0; i < args.length; i++) {
        var a = args[i];
        if (typeof a === 'string') parts.push(a);
        else {
          try { parts.push(JSON.stringify(a)); } catch (_) { parts.push(String(a)); }
        }
      }
      var msg = parts.join(' ').slice(0, 1000);
      logs.push({ ts: Date.now(), level: level, message: msg });
      if (logs.length > MAX_LOGS) logs.shift();
    } catch (_) {}
  }

  var origError = console.error;
  console.error = function() { pushLog('error', arguments); return origError.apply(console, arguments); };
  var origWarn = console.warn;
  console.warn = function() { pushLog('warn', arguments); return origWarn.apply(console, arguments); };
  window.addEventListener('error', function(e) {
    pushLog('error', [e.message || 'Uncaught error', e.filename ? (e.filename + ':' + e.lineno) : '']);
  });
  window.addEventListener('unhandledrejection', function(e) {
    pushLog('error', ['UnhandledRejection:', e.reason ? String(e.reason) : '']);
  });

  // 编号绑定文档和节点，不写入页面属性。重新排序不改号，删除、换页后旧编号失效。
  const prefix = 'e' + Math.random().toString(36).slice(2, 8) + '-';
  const ids = new WeakMap();
  let serial = 0, refs = new Map();
  const controls = 'a[href],button,input,textarea,select,summary,[tabindex],[contenteditable]:not([contenteditable=false]),[role]';
  function clean(s, n = 100) { return String(s || '').replace(/\s+/g, ' ').trim().slice(0, n); }
  function label(el) {
    const labelled = (el.getAttribute('aria-labelledby') || '').split(/\s+/)
      .map(id => id && el.getRootNode().getElementById(id)?.textContent).join(' ').trim();
    return clean(el.getAttribute('aria-label') || labelled || el.labels?.[0]?.innerText ||
      (el.matches('input,textarea,select') ? el.placeholder : el.innerText) ||
      el.title || el.alt || el.name || el.id);
  }
  function visible(el) {
    if (!el?.isConnected || !el.ownerDocument.defaultView || el.closest('[hidden],[inert]')) return false;
    const rect = el.getBoundingClientRect();
    if (!rect.width || !rect.height) return false;
    for (let node = el; node; node = node.parentElement || node.getRootNode().host || node.ownerDocument.defaultView.frameElement) {
      const style = node.ownerDocument.defaultView.getComputedStyle(node);
      if (style.visibility === 'hidden' || style.display === 'none' || style.opacity === '0') return false;
    }
    return true;
  }
  function disabled(el) { return el.matches(':disabled') || !!el.closest('[aria-disabled=true]'); }
  function roots(root = document, out = []) {
    out.push(root);
    for (const el of root.querySelectorAll('*')) {
      const inner = el.shadowRoot || (el.localName === 'iframe' && el.contentDocument);
      if (inner && visible(el)) roots(inner, out);
    }
    return out;
  }
  function query(selector) {
    for (const root of roots()) {
      for (const el of root.querySelectorAll(selector)) if (visible(el)) return el;
    }
  }
  function target(t, scroll = true) {
    const el = t.ref ? refs.get(t.ref) : query(t.selector);
    if (!visible(el)) throw Error('Element missing, hidden or stale. Refresh snapshot: ' + (t.ref || t.selector));
    if (disabled(el)) throw Error('Element is disabled');
    if (scroll) {
      el.scrollIntoView({block:'center',inline:'center',behavior:'instant'});
      const r = el.getBoundingClientRect();
      const root = el.getRootNode();
      const hit = root.elementFromPoint?.(r.left+r.width/2, r.top+r.height/2);
      if (hit && !el.contains(hit)) throw Error('Element is covered by ' + hit.localName);
    }
    return el;
  }
  function focused() {
    let el = document.activeElement || document.body;
    for (;;) {
      const child = el.shadowRoot?.activeElement || (el.localName === 'iframe' && el.contentDocument?.activeElement);
      if (!child) return el;
      el = child;
    }
  }
  function password(el) { return el.type === 'password' || /password/i.test(el.autocomplete || ''); }
  function checkField(el) {
    if (password(el))
      throw Error('Password field. Ask the user to enter credentials.');
    if (disabled(el) || el.readOnly || el.getAttribute('aria-readonly') === 'true') throw Error('Field is read-only');
  }
  function changed(el) {
    for (const name of ['input','change']) el.dispatchEvent(new Event(name, {bubbles:true,composed:true}));
  }
  window.__djg_snapshot = function(offset = 0) {
    const items = [], texts = [], next = new Map();
    const textStart = Math.floor(offset / 250) * 4000;
    let count = 0;
    for (const root of roots()) {
      const text = root.body?.innerText || (root.host && root.textContent);
      if (text) texts.push(clean(text, textStart + 4001));
      for (const el of root.querySelectorAll(controls)) {
        if (!visible(el) || el.matches('[role="presentation"],[role="none"]')) continue;
        if (count++ < offset || items.length >= 250) continue;
        if (!ids.has(el)) ids.set(el, prefix + (++serial));
        const ref = ids.get(el);
        next.set(ref, el);
        let role = el.getAttribute('role') || el.localName;
        if (el.localName === 'input') role = 'input[' + el.type + ']';
        let line = '[' + ref + '] ' + role + ' "' + label(el) + '"';
        if (password(el)) line += ' value=<redacted>';
        else if (el.matches('input[type=checkbox],input[type=radio]')) line += ' checked=' + el.checked;
        else if (el.matches('input,textarea,select') && el.value) line += ' value="' + clean(el.value) + '"';
        if (el.options && el.localName === 'select') line += ' options=' + JSON.stringify(Array.from(el.options).slice(0,25).map(o => [clean(o.label,40),clean(o.value,40)]));
        if (el.localName === 'a') line += ' href="' + clean(el.getAttribute('href'),150) + '"';
        for (const name of ['expanded','checked','selected','pressed','invalid','required']) {
          if (el.hasAttribute('aria-'+name)) line += ' '+name+'='+el.getAttribute('aria-'+name);
        }
        if (disabled(el)) line += ' (disabled)';
        if (el.readOnly) line += ' (readonly)';
        if (el === el.getRootNode().activeElement) line += ' (focused)';
        items.push(line);
      }
    }
    refs = next;
    const text = texts.join(' ');
    return {url:location.href,title:document.title, elements:items, element_count:count, offset,
      next_offset: count > offset+250 || text.length > textStart+4000 ? offset+250 : null,
      text:text.slice(textStart,textStart+4000), scroll:[window.scrollX,window.scrollY]};
  };
  window.__djg_action = function(a) {
    try {
      if (a.action === 'snapshot') return window.__djg_snapshot(a.offset);
      if (a.action === 'console_logs') {
        const out = logs.slice();
        if (a.clear) logs = [];
        return {ok:true, logs:out};
      }
      if (a.action === 'wait_for') {
        const el = a.selector ? query(a.selector) : null;
        const matched = a.selector ? !!el && (!a.text || (el.innerText ?? el.textContent ?? '').includes(a.text))
          : roots().some(r => (r.body?.innerText ?? r.host?.innerText ?? '').includes(a.text));
        return {ok:true, matched};
      }
      if (a.action === 'scroll') {
        const px = Math.min(5000, a.amount || 500);
        const [x,y] = ({up:[0,-px], down:[0,px], left:[-px,0], right:[px,0]})[a.direction || 'down'];
        const el = a.ref || a.selector ? target(a,false) : document.scrollingElement;
        const old = [el.scrollLeft, el.scrollTop];
        el.scrollBy({left:x,top:y,behavior:'instant'});
        return {ok:true,x:el.scrollLeft,y:el.scrollTop,moved:old[0]!==el.scrollLeft || old[1]!==el.scrollTop};
      }
      if (a.action === 'press_key') {
        const el = focused(), key = a.key;
        if (password(el)) checkField(el);
        const opts = {key,code:key,bubbles:true,cancelable:true,composed:true};
        const allowed = el.dispatchEvent(new KeyboardEvent('keydown',opts));
        if (allowed && key === 'Tab' && el === focused()) {
          const order = roots().flatMap(r => Array.from(r.querySelectorAll(controls))).filter(e=>visible(e) && !disabled(e) && e.tabIndex>=0);
          if (!order.length) throw Error('No focusable elements');
          order[(order.indexOf(el)+1)%order.length].focus();
        } else if (allowed && key === 'Enter' && el === focused()) {
          if (el.matches('button,a[href],summary,input[type=submit]')) el.click();
          else if (el.form && el.localName === 'input') submit(el);
        }
        el.dispatchEvent(new KeyboardEvent('keyup',opts));
        return {ok:true,dispatched:key,defaultPrevented:!allowed,focused:label(focused())};
      }
      const el = target(a);
      if (a.action === 'click') {
        el.focus?.({preventScroll:true});
        if (!el.isConnected || disabled(el)) throw Error('Element changed during focus');
        el.click();
        return {ok:true,clicked:el.localName};
      }
      checkField(el);
      if (a.action === 'select') {
        if (el.localName !== 'select') throw Error('Expected a select element');
        const opt = Array.from(el.options).find(o=>o.value===a.value && !o.matches(':disabled'));
        if (!opt) throw Error('No enabled option with that value');
        el.selectedIndex = opt.index;
      } else if (a.action === 'type') {
        if (!el.isContentEditable && !el.matches('input,textarea') || el.matches('input[type=file],input[type=checkbox],input[type=radio],input[type=hidden],input[type=submit],input[type=button]')) throw Error('Expected an editable field');
        el.focus();
        checkField(el);
        if (el !== focused()) throw Error('Could not focus field');
        if (el.isContentEditable) el.innerText = a.text;
        else {
          const win = el.ownerDocument.defaultView;
          const proto = (el.localName==='textarea' ? win.HTMLTextAreaElement : win.HTMLInputElement).prototype;
          Object.getOwnPropertyDescriptor(proto,'value').set.call(el,a.text);
          if (el.value !== a.text.replace(/\r\n?/g,'\n')) throw Error('Field rejected or normalized input. Check snapshot.');
        }
      } else throw Error('Unknown action');
      changed(el);
      if (el.isConnected && !el.isContentEditable && el.value !== (a.action==='type' ? a.text.replace(/\r\n?/g,'\n') : a.value))
        throw Error('Page changed the field value. Check snapshot.');
      if (a.submit) submit(el);
      return {ok:true,updated:el.localName};
    } catch (e) { return {ok:false,error:String(e)}; }
  };
  function submit(el) {
    const form = el.form || el.closest('form');
    if (form) {
      if (!form.noValidate && !form.checkValidity()) throw Error('Form validation failed');
      form.requestSubmit();
    } else {
      for (const name of ['keydown','keyup']) el.dispatchEvent(new KeyboardEvent(name,{key:'Enter',code:'Enter',bubbles:true,cancelable:true}));
    }
  }
})();"##;
