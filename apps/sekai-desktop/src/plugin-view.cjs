const { ipcMain, session, WebContentsView } = require('electron');
const { randomUUID } = require('node:crypto');
const { extname, join } = require('node:path');
const { named, query } = require('./api.cjs');

const types = {
  '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css',
  '.json': 'application/json', '.png': 'image/png', '.jpg': 'image/jpeg', '.webp': 'image/webp',
  '.gif': 'image/gif', '.woff2': 'font/woff2', '.ico': 'image/x-icon',
};
const headers = {
  'Content-Security-Policy': "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
  'Referrer-Policy': 'no-referrer', 'X-Content-Type-Options': 'nosniff',
};
const validResource = /^(?:[A-Za-z0-9_.-]+\/)*[A-Za-z0-9_.-]+$/;

class PluginView {
  #active;
  #revision = 0;
  #cleanup = Promise.resolve();

  constructor(host, send) {
    this.host = host;
    this.send = send;
    ipcMain.handle('sekai-plugin:context', async event => {
      const item = this.#sender(event);
      const descriptor = await this.#descriptor(item);
      if (item !== this.#active || descriptor.generation !== item.descriptor.generation) {
        throw new Error('插件页面已撤销');
      }
      return { scope: descriptor.scope, panels: descriptor.panels };
    });
    ipcMain.handle('sekai-plugin:action', async (event, panel, action) => {
      const item = this.#sender(event);
      if (!Number.isSafeInteger(action) || action < 0 || action > 255 ||
          !item.descriptor.panels.some(row => row.id === panel && action < row.actions.length)) {
        throw new Error('无效的面板操作');
      }
      const result = await this.host.request('desktop-ui/' + item.id + '/action/' + named(panel), {
        ...item.scope, generation: item.descriptor.generation, action,
      });
      if (item !== this.#active) throw new Error('插件页面已撤销');
      return result;
    });
  }

  #sender(event) {
    const item = this.#active;
    if (!item || event.sender !== item.view.webContents || event.senderFrame !== event.sender.mainFrame ||
        event.senderFrame?.url !== item.url) throw new Error('插件页面已撤销');
    return item;
  }

  #descriptor({ id, contribution, scope }) {
    return this.host.request('desktop-ui/' + id + '/view/' + contribution + '?' + query(scope));
  }

  async open(window, scope, values) {
    this.close(false);
    const id = named(values.id);
    const contribution = named(values.contribution);
    const revision = this.#revision;
    const [descriptor] = await Promise.all([this.#descriptor({ id, contribution, scope }), this.#cleanup]);
    if (revision !== this.#revision) throw new Error('插件页面已撤销');
    const nonce = randomUUID();
    const origin = 'sekai-plugin://' + nonce;
    const url = origin + '/' + descriptor.entry;
    const partition = session.fromPartition('sekai-desktop-plugin', { cache: false });
    partition.setPermissionRequestHandler((_, __, callback) => callback(false));
    partition.setPermissionCheckHandler(() => false);
    const preventDownload = event => event.preventDefault();
    partition.on('will-download', preventDownload);
    const view = new WebContentsView({ webPreferences: {
      session: partition, sandbox: true, nodeIntegration: false, contextIsolation: true,
      preload: join(__dirname, 'plugin-preload.cjs'), webSecurity: true,
    } });
    const item = this.#active = { view, partition, window, id, contribution, scope, descriptor, url, preventDownload };
    partition.webRequest.onBeforeRequest((details, callback) => callback({
      cancel: this.#active !== item || !details.url.startsWith(origin + '/'),
    }));
    partition.protocol.handle('sekai-plugin', async request => {
      const resource = new URL(request.url);
      const path = resource.pathname.slice(1);
      const type = types[extname(path)];
      if (this.#active !== item || request.method !== 'GET' || resource.hostname !== nonce ||
          !type || !validResource.test(path)) return new Response(null, { status: 404 });
      try {
        const bytes = await this.host.asset('desktop-ui/' + id + '/asset?' +
          query({ ...scope, generation: descriptor.generation, path }));
        if (this.#active !== item) return new Response(null, { status: 403 });
        return new Response(bytes, { headers: { ...headers, 'Content-Type': type } });
      } catch { return new Response(null, { status: 404 }); }
    });
    const contents = view.webContents;
    contents.setWindowOpenHandler(() => ({ action: 'deny' }));
    contents.on('will-frame-navigate', event => event.preventDefault());
    contents.on('will-redirect', event => event.preventDefault());
    contents.on('will-attach-webview', event => event.preventDefault());
    contents.on('render-process-gone', () => {
      if (this.#active === item) this.close(true, '插件页面已退出，可使用插件面板。');
    });
    try {
      await contents.loadURL(url);
      if (item !== this.#active) throw new Error('插件页面已撤销');
      window.contentView.addChildView(view);
      view.setVisible(false);
      return { title: descriptor.title };
    } catch (error) {
      if (this.#active === item) this.close(true, '插件页面加载失败，可使用插件面板。');
      throw error;
    }
  }

  async revalidate() {
    const item = this.#active;
    if (!item) return;
    const descriptor = await this.#descriptor(item).catch(() => undefined);
    if (this.#active === item && descriptor?.generation !== item.descriptor.generation) this.close();
  }

  place(bounds) {
    const item = this.#active;
    if (!item || !['x', 'y', 'width', 'height'].every(key => Number.isFinite(bounds[key]))) return;
    const [width, height] = item.window.getContentSize();
    const x = Math.max(0, Math.min(width, Math.floor(bounds.x)));
    const y = Math.max(0, Math.min(height, Math.floor(bounds.y)));
    const w = Math.max(0, Math.min(width - x, Math.floor(bounds.width)));
    const h = Math.max(0, Math.min(height - y, Math.floor(bounds.height)));
    item.view.setBounds({ x, y, width: w, height: h });
    item.view.setVisible(w > 0 && h > 0);
  }

  close(notify = true, detail) {
    this.#revision++;
    const item = this.#active;
    if (!item) return;
    this.#active = undefined;
    if (!item.window.isDestroyed()) item.window.contentView.removeChildView(item.view);
    if (!item.view.webContents.isDestroyed()) item.view.webContents.close({ waitForBeforeUnload: false });
    item.partition.protocol.unhandle('sekai-plugin');
    item.partition.webRequest.onBeforeRequest(null);
    item.partition.removeListener('will-download', item.preventDownload);
    this.#cleanup = item.partition.clearStorageData().catch(error => console.error(error.message));
    if (notify) this.send({ kind: 'plugin-closed', detail });
  }
}
module.exports = { PluginView };
