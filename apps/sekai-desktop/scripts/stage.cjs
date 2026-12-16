const { spawnSync } = require('node:child_process');
const { copyFileSync, cpSync, mkdirSync } = require('node:fs');
const { join, resolve } = require('node:path');

const desktop = resolve(__dirname, '..');
const repo = resolve(desktop, '../..');
const staged = join(desktop, '.staged');
const release = process.argv.includes('--release');
const target = join(repo, 'target');
const exe = process.platform === 'win32' ? '.exe' : '';
const binaries = ['sekai-agent', 'sekai-worker'];

if (release && (process.platform !== 'win32' || process.arch !== 'x64')) {
  throw new Error('Build the Windows x64 preview on a Windows x64 host.');
}
const build = spawnSync('cargo', [
  'build', '--locked', '--target-dir', target,
  ...binaries.flatMap(name => ['--bin', name]),
  ...(release ? ['--release', '--target', 'x86_64-pc-windows-msvc'] : []),
], { cwd: repo, stdio: 'inherit' });
if (build.error) throw build.error;
if (build.status !== 0) process.exit(build.status ?? 1);

if (release) {
  mkdirSync(join(staged, 'bin'), { recursive: true });
  for (const name of binaries) {
    const path = join(target, 'x86_64-pc-windows-msvc', 'release', name + exe);
    copyFileSync(path, join(staged, 'bin', name + exe));
  }
}
cpSync(join(repo, 'apps/sekai-console'), join(staged, 'console'), {
  recursive: true, filter: source => /(?:sekai-console|\.(?:html|js|css))$/.test(source),
});
