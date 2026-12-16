import { connectionControls, desktop, desktopApi, invoke } from './desktop.js';
import { exportProfile, mergeProfile } from './profile.js';
import { virtualList } from './virtual-list.js';

const root = (selector) => document.querySelector(selector);
document.body.toggleAttribute('data-electron', Boolean(desktop));
const composer = root('#run');
const workspaces = root('#workspaces');
const sessions = root('#sessions');
const token = new URLSearchParams(location.hash.slice(1)).get('token');
if (token) {
  sessionStorage.setItem('sekai-token', token);
  history.replaceState(null, '', location.pathname + location.search);
}

const statuses = {
  running: '运行中', cancel_requested: '取消中', cancelled: '已取消',
  interrupted: '运行已中断', failed: '运行失败', completed: '已完成', unknown: '终态未知',
};
const busyStates = ['running', 'cancel_requested'];
const clock = new Intl.DateTimeFormat('zh-CN', { dateStyle: 'short', timeStyle: 'medium' });
let workspace = 0;
let session;
let selection = 0;
let snapshot;
let currentRun;
let inspectedRun;
let cursor = 0;
let submitting = false;
let pendingApproval;
let approvalBusy = false;
let evidenceVersion = '';
let provider = {};
let plan = '';
let references = [];
let recent = [];
let deviceRuns = [];
let recentVersion;
let quick = new URLSearchParams(location.search).get('quick') === '1';
let quickDevices = [];
let quickResults = new Map();
let quickResultVersion;
let notificationsInitialized = false;
const notified = new Set();
let templateMode;
let applyingTemplate;
let hostReady = !desktop;
let sessionRows = [];
let layoutCleanup;
let layoutRevision = 0;
let pluginLoad = 0;
const templateParameter = /\{\{([^{}\r\n]{1,48})\}\}/g;

function node(tag, text, className) {
  const element = document.createElement(tag);
  if (text !== undefined) element.textContent = text;
  if (className) element.className = className;
  return element;
}

function button(label, action) {
  const element = node('button', label, 'button secondary');
  element.type = 'button';
  element.addEventListener('click', () => Promise.resolve().then(action).catch(report));
  return element;
}

function report(error) {
  const notice = root('#notice');
  notice.textContent = error?.message || '';
  notice.hidden = !error;
}

async function api(path, data) {
  if (desktop) return desktopApi(path, data);
  const headers = { Authorization: 'Bearer ' + (sessionStorage.getItem('sekai-token') || '') };
  if (data !== undefined) headers['Content-Type'] = 'application/json';
  const response = await fetch('/api/' + path, {
    method: data === undefined ? 'GET' : 'POST', headers,
    body: data === undefined ? undefined : JSON.stringify(data),
  });
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    const error = new Error(response.status === 401 ? '请从宿主打印的链接重新打开 Sekai。'
      : body.error || '请求失败（' + response.status + '）');
    error.status = response.status;
    throw error;
  }
  return response.status === 202 ? undefined : response.json();
}

function readSaved(key, fallback) {
  try { return JSON.parse(localStorage.getItem(key)) ?? fallback; }
  catch { return fallback; }
}

function draftKey() {
  return 'sekai-draft-' + (session ? 'session-' + session : 'workspace-' + workspace);
}

function saveDraft() {
  const { prompt, mode, model } = composer.elements;
  localStorage.setItem(draftKey(), JSON.stringify({ text: prompt.value, mode: mode.value, model: model.value, references, plan }));
}

function restoreDraft() {
  const draft = readSaved(draftKey(), {});
  const { prompt, mode, model } = composer.elements;
  prompt.value = draft.text ?? '';
  mode.value = draft.mode ?? 'plan';
  model.value = [...model.options].some(option => option.value === draft.model) ? draft.model : '';
  references = draft.references ?? [];
  plan = draft.plan ?? '';
  renderReferences();
}

function renderDisclosure() {
  const { model, mode } = composer.elements;
  const recipient = model.value ? model.selectedOptions[0]?.text : (provider.provider || '配置的默认模型');
  root('#model-disclosure').textContent = '本机 · ' + (mode.value === 'work' ? '逐项审批' : '只读') +
    (references.length ? ' · 将向 ' + recipient + ' 提供 ' + references.map(item => item.name).join('、') : '');
}

function renderReferences() {
  root('#references').replaceChildren(...references.map((reference, index) => button(reference.name + ' ×', () => {
    references.splice(index, 1);
    renderReferences();
    saveDraft();
  })));
  root('#edit-plan').hidden = !plan;
  renderDisclosure();
}

async function workspaceList(preferred, preferredSession) {
  const list = await api('workspaces');
  workspaces.replaceChildren(new Option('选择工作区', ''), ...list.map(item => new Option(item.path, item.id)));
  root('#quick-workspaces').replaceChildren(...[...workspaces.options].map(option => option.cloneNode(true)));
  const previous = preferred ?? Number(localStorage.getItem('sekai-workspace') || list.at(-1)?.id);
  workspaces.value = list.some(item => item.id === previous) ? previous : '';
  await changeWorkspace(Number(workspaces.value), preferredSession);
}

async function changeWorkspace(id, preferred) {
  root('#quick-run').hidden = true;
  workspace = id;
  workspaces.value = id || '';
  root('#quick-workspaces').value = workspaces.value;
  localStorage.setItem('sekai-workspace', id);
  const revision = ++selection;
  session = undefined;
  inspectedRun = undefined;
  evidenceVersion = '';
  sessionRows = [];
  renderSessionRows(true);
  restoreDraft();
  render(null);
  if (!id) return loadPlugins();
  const list = await api('workspaces/' + id + '/sessions');
  if (revision !== selection) return;
  sessionRows = list;
  renderSessionRows(true);
  const remembered = Number(localStorage.getItem('sekai-session-' + id));
  const previous = preferred ?? remembered;
  if (preferred === 0 || (preferred === undefined && remembered === 0 && localStorage.getItem('sekai-session-' + id) === '0')) {
    localStorage.setItem('sekai-session-' + id, '0');
    return loadPlugins();
  }
  const next = list.some(item => item.id === previous) ? previous : list[0]?.id;
  if (next) await openSession(next);
  else await loadPlugins();
}

async function openSession(id, run) {
  const revision = ++selection;
  session = id;
  inspectedRun = run;
  evidenceVersion = '';
  cursor = 0;
  localStorage.setItem('sekai-session-' + workspace, id);
  renderSessionRows();
  restoreDraft();
  render(null);
  await Promise.all([refresh(id, revision), loadPlugins()]);
}

function sessionRow(item) {
  const row = button(item.title, () => openSession(item.id));
  row.classList.add('session-link');
  row.dataset.session = item.id;
  row.setAttribute('aria-current', String(item.id === session));
  return row;
}

const virtualSessions = desktop && virtualList(sessions, { rowHeight: 42, limit: 8, render: sessionRow, key: item => String(item.id) });
function renderSessionRows(reset = false) {
  if (quick) {
    const quickSessions = root('#quick-sessions');
    quickSessions.replaceChildren(new Option('新会话', ''), ...sessionRows.map(item => new Option(item.title, item.id)));
    quickSessions.disabled = !workspace;
    quickSessions.value = session || '';
  }
  if (virtualSessions) virtualSessions(sessionRows, reset);
  else sessions.replaceChildren(...sessionRows.map(sessionRow));
}

async function refresh(id, revision) {
  const data = await api('sessions/' + id);
  if (revision !== selection || data.cursor < cursor) return;
  cursor = data.cursor;
  render(data);
}

function renderStatus() {
  const pill = root('#run-status');
  const waiting = pendingApproval?.run === currentRun?.id && Boolean(pendingApproval);
  pill.dataset.status = waiting ? 'waiting' : currentRun?.status || '';
  pill.textContent = waiting ? '待审批' : statuses[currentRun?.status] || '';
  pill.hidden = !pill.textContent;
}

function render(data) {
  snapshot = data;
  const runs = new Map((data?.runs ?? []).map(run => [run.id, run]));
  currentRun = data?.runs.at(-1);
  const busy = busyStates.includes(currentRun?.status);
  root('#scope-label').textContent = '本机' + (workspace ? ' · ' + workspaces.selectedOptions[0]?.text : '');
  root('#session-title').textContent = data?.session.title || '开始一项任务';
  root('#welcome-text').textContent = workspace ? '描述你希望在此工作区完成的任务。' : '选择一个文件夹，开始在本机查看项目。';
  root('#first-task').hidden = Boolean(data?.messages.length);
  root('#example').disabled = !workspace;
  root('#new-session').disabled = !workspace;
  root('#relocate').disabled = !workspace;
  root('#close-workspace').hidden = !workspace;
  root('#rename-session').hidden = !data;
  root('#attach-session').disabled = !data;
  composer.hidden = !workspace;
  composer.querySelector('[type=submit]').disabled = !hostReady || busy || submitting;
  root('#cancel').hidden = !busy;
  root('#cancel').disabled = currentRun?.status !== 'running';
  if (!busy || pendingApproval?.run !== currentRun.id) showApproval();
  if (!busy) showRunText('');
  renderStatus();

  const articles = (data?.messages ?? []).map(entry => {
    const article = node('article');
    article.dataset.role = entry.role;
    const run = runs.get(entry.run_id);
    article.append(node('strong', entry.role === 'user' ? '你' : 'Sekai'), node('p', entry.text));
    if (entry.role === 'user' && ['failed', 'cancelled', 'interrupted'].includes(run?.status)) {
      article.append(node('small', run.error || statuses[run.status]));
      article.append(button('载入原任务', () => {
        composer.elements.prompt.value = entry.text;
        composer.elements.mode.value = 'plan';
        references = [];
        saveDraft();
        renderReferences();
        composer.elements.prompt.focus();
      }));
    }
    if (entry.role === 'assistant') {
      article.append(button('作为计划审阅', () => {
        plan = entry.text.slice(0, 15000);
        saveDraft();
        renderReferences();
        editPlan();
      }));
    } else {
      article.append(button('保存为模板', () => showTemplate(entry.text, 'plan')));
    }
    return article;
  });
  root('#conversation').replaceChildren(...articles);
  const inspector = root('#inspect-run');
  inspector.replaceChildren(...[...runs.values()].reverse().map(run => new Option('#' + run.id + ' · ' + statuses[run.status], run.id)));
  if (data && !runs.has(inspectedRun)) inspectedRun = currentRun?.id;
  inspector.value = inspectedRun ?? '';
  if (!data || !inspectedRun) renderEvidence([]);
}

function showRunText(text) {
  const output = root('#run-text');
  output.textContent = text;
  output.hidden = !text;
}

function renderDiff(diff) {
  const container = node('div', undefined, 'diff-section');
  let lines;
  let group;
  let rows = [];
  const renderLine = line => node('span', line + '\n', line.startsWith('+') ? 'diff-add' : line.startsWith('-') ? 'diff-delete' : '');
  const flush = () => {
    if (!lines) return;
    if (rows[0] === '--- /dev/null' && rows[1]?.startsWith('+++ ')) {
      group.firstChild.textContent = rows[1].slice(4) + ' · 新增';
    }
    if (desktop && rows.length > 100) {
      virtualList(lines, { rowHeight: 20, limit: 20, render: renderLine })(rows, true);
    } else lines.append(...rows.map(renderLine));
    rows = [];
  };
  for (const line of diff.split('\n')) {
    if (line.startsWith('--- ')) {
      flush();
      group = node('details', undefined, 'evidence-item');
      group.open = !container.children.length;
      lines = node('div', undefined, 'evidence-output diff-output');
      group.append(node('summary', line.slice(4) === '/dev/null' ? '新增文件' : line.slice(4)), lines);
      container.append(group);
    }
    if (!lines) continue;
    rows.push(line);
  }
  flush();
  if (!container.children.length) container.append(node('p', '没有文本差异。'));
  return container;
}

function showApproval(request, run) {
  if (pendingApproval?.id === request?.id) return;
  const panel = root('#approval');
  pendingApproval = request ? { ...request, run } : undefined;
  panel.hidden = !request;
  renderStatus();
  if (!request) return;
  const patch = request.kind === 'patch';
  root('#approval-title').textContent = patch ? '审阅文件变更' : '审阅工作区命令';
  root('#approval-scope').textContent = '目标 · 本机 · ' + (workspaces.selectedOptions[0]?.text || '');
  root('#approval-preview').replaceChildren(patch ? renderDiff(request.preview) : node('pre', request.preview, 'evidence-output'));
}

async function decide(approved, adjust = false) {
  if (!pendingApproval || approvalBusy) return;
  approvalBusy = true;
  const request = pendingApproval;
  try {
    await api('runs/' + request.run + '/approval', { id: request.id, approved });
    if (pendingApproval?.id === request.id) showApproval();
    if (adjust) {
      composer.elements.prompt.placeholder = '补充约束，当前运行结束后可发送';
      composer.elements.prompt.focus();
    }
    report();
  } finally { approvalBusy = false; }
}

function fileActions(path) {
  const id = workspace;
  const actions = node('div', undefined, 'actions');
  actions.append(button('预览 ' + path, async () => {
    const { text } = await api('workspaces/' + id + '/file?' + new URLSearchParams({ path }));
    root('#file-preview').textContent = text;
    root('#file-dialog').showModal();
  }), button('定位文件', () => api('workspaces/' + id + '/file', { path })));
  return actions;
}

function renderEvidence(entries) {
  const target = root('#evidence');
  const open = new Set([...target.querySelectorAll('details[open][data-key]')].map(item => item.dataset.key));
  const latest = entries.at(-1);
  const labels = { started: '已开始', completed: '已结束', failed: '失败', approved: '已批准', rejected: '拒绝或失效', pending: '待审批', stale: '文件已变化，需重新审批' };
  root('#run-activity').textContent = latest
    ? clock.format(latest.time * 1000) + ' · ' + latest.label + (labels[latest.detail?.status] ? ' · ' + labels[latest.detail.status] : '')
    : currentRun && busyStates.includes(currentRun.status) ? '等待模型或执行方响应' : '';
  const records = entries.map((entry, index) => {
    if (entry.kind === 'activity' || entry.kind === 'approval') {
      const label = entry.kind === 'approval' ? (entry.label === 'patch' ? '文件变更审批' : '命令审批') : entry.label;
      return node('p', label + ' · ' + (labels[entry.detail?.status] || ''), 'scope evidence-item');
    }
    const item = node('details', undefined, 'evidence-item');
    item.dataset.key = String(index);
    item.open = open.has(item.dataset.key);
    const result = entry.detail.result;
    const status = entry.kind === 'command' ? (result?.cancelled ? '已取消' : result?.timed_out ? '已超时'
      : result?.exit_code === 0 ? '退出码 0' : '失败 · 退出码 ' + (result?.exit_code ?? '未知'))
      : result?.files?.every(file => file.applied) ? '已应用' : '有文件未应用';
    item.append(node('summary', entry.label + ' · ' + status));
    if (entry.kind === 'changes') {
      item.append(renderDiff(entry.detail.diff));
      for (const file of result?.files ?? []) {
        if (file.applied && !file.deleted) item.append(fileActions(file.path));
        else if (!file.applied) item.append(node('p', file.path + ' · ' + file.error, 'scope'));
      }
    } else {
      item.append(node('p', entry.detail.directory, 'scope'), node('pre', (result?.output || result?.error || '无命令输出') +
        (result?.truncated ? '\n[输出已截断]' : ''), 'evidence-output'));
    }
    return item;
  });
  const checks = entries.filter(entry => entry.kind === 'command' && entry.detail.verification);
  const verified = checks.length && checks.every(({ detail: { result } }) =>
    result.exit_code === 0 && !result.cancelled && !result.timed_out);
  const validation = '验证 · ' + (verified ? '已验证' : checks.length ? '验证失败' : '未验证');
  target.replaceChildren(node('p', validation, 'scope'), ...records.reverse());
}

async function refreshEvidence(id) {
  const entries = await api('runs/' + id + '/evidence');
  if (id !== inspectedRun) return;
  const version = JSON.stringify([id, entries]);
  if (version !== evidenceVersion) {
    evidenceVersion = version;
    renderEvidence(entries);
  }
}

function renderRecent() {
  const kind = root('#run-filter').value;
  const query = root('#run-search').value.toLocaleLowerCase();
  const workspaceRuns = recent.map(item => ({
    ...item.run, waiting: item.waiting,
    pending: item.waiting || ['failed', 'interrupted'].includes(item.run.status),
  }));
  const devices = deviceRuns.map(([id, item]) => ({
    ...item, id, title: item.worker_id + ' · ' + (item.name || '设备任务'),
    status: item.status === 'running' && item.cancel_requested ? 'cancel_requested' : item.status,
    pending: ['unknown', 'failed'].includes(item.status), device: true,
  }));
  const all = [...workspaceRuns, ...devices];
  root('#pending-count').textContent = all.filter(item => item.pending).length + ' 项待处理';
  const rows = all.filter(item => (!query || item.title.toLocaleLowerCase().includes(query)) &&
    (kind !== 'pending' || item.pending) && (kind !== 'device' || item.device) && (kind !== 'workspace' || !item.device));
  if (virtualRecent) virtualRecent(rows);
  else root('#recent').replaceChildren(...rows.slice(0, 30).map(recentRow));
}

function recentRow(item) {
    const label = item.title + ' · ' + (item.waiting ? '待审批' : statuses[item.status]);
    if (item.device) {
      const link = node('a', label);
      link.href = '/devices?' + new URLSearchParams({ task: item.id });
      return link;
    }
    return button(label, async () => {
      if (workspace !== item.workspace_id) await workspaceList(item.workspace_id, item.session_id);
      if (session !== item.session_id) await openSession(item.session_id, item.id);
      inspectedRun = item.id;
      root('#inspect-run').value = item.id;
      await refreshEvidence(item.id);
      if (item.waiting) {
        showApproval(await api('runs/' + item.id + '/approval'), item.id);
        root('#approve').focus();
      } else showDetails();
    });
}
const virtualRecent = desktop && virtualList(root('#recent'), { rowHeight: 44, limit: 6, render: recentRow,
  key: item => (item.device ? 'device-' : 'run-') + item.id });

async function refreshRecent() {
  const [runs, devices] = await Promise.all([api('runs'), api('device-tasks')]);
  const version = JSON.stringify([runs, devices]);
  if (recentVersion !== version) {
    [recent, deviceRuns] = [runs, devices];
    recentVersion = version;
    renderRecent();
  }
  if (!desktop) showNotifications(runs, devices);
  if (quick && quickResults.size) renderQuickResults();
}

function showNotifications(runs, devices) {
  const items = [
    ...runs.map(item => ({
      key: 'workspace:' + item.run.id, status: item.waiting ? 'waiting' : item.run.status,
      href: '/?' + new URLSearchParams({ workspace: item.run.workspace_id, session: item.run.session_id, run: item.run.id }),
    })),
    ...devices.map(([id, item]) => ({ key: 'device:' + id, status: item.status, href: '/devices?' + new URLSearchParams({ task: id }) })),
  ];
  for (const item of items) {
    if (!['waiting', 'completed', 'failed', 'cancelled', 'unknown'].includes(item.status)) continue;
    const key = item.key + ':' + item.status;
    if (notified.has(key)) continue;
    notified.add(key);
    if (!notificationsInitialized || document.hasFocus() || !('Notification' in window) || Notification.permission !== 'granted') continue;
    try {
      const alert = new Notification('Sekai', { body: '任务' + (item.status === 'waiting' ? '待审批' : statuses[item.status]), tag: item.key });
      alert.onclick = () => { window.focus(); location.href = item.href; };
    } catch { /* Some browser shells disable desktop notifications. */ }
  }
  notificationsInitialized = true;
}

async function refreshVisible(kinds = null) {
  const id = session;
  const revision = selection;
  const should = (...names) => !kinds || kinds.has('reset') || names.some(name => kinds.has(name));
    if (id) {
      const update = should('runs') ? await api('sessions/' + id + '/events?after=' + cursor) : null;
      if (selection === revision && update && (update.reset || update.events.length)) {
        if (update.reset) cursor = 0;
        await refresh(id, revision);
      }
      if (selection === revision && currentRun?.status === 'running' && should('approval', 'text', 'runs')) {
        const run = currentRun.id;
        const stillCurrent = () => selection === revision && currentRun?.id === run;
        await Promise.all([
          should('approval', 'runs') && api('runs/' + run + '/approval').then(value => { if (stillCurrent()) showApproval(value, run); }),
          should('text', 'runs') && api('runs/' + run + '/text').then(value => { if (stillCurrent()) showRunText(value); }),
        ]);
      }
      if (selection === revision && inspectedRun && (!desktop || root('#run-inspector').dataset.open) &&
          should('evidence', 'approval', 'runs')) await refreshEvidence(inspectedRun);
    }
    if (should('runs', 'approval', 'device-tasks')) await refreshRecent();
}

async function poll() {
  try {
    await refreshVisible();
    root('#connection').textContent = '已连接本机';
  } catch {
    root('#connection').textContent = '连接中断，正在重试';
  }
  setTimeout(poll, 1500);
}

async function showModel() {
  provider = await api('settings/model');
  root('#model-status').textContent = provider.configured ? '当前接收方 · ' + provider.provider : '请配置默认模型或选择已启用的插件模型。';
  if (!root('#model-dialog').open) root('#model-dialog').showModal();
  renderDisclosure();
}

const layoutModules = { compact: () => import('./compact-layout.js') };
const builtinComponents = {
  'layout-picker': () => import('./compact-layout.js').then(module => module.layoutPicker),
};
async function mountLayout(layout) {
  const revision = ++layoutRevision;
  layoutCleanup?.();
  layoutCleanup = undefined;
  if (!Object.hasOwn(layoutModules, layout)) return;
  try {
    const module = await layoutModules[layout]();
    if (revision !== layoutRevision) return;
    layoutCleanup = module.mount(root('.desktop-grid'), {
      workspace: root('.session-pane'), navigation: root('.fleet'), inspector: root('#run-inspector'),
    });
  } catch (error) {
    root('#layout').value = '';
    report(error);
  }
}

const viewport = root('#plugin-viewport');
const pluginPage = root('#plugin-page');
function positionPlugin() {
  if (pluginPage.hidden) return;
  const { x, y, width, height } = viewport.getBoundingClientRect();
  const bottom = Math.min(y + height, window.innerHeight);
  const top = Math.max(y, 0);
  void invoke('placePlugin', { x, y: top, width, height: Math.max(0, bottom - top) }).catch(report);
}
async function showPlugin(plugin, contribution, source) {
  const { title } = await invoke('showPlugin', { id: plugin, contribution });
  pluginPage.hidden = false;
  root('#plugin-page-title').textContent = title;
  root('#close-plugin-page').focus();
  viewport.scrollIntoView({ block: 'nearest' });
  requestAnimationFrame(positionPlugin);
  pluginPage.returnFocus = source;
}
function hidePluginPage() {
  if (pluginPage.hidden) return;
  pluginPage.hidden = true;
  if (document.activeElement === root('#close-plugin-page')) pluginPage.returnFocus?.focus();
}

async function addWorkspace(path, replace = false) {
  const item = await api(replace ? 'workspaces/' + workspace + '/relocate' : 'workspaces', { path });
  await workspaceList(replace ? workspace : item.id);
  report();
}

async function submit(event) {
  event.preventDefault();
  if (!hostReady || !workspace || submitting || event.isComposing || busyStates.includes(currentRun?.status)) return;
  const { prompt: input, mode, model: selected } = composer.elements;
  const text = input.value.trim();
  if (!text) return;
  const prompt = [text, mode.value === 'draft' ? '请只读调查并给出计划，列出目标、涉及的文件、步骤、预期成果和验证方式。' : '',
    ...references.map(reference => '用户引用 ' + reference.name + '\n' + reference.text)].filter(Boolean).join('\n\n');
  if (new TextEncoder().encode(prompt).length > 16384) return report(new Error('任务与引用合计最多 16 KiB。'));
  const allow_changes = mode.value === 'work';
  const model = selected.value ? JSON.parse(selected.value) : null;
  submitting = true;
  let id = session;
  let revision = selection;
  let key;
  const submitButton = composer.querySelector('[type=submit]');
  submitButton.disabled = true;
  try {
    if (!model && !provider.configured) {
      provider = await api('settings/model');
      if (!provider.configured) return await showModel();
    }
    if (!id) {
      saveDraft();
      const source = draftKey();
      const draft = localStorage.getItem(source);
      const item = await api('workspaces/' + workspace + '/sessions', { title: [...text].slice(0, 42).join('') });
      if (selection !== revision) return;
      localStorage.setItem('sekai-draft-session-' + item.id, draft);
      localStorage.removeItem(source);
      await changeWorkspace(workspace, item.id);
      id = item.id;
      revision = selection;
    }
    key = 'sekai-request-' + id;
    const pending = readSaved(key, null);
    if (pending && (pending.prompt !== prompt || pending.allow_changes !== allow_changes
      || JSON.stringify(pending.model) !== JSON.stringify(model))) {
      const recovered = await api('sessions/' + id + '/requests?' + new URLSearchParams({ id: pending.request_id }));
      localStorage.removeItem(key);
      if (recovered) throw new Error('上一次提交已登记，请先查看运行记录。');
    }
    const request = readSaved(key, null) ?? { request_id: crypto.randomUUID(), prompt, allow_changes, model };
    localStorage.setItem(key, JSON.stringify(request));
    const run = await api('sessions/' + id + '/runs', request);
    localStorage.removeItem(key);
    if (selection === revision && input.value.trim() === text) {
      localStorage.removeItem('sekai-draft-session-' + id);
      restoreDraft();
    }
    report();
    if (desktop && quick && run?.id) {
      const target = { workspace, session: id, run: run.id };
      root('#quick-run').onclick = () => invoke('openRun', target).catch(report);
      root('#quick-run').hidden = false;
    }
  } catch (error) {
    if (key && error.status && error.status < 500) localStorage.removeItem(key);
    report(error);
  } finally {
    submitting = false;
    if (id && revision === selection) await refresh(id, revision).catch(report);
    submitButton.disabled = !hostReady || busyStates.includes(currentRun?.status);
  }
}

async function addFiles(files) {
  const accepted = [];
  for (const file of files) {
    if (file.size > 8192) throw new Error(file.name + ' 超过 8 KiB，无法添加为文本引用。');
    const text = new TextDecoder('utf-8', { fatal: true }).decode(await file.arrayBuffer());
    if (text.includes('\0')) throw new Error(file.name + ' 不是文本文件。');
    accepted.push({ name: file.name, text });
  }
  references.push(...accepted);
  renderReferences();
  saveDraft();
}

function editPlan() {
  const dialog = root('#plan-dialog');
  root('#plan-form').elements.plan.value = plan;
  dialog.showModal();
}

function showDetails() {
  root('#run-inspector').dataset.open = '';
  root('#inspect-run').focus();
  if (inspectedRun) return refreshEvidence(inspectedRun);
}

function renderTemplates() {
  const templates = readSaved('sekai-templates', []);
  root('#templates').replaceChildren(new Option('使用模板', ''), ...templates.map((item, index) => new Option(item.name, index)));
}

function showTemplate(text, mode) {
  if (!text.trim()) return report(new Error('请先填写任务内容。'));
  const { name, task, output, checks } = root('#template-form').elements;
  name.value = [...text.trim().split('\n')[0]].slice(0, 36).join('');
  task.value = text.slice(0, 12000);
  output.value = '';
  checks.value = '';
  templateMode = mode;
  root('#template-dialog').showModal();
}

async function applyTemplate(item, params = new Map()) {
  if (item.workspace !== workspace) await workspaceList(item.workspace, 0);
  if (!workspace) throw new Error('请先选择这个模板的工作区。');
  const replace = (text) => (text || '').replace(templateParameter, (_, name) => params.get(name.trim()) ?? '');
  composer.elements.prompt.value = [
    replace(item.text),
    item.output && '预期成果\n' + replace(item.output),
    item.checks && '验证方式\n' + replace(item.checks),
  ].filter(Boolean).join('\n\n');
  composer.elements.mode.value = item.mode;
  saveDraft();
  renderDisclosure();
  composer.elements.prompt.focus();
}

function setQuick(value) {
  quick = value;
  document.body.toggleAttribute('data-quick', value);
  history.replaceState(null, '', value ? '/?quick=1' : '/');
  root('#quick-toggle').textContent = value ? '在主窗口继续' : '快捷窗口';
  root('#quick-device').hidden = !value;
  if (value && hostReady) loadQuickDevices().catch(report);
  composer.elements.prompt.focus();
}

async function loadQuickDevices() {
  const state = await api('state');
  quickDevices = state.devices.filter(device => device.online && device.canInspect);
  root('#quick-targets').replaceChildren(...quickDevices.map(device => {
    const group = node('label', undefined, 'field');
    const input = node('input');
    input.type = 'checkbox';
    input.value = device.id;
    group.append(input, (device.local ? '本机 ' : '远端 ') + device.id);
    return group;
  }));
}

function renderQuickResults() {
  const rows = [...quickResults].map(([id, record]) => [id, deviceRuns.find(([key]) => key === id)?.[1] ?? record]);
  const version = JSON.stringify(rows);
  if (version === quickResultVersion) return;
  quickResultVersion = version;
  root('#quick-results').replaceChildren(...rows.map(([id, task]) => {
    const item = node('details', undefined, 'evidence-item');
    item.open = true;
    const stamp = task.updated_at ? clock.format(task.updated_at * 1000) + '\n' : '';
    const result = task.result?.payload ?? task.result?.error?.message ?? task.result?.error ?? task.error;
    const link = node('a', '设备执行记录');
    link.href = '/devices?' + new URLSearchParams({ task: id });
    item.append(node('summary', task.worker_id + ' · ' + (statuses[task.status] || '提交中')),
      node('pre', stamp + (result ?? ''), 'evidence-output'), link);
    return item;
  }));
}

for (const [selector, handler] of Object.entries({
  '#approve': () => decide(true), '#decline': () => decide(false), '#adjust': () => decide(false, true),
  '#settings': showModel, '#edit-plan': editPlan, '#show-details': showDetails,
  '#close-details': () => { delete root('#run-inspector').dataset.open; root('#show-details').focus(); },
  '#quick-toggle': async () => {
    if (!desktop && !provider.desktopWindow) return setQuick(!quick);
    if (workspace) saveDraft();
    await api('desktop/window', { quick: !quick, workspace: workspace || null, session: session || null });
  },
  '#quick-folder': () => pickWorkspace(),
  '#refresh-quick-targets': loadQuickDevices,
  '#attach-trigger': () => root('#attach-files').click(),
  '#notifications': async () => {
    const permission = await Notification.requestPermission();
    root('#notifications').hidden = permission !== 'default';
  },
  '#pick-workspace': () => pickWorkspace(),
  '#new-session': async () => { await changeWorkspace(workspace, 0); composer.elements.prompt.focus(); },
  '#close-workspace': async () => { await api('workspaces/' + workspace + '/close', {}); await changeWorkspace(0); },
  '#example': () => { composer.elements.prompt.value = '找出这个项目的测试入口，并给出对应文件和命令。'; composer.elements.mode.value = 'plan'; composer.elements.prompt.focus(); saveDraft(); renderDisclosure(); },
  '#relocate': async () => {
    const path = root('#create-workspace').elements.path.value.trim();
    if (path && window.confirm('将现有会话关联到新目录？\n' + path)) await addWorkspace(path, true);
  },
  '#rename-session': async () => {
    const title = window.prompt('会话名称', snapshot.session.title)?.trim();
    if (title) { await api('sessions/' + session + '/rename', { title }); await changeWorkspace(workspace, session); }
  },
  '#cancel': async () => { await api('runs/' + currentRun.id + '/cancel', {}); await refresh(session, selection); },
  '#attach-session': () => {
    const messages = snapshot?.messages.slice(-4).map(item => item.role + ' · ' + item.text).join('\n') || '';
    if (!messages) return report(new Error('当前会话还没有可引用的消息。'));
    references.push({ name: snapshot.session.title, text: messages.slice(-3500) });
    renderReferences();
    saveDraft();
  },
  '#save-template': () => showTemplate(composer.elements.prompt.value, composer.elements.mode.value),
})) root(selector).addEventListener('click', () => Promise.resolve().then(handler).catch(report));

async function pickWorkspace() {
  const selection = await api('workspaces/pick', {});
  if (selection) await addWorkspace(selection);
}

root('#create-workspace').addEventListener('submit', event => {
  event.preventDefault();
  addWorkspace(event.currentTarget.elements.path.value.trim()).catch(report);
});
root('#model-form').addEventListener('submit', async event => {
  event.preventDefault();
  const form = event.currentTarget;
  try {
    provider = await api('settings/model', { key: form.elements.key.value });
    form.reset();
    root('#model-dialog').close();
    renderDisclosure();
    composer.elements.prompt.focus();
    report();
  } catch (error) { root('#model-status').textContent = error.message; }
});
root('#plan-form').addEventListener('submit', event => {
  event.preventDefault();
  plan = event.currentTarget.elements.plan.value.trim();
  composer.elements.prompt.value = '请按以下已审阅计划执行。操作仍需逐项批准。\n\n' + plan;
  composer.elements.mode.value = 'work';
  saveDraft();
  renderReferences();
  root('#plan-dialog').close();
  composer.elements.prompt.focus();
});
root('#inspect-run').addEventListener('change', event => {
  inspectedRun = Number(event.target.value);
  if (inspectedRun) refreshEvidence(inspectedRun).catch(report);
});
root('#run-search').addEventListener('input', renderRecent);
root('#run-filter').addEventListener('change', renderRecent);
root('#template-form').addEventListener('submit', event => {
  event.preventDefault();
  const form = event.currentTarget;
  const { name, task, output, checks } = form.elements;
  const title = name.value.trim();
  if (!title || !task.value.trim()) return;
  const templates = readSaved('sekai-templates', []).filter(item => item.name !== title);
  templates.unshift({ name: title, text: task.value.trim(), output: output.value.trim(), checks: checks.value.trim(), mode: templateMode, workspace });
  localStorage.setItem('sekai-templates', JSON.stringify(templates.slice(0, 30)));
  renderTemplates();
  root('#template-dialog').close();
});
root('#template-input-form').addEventListener('submit', event => {
  event.preventDefault();
  const params = new Map([...event.currentTarget.querySelectorAll('[data-param]')].map(input => [input.dataset.param, input.value]));
  root('#template-input-dialog').close();
  applyTemplate(applyingTemplate, params).catch(report);
});
root('#templates').addEventListener('change', async event => {
  const value = event.currentTarget.value;
  event.currentTarget.value = '';
  if (value === '') return;
  const item = readSaved('sekai-templates', [])[Number(value)];
  if (!item) return;
  const fields = new Set(Array.from([item.text, item.output, item.checks].join('\n')
    .matchAll(templateParameter), match => match[1].trim()).filter(Boolean));
  if (!fields.size) return applyTemplate(item).catch(report);
  applyingTemplate = item;
  root('#template-inputs').replaceChildren(...[...fields].map(field => {
    const label = node('label', field, 'field');
    const input = node('input');
    input.required = true;
    input.dataset.param = field;
    label.append(input);
    return label;
  }));
  root('#template-input-dialog').showModal();
});
root('#attach-files').addEventListener('change', event => {
  addFiles([...event.target.files]).catch(report);
  event.target.value = '';
});
composer.addEventListener('dragover', event => {
  if (event.dataTransfer.types.includes('Files')) event.preventDefault();
});
composer.addEventListener('drop', event => {
  if (!event.dataTransfer.files.length) return;
  event.preventDefault();
  addFiles([...event.dataTransfer.files]).catch(report);
});
composer.addEventListener('input', () => { saveDraft(); renderDisclosure(); });
composer.addEventListener('submit', submit);
composer.elements.prompt.addEventListener('keydown', event => {
  if (!event.isComposing && event.key === 'Enter' && (event.ctrlKey || event.metaKey)) {
    event.preventDefault();
    composer.requestSubmit();
  }
});
workspaces.addEventListener('change', () => changeWorkspace(Number(workspaces.value)).catch(report));
root('#quick-workspaces').addEventListener('change', event => changeWorkspace(Number(event.target.value)).catch(report));
root('#quick-sessions').addEventListener('change', event => {
  const id = Number(event.target.value);
  (id ? openSession(id) : changeWorkspace(workspace, 0)).catch(report);
});
root('#quick-form').addEventListener('submit', async event => {
  event.preventDefault();
  const checked = [...root('#quick-targets').querySelectorAll(':checked')].map(input => input.value);
  if (!checked.length) return report(new Error('请选择至少一台在线设备。'));
  const submit = event.currentTarget.querySelector('[type=submit]');
  submit.disabled = true;
  const confirmed = quickDevices.filter(device => checked.includes(device.id));
  quickResults = new Map();
  await Promise.all(confirmed.map(async device => {
    const request_id = crypto.randomUUID();
    quickResults.set(request_id, { worker_id: device.id });
    renderQuickResults();
    try {
      const result = await api('device-tasks', { id: device.id, boot: device.boot, name: 'pc.info', args: '', request_id });
      quickResults.set(request_id, result);
    } catch (error) {
      quickResults.set(request_id, { worker_id: device.id, status: error.status ? 'failed' : 'unknown', error: error.message });
    }
    renderQuickResults();
  }));
  submit.disabled = false;
});
for (const close of document.querySelectorAll('[data-dismiss]')) close.addEventListener('click', () => close.closest('dialog').close());

function pluginButton(text, handler) {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'button secondary';
  button.textContent = text;
  button.addEventListener('click', async () => {
    button.disabled = true;
    try {
      await handler();
      report();
    } catch (error) {
      report(error);
    } finally {
      button.disabled = false;
    }
  });
  return button;
}

async function loadPlugins() {
  const revision = selection;
  const load = ++pluginLoad;
  const scope = new URLSearchParams();
  if (workspace) scope.set('workspace_id', workspace);
  if (session) scope.set('session_id', session);
  if (desktop && !quick) await invoke('selectScope', { workspace_id: workspace, session_id: session });
  const [list, builtinUi] = await Promise.all([
    api('plugins?' + scope), desktop && !quick ? invoke('listBuiltinUi', { workspace_id: workspace, session_id: session }) : [],
  ]);
  if (revision !== selection || load !== pluginLoad) return;
  if (desktop && !quick) {
    const selectLayout = root('#layout');
    selectLayout.replaceChildren(new Option('Sekai', ''), ...builtinUi.filter(layout =>
      layout.version === 1 && layout.slot === 'workspace.layout' && Object.hasOwn(layoutModules, layout.id))
      .map(layout => new Option(layout.title, layout.id)));
    const stored = localStorage.getItem('sekai-workspace-layout');
    selectLayout.value = [...selectLayout.options].some(option => option.value === stored) ? stored : '';
    root('#layout-control').hidden = selectLayout.options.length < 2;
    void mountLayout(selectLayout.value);
    for (const slot of ['navigation', 'sidebar', 'toolbar', 'statusbar']) {
      const section = root('#plugin-' + slot);
      const controls = list.flatMap(plugin => (plugin.desktop_ui?.contributions ?? [])
        .filter(item => item.slot === slot)
        .map(item => {
          const entry = button(item.title, () => showPlugin(plugin.id, item.id, entry));
          return entry;
        }));
      section.replaceChildren(...controls);
      section.hidden = !controls.length;
      for (const item of builtinUi.filter(item =>
        item.version === 1 && item.slot === slot && Object.hasOwn(builtinComponents, item.id))) {
        void builtinComponents[item.id]().then(create => {
          if (revision !== selection || load !== pluginLoad) return;
          section.prepend(create(item.title, selectLayout));
          section.hidden = false;
        }).catch(report);
      }
    }
  }
  const select = composer.elements.model;
  const selected = select.value;
  const options = [new Option('默认模型', '')];
  const rows = list.map(plugin => {
    const article = document.createElement('article');
    article.className = 'session-form';
    const title = document.createElement('strong');
    const state = plugin.active ? '运行中' : plugin.enabled ? '未激活' : '已停用';
    title.textContent = plugin.id + ' ' + plugin.version + ' · ' + state;
    article.append(title);
    if (plugin.source || plugin.grants) {
      article.append(node('small', [plugin.source, (plugin.grants || []).join('、')].filter(Boolean).join(' · '), 'scope'));
    }
    if (plugin.error) {
      const error = document.createElement('small');
      error.textContent = plugin.error;
      article.append(error);
    }
    const endpoint = 'plugins/' + encodeURIComponent(plugin.id);
    for (const [action, label] of [[plugin.enabled && plugin.active ? 'disable' : 'enable',
      plugin.enabled && plugin.active ? '停用' : '启用'], ['remove', '卸载']]) {
      article.append(pluginButton(label, async () => {
        await api(endpoint, { action });
        await loadPlugins();
      }));
    }
    for (const model of plugin.registration?.models || []) {
      options.push(new Option(model.label, JSON.stringify({ plugin: plugin.id, model: model.id })));
    }
    for (const panel of plugin.registration?.panels || []) {
      const section = document.createElement('section');
      const heading = document.createElement('h3');
      const text = document.createElement('p');
      const output = document.createElement('pre');
      output.hidden = true;
      heading.textContent = panel.title;
      text.textContent = panel.text;
      section.append(heading, text);
      panel.actions.forEach(({ label }, action) => {
        section.append(pluginButton(label, async () => {
          const reply = await api(endpoint + '/panels/' + encodeURIComponent(panel.id),
            { action, workspace_id: workspace || null, session_id: session || null });
          if (!reply.ok) throw new Error(reply.error.message);
          output.textContent = reply.result.display ?? JSON.stringify(reply.result.data, null, 2);
          output.hidden = false;
        }));
      });
      section.append(output);
      article.append(section);
    }
    return article;
  });
  root('#plugin-list').replaceChildren(...rows);
  select.replaceChildren(...options);
  const wanted = readSaved(draftKey(), {}).model ?? selected;
  select.value = options.some(option => option.value === wanted) ? wanted : '';
  renderDisclosure();
  if (root('#plugins').open) await loadPluginChanges();
}

async function loadPluginChanges() {
  const entries = await api('plugin-changes');
  const labels = { install: '安装或升级', enable: '启用', disable: '停用', remove: '卸载' };
  root('#plugin-changes').replaceChildren(...entries.map(entry => {
    const grants = Array.isArray(entry.detail) ? entry.detail : [];
    const details = [clock.format(entry.time * 1000), labels[entry.kind] || entry.kind, entry.label, ...grants];
    return node('p', details.join(' · '), 'scope evidence-item');
  }));
}

root('#plugins').addEventListener('toggle', event => {
  if (event.target.open) loadPlugins().catch(report);
});

renderTemplates();
const deepLink = new URLSearchParams(location.search);
setQuick(quick);
root('#notifications').hidden = Boolean(desktop) || !('Notification' in window) || Notification.permission !== 'default';

async function navigate(workspaceId, sessionId, run) {
  if (workspaceId !== workspace || sessionId !== session || !snapshot) {
    await workspaceList(workspaceId, sessionId);
  }
    if (run && snapshot?.runs.some(item => item.id === run)) {
      inspectedRun = run;
      root('#inspect-run').value = run;
      await showDetails();
    }
}
const refreshModel = async () => { provider = await api('settings/model'); renderDisclosure(); };
async function initialize() {
  await Promise.all([
    navigate(Number(deepLink.get('workspace')) || undefined, Number(deepLink.get('session')) || undefined, Number(deepLink.get('run'))),
    refreshModel(),
  ]);
}

root('#migrate-profile').onclick = async () => {
  try {
    if (!desktop) return exportProfile(localStorage);
    const profile = await invoke('importProfile');
    if (!profile) return;
    mergeProfile(localStorage, profile);
    renderTemplates();
    restoreDraft();
    root('#notice').textContent = '桌面数据已导入';
    root('#notice').hidden = false;
  } catch (error) { report(error); }
};
if (desktop) {
  root('#migrate-profile').textContent = '导入桌面数据';
  root('#desktop-ui-grant').hidden = false;
  root('#layout').onchange = event => {
    localStorage.setItem('sekai-workspace-layout', event.target.value);
    void mountLayout(event.target.value);
  };
  root('#close-plugin-page').onclick = () => invoke('hidePlugin').catch(report);
  new ResizeObserver(positionPlugin).observe(viewport);
  window.addEventListener('scroll', positionPlugin, { passive: true, capture: true });
  const kinds = new Set();
  let updating = false;
  let frame;
  let initialized = false;
  const schedule = (kind, urgent = false) => {
    kinds.add(kind);
    if (updating || !hostReady || !initialized || document.hidden) return;
    if (urgent && frame) { cancelAnimationFrame(frame); frame = undefined; }
    if (!frame) {
      if (urgent) void flush();
      else frame = requestAnimationFrame(flush);
    }
  };
  async function flush() {
    frame = undefined;
    if (!hostReady || document.hidden || !kinds.size) return;
    const batch = new Set(kinds);
    kinds.clear();
    updating = true;
    try {
      if (batch.has('reset') || batch.has('selection')) await refreshSessionRows();
      if (batch.has('reset') || batch.has('plugins') || batch.has('plugin-health')) await loadPlugins();
      if (batch.has('model')) await refreshModel();
      if (quick && (batch.has('devices') || batch.has('reset'))) await loadQuickDevices();
      await refreshVisible(batch);
    } catch (error) {
      if (hostReady) report(error);
    } finally {
      updating = false;
      if (kinds.size) schedule('text');
    }
  }
  async function refreshSessionRows() {
    const revision = selection;
    const [workspacesNow, sessionsNow] = await Promise.all([
      api('workspaces'), workspace ? api('workspaces/' + workspace + '/sessions') : [],
    ]);
    if (revision !== selection) return;
    for (const picker of [workspaces, root('#quick-workspaces')]) {
      picker.replaceChildren(new Option('选择工作区', ''), ...workspacesNow.map(item => new Option(item.path, item.id)));
      picker.value = workspace || '';
    }
    sessionRows = sessionsNow;
    renderSessionRows();
  }
  async function reconnect() {
    if (!initialized) {
      await initialize();
      initialized = true;
    } else if (session) {
      const id = session;
      const key = 'sekai-request-' + id;
      const pending = readSaved(key, null);
      if (pending) {
        const run = await api('sessions/' + id + '/requests?' + new URLSearchParams({ id: pending.request_id }));
        if (run) localStorage.removeItem(key);
      }
    }
    schedule('reset', true);
  }
  connectionControls(ready => {
    if (ready === hostReady) return;
    hostReady = ready;
    composer.querySelector('[type=submit]').disabled = !ready || busyStates.includes(currentRun?.status);
    if (ready) reconnect().catch(report);
  });
  desktop.subscribe(message => {
    const { kind } = message;
    if (kind === 'navigate') { void navigate(message.workspace, message.session, message.run).catch(report); return; }
    if (kind === 'quick-focus') {
      const target = message.workspace;
      if (target && (workspace !== target || (message.session || undefined) !== session)) {
        void navigate(target, message.session).then(() => composer.elements.prompt.focus()).catch(report);
      } else composer.elements.prompt.focus();
      return;
    }
    if (kind === 'plugin-closed') { hidePluginPage(); if (message.detail) report(new Error(message.detail)); return; }
    if (kind === 'connection') return;
    if (message.session && message.session !== session && !['approval', 'runs'].includes(kind)) return;
    schedule(kind, ['approval', 'runs'].includes(kind));
  });
  document.addEventListener('visibilitychange', () => { if (!document.hidden) schedule('reset', true); });
  window.addEventListener('storage', event => {
    if (event.key === draftKey() && document.activeElement !== composer.elements.prompt) restoreDraft();
  });
} else {
  initialize().catch(report).finally(poll);
}
root('#install-plugin').addEventListener('submit', async event => {
  event.preventDefault();
  const form = event.target;
  const submit = form.querySelector('[type=submit]');
  submit.disabled = true;
  try {
    await api('plugins', {
      manifest: form.elements.manifest.value.trim(),
      trusted: form.elements.trusted.checked,
      grants: new FormData(form).getAll('grant'),
    });
    form.reset();
    report();
  } catch (error) {
    report(error);
  } finally {
    await loadPlugins().catch(report);
    submit.disabled = false;
  }
});




