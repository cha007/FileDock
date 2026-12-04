/**
 * Explorer caches a taskbar button's icon by exe path, so overwriting
 * dist/FileDock.exe in place keeps showing the previous artwork until the shell
 * re-reads it. Bounce explorer.exe once per packaging run so the new icon shows
 * up immediately. Windows only; other platforms just skip.
 */

import { execFileSync } from 'node:child_process';

if (process.platform !== 'win32') {
  process.exit(0);
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

try {
  execFileSync('taskkill', ['/f', '/im', 'explorer.exe'], { stdio: 'ignore' });
} catch {
  // explorer may already be gone; starting it again is all that matters
}

await sleep(1200);
execFileSync('cmd', ['/c', 'start', '', 'explorer.exe'], { stdio: 'ignore' });
await sleep(1500);
console.log('已重启资源管理器，任务栏图标缓存已刷新');
