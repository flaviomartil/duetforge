//! Fixed in-page functions, executed inside the owned page via
//! `Runtime.evaluate` as `(fn)(arg)` with JSON arguments — no prompt, DOM
//! text or model text is ever evaluated as host code.
//!
//! Ports of the page functions in `browser_driver.mjs`
//! (`pageFacts`, `compose`, `sendReady`, `duetSnapshot`, `museSnapshot`,
//! watch helpers) and the `page.evaluate` bodies in
//! `browser` (dump, list maps).
//! Behaviour is kept identical; only host plumbing differs (Rust string
//! constants instead of JS function objects).

/// `pageFacts(provider)` — mjs. Returns href/login/challenge/composer/
/// draft/ready/quota facts for the current page.
pub const PAGE_FACTS: &str = r##"
(provider) => {
  const visible = node => node && !!(node.offsetWidth || node.offsetHeight || node.getClientRects().length);
  const first = selectors => selectors.flatMap(s => [...document.querySelectorAll(s)]).find(visible);
  const duet = provider === 'duetomation';
  const composer = first(duet ? ['textarea[aria-label^="#"][aria-label$=" 채널에 메시지를 입력하세요"]', 'textarea[placeholder^="Message #"]', 'textarea[aria-label^="Message"]', 'textarea[placeholder^="Message"]'] : ['textarea']);
  const login = !!first(['input[type="email"]', 'input[type="password"]', 'a[href="/login"]', '[data-testid="login-button"]']);
  const challenge = /just a moment|attention required/i.test(document.title) || !!first(['iframe[src*="challenges.cloudflare.com"]', 'iframe[src*="recaptcha"]']);
  const notices = [...document.querySelectorAll('[role="alert"]')].filter(visible)
    .filter(el => !el.closest('[class*="bubble"], [data-message-id]')).map(el => el.innerText || '').join('\n').slice(0, 1000);
  const hydration = document.querySelector('[data-hatch-shell-hydration-state]');
  return { href: location.href, login: login, challenge: challenge, composer: !!composer, draft: !!composer?.value,
    ready: document.readyState === 'complete' && !!composer && !composer.disabled &&
      (!hydration || hydration.getAttribute('data-hatch-shell-hydration-state') === 'hydrated'),
    quota: /out of credits|usage limit|limit reached|token limit/i.test(notices) };
}
"##;

/// `compose({provider, prompt})` — mjs. Sets the composer value via the
/// native setter so React controlled inputs observe it; refuses a
/// non-empty draft (`browser_draft_present`).
pub const COMPOSE: &str = r##"
({ provider, prompt }) => {
  const shown = el => el && !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);
  const selectors = provider === 'duetomation' ? ['textarea[aria-label^="#"][aria-label$=" 채널에 메시지를 입력하세요"]', 'textarea[placeholder^="Message #"]', 'textarea[aria-label^="Message"]', 'textarea[placeholder^="Message"]'] : ['textarea'];
  const input = selectors.flatMap(s => [...document.querySelectorAll(s)]).find(shown);
  if (!input || input.disabled) return { ok: false, code: 'browser_composer_missing' };
  if (input.value) return { ok: false, code: 'browser_draft_present' };
  input.focus();
  Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(input, prompt);
  input.dispatchEvent(new Event('input', { bubbles: true }));
  input.dispatchEvent(new Event('change', { bubbles: true }));
  return { ok: input.value === prompt };
}
"##;

/// `sendReady({provider, prompt, click, token})` — mjs. With `click:true`
/// it arms the activity watch and clicks send; the watch must be armed,
/// inactive and connected or it refuses.
pub const SEND_READY: &str = r##"
({ provider, prompt, click, token = null }) => {
  const shown = el => el && !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);
  const selectors = provider === 'duetomation' ? ['textarea[aria-label^="#"][aria-label$=" 채널에 메시지를 입력하세요"]', 'textarea[placeholder^="Message #"]', 'textarea[aria-label^="Message"]', 'textarea[placeholder^="Message"]'] : ['textarea'];
  const input = selectors.flatMap(s => [...document.querySelectorAll(s)]).find(shown);
  if (!input || input.value !== prompt || input.disabled) return false;
  const button = [...document.querySelectorAll('button,[role="button"]')].find(el => shown(el) &&
    (provider === 'duetomation' ? ['Send', '보내기'].includes(el.getAttribute('aria-label')) :
      /send|보내기|发送|發送|submit/i.test((el.getAttribute('aria-label') || '') + ' ' + (el.getAttribute('data-testid') || ''))));
  if (!button || button.disabled || button.getAttribute('aria-disabled') === 'true') return false;
  if (click) {
    const watch = globalThis.__private2apiWatch;
    if (!token || watch?.token !== token || watch.provider !== provider || watch.active !== false || watch.closed) return false;
    watch.armed = true; watch.sawGeneration = false; watch.ended = false;
    button.click();
  }
  return true;
}
"##;

/// `museSnapshot(token)` — mjs.
pub const MUSE_SNAPSHOT: &str = r#"
(token = null) => {
  const shown = node => node && !!(node.offsetWidth || node.offsetHeight || node.getClientRects().length);
  const all = [...document.querySelectorAll('div[class*="hatch-chat-groupable-bubble"]')];
  const users = all.filter(el => /chat-user-bubble/.test(el.className));
  const agents = all.filter(el => /hatch-agent-bubble-bg/.test(el.className));
  const stop = [...document.querySelectorAll('[data-testid="hatch-composer-stop-button"], button[aria-label*="Stop" i], button[aria-label*="停止"]')].some(shown);
  const input = [...document.querySelectorAll('textarea')].find(shown);
  return { href: location.href, userCount: users.length, lastUser: (users.at(-1)?.innerText || '').trim(),
    agentCount: agents.length, text: agents.map(el => (el.innerText || '').trim()).filter(Boolean).join('\n\n'), generating: stop,
    approval: [...document.querySelectorAll('[data-testid="hatch-inline-approval-card"]')].some(shown),
    inputEmpty: !!input && !input.value,
    watch: token && globalThis.__private2apiWatch?.token === token ? {
      sawGeneration: globalThis.__private2apiWatch.sawGeneration,
      ended: globalThis.__private2apiWatch.ended,
      armed: globalThis.__private2apiWatch.armed } : null };
}
"#;

/// `startMuseWatch({token})` — mjs.
pub const START_MUSE_WATCH: &str = r#"
({ token }) => {
  const previous = globalThis.__private2apiWatch;
  previous?.stop?.();
  const state = { token: token, provider: 'musemation', armed: false, sawGeneration: false, ended: false, active: false };
  const sample = () => {
    const visible = el => el && !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);
    const active = [...document.querySelectorAll('[data-testid="hatch-composer-stop-button"], button[aria-label*="Stop" i], button[aria-label*="停止"]')].some(visible);
    if (state.armed) {
      if (active) { state.sawGeneration = true; state.ended = false; }
      else if (state.active && state.sawGeneration) state.ended = true;
    }
    state.active = active;
  };
  const observer = new MutationObserver(sample);
  observer.observe(document.documentElement, { childList: true, subtree: true, attributes: true,
    attributeFilter: ['class', 'style', 'hidden', 'aria-label', 'data-testid'] });
  state.stop = () => observer.disconnect();
  globalThis.__private2apiWatch = state;
  sample();
  return { ok: !state.active };
}
"#;

/// `startDuetWatch({token, channel, identity})` — mjs (SSE session_activity).
pub const START_DUET_WATCH: &str = r#"
async ({ token, channel, identity }) => {
  globalThis.__private2apiWatch?.stop?.();
  const controller = new AbortController();
  const state = { token: token, provider: 'duetomation', armed: false, sawGeneration: false, ended: false,
    active: null, connected: false, closed: false, error: null };
  const roots = new Map();
  state.stop = () => controller.abort();
  globalThis.__private2apiWatch = state;
  let settle;
  const initial = new Promise(resolve => { settle = resolve; });
  const timer = setTimeout(() => { controller.abort(); settle(false); }, 5000);
  void (async () => {
    try {
      const response = await fetch('/v1/code/channels/' + channel + '/messages/stream?from=tail', {
        headers: { 'x-organization-uuid': identity.organization, 'anthropic-version': '2023-06-01', accept: 'text/event-stream' },
        credentials: 'include', cache: 'no-store', signal: controller.signal });
      if (!response.ok || !response.body || !response.headers.get('content-type')?.includes('event-stream')) throw new Error('stream');
      const reader = response.body.getReader(); const decoder = new TextDecoder(); let buffer = '';
      for (;;) {
        const { value, done } = await reader.read(); if (done) break;
        buffer += decoder.decode(value, { stream: true });
        if (buffer.length > 131072) throw new Error('frame');
        buffer = buffer.replace(/\r\n/g, '\n');
        for (let end; (end = buffer.indexOf('\n\n')) !== -1;) {
          const block = buffer.slice(0, end); buffer = buffer.slice(end + 2);
          if (block.match(/^event: ?(.*)$/m)?.[1] !== 'session_activity') continue;
          const raw = block.split('\n').filter(line => line.startsWith('data:')).map(line => line.slice(5).trimStart()).join('\n');
          let event; try { event = JSON.parse(raw); } catch { throw new Error('event'); }
          if (typeof event?.working !== 'boolean' || (event.thread_root_id != null && typeof event.thread_root_id !== 'string')) throw new Error('schema');
          if (roots.size >= 1024 && !roots.has(event.thread_root_id || '')) throw new Error('roots');
          roots.set(event.thread_root_id || '', event.working);
          const active = [...roots.values()].some(Boolean);
          if (state.armed) {
            if (active) { state.sawGeneration = true; state.ended = false; }
            else if (state.active && state.sawGeneration) state.ended = true;
          }
          state.active = active; state.connected = true;
          clearTimeout(timer); settle(true);
        }
      }
    } catch { state.error = 'browser_activity_disconnected'; }
    finally { state.closed = true; clearTimeout(timer); settle(false); }
  })();
  const ok = await initial;
  return { ok: ok && !state.active && !state.closed };
}
"#;

/// `readDuetWatch(token)` — mjs.
pub const READ_DUET_WATCH: &str = r#"
(token) => {
  const state = globalThis.__private2apiWatch;
  if (!state || state.token !== token || state.provider !== 'duetomation') return null;
  return { active: state.active, connected: state.connected, closed: state.closed, error: state.error,
    sawGeneration: state.sawGeneration, ended: state.ended, armed: state.armed };
}
"#;

/// `stopWatch(token)` — mjs.
pub const STOP_WATCH: &str = r#"
(token) => {
  const state = globalThis.__private2apiWatch;
  if (state?.token === token) { state.stop?.(); delete globalThis.__private2apiWatch; }
}
"#;

/// `duetSnapshot({channel, streamMs, readActivity})` — mjs. Reads the
/// private channel timeline + activity stream from inside the page with
/// the page's own session cookies. Returns `{code:'ok', items, working,
/// identity, channel}` or `{code: <error-code>}`.
pub const DUET_SNAPSHOT: &str = r#"
async ({ channel, streamMs = 2500, readActivity = true }) => {
  const read = async (url, headers = {}) => {
    const controller = new AbortController(); const timer = setTimeout(() => controller.abort(), 4000);
    try {
      const r = await fetch(url, { headers: headers, credentials: 'include', cache: 'no-store', signal: controller.signal });
      if (r.status === 401) return { error: 'login_required' };
      if (r.status === 429) return { error: 'quota_exhausted' };
      if (!r.ok || !r.headers.get('content-type')?.includes('json')) return { error: 'browser_channel_unavailable' };
      if (!r.body) return { error: 'browser_page_changed' };
      const reader = r.body.getReader(), decoder = new TextDecoder(); let text = '', size = 0;
      for (;;) {
        const { value, done } = await reader.read(); if (done) break;
        size += value.byteLength;
        if (size > 1024 * 1024) { await reader.cancel(); return { error: 'browser_page_changed' }; }
        text += decoder.decode(value, { stream: true });
      }
      text += decoder.decode();
      return JSON.parse(text);
    } catch { return { error: 'browser_read_failed' }; }
    finally { clearTimeout(timer); }
  };
  const organizations = await read('/api/organizations');
  if (!Array.isArray(organizations)) return { code: organizations.error || 'browser_page_changed' };
  if (!organizations.length) return { code: 'login_required' };
  let record, headers, organization;
  for (const org of organizations.slice(0, 16)) {
    if (typeof org?.uuid !== 'string' || !/^[A-Za-z0-9-]{1,64}$/.test(org.uuid)) continue;
    const h = { 'x-organization-uuid': org.uuid, 'anthropic-version': '2023-06-01' };
    const value = await read('/v1/code/channels/' + channel, h);
    if (value.channel?.id === channel) { record = value.channel; headers = h; organization = org.uuid; break; }
    if (value.error === 'login_required' || value.error === 'quota_exhausted') return { code: value.error };
  }
  if (!record) return { code: 'browser_channel_unavailable' };
  if (record.membership?.role !== 'owner' || typeof record.membership.account_id !== 'string' || !record.membership.account_id ||
      record.visibility !== 'private' || record.archived_at || record.disabled_at || record.members_truncated === true ||
      !Array.isArray(record.members) || record.members.length > 1 ||
      record.members.some(m => m?.role !== 'owner' || m.account_id !== record.membership.account_id) ||
      !Array.isArray(record.guests) || record.guests.length ||
      typeof record.agent_id !== 'string' || !record.agent_id) return { code: 'browser_channel_refused' };
  const timeline = await read('/v1/code/channels/' + channel + '/timeline?limit=32', headers);
  if (!Array.isArray(timeline.data)) return { code: timeline.error || 'browser_page_changed' };
  const items = [];
  for (const message of timeline.data) {
    if (typeof message?.id !== 'string' || typeof message.created_at !== 'string' || !Number.isFinite(Date.parse(message.created_at))) return { code: 'browser_page_changed' };
    if (message.server_notice === true || message.in_timeline === false) continue;
    const role = message.author_account_id === record.membership.account_id ? 'owner' :
      message.author_agent_id === record.agent_id ? 'assistant' : 'other';
    items.push({ id: message.id, at: message.created_at, role: role, text: typeof message.body === 'string' ? message.body.slice(0, 131072) : '' });
  }
  items.sort((a, b) => Date.parse(a.at) - Date.parse(b.at));
  if (!readActivity) return { code: 'ok', items: items, working: null, identity: { organization: organization, owner: record.membership.account_id }, channel: channel };
  const controller = new AbortController(); const timer = setTimeout(() => controller.abort(), streamMs);
  const activity = []; let seen = false;
  try {
    const r = await fetch('/v1/code/channels/' + channel + '/messages/stream?from=tail', {
      headers: { ...headers, accept: 'text/event-stream' }, credentials: 'include', cache: 'no-store', signal: controller.signal });
    if (r.ok && r.body && r.headers.get('content-type')?.includes('event-stream')) {
      const reader = r.body.getReader(); const decoder = new TextDecoder(); let buffer = '';
      outer: for (;;) {
        const { value, done } = await reader.read(); if (done) break;
        buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n');
        if (buffer.length > 131072) break;
        for (let end; (end = buffer.indexOf('\n\n')) !== -1;) {
          const block = buffer.slice(0, end); buffer = buffer.slice(end + 2);
          const event = block.match(/^event: ?(.*)$/m)?.[1]; if (event === undefined) continue;
          if (event !== 'session_activity') break outer;
          try {
            const data = JSON.parse(block.match(/^data: ?(.*)$/m)?.[1]);
            if (typeof data?.working === 'boolean') { seen = true; activity.push({ root: data.thread_root_id || '', working: data.working }); }
          } catch {}
        }
      }
      await reader.cancel().catch(() => {});
    }
  } catch {} finally { clearTimeout(timer); controller.abort(); }
  const ids = new Set(items.map(item => item.id));
  const working = seen ? activity.some(item => item.working && (!item.root || ids.has(item.root))) : null;
  return { code: 'ok', items: items, working: working, identity: { organization: organization, owner: record.membership.account_id }, channel: channel };
}
"#;

/// `dumpPage()` body — browser `dumpPage` evaluate. Structured DOM
/// dump for calibration: headings, buttons, links, data-* attributes.
pub const DUMP_PAGE: &str = r#"
() => {
  const grab = (sel, limit) =>
    Array.from(document.querySelectorAll(sel)).slice(0, limit).map((el) => {
      const attrs = {};
      for (const a of Array.from(el.attributes)) {
        if (a.name.startsWith('data-') || a.name === 'href' || a.name === 'role' || a.name === 'aria-label') {
          attrs[a.name] = a.value.slice(0, 120);
        }
      }
      return {
        tag: el.tagName.toLowerCase(),
        text: (el.textContent ?? '').trim().replace(/\s+/g, ' ').slice(0, 160),
        attrs: attrs,
      };
    });
  return {
    url: location.href,
    title: document.title,
    headings: Array.from(document.querySelectorAll('h1,h2,h3')).map((h) => (h.textContent?.trim() ?? '').slice(0, 120)),
    inputs: grab('textarea, input, [contenteditable]', 20),
    buttons: grab("button, [role='button']", 40),
    links: grab('a[href]', 40),
    keyed: grab('[data-testid], [data-id], [data-channel-id], [data-task-id], [data-approval-id]', 60),
  };
}
"#;

/// browser `listChannels` $$eval map. Arg: selector string.
pub const MAP_CHANNELS: &str = r#"
(sel) => Array.from(document.querySelectorAll(sel)).map((el) => {
  const href = el.getAttribute('href') ?? undefined;
  const id = el.getAttribute('data-channel-id') ?? el.getAttribute('data-id') ??
    (href ? href.split('/').pop() : undefined) ?? '';
  return {
    id: id,
    name: (el.getAttribute('aria-label') ?? el.textContent ?? '').trim().slice(0, 200),
    ...(href ? { href: href } : {}),
  };
})
"#;

/// browser `readThread` $$eval map. Arg: selector string.
pub const MAP_MESSAGES: &str = r#"
(sel) => Array.from(document.querySelectorAll(sel)).filter(el => !el.querySelector(sel)).map((el, i) => {
  const side = el.closest('[data-side]')?.getAttribute('data-side');
  const fromAttr = el.getAttribute('data-role') ?? (side === 'agent' ? 'assistant' : side === 'user' ? 'user' : null);
  const fromClass = (el.className ?? '').toString();
  const role = fromAttr ??
    (fromClass.toLowerCase().includes('user') ? 'user' : /\bassistant\b|assistant/i.test(fromClass) ? 'assistant' : 'unknown');
  return { index: i, role: role, text: (el.textContent ?? '').trim() };
})
"#;

/// browser `listTasks` $$eval map. Arg: selector string.
pub const MAP_TASKS: &str = r#"
(sel) => Array.from(document.querySelectorAll(sel)).map((el) => {
  const out = {
    id: el.getAttribute('data-task-id') ?? el.getAttribute('data-id') ??
      el.getAttribute('href')?.split('/').pop() ?? '',
    title: (el.getAttribute('aria-label') ?? el.textContent ?? '').trim().slice(0, 240),
    status: el.getAttribute('data-status') ??
      (el.textContent?.match(/\b(done|completed|running|pending|failed|blocked)\b/i)?.[1] ?? 'unknown'),
  };
  const href = el.getAttribute('href');
  if (href) out.href = href;
  const updated = el.getAttribute('data-updated');
  if (updated) out.updated = updated;
  return out;
})
"#;

/// browser `searchHistory` $$eval map. Arg: selector string.
pub const MAP_SEARCH: &str = r#"
(sel) => Array.from(document.querySelectorAll(sel)).map((el) => {
  const out = { text: (el.getAttribute('aria-label') ?? el.textContent ?? '').trim().slice(0, 300) };
  const href = el.getAttribute('href');
  if (href) out.href = href;
  return out;
})
"#;

/// browser `listConnectors` $$eval map. Arg: selector string.
pub const MAP_CONNECTORS: &str = r#"
(sel) => Array.from(document.querySelectorAll(sel)).map((el) => ({
  name: (el.getAttribute('aria-label') ?? el.textContent ?? '').trim().slice(0, 200),
  status: /connected|active/i.test(el.textContent ?? '') ? 'connected' : 'other',
}))
"#;

/// browser `listApprovals`: per-card id/text + button presence
/// (approve|allow|yes|permit / reject|deny|no|decline). Arg: selector.
pub const MAP_APPROVALS: &str = r#"
(sel) => Array.from(document.querySelectorAll(sel)).map((card, i) => {
  const buttons = Array.from(card.querySelectorAll('button'));
  const has = re => buttons.some(b => re.test(b.textContent ?? ''));
  return {
    id: card.getAttribute('data-approval-id') ?? card.getAttribute('data-id') ?? ('idx-' + i),
    text: (card.innerText ?? '').trim().slice(0, 1000),
    canApprove: has(/approve|allow|yes|permit/i),
    canReject: has(/reject|deny|no|decline/i),
  };
})
"#;

/// browser `respondToApproval` body. Arg: {selector, id, approve, note}.
pub const RESPOND_APPROVAL: &str = r#"
({ selector, id, approve, note }) => {
  const esc = (typeof CSS !== 'undefined' && CSS.escape) ? CSS.escape(id) : id.replace(/["\\]/g, '\\$&');
  const card = document.querySelector(selector + '[data-approval-id="' + esc + '"]') ??
    document.querySelector(selector + '[data-id="' + esc + '"]');
  if (!card) return { ok: false, reason: 'no approval card found for ' + id + ' (calibrate SELECTORS)' };
  const re = approve ? /approve|allow|yes|permit/i : /reject|deny|no|decline/i;
  const btn = Array.from(card.querySelectorAll('button')).find(b => re.test(b.textContent ?? ''));
  if (!btn) return { ok: false, reason: 'no ' + (approve ? 'approve' : 'reject') + ' button found for approval ' + id + ' (calibrate SELECTORS)' };
  if (note) {
    const box = card.querySelector("textarea, input[type='text']");
    if (box) {
      box.focus();
      if (box.tagName === 'TEXTAREA') {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(box, note);
      } else { box.value = note; }
      box.dispatchEvent(new Event('input', { bubbles: true }));
      box.dispatchEvent(new Event('change', { bubbles: true }));
    }
  }
  btn.click();
  return { ok: true };
}
"#;

/// browser `getBrief`/`getTask` detail: first element matching
/// selector (falling back to `main`), innerText trimmed to limit.
/// Arg: {selector, limit}.
pub const INNER_TEXT: &str = r#"
({ selector, limit }) => {
  const el = document.querySelector(selector) ?? document.querySelector('main');
  return el ? (el.innerText ?? '').trim().slice(0, limit) : '';
}
"#;

/// browser `sendMessage` typing half (Playwright pressSequentially
/// equivalent): focus composer, set text (native setter for textarea,
/// insertText for contenteditable), click a visible enabled send
/// button if present. Arg: {composerSel, messageSel, message}.
/// Returns {ok, clicked, before} — Rust caller polls message count and
/// falls back to Enter when `clicked` is false.
pub const SEND_IN_PAGE: &str = r#"
({ composerSel, messageSel, message }) => {
  const shown = el => el && !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);
  const before = document.querySelectorAll(messageSel).length;
  const composer = [...document.querySelectorAll(composerSel)].find(shown) ?? document.querySelector(composerSel);
  if (!composer) return { ok: false, clicked: false, before: before };
  const draft = composer.isContentEditable ? composer.textContent : composer.value;
  if (draft && draft !== message) return { ok: false, draft: true };
  composer.focus();
  if (composer.tagName === 'TEXTAREA') {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(composer, message);
    composer.dispatchEvent(new Event('input', { bubbles: true }));
    composer.dispatchEvent(new Event('change', { bubbles: true }));
  } else if (composer.isContentEditable) {
    document.execCommand('selectAll', false, null);
    document.execCommand('insertText', false, message);
  } else {
    try { composer.value = message; } catch (e) { composer.textContent = message; }
    composer.dispatchEvent(new Event('input', { bubbles: true }));
  }
  return { ok: true, clicked: false, before: before };
}
"#;

/// Count matches for a selector. Arg: selector string (JSON-quoted by caller
/// through the Rust builder below, or passed as evaluate arg).
pub const COUNT: &str = r#"(sel) => document.querySelectorAll(sel).length"#;

/// Any visible match for a selector (login-wall / waitVisible probes).
pub const ANY_VISIBLE: &str = r#"
(sel) => [...document.querySelectorAll(sel)].some(el =>
  !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length))
"#;

/// `document.readyState === 'complete'` probe (navigate settle).
pub const READY_STATE_COMPLETE: &str = r#"() => document.readyState === 'complete'"#;

// ---- expression builders (host side; selectors are forge constants) ----

fn q(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// `document.querySelectorAll(<sel>).length` expression.
pub fn count_expr(sel: &str) -> String {
    format!("document.querySelectorAll({}).length", q(sel))
}

/// Visible-match expression for a selector.
pub fn any_visible_expr(sel: &str) -> String {
    format!(
        "[...document.querySelectorAll({})].some(el => !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length))",
        q(sel)
    )
}
