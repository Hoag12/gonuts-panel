const $ = (id) => document.getElementById(id);
const CSRF = document.querySelector('meta[name="gonuts-csrf"]').content;
let current = null, toastTimer = 0, countdown = 0;
let viewMode = localStorage.getItem('gonuts.viewMode') || 'split';
let scope = localStorage.getItem('gonuts.scope') || 'all';
let maskNames = localStorage.getItem('gonuts.mask') === '1';
let swarmData = null, swarmValidUntil = 0, swarmAt = 0;
let swarmMode = localStorage.getItem('gonuts.swarmTab') === 'hive' ? 'hive' : 'rank';
let pricingSyncActive = null;
function displayName(inst, i) { return maskNames ? 'Account ' + (i + 1) : (inst.name || 'GoNuts client'); }

async function api(path, opts = {}) {
  const headers = new Headers(opts.headers || {});
  headers.set('X-Gonuts-Csrf', CSRF);
  if (opts.body && !headers.has('Content-Type')) headers.set('Content-Type', 'application/json');
  const r = await fetch(path, { ...opts, headers, credentials: 'same-origin' });
  if (r.status === 401) { location.href = '/dashboard'; throw new Error('signed out'); }
  if (r.status === 403 && !sessionStorage.getItem('gonuts.csrf-reload')) {
    sessionStorage.setItem('gonuts.csrf-reload', '1');
    location.reload();
    throw new Error('refreshing session');
  }
  let data = null;
  try { data = await r.json(); } catch (e) {}
  if (r.ok) sessionStorage.removeItem('gonuts.csrf-reload');
  if (!r.ok) { const error = new Error((data && data.message) || ('HTTP ' + r.status)); error.status = r.status; throw error; }
  return data;
}
function el(tag, cls, text) { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; }
function money(v) {
  if (v == null || !Number.isFinite(Number(v))) return '—';
  const n = Number(v), a = Math.abs(n), sign = n < 0 ? '-' : '';
  if (a >= 1e9) return sign + '$' + (a / 1e9).toFixed(2) + 'b';
  if (a >= 1e6) return sign + '$' + (a / 1e6).toFixed(2) + 'm';
  if (a >= 1e3) return sign + '$' + (a / 1e3).toFixed(1) + 'k';
  return sign + '$' + Math.round(a);
}
function compact(v) { if (v == null) return '—'; const a = Math.abs(Number(v)); return a >= 1e6 ? (Number(v)/1e6).toFixed(1)+'m' : a >= 1e3 ? (Number(v)/1e3).toFixed(1)+'k' : String(v); }
function ago(ms) {
  if (!ms) return 'never';
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 60) return s + 's ago';
  if (s < 3600) return Math.floor(s / 60) + 'm ago';
  if (s < 86400) return Math.floor(s / 3600) + 'h ago';
  return Math.floor(s / 86400) + 'd ago';
}
// The ranking card uses the compact figures of the old hosted dashboard:
// 172M, 2.3K, 201 — no currency symbol.
function shortVal(v) {
  if (v == null || !Number.isFinite(Number(v))) return '—';
  const n = Number(v), a = Math.abs(n), sign = n < 0 ? '-' : '';
  const trim = x => { const s = (Math.round(x * 10) / 10).toFixed(1); return s.endsWith('.0') ? s.slice(0, -2) : s; };
  if (a >= 1e9) return sign + trim(a / 1e9) + 'B';
  if (a >= 1e6) return sign + trim(a / 1e6) + 'M';
  if (a >= 1e3) return sign + trim(a / 1e3) + 'K';
  return sign + Math.round(a);
}
function interval(v) { return v && v.h24 != null ? v.h24 : null; }
function source(v) { return v && v.source ? v.source : 'booked'; }
function stateClass(state) { return state === 'STOPPED' || state === 'OFFLINE' ? 'bad' : state === 'PAUSED' ? 'paused' : ''; }
function row(label, value, full) {
  const d = el('div', 'kv' + (full ? ' full' : ''));
  d.append(el('dt', '', label), el('dd', '', value == null ? '—' : String(value)));
  return d;
}
function card(inst, index) {
  const t = inst.telemetry || {};
  const article = el('article', 'card');
  const head = el('div', 'card-head');
  head.append(el('h2', '', displayName(inst, index)));
  head.append(el('span', 'pill' + (inst.online ? '' : ' offline'), inst.online ? 'online' : 'offline'));
  article.append(head);

  const stateRow = el('div', 'state-row');
  stateRow.append(el('div', 'mascot face-' + (t.mascotFace || 'IDLE')));
  const stateBox = el('div');
  const state = inst.online ? (t.state || 'UNKNOWN') : 'OFFLINE';
  const detail = inst.online && t.detail ? ' · ' + t.detail : '';
  stateBox.append(el('div', 'state ' + stateClass(state), state + detail));
  stateBox.append(el('div', 'state-detail', t.lastAction ? 'last: ' + t.lastAction + ' · ' + ago(t.lastActionAt) : 'Waiting for activity'));
  stateRow.append(stateBox);
  article.append(stateRow);

  const rows = el('section', 'rows');
  rows.append(row('account', t.account || '—'));
  rows.append(row('bank', t.bank == null ? '—' : money(t.bank)));
  rows.append(row('profit 1h', t.profit && t.profit.h1 != null ? money(t.profit.h1) : '—'));
  rows.append(row('profit 24h', t.profit && t.profit.h24 != null ? money(t.profit.h24) : '—'));
  rows.append(row('sales 1h / 24h', (t.sales && t.sales.h1 != null ? compact(t.sales.h1) : '—') + ' / ' + (t.sales && t.sales.h24 != null ? compact(t.sales.h24) : '—')));
  rows.append(row('purchases 24h', t.purchases && t.purchases.h24 != null ? compact(t.purchases.h24) : '—'));
  rows.append(row('listings 1h', t.listings && t.listings.h1 != null ? compact(t.listings.h1) : '—'));
  rows.append(row('reprices 1h', t.reprices && t.reprices.h1 != null ? compact(t.reprices.h1) : '—'));
  rows.append(row('listed / slots', (t.listed == null ? '—' : t.listed) + ' / ' + (t.slots == null ? '—' : t.slots)));
  rows.append(row('trades (session)', t.trades == null ? '—' : t.trades));
  rows.append(row('profit source', source(t.profit), true));
  article.append(rows);

  if (t.swarm && t.swarm.enabled) {
    const swarm = el('div', 'swarm');
    swarm.append(el('span', 'tag', 'Swarm'));
    swarm.append(el('span', 'on', 'sharing market observations'));
    swarm.append(el('span', '', '· guidance ' + (t.swarm.guidanceEnabled ? 'on' : 'off')));
    swarm.append(el('span', '', '· ' + (t.swarm.eligible ? 'eligible' : 'not eligible')));
    article.append(swarm);
  }

  const actions = el('div', 'actions');
  const open = el('button', 'btn gold', 'Open panel');
  open.onclick = () => { location.href = '/dashboard/panel/' + inst.id + '/'; };
  const pause = el('button', 'btn', 'Pause');
  pause.disabled = !inst.online || !(t.controls ? t.controls.pause : false);
  pause.onclick = () => command(inst.id, 'pause');
  const resume = el('button', 'btn', 'Resume');
  resume.disabled = !inst.online || !(t.controls ? t.controls.resume : false);
  resume.onclick = () => command(inst.id, 'resume');
  const refresh = el('button', 'btn', 'Refresh');
  refresh.disabled = !inst.online;
  refresh.onclick = () => command(inst.id, 'snapshot');
  actions.append(open, pause, resume, refresh);
  article.append(actions);

  const foot = el('div', 'card-foot');
  foot.append(el('span', '', t.build || inst.build || 'unknown build'));
  foot.append(el('span', '', 'seen ' + ago(inst.lastSeen)));
  const links = el('div', 'links');
  const rename = el('button', 'link', 'rename');
  rename.onclick = () => renameInst(inst);
  const unlink = el('button', 'link', 'unlink');
  unlink.onclick = () => unlinkInst(inst);
  links.append(rename, unlink);
  foot.append(links);
  article.append(foot);

  if (inst.lastCommand && inst.lastCommand.state && !['completed'].includes(inst.lastCommand.state)) {
    article.append(el('div', 'muted', 'Last command: ' + inst.lastCommand.command + ' · ' + inst.lastCommand.state + (inst.lastCommand.reason ? ' · ' + inst.lastCommand.reason : '')));
  }
  return article;
}
function total(items, pick) {
  let n = 0, any = false;
  for (const item of items) {
    const v = pick(item);
    if (v == null || !Number.isFinite(Number(v))) continue;
    n += Number(v); any = true;
  }
  return any ? n : null;
}
function swarmTile(label, value, note, opts = {}) {
  const cls = 'swarm-tile' + (opts.wide ? ' hero-tile' : '') + (opts.grid ? ' grid' : '') + (opts.cls ? ' ' + opts.cls : '');
  const d = el('div', cls);
  d.append(el('span', 'label', label));
  const b = el('strong', '', value == null ? '—' : String(value));
  if (opts.den) b.append(el('span', 'den', opts.den));
  d.append(b);
  d.append(el('small', '', note || ''));
  return d;
}
function renderSwarm() {
  if (!swarmData) return;
  const you = swarmData.you || {};
  const metrics = you.metrics || {};
  const hives = Number(swarmData.hives) || 0;
  const bots = Number(swarmData.bots) || 0;
  const active = !!you.active;
  const ranked = swarmMode === 'rank';
  $('swarmTabRank').setAttribute('aria-pressed', ranked ? 'true' : 'false');
  $('swarmTabHive').setAttribute('aria-pressed', ranked ? 'false' : 'true');
  $('swarmHero').hidden = !ranked;
  const of = active ? (Number(you.of) || hives) : 0;
  $('swarmRank').textContent = active && you.rank ? '#' + you.rank : '#—';
  $('swarmOf').textContent = active
    ? (you.rank ? ' of ' + of + ' active hive' + (of === 1 ? '' : 's') : ' unranked · ' + hives + ' active hive' + (hives === 1 ? '' : 's'))
    : ' no active hive for this Discord account';
  $('swarmFoot').textContent = 'Whole Swarm and your hive · ' + hives + ' active hive' + (hives === 1 ? '' : 's') + ' · ' + bots + ' bot' + (bots === 1 ? '' : 's');

  const tiles = [];
  if (you.score != null) {
    const metricNote = Number(you.scoreMetrics) === 6 ? 'all 6 metrics' : (you.scoreMetrics || 0) + ' of 6 metrics';
    const note = ranked ? '#' + you.scoreRank + ' of ' + you.scoreOf + ' hives · ' + metricNote : metricNote;
    tiles.push(swarmTile('Overall Swarm score', Number(you.score).toFixed(1), note, { wide: true, cls: 'gold', den: ' / 100' }));
  } else {
    tiles.push(swarmTile('Overall Swarm score', '—', 'no metrics reported yet', { wide: true, cls: 'gold' }));
  }
  tiles.push(swarmTile('Bank now', shortVal(you.bank), 'a balance, not profit', { wide: true, cls: 'gold' }));
  tiles.push(swarmTile('Profit, last 24h', shortVal(you.profit24), 'booked by your hive', { wide: true, cls: 'good' }));
  tiles.push(swarmTile('Sales records, last 24 h', shortVal(you.sales24), 'booked sales, not unique trades', { wide: true }));
  const grid = [
    ['Sales records last hour', 'sales1', 'booked', v => shortVal(v), ''],
    ['Profit last hour', 'profit1', 'booked', v => shortVal(v), 'good'],
    ['Profit last 24h', 'profit24', 'booked by your hive', v => shortVal(v), 'good'],
    ['Profit margin 24h', 'margin', 'profit / sales revenue', v => Number(v).toFixed(1) + '%', ''],
    ['Sales revenue last 24h', 'revenue24', 'gross booked sales', v => shortVal(v), ''],
    ['Sales revenue last hour', 'revenue1', 'gross booked sales', v => shortVal(v), '']
  ];
  for (const [label, key, fallback, fmt, cls] of grid) {
    const met = metrics[key];
    const value = met ? fmt(met.value) : '—';
    const note = met && ranked ? '#' + met.rank + ' of ' + met.of + ' hives' : fallback;
    tiles.push(swarmTile(label, value, note, { grid: true, cls }));
  }
  $('swarmTiles').replaceChildren(...tiles);
}
function tickSwarmValid() {
  if (!swarmData) return;
  const left = Math.max(0, Math.ceil((swarmValidUntil - Date.now()) / 1000));
  $('swarmValid').textContent = left > 0 ? 'valid ' + left + ' s' : 'refreshing…';
}
async function loadSwarm(force) {
  const now = Date.now();
  if (!force && now - swarmAt < 10000) return;
  swarmAt = now;
  try {
    swarmData = await api('/dashboard/api/swarm', { cache: 'no-store' });
    swarmValidUntil = Date.now() + (Number(swarmData.validForSec) || 60) * 1000;
    renderSwarm();
    tickSwarmValid();
  } catch (e) { /* ranking is additive: the rest of the dashboard still works */ }
}
function setSwarmMode(mode) {
  swarmMode = mode === 'hive' ? 'hive' : 'rank';
  localStorage.setItem('gonuts.swarmTab', swarmMode);
  renderSwarm();
}
function selectedInstallations(data) {
  const all = data.installations || [];
  return scope === 'all' ? all : all.filter(i => String(i.id) === String(scope));
}
function pricingEligible(installs) {
  return installs.filter(i => i.online && i.capabilities?.includes('pricing_sync') && i.capabilities?.includes('pricing_scan')).length >= 2;
}
function renderHive(data) {
  const all = data.installations || [];
  if (!all.length) { $('hiveOverview').hidden = true; return; }
  $('hiveOverview').hidden = viewMode !== 'hive';
  if (scope !== 'all' && !all.some(i => String(i.id) === String(scope))) scope = 'all';
  const selected = selectedInstallations(data);
  const online = selected.filter(i => i.online);
  const sel = $('scope');
  const shape = all.map(i => i.id + ':' + (i.name || '') + ':' + (i.online ? 1 : 0)).join('|');
  if (sel.dataset.shape !== shape) {
    sel.replaceChildren();
    sel.append(new Option('All accounts', 'all'));
    all.forEach((i, idx) => sel.append(new Option(displayName(i, idx) + (i.online ? '' : ' (offline)'), String(i.id))));
    sel.dataset.shape = shape;
  }
  sel.value = scope;
  $('hiveName').textContent = scope === 'all'
    ? all.length + ' account' + (all.length === 1 ? '' : 's') + ' · ' + all.filter(i => i.online).length + ' online'
    : (selected[0] ? displayName(selected[0], all.indexOf(selected[0])) : '—');
  $('hiveScopeNote').textContent = scope === 'all'
    ? (online.length === selected.length ? 'Controlling all accounts' : 'Controlling online accounts')
    : 'Controlling ' + (selected[0] ? displayName(selected[0], all.indexOf(selected[0])) : 'account');
  const live = selected.filter(i => i.online);
  const listed = total(live, i => i.telemetry?.listed);
  const slots = total(live, i => i.telemetry?.slots);
  $('hiveSlots').textContent = listed == null && slots == null ? '—' : (listed == null ? '—' : listed) + ' / ' + (slots == null ? '—' : slots);
  $('hiveBank').textContent = money(total(live, i => i.telemetry?.bank));
  $('hiveTrades').textContent = compact(total(live, i => i.telemetry?.trades));
  $('hiveOnline').textContent = online.length + ' / ' + selected.length;
  $('hivePause').disabled = !online.length;
  $('hiveResume').disabled = !online.length;
  $('hiveRefresh').disabled = !online.length;
  $('hiveSyncPricing').disabled = pricingSyncActive != null || !pricingEligible(all);
  $('hiveSyncPricing').onclick = syncPricing;
  $('hivePause').onclick = () => commandMany(online, 'pause');
  $('hiveResume').onclick = () => commandMany(online, 'resume');
  $('hiveRefresh').onclick = () => commandMany(online, 'snapshot');
  document.querySelectorAll('#viewToggle button').forEach(b => {
    b.setAttribute('aria-pressed', b.dataset.view === viewMode ? 'true' : 'false');
    b.onclick = () => { viewMode = b.dataset.view; localStorage.setItem('gonuts.viewMode', viewMode); if (current) render(current); };
  });
}
function render(data) {
  current = data;
  // The Discord handle (username) is the stable account name; the global
  // name is a display alias the user can change at any time.
  const who = $('who');
  who.textContent = data.user.username || data.user.globalName || '';
  who.title = [data.user.globalName, data.user.username].filter(Boolean).join(' · ');
  const all = data.installations || [];
  const cards = $('cards');
  const showCards = viewMode === 'split';
  cards.hidden = !showCards || !all.length;
  cards.replaceChildren(...(showCards ? all.map((inst, i) => card(inst, i)) : []));
  $('empty').hidden = all.length > 0;
  $('swarmPanel').hidden = all.length === 0;
  renderHive(data);
}
let onlineSig = null;
async function load() {
  try {
    const data = await api('/dashboard/api/state', { cache: 'no-store' });
    // A hive joins or leaves the ranking the moment its bot connects or
    // disconnects, so refetch the ranking whenever presence changes instead of
    // waiting for the next allowed poll.
    const sig = (data.installations || []).map(i => i.id + (i.online ? '1' : '0')).join(',');
    const presenceChanged = sig !== onlineSig;
    onlineSig = sig;
    render(data);
    loadSwarm(presenceChanged);
  } catch (e) { toast(e.message, true); }
}
async function commandMany(insts, cmd) {
  const targets = insts.filter(i => i.online);
  if (!targets.length) { toast('No online accounts', true); return; }
  try {
    await Promise.all(targets.map(i => api('/dashboard/api/installations/' + i.id + '/command', {
      method: 'POST', body: JSON.stringify({ command: cmd })
    })));
    toast(cmd + ' sent to ' + targets.length + ' account' + (targets.length === 1 ? '' : 's'));
    setTimeout(load, 400);
  } catch (e) { toast(e.message, true); }
}
function pricingDisplayName(inst) {
  const all = current?.installations || [];
  const index = all.findIndex(i => i.id === inst.id);
  return index >= 0 ? displayName(inst, index) : (inst.name || 'Account');
}
function renderPricingResults(data) {
  const box = $('hiveSyncResults');
  box.replaceChildren();
  if (data.source) {
    const scan = data.scan ? ' · scan ' + money(data.scan.delta) + ' over ' + Math.round((data.durationMs || 60000) / 1000) + 's · ' + (data.scan.samples || 0) + ' samples' : '';
    box.append(el('div', 'sync-result', 'Source: ' + pricingDisplayName(data.source) + scan));
  }
  for (const target of data.targets || []) {
    const row = el('div', 'sync-result ' + (target.status || 'failed'));
    const detail = target.status === 'applied'
      ? 'applied ' + (target.applied || 0) + ' rule' + (target.applied === 1 ? '' : 's')
      : (target.status || 'failed') + (target.reason ? ' · ' + target.reason : '');
    row.append(el('span', 'sync-name', pricingDisplayName(target)), el('span', 'sync-status', detail));
    box.append(row);
  }
  box.hidden = false;
}
async function pollPricingSync(id, durationMs) {
  let failures = 0;
  while (pricingSyncActive === id) {
    let data;
    try {
      data = await api('/dashboard/api/sync/pricing/' + encodeURIComponent(id), { cache: 'no-store' });
      failures = 0;
    } catch (e) {
      if (e.status >= 400 && e.status < 500 && e.status !== 408 && e.status !== 429) throw e;
      failures++;
      if (failures >= 5) throw e;
      $('hiveSyncResults').replaceChildren(el('div', 'muted', 'Connection interrupted; retrying (' + failures + '/4)…'));
      await new Promise(resolve => setTimeout(resolve, 1000 * failures));
      continue;
    }
    const remaining = Math.max(0, Math.ceil(((durationMs || 60000) - (data.elapsedMs || 0)) / 1000));
    const button = $('hiveSyncPricing');
    const box = $('hiveSyncResults');
    if (data.status === 'scanning') {
      button.textContent = 'Scanning 0:' + String(remaining).padStart(2, '0');
      box.replaceChildren(el('div', 'muted', 'Scanning booked profit… ' + (data.samples || 0) + ' samples · ' + remaining + 's left'));
      box.hidden = false;
    } else if (data.status === 'applying') {
      button.textContent = 'Applying…';
      box.replaceChildren(el('div', 'muted', 'Winner selected; applying pricing rules…'));
      box.hidden = false;
    } else if (data.status === 'completed') {
      renderPricingResults(data);
      const applied = (data.targets || []).filter(i => i.status === 'applied').length;
      const failed = (data.targets || []).filter(i => i.status === 'failed').length;
      toast('Pricing synced to ' + applied + ' account' + (applied === 1 ? '' : 's') + (failed ? '; ' + failed + ' failed' : ''));
      load();
      return;
    } else if (data.status === 'failed') {
      box.replaceChildren(el('div', 'sync-result failed', data.message || 'Pricing scan failed'));
      box.hidden = false;
      toast(data.message || 'Pricing scan failed', true);
      return;
    }
    await new Promise(resolve => setTimeout(resolve, 1000));
  }
}
async function syncPricing() {
  if (pricingSyncActive != null) return;
  const all = current?.installations || [];
  if (!pricingEligible(all)) { toast('At least two online accounts need pricing sync support', true); return; }
  const button = $('hiveSyncPricing');
  const box = $('hiveSyncResults');
  button.disabled = true;
  button.textContent = 'Starting…';
  box.replaceChildren(el('div', 'muted', 'Starting the 60-second pricing scan…'));
  box.hidden = false;
  try {
    const started = await api('/dashboard/api/sync/pricing', { method: 'POST', body: '{}' });
    pricingSyncActive = started.id;
    button.textContent = 'Scanning 1:00';
    await pollPricingSync(started.id, started.durationMs || 60000);
  } catch (e) {
    box.replaceChildren(el('div', 'sync-result failed', e.message));
    toast(e.message, true);
  } finally {
    pricingSyncActive = null;
    button.textContent = 'Sync pricing';
    button.disabled = !pricingEligible(current?.installations || []);
  }
}
function command(id, cmd) {
  const inst = current && current.installations.find(i => i.id === id);
  commandMany(inst ? [inst] : [], cmd);
}
async function renameInst(inst) {
  const name = prompt('Client label', inst.name || '');
  if (name == null || !name.trim()) return;
  try { await api('/dashboard/api/installations/' + inst.id + '/rename', { method: 'POST', body: JSON.stringify({ name: name.trim() }) }); toast('Renamed'); load(); }
  catch (e) { toast(e.message, true); }
}
async function unlinkInst(inst) {
  if (!confirm('Unlink ' + (inst.name || 'this client') + '? The bot will stop connecting.')) return;
  try { await api('/dashboard/api/installations/' + inst.id, { method: 'DELETE' }); toast('Unlinked'); load(); }
  catch (e) { toast(e.message, true); }
}
function toast(text, bad) {
  const t = $('toast'); t.textContent = text; t.className = 'toast' + (bad ? ' bad' : ''); t.hidden = false;
  clearTimeout(toastTimer); toastTimer = setTimeout(() => t.hidden = true, 4000);
}
async function linkClient() {
  try {
    const p = await api('/dashboard/api/pair/code', { method: 'POST' });
    $('code').textContent = p.code;
    $('modal').hidden = false;
    countdown = Math.max(0, Math.floor((p.expiresAt - Date.now()) / 1000));
    const tick = () => {
      if ($('modal').hidden) return;
      $('codeExpiry').textContent = countdown > 0 ? 'Expires in ' + Math.floor(countdown / 60) + ':' + String(countdown % 60).padStart(2, '0') : 'Code expired — create a new one';
      countdown--; setTimeout(tick, 1000);
    };
    tick();
  } catch (e) { toast(e.message, true); }
}
$('maskNames').onclick = () => {
  maskNames = !maskNames;
  localStorage.setItem('gonuts.mask', maskNames ? '1' : '0');
  $('maskNames').setAttribute('aria-pressed', maskNames ? 'true' : 'false');
  $('maskNames').textContent = maskNames ? 'Show names' : 'Hide names';
  if (current) render(current);
};
$('maskNames').setAttribute('aria-pressed', maskNames ? 'true' : 'false');
$('maskNames').textContent = maskNames ? 'Show names' : 'Hide names';
$('scope').addEventListener('change', e => { scope = e.target.value; localStorage.setItem('gonuts.scope', scope); if (current) render(current); });
$('swarmTabRank').onclick = () => setSwarmMode('rank');
$('swarmTabHive').onclick = () => setSwarmMode('hive');
$('swarmHelp').onclick = () => { $('rankModal').hidden = false; };
$('closeRankModal').onclick = () => { $('rankModal').hidden = true; };
$('linkClient').onclick = linkClient;
$('closeModal').onclick = () => { $('modal').hidden = true; load(); };
$('copyCode').onclick = async () => { try { await navigator.clipboard.writeText($('code').textContent); toast('Copied'); } catch (e) { toast('Copy failed', true); } };

// Keep same-origin navigation inside the installed app window instead of
// handing it to Safari. External links keep their default behaviour.
document.addEventListener('click', e => {
  const a = e.target.closest && e.target.closest('a[href]');
  if (!a) return;
  const url = new URL(a.href, location.href);
  if (url.origin !== location.origin) return;
  if (!a.target || a.target === '_self') return;
  e.preventDefault();
  location.href = url.href;
});

// Refresh data in place (no full reload) when the browser chrome is hidden on
// the iPhone home screen.
const refreshFab = $('refreshFab');
if (refreshFab) refreshFab.onclick = async () => {
  refreshFab.setAttribute('aria-busy', 'true');
  try { await load(); toast('Refreshed'); } finally { refreshFab.removeAttribute('aria-busy'); }
};

let sse = null;
function connect() {
  sse = new EventSource('/dashboard/events');
  sse.addEventListener('update', () => load());
  sse.onerror = () => { sse.close(); setTimeout(connect, 5000); };
}
// The shell embeds the first state, so paint data without waiting for a
// round trip. A missing or broken payload falls back to the normal fetch.
let boot = null;
try { boot = JSON.parse($('initial-state').textContent || 'null'); } catch (e) {}
if (boot && boot.user && Array.isArray(boot.installations)) {
  onlineSig = boot.installations.map(i => i.id + (i.online ? '1' : '0')).join(',');
  render(boot);
  loadSwarm(true);
  setTimeout(load, 4000);
} else {
  load();
}
connect();
// Poll as well as stream: the hub's Updates() channel is single-consumer, so a
// second tab can miss an event that another tab consumed.
setInterval(load, 15000);
// Refresh relative timestamps without refetching.
setInterval(() => { if (current) render(current); }, 10000);
// The ranking snapshot is valid for 60 seconds; count it down locally.
setInterval(tickSwarmValid, 1000);
