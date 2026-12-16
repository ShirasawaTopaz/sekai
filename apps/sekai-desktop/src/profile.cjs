const { open } = require('node:fs/promises');

async function importProfile(window, dialog) {
  const { filePaths } = await dialog.showOpenDialog(window, {
    properties: ['openFile'], filters: [{ name: 'Sekai JSON', extensions: ['json'] }],
  });
  if (!filePaths.length) return null;
  const file = await open(filePaths[0], 'r');
  try {
    const limit = 4 * 1024 * 1024;
    const bytes = Buffer.alloc(limit + 1);
    let length = 0;
    while (length <= limit) {
      const { bytesRead } = await file.read(bytes, length, bytes.length - length, length);
      if (!bytesRead) break;
      length += bytesRead;
    }
    if (length > limit) throw new Error('迁移文件不能超过 4 MiB');
    return JSON.parse(bytes.subarray(0, length).toString('utf8'));
  } finally {
    await file.close();
  }
}

module.exports = { importProfile };
