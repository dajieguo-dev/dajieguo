//! 注入到内置浏览器页面里的辅助脚本：
//! - 采集 `console.error` / `console.warn` / 未捕获异常（循环缓冲最近 100 条）；
//! - 生成精简 DOM/无障碍快照，为可见可交互元素分配短期编号 `[eabc-1]`、`[eabc-2]`…；
//! - 提供按编号或 CSS 选择器执行的点击、输入、下拉选择、滚动与按键动作；
//! - 内置输入动作：拒绝向 `input[type="password"]` 写入文本。

/// 页面文档开始加载前注入的初始化脚本（幂等）。
// l10n:ignore
pub static INIT_SCRIPT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    SOURCE.replace(
        "/* DJG_SENSITIVE_PARAMETERS */",
        &format!(
            "const sensitiveParts = {}; const sensitiveNames = {};",
            serde_json::json!(super::SENSITIVE_PARAMETER_PARTS),
            serde_json::json!(super::SENSITIVE_PARAMETER_NAMES),
        ),
    )
});

// l10n:ignore
const SOURCE: &str = r##"(function() {
  if (window.__djg_browser_installed) return;
  window.__djg_browser_installed = true;

  if (window === window.top) {
    const changed = () => window.ipc?.postMessage('djg-location');
    window.addEventListener('popstate', changed);
    window.addEventListener('hashchange', changed);
  }
  /* DJG_SENSITIVE_PARAMETERS */
  function scrub(s) {
    return String(s)
      .replace(/(https?:\/\/)[^\s/@]+@/gi, '$1')
      .replace(/((?:[?&#]|^)([^?&#=\s"'<>]+)=)[^&#\s"'<>]*/g, (all, prefix, encoded) => {
        let key = encoded.toLowerCase();
        try { key = decodeURIComponent(key); } catch (_) {}
        return sensitiveNames.includes(key) || sensitiveParts.some(part => key.includes(part))
          ? prefix + '[redacted]' : all;
      })
      .replace(/\b(bearer\s+)[^\s"',]+/gi, '$1[redacted]');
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
      var msg = scrub(parts.join(' ')).slice(0, 1000);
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
  const newPrefix = () => 'e' + Math.random().toString(36).slice(2, 8) + '-';
  let prefix = newPrefix(), ids = new WeakMap(), epoch;
  let serial = 0, refs = new Map();
  const controls = 'a[href],iframe,button,input,textarea,select,summary,[tabindex],[contenteditable]:not([contenteditable=false]),[role]';
  function clean(s, n = 100) { return String(s || '').replace(/\s+/g, ' ').trim().slice(0, n); }
  function label(el) {
    if (password(el)) return 'Sensitive field';
    const labelled = (el.getAttribute('aria-labelledby') || '').split(/\s+/)
      .map(id => id && el.getRootNode().getElementById(id)?.textContent).join(' ').trim();
    return clean(scrub(el.getAttribute('aria-label') || labelled || el.labels?.[0]?.innerText ||
      (el.matches('input,textarea,select') ? el.placeholder : el.innerText) ||
      el.title || el.alt || el.name || el.id || ""));
  }
  function visible(el) {
    if (!el?.isConnected || !el.ownerDocument.defaultView || el.closest('[hidden],[inert]')) return false;
    const rect = el.getBoundingClientRect();
    if (!rect.width || !rect.height) return false;
    for (let node = el; node; node = node.parentElement || node.getRootNode().host || node.ownerDocument.defaultView.frameElement) {
      if (node.matches('[hidden],[inert]')) return false;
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
  function* matches(selector) {
    for (const root of roots()) {
      for (const el of root.querySelectorAll(selector)) if (visible(el)) yield el;
    }
  }
  function identity(el) {
    const row = el.closest('tr,li,[role=row],[role=listitem],[data-id]');
    return JSON.stringify([el.localName,el.id,el.name,el.type,el.href,el.form?.action,el.form?.method,
      el.formAction,el.formMethod,el.formTarget,el.matches('button,input[type=submit]') ? el.value : null,
      el.isContentEditable ? '' : label(el), row?.getAttribute('data-id'), clean(row?.innerText,200)]);
  }
  function assertTarget(el, before) {
    if (!visible(el) || disabled(el) || identity(el) !== before)
      throw Error('Element changed or is disabled. Refresh snapshot.');
    const r = el.getBoundingClientRect(), win = el.ownerDocument.defaultView;
    let x = (Math.max(0,r.left)+Math.min(win.innerWidth,r.right))/2;
    let y = (Math.max(0,r.top)+Math.min(win.innerHeight,r.bottom))/2;
    for (let node = el; node;) {
      const root = node.getRootNode();
      if (root.elementFromPoint) {
        const hit = root.elementFromPoint(x,y);
        if (!hit || !node.contains(hit)) throw Error('Element is covered or outside the viewport.');
      }
      if (root.host) { node = root.host; continue; }
      node = root.defaultView.frameElement;
      if (node) {
        const box = node.getBoundingClientRect();
        x = box.left+(node.clientLeft+x)*box.width/node.offsetWidth;
        y = box.top+(node.clientTop+y)*box.height/node.offsetHeight;
      }
    }
  }
  function target(t, scroll = true) {
    let el;
    if (t.ref) el = refs.get(t.ref)?.el;
    else {
      const choices = matches(t.selector);
      el = choices.next().value;
      if (!choices.next().done) throw Error('Multiple visible matches. Use a snapshot ref or a more specific selector.');
    }
    if (!visible(el)) throw Error('Element missing, hidden or stale. Refresh snapshot: ' + (t.ref || t.selector));
    const before = t.ref ? refs.get(t.ref).identity : identity(el);
    if (disabled(el) || before !== identity(el)) throw Error('Element disabled or changed. Refresh snapshot.');
    if (scroll) {
      el.scrollIntoView({block:'center',inline:'center',behavior:'instant'});
      assertTarget(el, before);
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
  function password(el) { return el.type === 'password' || /password|one-time-code|cc-(number|csc|exp)/i.test(el.autocomplete || ''); }
  function checkField(el) {
    if (password(el))
      throw Error('Sensitive field. Hand control to the user.');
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
      const text = root.body?.innerText ?? root.host?.innerText;
      if (text) texts.push(clean(text, textStart + 4001));
      for (const el of root.querySelectorAll(controls)) {
        if (!visible(el) || el.matches('[role="presentation"],[role="none"]')) continue;
        if (count++ < offset || items.length >= 250) continue;
        const fingerprint = identity(el);
        if (ids.get(el)?.identity !== fingerprint) ids.set(el, {ref:prefix + (++serial), identity:fingerprint});
        const ref = ids.get(el).ref;
        next.set(ref, {el,identity:fingerprint});
        let role = el.getAttribute('role') || el.localName;
        if (el.localName === 'input') role = 'input[' + el.type + ']';
        let line = '[' + ref + '] ' + role + ' "' + label(el) + '"';
        if (el.localName === 'iframe') line += el.contentDocument ? ' (same-origin)' : ' (cross-origin, manual control)';
        if (password(el)) line += ' value=<redacted>';
        else if (el.matches('input[type=checkbox],input[type=radio]')) line += ' checked=' + el.checked;
        else if (el.matches('input,textarea,select') && el.value) line += ' value="' + clean(scrub(el.value)) + '"';
        if (!password(el) && el.options && el.localName === 'select') line += ' options=' + JSON.stringify(Array.from(el.options).slice(0,25).map(o => [clean(o.label,40),clean(o.value,40)]));
        if (el.localName === 'a') line += ' href="' + clean(scrub(el.getAttribute('href')),150) + '"';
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
    return {url:scrub(location.href),title:scrub(document.title), elements:items, element_count:count, offset,
      next_offset: count > offset+250 || text.length > textStart+4000 ? offset+250 : null,
      text:scrub(text.slice(textStart,textStart+4000)), scroll:[window.scrollX,window.scrollY]};
  };
  window.__djg_action = function(a) {
    try {
      if (a.control_epoch !== epoch) {
        epoch = a.control_epoch;
        prefix = newPrefix();
        ids = new WeakMap();
        refs = new Map();
        serial = 0;
      }
      if (a.action === 'snapshot') return window.__djg_snapshot(a.offset);
      if (a.action === 'console_logs') {
        const out = logs.slice();
        if (a.clear) logs = [];
        return {ok:true, logs:out};
      }
      if (a.action === 'wait_for') {
        const enabled = a.state === 'enabled';
        let found = false;
        if (a.selector) {
          for (const el of matches(a.selector)) {
            if ((!enabled || !disabled(el)) && (!a.text || (el.innerText ?? el.textContent ?? '').includes(a.text))) {
              found = true; break;
            }
          }
        } else if (a.text) found = roots().some(r => (r.body?.innerText ?? r.host?.innerText ?? '').includes(a.text));
        else found = true;
        const matched = (a.state === 'hidden' ? !found : found) && (!a.url_contains || location.href.includes(a.url_contains));
        return {ok:true,matched,url:scrub(location.href)};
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
        if (el.localName === 'iframe' || el.matches('input[type=file]')) throw Error('Hand control to the user.');
        if (disabled(el)) throw Error('Element is disabled');
        if (password(el)) checkField(el);
        if (a.managed_external && key === 'Enter' && opensNewTab(el)) return {ok:false, opens_new_tab:true};
        const before = identity(el);
        const plan = key === 'Enter' && el.localName === 'input' && el.form ? submission(el) : null;
        const opts = {key,code:key,bubbles:true,cancelable:true,composed:true};
        const allowed = el.dispatchEvent(new KeyboardEvent('keydown',opts));
        if (allowed && key === 'Tab' && el === focused()) {
          const order = roots().flatMap(r => Array.from(r.querySelectorAll(controls))).filter(e=>visible(e) && !disabled(e) && e.tabIndex>=0);
          if (!order.length) throw Error('No focusable elements');
          order[(order.indexOf(el)+1)%order.length].focus();
        } else if (allowed && key === 'Enter' && el === focused()) {
          if (el.matches('button,a[href],summary,input[type=submit]')) {
            assertTarget(el,before);
            el.click();
          } else if (plan) {
            assertTarget(el,before);
            checkField(el);
            submit(el,plan);
          }
        }
        el.dispatchEvent(new KeyboardEvent('keyup',opts));
        return {ok:true,dispatched:key,synthetic:true,verify_result:true,defaultPrevented:!allowed,focused:label(focused())};
      }
      const el = target(a);
      if (el.matches('input[type=file],iframe') || el.control?.type === 'file')
        throw Error('Hand control to the user for file selection or frame interaction.');
      if (a.action === 'hover') {
        const rect = el.getBoundingClientRect();
        for (const name of ['mouseover','mouseenter','mousemove']) {
          el.dispatchEvent(new MouseEvent(name,{bubbles:name!=='mouseenter',composed:true,
            clientX:rect.left+rect.width/2,clientY:rect.top+rect.height/2}));
        }
        return {ok:true,synthetic:true,verify_result:true};
      }
      const before = identity(el), plan = a.submit ? submission(el) : null;
      if (a.action === 'click') {
        if (a.managed_external && opensNewTab(el)) return {ok:false, opens_new_tab:true};
        el.focus?.({preventScroll:true});
        assertTarget(el,before);
        el.click();
        return {ok:true,clicked:el.localName,verify_result:true};
      }
      checkField(el);
      if (a.action === 'select') {
        if (el.localName !== 'select') throw Error('Expected a select element');
        if (el.multiple) throw Error('Multiple selection would overwrite other choices. Hand control to the user.');
        const options = Array.from(el.options).filter(o=>o.value===a.value && !o.matches(':disabled'));
        if (options.length !== 1) throw Error('Expected one enabled option with that value.');
        el.selectedIndex = options[0].index;
      } else if (a.action === 'type') {
        if (!el.isContentEditable && !el.matches('input,textarea') || el.matches('input[type=file],input[type=checkbox],input[type=radio],input[type=hidden],input[type=submit],input[type=button]')) throw Error('Expected an editable field');
        el.focus();
        checkField(el);
        if (el !== focused()) throw Error('Could not focus field');
        assertTarget(el,before);
        if (el.maxLength >= 0 && a.text.length > el.maxLength) throw Error('Text exceeds field maxlength.');
        if (!el.dispatchEvent(new InputEvent('beforeinput',{inputType:'insertText',data:a.text,bubbles:true,cancelable:true,composed:true})))
          throw Error('Page rejected input.');
        checkField(el);
        assertTarget(el,before);
        if (el !== focused()) throw Error('Field lost focus before input.');
        if (el.isContentEditable) el.innerText = a.text;
        else {
          const win = el.ownerDocument.defaultView;
          const proto = (el.localName==='textarea' ? win.HTMLTextAreaElement : win.HTMLInputElement).prototype;
          Object.getOwnPropertyDescriptor(proto,'value').set.call(el,a.text);
          if (el.value !== a.text.replace(/\r\n?/g,'\n')) throw Error('Field rejected or normalized input. Check snapshot.');
        }
      } else throw Error('Unknown action');
      changed(el);
      if (!el.isConnected) throw Error('Field replaced after edit. Inspect before retrying.');
      if ((el.isContentEditable ? el.innerText : el.value) !== (a.action==='type' ? a.text.replace(/\r\n?/g,'\n') : a.value))
        throw Error('Page changed the field value. Check snapshot.');
      if (a.submit) {
        checkField(el);
        submit(el,plan);
      }
      return {ok:true,updated:el.localName,submit_requested:!!a.submit,verify_result:true};
    } catch (e) { return {ok:false,error:String(e)}; }
  };
  function opensNewTab(el) {
    const link = el.closest('a[href],area[href]');
    if (!link) return false;
    const target = (link.target || link.ownerDocument.querySelector('base[target]')?.target || '').toLowerCase();
    return target !== '' && !['_self','_parent','_top'].includes(target);
  }
  function submission(el) {
    const form = el.form || el.closest('form');
    if (!form) return {form};
    const buttons = Array.from(form.elements).filter(e => e.type === 'submit');
    for (const e of form.getRootNode().querySelectorAll('input[type=image]')) {
      if (e.form === form && !buttons.includes(e)) buttons.push(e);
    }
    const button = buttons[0];
    return {form,button,count:buttons.length,
      signature:JSON.stringify([form.action,form.method,form.target,form.noValidate,button && identity(button)])};
  }
  function submit(el,plan) {
    const {form,button,count,signature} = submission(el);
    if (form !== plan.form || button !== plan.button || signature !== plan.signature || count !== plan.count)
      throw Error('Form changed after input. Inspect before submitting.');
    if (form) {
      if (count > 1 || (button && (!visible(button) || disabled(button))))
        throw Error('No unique available submit button. Inspect the form and choose explicitly.');
      if (!form.noValidate && !form.checkValidity()) throw Error('Form validation failed');
      form.requestSubmit(button);
    } else {
      for (const name of ['keydown','keyup']) el.dispatchEvent(new KeyboardEvent(name,{key:'Enter',code:'Enter',bubbles:true,cancelable:true}));
    }
  }
})();"##;
