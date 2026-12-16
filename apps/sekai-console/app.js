import { connectionControls, desktop, desktopApi } from './desktop.js'

const byId = (id) => document.getElementById(id)
const records = []
let aliases = new Map()
try {
  aliases = new Map(Object.entries(JSON.parse(localStorage.getItem('sekai-device-names') ?? '{}')))
} catch {
  // Browser storage can be disabled.
}
let devices = []
let selected
let filter = 'all'
let workerAddress
let connected = false
let refreshInFlight
let renderedView
let activeRename
const busy = new Set()
const native = location.pathname === '/devices'
const activeTasks = new Map()
let taskTarget
const selectedTask = new URLSearchParams(location.search).get('task')
let taskVersion
const taskLabels = {
  running: '运行中', completed: '已完成', failed: '执行失败',
  cancelled: 'Worker 已确认取消', unknown: '终态未知',
}
byId('sessions-link').hidden = !native
const clock = new Intl.DateTimeFormat('zh-CN', { dateStyle: 'short', timeStyle: 'medium', hour12: false })

function element(tag, className, text) {
  const node = document.createElement(tag)
  if (className) node.className = className
  if (text !== undefined) node.textContent = text
  return node
}

function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  const use = document.createElementNS(svg.namespaceURI, 'use')
  svg.setAttribute('aria-hidden', 'true')
  use.setAttribute('href', '#' + name)
  svg.append(use)
  return svg
}

function deviceIcon() {
  const node = element('span', 'device-icon')
  node.append(icon('monitor'))
  return node
}

function action(label, iconName, handler, className = 'button secondary') {
  const button = element('button', className)
  button.type = 'button'
  button.append(icon(iconName))
  if (className === 'icon-button') {
    button.title = label
    button.setAttribute('aria-label', label)
  } else {
    button.append(label)
  }
  button.addEventListener('click', handler)
  return button
}

function stateLabel(device) {
  const online = connected && device.online
  const node = element('span', 'state')
  node.append(element('span', online ? 'dot online' : 'dot'), connected ? (online ? '在线' : '离线') : '状态未知')
  return node
}

function deviceName(id) {
  return aliases.get(id) ?? id
}

async function api(path, data) {
  if (desktop) return desktopApi(path, data)
  const headers = {}
  if (native) headers.Authorization = 'Bearer ' + (sessionStorage.getItem('sekai-token') || '')
  if (data !== undefined) headers['Content-Type'] = 'application/json'
  const response = await fetch('/api/' + path, {
    method: data === undefined ? 'GET' : 'POST',
    headers,
    body: data === undefined ? undefined : JSON.stringify(data),
  })
  const result = await response.json().catch(() => ({}))
  if (!response.ok) {
    const error = new Error(result.error ?? '请求失败')
    error.status = response.status
    throw error
  }
  return result
}

function announce(message) {
  byId('notice').hidden = !message
  byId('notice').textContent = message ?? ''
}

function refresh() {
  refreshInFlight ??= (async () => {
    try {
      const state = await api('state')
      if (state.error) throw new Error(state.error)
      workerAddress = state.workerAddress
      devices = state.devices
      byId('start-imported').hidden = !state.importedWorker
      connected = true
      if (native) await refreshTasks()
    } catch (error) {
      if (connected || !byId('connection-text').textContent.includes('断开')) {
        announce('无法读取设备状态。' + error.message)
      }
      connected = false
    }
    if (connected && byId('connection-text').textContent === 'Router 连接断开') announce()
    render()
  })().finally(() => { refreshInFlight = undefined })
  return refreshInFlight
}

function orderedDevices() {
  return devices.slice().sort((a, b) => Number(b.online) - Number(a.online) ||
    deviceName(a.id).localeCompare(deviceName(b.id), 'zh-CN'))
}

function render() {
  const onlineCount = connected ? devices.filter((device) => device.online).length : 0
  byId('connection-text').textContent = connected ? 'Router 已连接' : 'Router 连接断开'
  byId('connection-dot').className = connected ? 'dot online' : 'dot failure'
  byId('address').textContent = connected ? workerAddress : ''
  byId('summary').textContent = connected
    ? `${devices.length} 台设备 · ${onlineCount} 台在线 · ${devices.length - onlineCount} 台离线`
    : '设备状态暂不可用'
  byId('fleet-count').textContent = devices.length
  byId('add-device').disabled = !connected
  byId('inspect-all').disabled = !devices.some((device) => canInspect(device))

  selected ??= orderedDevices()[0]?.id
  const search = byId('search').value.trim().toLocaleLowerCase()
  const key = JSON.stringify([
    connected, selected, filter, search, [...aliases], [...busy],
    devices,
  ])
  if (renderedView === key) return
  renderedView = key
  const focus = document.activeElement?.dataset.focus
  renderDevices(search)
  renderDetail()
  if (focus) Array.from(document.querySelectorAll('[data-focus]'))
    .find((node) => node.dataset.focus === focus)?.focus({ preventScroll: true })
}

function renderDevices(search) {
  const visible = orderedDevices().filter((device) => {
    const matchesState = filter === 'all' || (connected && device.online === (filter === 'online'))
    const matchesText = [device.id, deviceName(device.id)].some((value) => value.toLocaleLowerCase().includes(search))
    return matchesState && matchesText
  })
  const rows = visible.map((device) => {
    const row = element('button', 'device-row')
    row.type = 'button'
    row.dataset.focus = 'device:' + device.id
    row.setAttribute('aria-current', String(device.id === selected))
    const info = element('span')
    const name = deviceName(device.id)
    info.append(element('span', 'device-name', name))
    if (name !== device.id) info.append(element('span', 'device-id', device.id))
    info.append(stateLabel(device))
    row.append(deviceIcon(), info, icon('chevron'))
    row.addEventListener('click', () => {
      selected = device.id
      render()
    })
    return row
  })
  byId('devices').replaceChildren(...(rows.length ? rows : [
    element('p', 'empty', devices.length ? '没有匹配的设备' : '暂无设备'),
  ]))
}

function canInspect(device) {
  return connected && device.online && device.canInspect && !busy.has(device.id)
}

function field(label, value, className) {
  const group = element('div', className)
  group.append(element('dt', null, label), element('dd', null, value))
  return group
}

const systemLabels = new Map([
  ['host', '主机名'], ['os', '操作系统'], ['pid', '进程 ID'],
  ['llm', 'LLM 通道'], ['gpio', 'GPIO'], ['dsh_tools', 'DSH 工具'], ['cwd', '工作目录'],
  ['disk_free_bytes', '工作目录所在磁盘可用字节'],
])

function renderDetail() {
  const target = byId('device-detail')
  const device = devices.find((entry) => entry.id === selected)
  if (native) renderTaskForm(device)
  if (!device) {
    const empty = element('div', 'empty empty-detail')
    const add = action('接入设备', 'plus', openSetup)
    add.disabled = !connected
    empty.append(deviceIcon(), element('h2', null, '还没有接入设备'), add)
    target.replaceChildren(empty)
    return
  }
  const header = element('div', 'detail-top')
  const title = element('div', 'detail-title')
  const words = element('div')
  words.append(element('h2', null, deviceName(device.id)), stateLabel(device))
  title.append(deviceIcon(), words)
  const controls = element('div', 'actions')
  const rename = action('修改设备名称', 'edit-icon', () => {
    activeRename = device.id
    byId('device-name').value = deviceName(device.id)
    byId('rename').showModal()
    byId('device-name').select()
  }, 'icon-button')
  rename.dataset.focus = 'rename'
  const inspect = action(busy.has(device.id) ? '正在查询' : '查看系统信息', 'refresh-icon', () => inspectDevice(device))
  inspect.disabled = !canInspect(device)
  inspect.dataset.focus = 'inspect'
  controls.append(rename, inspect)
  if (device.local && connected) {
    const stop = action('断开本机 Worker', 'close-icon', async () => {
      stop.disabled = true
      try {
        await api('local/stop', { id: device.id })
        await refresh()
      } catch (error) {
        announce(error.message)
        stop.disabled = false
      }
    }, 'icon-button')
    stop.dataset.focus = 'disconnect'
    controls.append(stop)
  }
  header.append(title, controls)

  const facts = element('dl', 'facts')
  const lastSeen = device.lastSeen ? clock.format(device.lastSeen) : '暂无'
  facts.append(field('设备 ID', device.id), field('位置', device.local ? '本机' : '远端'),
    field('Worker 版本', device.firmware || '未知'), field('最近响应', lastSeen))
  if (device.tools?.length) facts.append(field('已报告工具', device.tools.join('、'), 'wide'))
  const heading = element('div', 'system-heading')
  heading.append(element('h3', null, '系统信息'))
  const latest = records.find((record) => record.id === device.id && record.state === 'success')
  let result = element('p', 'empty', device.canInspect ? '暂无查询结果' : '此设备未提供系统信息查询')
  if (latest) {
    const fields = new Map(latest.payload.trimEnd().split('\n').map((line) => {
      const separator = line.indexOf('=')
      return [line.slice(0, separator), line.slice(separator + 1)]
    }))
    heading.append(element('time', 'state', '查询于 ' + clock.format(latest.time)))
    result = element('dl', 'system-grid')
    for (const [key, label] of systemLabels) {
      if (fields.has(key)) result.append(field(label, fields.get(key), key === 'cwd' ? 'wide' : undefined))
    }
  }
  target.replaceChildren(header, facts, heading, result)
}

function renderTaskForm(device) {
  const names = (device?.tasks ?? []).filter(name => ['pc.ask', 'sleep', 'echo'].includes(name))
  const form = byId('device-task-form')
  byId('device-tasks').hidden = !names.length && activeTasks.size === 0
  form.hidden = !connected || !device?.online || !names.length
  const key = JSON.stringify([device?.id, device?.boot, names])
  if (taskTarget !== key) {
    taskTarget = key
    form.elements.name.replaceChildren(...names.map(name => new Option(name, name)))
    form.elements.args.value = ''
  }
}

byId('device-task-form').addEventListener('submit', async event => {
  event.preventDefault()
  const device = devices.find(entry => entry.id === selected)
  const form = event.currentTarget
  if (!device?.online || !connected) return
  const button = form.querySelector('button')
  const key = 'sekai-device-pending:' + device.id
  const request = { id: device.id, boot: device.boot, name: form.elements.name.value, args: form.elements.args.value }
  button.disabled = true
  try {
    const pending = JSON.parse(localStorage.getItem(key) || 'null')
    if (pending) {
      try {
        const task = await api('device-tasks/' + pending.request_id)
        activeTasks.set(pending.request_id, task)
        localStorage.removeItem(key)
        displayTasks()
        announce('已找到上一次提交，请查看任务记录。')
        return
      } catch (error) {
        if (error.status !== 404) throw error
      }
    }
    const request_id = pending && ['id', 'boot', 'name', 'args'].every(field => pending[field] === request[field])
      ? pending.request_id : crypto.randomUUID()
    localStorage.setItem(key, JSON.stringify({ ...request, request_id }))
    const task = await api('device-tasks', { ...request, request_id })
    localStorage.removeItem(key)
    activeTasks.set(request_id, task)
    displayTasks()
  } catch (error) {
    if (error.status && error.status < 500) localStorage.removeItem(key)
    announce(error.message)
  } finally {
    button.disabled = false
  }
})

async function refreshTasks() {
  const entries = await api('device-tasks')
  if (selectedTask && !entries.some(([id]) => id === selectedTask)) {
    try { entries.push([selectedTask, await api('device-tasks/' + selectedTask)]) }
    catch (error) { if (error.status !== 404) throw error }
  }
  activeTasks.clear()
  for (const [id, task] of entries) activeTasks.set(id, task)
  if (!selected && selectedTask) selected = activeTasks.get(selectedTask)?.worker_id
  const changed = JSON.stringify([entries, devices.map(item => [item.id, item.online, item.canInspect])])
  if (taskVersion !== changed) {
    taskVersion = changed
    displayTasks()
    renderedView = undefined
  }
}

function displayTasks() {
  byId('task-records').replaceChildren(...[...activeTasks].sort(([a], [b]) => Number(b === selectedTask) - Number(a === selectedTask)).map(([id, task]) => {
    const row = element('article', 'task-row')
    const status = task.status === 'running' && task.cancel_requested ? '已发送取消请求' : taskLabels[task.status]
    if (id === selectedTask) row.setAttribute('aria-current', 'true')
    row.append(element('strong', null, deviceName(task.worker_id) + ' · ' + (task.name || '设备任务') + ' · ' + status))
    if (task.updated_at) row.append(element('p', 'state', '最后记录 ' + clock.format(task.updated_at * 1000)))
    if (task.cmd_id !== '0') row.append(element('p', 'state', '回执编号 ' + task.cmd_id))
    if (task.status === 'unknown') {
      const device = devices.find(entry => entry.id === task.worker_id)
      const check = action('核对设备状态', 'refresh-icon', () => inspectDevice(device))
      check.disabled = !device || !canInspect(device)
      row.append(check)
    }
    if (task.status === 'running' && !task.cancel_requested) {
      row.append(action('请求取消任务', 'close-icon', async () => {
        try {
          activeTasks.set(id, await api('device-tasks/' + id, {}))
          displayTasks()
        } catch (error) {
          announce(error.message)
        }
      }))
    }
    if (task.result) row.append(element('pre', null, task.result.payload ?? task.result.error?.message ?? task.result.error ?? JSON.stringify(task.result)))
    return row
  }))
}

function renderRecords() {
  byId('record-count').textContent = records.length
  const rows = records.map((record) => {
    const row = element('div', 'record')
    const detail = element('div')
    const labels = { pending: '查询中', success: '查询成功', failure: '查询失败' }
    const title = deviceName(record.id) + ' · ' + labels[record.state]
    detail.append(element('strong', null, title))
    if (record.error) detail.append(element('p', null, record.error))
    else if (record.state === 'success') detail.append(element('p', null, `系统信息 · ${record.elapsedMs} ms`))
    const time = element('div', 'time')
    time.append(element('p', null, clock.format(record.time)))
    row.append(element('span', 'dot ' + record.state), detail, time)
    return row
  })
  byId('records').replaceChildren(...(rows.length ? rows : [element('p', 'empty', '暂无查询记录')]))
}

async function inspectDevice(device) {
  if (!canInspect(device)) return
  busy.add(device.id)
  const record = { id: device.id, time: Date.now(), state: 'pending' }
  records.unshift(record)
  render()
  renderRecords()
  try {
    const result = await api('inspect', { id: device.id, boot: device.boot })
    Object.assign(record, result, { state: 'success' })
  } catch (error) {
    Object.assign(record, { state: 'failure', error: error.message })
  } finally {
    busy.delete(device.id)
    for (let index = records.length - 1; index >= 50; index--) {
      if (records[index].state !== 'pending') records.splice(index, 1)
    }
    renderedView = undefined
    render()
    renderRecords()
    void refresh()
  }
}

function openSetup() {
  const remoteId = 'pc-' + crypto.randomUUID().slice(0, 8)
  byId('connect-command').textContent = `sekai-worker connect ${workerAddress} --worker-id ${remoteId} --llm off`
  byId('remote-hint').textContent = workerAddress.startsWith('127.')
    ? (native
      ? '桌面宿主监听本机回环地址。接入另一台电脑时，先在该电脑通过可信隧道转发同一端口，再运行以下命令。重连时使用同一条命令。'
      : '当前 Worker 地址仅限本机。接入其他电脑时，用 --worker-listen 指定本机的局域网地址。')
    : '在另一台电脑运行以下命令。之后用同一条命令重连，即可沿用该设备的 ID。'
  byId('copy-command').disabled = !native && workerAddress.startsWith('127.')
  byId('setup-status').textContent = ''
  byId('setup').showModal()
}

byId('add-device').addEventListener('click', openSetup)
byId('inspect-all').addEventListener('click', () => {
  for (const device of devices.filter(canInspect)) void inspectDevice(device)
})
byId('search').addEventListener('input', render)
for (const button of document.querySelectorAll('[data-filter]')) {
  button.addEventListener('click', () => {
    filter = button.dataset.filter
    for (const option of document.querySelectorAll('[data-filter]')) {
      option.setAttribute('aria-pressed', String(option === button))
    }
    render()
  })
}
for (const button of document.querySelectorAll('[data-close]')) {
  button.addEventListener('click', () => button.closest('dialog').close())
}
byId('copy-command').addEventListener('click', async () => {
  try {
    await navigator.clipboard.writeText(byId('connect-command').textContent)
    byId('setup-status').textContent = '命令已复制'
  } catch {
    byId('setup-status').textContent = '无法访问剪贴板，请手动复制命令'
  }
})
async function startLocalWorker(event) {
  const button = event.currentTarget
  button.disabled = true
  byId('setup-status').textContent = '正在等待本机 Worker 上线'
  try {
    const endpoint = button.id === 'start-imported' ? 'local/imported' : 'local/start'
    const { id } = await api(endpoint, {})
    selected = id
    await refresh()
    if (!devices.some((device) => device.id === id)) await refresh()
    byId('setup').close()
  } catch (error) {
    byId('setup-status').textContent = error.message
    if (!byId('setup').open) announce(error.message)
  } finally {
    button.disabled = false
  }
}
byId('start-local').addEventListener('click', startLocalWorker)
byId('start-imported').addEventListener('click', startLocalWorker)
byId('rename-form').addEventListener('submit', (event) => {
  event.preventDefault()
  const input = byId('device-name')
  const name = input.value.trim()
  if (!name) {
    input.value = ''
    input.reportValidity()
    return
  }
  if (name === activeRename) aliases.delete(activeRename)
  else aliases.set(activeRename, name)
  try {
    localStorage.setItem('sekai-device-names', JSON.stringify(Object.fromEntries(aliases)))
  } catch {
    announce('当前浏览器无法保存设备名称，刷新后会恢复原名。')
  }
  byId('rename').close()
  render()
  renderRecords()
})

renderRecords()
if (desktop) {
  const ready = connectionControls(value => {
    if (value) void refresh()
    else { connected = false; render() }
  })
  desktop.subscribe(({ kind }) => {
    if (ready() && ['reset', 'devices', 'device-tasks'].includes(kind) && !document.hidden) void refresh()
  })
  document.addEventListener('visibilitychange', () => { if (!document.hidden && ready()) void refresh() })
} else {
  void refresh()
  setInterval(refresh, 1000)
}

