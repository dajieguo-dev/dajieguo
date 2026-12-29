//! 注入到内置浏览器页面里的辅助脚本：
//! - 采集 `console.error` / `console.warn` / 未捕获异常（循环缓冲最近 100 条）；
//! - 生成精简 DOM/无障碍快照，为可见可交互元素分配短期编号 `[e1]`、`[e2]`…；
//! - 提供按编号或 CSS 选择器执行的点击、输入、下拉选择、滚动与按键动作；
//! - 硬安全边界：拒绝向 `input[type="password"]` 写入文本。

/// 页面文档开始加载前注入的初始化脚本（幂等）。
pub const INIT_SCRIPT: &str = r#"(function() {
  if (window.__djg_browser_installed) return;
  window.__djg_browser_installed = true;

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

  var refMap = {};

  function isVisible(el) {
    if (!el || !el.getBoundingClientRect) return false;
    var style = window.getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) return false;
    var r = el.getBoundingClientRect();
    return r.width > 1 && r.height > 1;
  }

  function resolveEl(refOrSelector) {
    if (!refOrSelector) return null;
    if (refMap[refOrSelector] && refMap[refOrSelector].isConnected) {
      return refMap[refOrSelector];
    }
    try {
      var byAttr = document.querySelector('[data-djg-ref="' + String(refOrSelector).replace(/\\/g, '\\\\').replace(/"/g, '\\"') + '"]');
      if (byAttr) return byAttr;
    } catch (_) {}
    try { return document.querySelector(refOrSelector); } catch (_) { return null; }
  }

  function cleanText(s, maxLen) {
    if (!s) return '';
    return String(s).replace(/\s+/g, ' ').trim().slice(0, maxLen || 120);
  }

  function elLabel(el) {
    var aria = el.getAttribute('aria-label');
    if (aria) return cleanText(aria, 100);
    var placeholder = el.getAttribute('placeholder');
    var text = cleanText(el.innerText || el.textContent || '', 100);
    if (text) return text;
    if (placeholder) return cleanText(placeholder, 100);
    var title = el.getAttribute('title');
    if (title) return cleanText(title, 100);
    var alt = el.getAttribute('alt');
    if (alt) return cleanText(alt, 100);
    var name = el.getAttribute('name');
    if (name) return cleanText(name, 80);
    return '';
  }

  window.__djg_snapshot = function() {
    refMap = {};
    var old = document.querySelectorAll('[data-djg-ref]');
    for (var i = 0; i < old.length; i++) old[i].removeAttribute('data-djg-ref');

    var selector = [
      'a[href]', 'button', 'input', 'textarea', 'select',
      '[role="button"]', '[role="link"]', '[role="textbox"]',
      '[role="checkbox"]', '[role="radio"]', '[role="tab"]',
      '[role="menuitem"]', '[role="switch"]', '[contenteditable="true"]'
    ].join(',');

    var nodes = document.querySelectorAll(selector);
    var items = [];
    var idx = 0;
    for (var j = 0; j < nodes.length && idx < 250; j++) {
      var el = nodes[j];
      if (!isVisible(el)) continue;
      idx++;
      var ref = 'e' + idx;
      refMap[ref] = el;
      el.setAttribute('data-djg-ref', ref);

      var tag = el.tagName.toLowerCase();
      var role = el.getAttribute('role') || tag;
      var typeAttr = (el.getAttribute('type') || '').toLowerCase();
      if (tag === 'input' && typeAttr) role = 'input[' + typeAttr + ']';
      var label = elLabel(el);
      var line = '[' + ref + '] ' + role;
      if (label) line += ' "' + label + '"';
      if (tag === 'input' || tag === 'textarea' || tag === 'select') {
        if (typeAttr === 'password') {
          line += ' value=<redacted>';
        } else if (typeAttr === 'checkbox' || typeAttr === 'radio') {
          line += ' checked=' + (el.checked ? 'true' : 'false');
        } else {
          var v = cleanText(el.value || '', 80);
          if (v) line += ' value="' + v + '"';
        }
      }
      if (el.disabled) line += ' (disabled)';
      items.push(line);
    }

    var bodyText = cleanText(document.body ? (document.body.innerText || '') : '', 2000);
    return JSON.stringify({
      url: location.href,
      title: document.title || '',
      elements: items,
      element_count: items.length,
      text: bodyText
    });
  };

  window.__djg_click = function(target) {
    var el = resolveEl(target);
    if (!el) return JSON.stringify({ ok: false, error: 'Element not found: ' + target });
    try {
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      el.focus && el.focus();
      el.click();
      return JSON.stringify({ ok: true, target: target, tag: el.tagName.toLowerCase() });
    } catch (e) {
      return JSON.stringify({ ok: false, error: String(e) });
    }
  };

  window.__djg_type = function(target, text, submit) {
    var el = resolveEl(target);
    if (!el) return JSON.stringify({ ok: false, error: 'Element not found: ' + target });
    var typeAttr = (el.getAttribute && (el.getAttribute('type') || '')).toLowerCase();
    if (typeAttr === 'password') {
      return JSON.stringify({ ok: false, error: 'Refused to type into a password field for safety.' });
    }
    try {
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      el.focus && el.focus();
      if (el.isContentEditable) {
        el.innerText = text;
        el.dispatchEvent(new Event('input', { bubbles: true }));
      } else {
        var proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
        var setter = proto && Object.getOwnPropertyDescriptor(proto, 'value');
        if (setter && setter.set) setter.set.call(el, text);
        else el.value = text;
        el.dispatchEvent(new Event('input', { bubbles: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
      }
      if (submit) {
        var form = el.form || (el.closest && el.closest('form'));
        if (form) {
          if (form.requestSubmit) form.requestSubmit();
          else form.submit();
        } else {
          el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', code: 'Enter', bubbles: true }));
          el.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter', code: 'Enter', bubbles: true }));
        }
      }
      return JSON.stringify({ ok: true, target: target });
    } catch (e) {
      return JSON.stringify({ ok: false, error: String(e) });
    }
  };

  window.__djg_select = function(target, value) {
    var el = resolveEl(target);
    if (!el) return JSON.stringify({ ok: false, error: 'Element not found: ' + target });
    if (el.tagName !== 'SELECT') return JSON.stringify({ ok: false, error: 'Element is not a <select>.' });
    try {
      el.value = value;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
      return JSON.stringify({ ok: true, target: target, value: el.value });
    } catch (e) {
      return JSON.stringify({ ok: false, error: String(e) });
    }
  };

  window.__djg_scroll = function(dir, amount) {
    var px = Math.max(50, Math.min(5000, Number(amount) || 500));
    var dx = 0, dy = 0;
    if (dir === 'up') dy = -px;
    else if (dir === 'left') dx = -px;
    else if (dir === 'right') dx = px;
    else dy = px;
    window.scrollBy(dx, dy);
    return JSON.stringify({ ok: true, x: Math.round(window.scrollX), y: Math.round(window.scrollY) });
  };

  window.__djg_press_key = function(key) {
    var el = document.activeElement || document.body;
    var ev = { key: key, code: key, bubbles: true, cancelable: true };
    el.dispatchEvent(new KeyboardEvent('keydown', ev));
    el.dispatchEvent(new KeyboardEvent('keyup', ev));
    return JSON.stringify({ ok: true, key: key });
  };

  window.__djg_logs_read = function(clear) {
    var out = logs.slice();
    if (clear) logs = [];
    return JSON.stringify({ ok: true, logs: out });
  };
})();"#;
