module.exports = {
  packagerConfig: {
    name: 'sekai-desktop',
    executableName: 'Sekai',
    asar: true,
    download: { cacheRoot: process.env.electron_config_cache },
    extraResource: ['.staged/bin', 'README.md'],
    ignore: /^\/(?:\.staged\/bin|out|test|scripts)(?:\/|$)/,
  },
};
