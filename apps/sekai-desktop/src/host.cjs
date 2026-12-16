const { spawn } = require('node:child_process');
const { once, EventEmitter } = require('node:events');

const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
class Host extends EventEmitter {
  #child;
  #connection;
  #sequence;
  #requestAbort;

  constructor(program, args) {
    super();
    this.program = program;
    this.args = args;
    this.status = 'starting';
  }

  start() {
    if (this.#child || this.closing) return;
    this.status = 'starting';
    this.emit('update', { kind: 'connection', status: this.status });
    const child = this.#child = spawn(this.program, ['console', '--desktop-managed', ...this.args], {
      windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'],
    });
    child.stdin.on('error', () => {});
    let line = '';
    const timer = setTimeout(() => {
      this.lastError = 'Rust 宿主启动超时';
      void this.stopChild(child);
    }, 15_000);
    child.stderr.setEncoding('utf8').on('data', message => {
      this.lastError = message.trim().slice(-500);
      process.stderr.write(message);
    });
    child.stdout.setEncoding('utf8').on('data', chunk => {
      if (this.#connection || this.#child !== child) return;
      line += chunk;
      if (line.length <= 1024 && !line.includes('\n')) return;
      try {
        const { version, port, token } = JSON.parse(line.split('\n', 1)[0]);
        if (version !== 1 || !Number.isInteger(port) || port < 1 || port > 65535 ||
            typeof token !== 'string' || !/^[a-f0-9]{64}$/.test(token)) throw new Error();
        clearTimeout(timer);
        const connection = this.#connection = { port, token };
        this.#sequence = undefined;
        this.#requestAbort = new AbortController();
        this.status = 'ready';
        this.lastError = undefined;
        this.emit('update', { kind: 'connection', status: this.status });
        void this.#events(connection, this.#requestAbort.signal);
      } catch {
        this.lastError = '无法读取 Rust 宿主握手';
        void this.stopChild(child);
      }
    });
    child.on('error', error => { this.lastError = error.message; });
    child.once('close', () => {
      clearTimeout(timer);
      if (this.#child !== child) return;
      this.#child = undefined;
      this.#connection = undefined;
      this.#requestAbort?.abort();
      this.status = 'offline';
      this.emit('update', { kind: 'connection', status: this.status, detail: this.lastError });
    });
  }

  async fetch(path, data, connection, signal, extraHeaders = {}) {
    if (!connection) throw Object.assign(new Error('Rust 宿主尚未连接'), { status: 503 });
    return fetch('http://127.0.0.1:' + connection.port + '/api/' + path, {
      method: data === undefined ? 'GET' : 'POST',
      redirect: 'error',
      signal,
      headers: { Authorization: 'Bearer ' + connection.token, ...extraHeaders,
        ...(data === undefined ? {} : { 'Content-Type': 'application/json' }) },
      body: data === undefined ? undefined : JSON.stringify(data),
    });
  }

  async request(path, data) {
    const timeout = AbortSignal.timeout(45_000);
    const signal = this.#requestAbort ? AbortSignal.any([timeout, this.#requestAbort.signal]) : timeout;
    const response = await this.fetch(path, data, this.#connection, signal);
    const body = response.status === 202 ? undefined : await response.json().catch(() => undefined);
    if (!response.ok) throw Object.assign(new Error(body?.error || '请求失败 (' + response.status + ')'), { status: response.status });
    return body;
  }

  async asset(path) {
    const timeout = AbortSignal.timeout(10_000);
    const signal = this.#requestAbort ? AbortSignal.any([timeout, this.#requestAbort.signal]) : timeout;
    const response = await this.fetch(path, undefined, this.#connection, signal);
    if (!response.ok) throw new Error('插件资源不可用');
    return response.arrayBuffer();
  }

  async #events(connection, signal) {
    while (!signal.aborted) {
      try {
        const headers = this.#sequence ? { 'Last-Event-ID': this.#sequence } : {};
        const response = await this.fetch('host-events', undefined, connection, signal, headers);
        if (!response.ok) throw new Error('SSE ' + response.status);
        let pending = '';
        for await (const chunk of response.body.pipeThrough(new TextDecoderStream())) {
          pending += chunk;
          if (pending.length > 65536) throw new Error('Oversized event frame');
          let end;
          while ((end = pending.indexOf('\n\n')) >= 0) {
            const lines = pending.slice(0, end).split('\n');
            pending = pending.slice(end + 2);
            const eventId = lines.find(line => line.startsWith('id: '))?.slice(4);
            const data = lines.find(line => line.startsWith('data: '))?.slice(6);
            if (!eventId || !data || eventId === this.#sequence || signal.aborted) continue;
            this.#sequence = eventId;
            this.emit('update', JSON.parse(data));
          }
        }
      } catch (error) {
        if (!signal.aborted) console.error(error.message);
      }
      if (!signal.aborted) await delay(500);
    }
  }

  async stopChild(child) {
    if (!child || child.exitCode !== null || child.signalCode !== null) return;
    const closed = once(child, 'close').catch(() => {});
    child.stdin.end();
    let timer;
    const timedOut = await Promise.race([closed.then(() => false), new Promise(resolve => {
      timer = setTimeout(() => resolve(true), 4000);
    })]);
    clearTimeout(timer);
    if (!timedOut) return;
    if (process.platform === 'win32' && child.pid) {
      const tree = spawn('taskkill.exe', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' });
      await once(tree, 'close').catch(() => {});
    }
    child.kill();
    await Promise.race([closed, delay(1000)]);
  }

  stop() {
    this.closing = true;
    return this.stopChild(this.#child);
  }
}
module.exports = { Host };
