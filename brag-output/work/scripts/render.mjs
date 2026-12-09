// Render a page whose `window.render(t)` draws the frame at time t (seconds).
// usage: node render.mjs <page.html> <outDir> <duration|t1,t2,...> [fps]
// A comma list renders just those stills as PNG; otherwise every frame as JPEG.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';

const [, , pageArg, outDir, spec, fpsArg = '30'] = process.argv;
const fps = Number(fpsArg);
const W = 1920, H = 1080, PORT = 9333 + Math.floor(Math.random() * 500);
fs.mkdirSync(outDir, { recursive: true });
const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'brag-chrome-'));
const chrome = spawn('/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', [
  '--headless=new', `--remote-debugging-port=${PORT}`, `--user-data-dir=${profile}`,
  '--hide-scrollbars', '--force-device-scale-factor=1', '--allow-file-access-from-files',
  '--no-first-run', '--no-default-browser-check', 'about:blank',
], { stdio: 'ignore' });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let wsUrl;
for (let i = 0; i < 100 && !wsUrl; i++) {
  try { wsUrl = (await (await fetch(`http://127.0.0.1:${PORT}/json/version`)).json()).webSocketDebuggerUrl; }
  catch { await sleep(100); }
}
const ws = new WebSocket(wsUrl);
await new Promise((r) => ws.addEventListener('open', r, { once: true }));
let nextId = 1; const pending = new Map(); const waiters = [];
ws.addEventListener('message', (e) => {
  const msg = JSON.parse(e.data);
  if (msg.id && pending.has(msg.id)) {
    const { resolve, reject } = pending.get(msg.id); pending.delete(msg.id);
    msg.error ? reject(new Error(JSON.stringify(msg.error))) : resolve(msg.result);
  } else if (msg.method) {
    for (const w of waiters.splice(0)) w(msg);
  }
});
const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
  const id = nextId++; pending.set(id, { resolve, reject });
  ws.send(JSON.stringify({ id, method, params, sessionId }));
});

try {
  const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
  const s = (m, p) => send(m, p, sessionId);
  await s('Emulation.setDeviceMetricsOverride', { width: W, height: H, deviceScaleFactor: 1, mobile: false });
  await s('Page.enable');
  await s('Page.navigate', { url: 'file://' + path.resolve(pageArg) });
  await sleep(500);
  const evalJs = async (expression) => {
    const r = await s('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || 'eval failed');
    return r.result.value;
  };
  for (let i = 0; i < 50 && !(await evalJs('typeof window.render === "function" && document.readyState === "complete"')); i++) await sleep(100);
  await evalJs('document.fonts.ready.then(() => Promise.all([...document.images].map(i => i.decode().catch(() => 0)))).then(() => 1)');

  const stills = spec.includes(',') || spec.includes('.') ? spec.split(',').map(Number) : null;
  const times = stills ?? Array.from({ length: Math.round(Number(spec) * fps) }, (_, i) => i / fps);
  for (const [i, t] of times.entries()) {
    await evalJs(`window.render(${t}); 1`);
    const { data } = await s('Page.captureScreenshot', stills ? { format: 'png' } : { format: 'jpeg', quality: 93 });
    const name = stills ? `still-${t.toFixed(2)}.png` : `f${String(i).padStart(5, '0')}.jpg`;
    fs.writeFileSync(path.join(outDir, name), Buffer.from(data, 'base64'));
    if (!stills && i % 60 === 0) process.stdout.write(`${i}/${times.length} `);
  }
  console.log(`\nrendered ${times.length} → ${outDir}`);
} finally {
  ws.close();
  const exited = new Promise((r) => chrome.once('exit', r));
  chrome.kill(); await exited;
  fs.rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
}
