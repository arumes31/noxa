// Record the README demo GIF from the real client frontend with fictional,
// local-only native API data: update, connect, join voice, channel chat,
// direct message and a private call.
// Run from the repository root: node website/scripts/record-demo.mjs
// Needs Docker for ffmpeg (WebM -> GIF). Output: assets/readme/demo.gif
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, realpathSync } from 'node:fs';
import { mkdtemp, readFile, readdir, rm } from 'node:fs/promises';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const frontend = path.join(root, 'client/frontend');
const require = createRequire(path.join(frontend, 'package.json'));
const { chromium } = require('@playwright/test');
const { createServer } = await import(pathToFileURL(require.resolve('vite')).href);
const output = path.join(root, 'assets/readme/demo.gif');
const videoDir = await mkdtemp(path.join(os.tmpdir(), 'noxa-demo-'));
const size = { width: 1280, height: 800 };
const docker = (...args) => execFileSync('docker', ['run', '--rm', ...args], { stdio: 'inherit', env: { ...process.env, MSYS_NO_PATHCONV: '1' } });

// Shared screens play a clip of Big Buck Bunny (c) Blender Foundation,
// CC BY 3.0, peach.blender.org. Downloaded once into a local cache.
const cache = path.join(os.homedir(), '.cache/noxa-demo');
const clip = path.join(cache, 'clip.webm');
if (!existsSync(clip)) {
  mkdirSync(cache, { recursive: true });
  const response = await fetch('https://upload.wikimedia.org/wikipedia/commons/transcoded/c/c0/Big_Buck_Bunny_4K.webm/Big_Buck_Bunny_4K.webm.480p.vp9.webm',
    { headers: { 'user-agent': 'noxa-demo-recorder/1.0' } });
  if (!response.ok) throw new Error(`clip download failed: ${response.status}`);
  const { rename, writeFile } = await import('node:fs/promises');
  try {
    await writeFile(path.join(cache, 'source.webm'), Buffer.from(await response.arrayBuffer()));
    // Trim to a temp name: an interrupted run must never leave a cached half clip.
    docker('-v', `${cache}:/c`, 'linuxserver/ffmpeg:latest', '-loglevel', 'error', '-y', '-ss', '70', '-t', '24', '-i', '/c/source.webm',
      '-an', '-c:v', 'libvpx', '-b:v', '1M', '-deadline', 'realtime', '-cpu-used', '8', '/c/clip.tmp.webm');
    await rename(path.join(cache, 'clip.tmp.webm'), clip);
  } finally {
    await rm(path.join(cache, 'source.webm'), { force: true });
    await rm(path.join(cache, 'clip.tmp.webm'), { force: true });
  }
}

const server = await createServer({ root: frontend, logLevel: 'error', server: {
  host: '127.0.0.1', port: 12368, strictPort: true,
  fs: { allow: [frontend, realpathSync(path.join(frontend, 'node_modules'))] },
} });
let browser;
try {
  await server.listen();
  browser = await chromium.launch({ executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH || undefined,
    args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream'] });
  const context = await browser.newContext({ viewport: size, deviceScaleFactor: 1, locale: 'en-GB',
    timezoneId: 'UTC', recordVideo: { dir: videoDir, size } });
  // Never connect the fixture to a public server or third-party asset host.
  await context.route('**/*', route => new URL(route.request().url()).hostname === '127.0.0.1'
    ? route.continue() : route.abort());
  const clipBody = await readFile(clip);
  await context.route('**/__demo/clip.webm', route => route.fulfill({ body: clipBody, contentType: 'video/webm' }));
  const page = await context.newPage();
  page.setDefaultNavigationTimeout(120000);
  page.on('pageerror', error => console.warn('page error:', error.message));
  page.on('console', message => { if (message.type() === 'error' || message.type() === 'warning') console.warn('console:', message.text()); });
  await page.addInitScript(fixture);
  await page.addInitScript(`window.demoScreen = ${demoScreen};`);
  await page.goto('http://127.0.0.1:12368/');
  await page.waitForFunction(() => !!window.__noxa?.openSettings);
  await page.evaluate(() => document.fonts.ready);
  const pause = ms => page.waitForTimeout(ms);
  const glide = async (selector, click = true) => {
    const box = await page.locator(selector).first().boundingBox();
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2, { steps: 18 });
    if (click) await page.evaluate(() => window.__demoClick());
  };
  const emit = (type, data) => page.evaluate(([type, data]) => {
    for (const callback of window.__captureEvents.event || []) callback(JSON.stringify({ type, data }));
  }, [type, data]);

  // 1. Update: the signed self-update offer and download.
  await page.mouse.move(640, 400);
  await page.evaluate(() => window.__noxa.checkForUpdatesInteractive());
  await page.locator('.upd-update:not(.hidden)').waitFor();
  await pause(900);
  await glide('.upd-update');
  await page.evaluate(() => document.querySelector('.upd-update').click());
  await pause(3200);
  await page.keyboard.press('Escape');
  await page.evaluate(() => document.querySelector('.dlg-overlay')?.remove());

  // 2. Connect to a server.
  await page.evaluate(() => window.__noxa.showLogin());
  await page.locator('#login-addr').fill('');
  await glide('#login-addr');
  await page.locator('#login-addr').pressSequentially('community.example', { delay: 35 });
  await glide('#login-nick');
  await page.locator('#login-nick').fill('');
  await page.locator('#login-nick').pressSequentially('Rowan', { delay: 60 });
  await pause(300);
  await page.evaluate(() => window.__demoClick());
  await page.evaluate(async () => {
    for (const callback of window.__captureEvents.tab_update || []) callback(await window.go.main.App.ListTabs());
    for (const callback of window.__captureEvents.tab_reset || []) callback('demo-server');
  });
  await page.waitForFunction(() => document.getElementById('conn-pill')?.classList.contains('up'));
  await page.evaluate(() => {
    const app = window.__noxa;
    Object.assign(app.state, { myClientID: 'rowan', myUniqueID: 'fictional-rowan', myNickname: 'Rowan',
      myChannelID: 1, isGuest: false, authorizationModel: 'roles-v1', activeTabID: 'demo-server',
      channels: [
        { ChannelID: 1, Name: 'Lobby', ParentID: 0, Topic: 'Say hi!' },
        { ChannelID: 2, Name: 'The lounge', ParentID: 0, Topic: 'A good place to catch up.' },
        { ChannelID: 3, Name: 'Game night', ParentID: 0 },
        { ChannelID: 4, Name: 'Quiet corner', ParentID: 0 },
      ],
      clients: [['Rowan', 1], ['Avery', 2], ['Sage', 2], ['Morgan', 2], ['Quinn', 3], ['Jules', 3]].map(([nickname, channel]) => ({
        client_id: nickname.toLowerCase(), unique_id: 'fictional-' + nickname.toLowerCase(),
        nickname, channel_id: channel, is_speaking: false })),
    });
    app.showWorkspace(false);
    app.renderTree();
    window.__noxaChat.onMyChannelChanged();
  });
  await pause(1200);

  // 3. Join a voice channel with several people talking.
  await glide('[data-chid="2"]');
  await page.evaluate(() => {
    const app = window.__noxa;
    app.state.myChannelID = 2;
    app.state.clients.find(c => c.client_id === 'rowan').channel_id = 2;
    app.renderTree();
    window.__noxaChat.onMyChannelChanged();
  });
  for (const [who, on] of [['avery', true], ['avery', false], ['sage', true], ['morgan', true], ['sage', false], ['morgan', false]]) {
    await emit('speaking_changed', { client_id: who, channel_id: 2, speaking: on });
    await pause(450);
  }

  // 4. Chat in the channel.
  const chat = (id, from, text) => emit('chat', { id, channel_id: 2, enc_verified: true, from,
    from_unique_id: 'fictional-' + from.toLowerCase(), text, sent_at: Date.now() });
  await chat(1, 'Avery', 'Evening! Game night starts in ten 🎲');
  await pause(700);
  await glide('#chat-text');
  await page.locator('#chat-text').pressSequentially('On my way, saving a seat', { delay: 40 });
  await pause(250);
  await page.evaluate(() => { document.getElementById('chat-text').value = ''; });
  await chat(2, 'Rowan', 'On my way, saving a seat');
  await emit('speaking_changed', { client_id: 'sage', channel_id: 2, speaking: true });
  await pause(600);
  await chat(3, 'Sage', 'Bring snacks this time 🍿');
  await emit('speaking_changed', { client_id: 'sage', channel_id: 2, speaking: false });
  await pause(1200);

  // 5. Channel streaming: Sage shares a screen to the lounge, Rowan watches.
  await page.evaluate(startChannelStream);
  await page.locator('#stream-catalog .stream-watch').waitFor();
  await pause(1200);
  await glide('#stream-catalog .stream-watch');
  await page.locator('#stream-catalog .stream-watch').click();
  await page.mouse.move(900, 640, { steps: 12 });
  await page.locator('#video-grid video').first().waitFor({ timeout: 15000 });
  await pause(4000);
  await page.evaluate(async () => {
    window.__noxa.state.clients.find(c => c.client_id === 'sage').sharing = false;
    (await import('/src/stream-controls.js')).stopStreamSession();
    window.__noxa.state.pc?.close(); window.__noxa.state.pc = null;
  });

  // 6. Private, end-to-end encrypted direct message.
  const dm = (n, self, text) => emit('ratchet_message', { protocol: 'noxa-olm-v1', scope: 'direct', purpose: 'chat',
    peer: 'fictional-avery', self, sender: self ? 'fictional-rowan' : 'fictional-avery', key: 'demo-' + n,
    reference: 'demo-' + n, status: 'accepted', body: { text }, sent_at: Date.now() / 1000 });
  await glide('[data-clid="avery"]', true);
  await page.evaluate(async () => { const { openPM } = await import('/src/chat-ui-views.js'); openPM('fictional-avery', 'Avery'); });
  await dm(1, false, 'Psst, can you help me test the new stream setup?');
  await pause(900);
  await glide('#chat-text');
  await page.locator('#chat-text').pressSequentially('Sure, call me', { delay: 45 });
  await page.evaluate(() => { document.getElementById('chat-text').value = ''; });
  await dm(2, true, 'Sure, call me');
  await pause(900);

  // 7. Private call: incoming ring, accept, then Avery shares a screen.
  // The fixture has no media keys: a no-op call encryption session stands in,
  // and Avery is a real in-page WebRTC peer on loopback (no TURN needed).
  await page.evaluate(async () => {
    window.__demoCallState = 'ringing';
    const { useCallMediaFactory } = await import('/src/private-calls.js');
    useCallMediaFactory(() => ({ active: true, setRoster() {}, async start() {}, stop() {}, receive: () => ({ ok: true }),
      peerConfig: () => ({}), protectPeer: pc => pc, bindPeer: async () => {}, releasePeer() {}, syncPeer() {}, endpointID: () => '' }));
  });
  await emit('private_call', { id: 'demo-call' });
  await page.locator('.private-call-panel').waitFor();
  await pause(1300);
  await glide('.private-call-controls button');
  await page.evaluate(() => document.querySelector('.private-call-controls button').click());
  // Accepting asks before leaving the voice channel.
  const confirm = page.getByRole('button', { name: 'Confirm', exact: true });
  await confirm.waitFor();
  await pause(600);
  await glide('button:has-text("Confirm")', true);
  await confirm.click();
  // Avery left the lounge to take the call.
  await page.evaluate(() => { window.__noxa.state.clients.find(c => c.client_id === 'avery').channel_id = 0; window.__noxa.renderTree(); });
  await page.evaluate(startAvery);
  await page.locator('.call-media-tile[data-source="screen"] video').waitFor({ timeout: 20000 });
  await page.waitForFunction(() => document.querySelector('.call-connection-status')?.dataset.phase === 'media', null, { timeout: 20000 });
  await pause(2500);
  await glide('.private-call-controls button:has-text("Start camera")');
  await page.locator('.private-call-controls button:has-text("Start camera")').click();
  await page.locator('.call-media-tile[data-local="true"][data-source="camera"]').waitFor({ timeout: 15000 });
  await pause(3500);

  if (!await page.evaluate(() => window.__noxaPrivateCalls.active())) throw new Error('demo call did not connect');
  await context.close();
  const [video] = (await readdir(videoDir)).filter(name => name.endsWith('.webm'));
  // Two-pass palette keeps the dark UI clean; 8 fps at 800 px keeps it small.
  docker('-v', `${videoDir}:/in`, '-v', `${path.dirname(output)}:/out`,
    'linuxserver/ffmpeg:latest', '-y', '-i', `/in/${video}`, '-vf',
    'fps=8,scale=800:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=64:stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle',
    '-loop', '0', '/out/demo.gif');
  console.log('wrote', output);
} finally {
  await browser?.close();
  await server.close();
  await rm(videoDir, { recursive: true, force: true }).catch(() => {}); // never mask the real failure
}

// A looping open-movie clip stands in for a shared screen.
async function demoScreen(startAt) {
  const video = Object.assign(document.createElement('video'), { src: '/__demo/clip.webm', muted: true, loop: true, playsInline: true });
  video.style.cssText = 'position:fixed;left:-10000px;width:854px'; // must stay rendered to keep producing frames
  document.body.append(video);
  await new Promise(done => video.addEventListener('loadeddata', done, { once: true }));
  video.currentTime = startAt;
  await video.play();
  return video.captureStream(24).getVideoTracks()[0];
}

// Sage's channel stream: the server catalogue is mocked, the picture is local.
async function startChannelStream() {
  const app = window.__noxa;
  app.state.pc = new RTCPeerConnection();
  app.state.clients.find(c => c.client_id === 'sage').sharing = true;
  const [{ startStreamSession, receiveStreamTrack }, { videoTrackAdded, videoTrackRemoved }] =
    await Promise.all([import('/src/stream-controls.js'), import('/src/video.js')]);
  startStreamSession(app.state.pc, videoTrackAdded, videoTrackRemoved);
  await new Promise(done => setTimeout(done, 300));
  receiveStreamTrack(await demoScreen(0), { client_id: 'sage' }, 'sage|screen');
  app.renderTree();
}

// Avery's side of the call: voice, a shared "screen" and the call-media state.
async function startAvery() {
  const { CALL_E2EE_MARKER } = await import('/src/call-media-e2ee.js');
  const pc = window.__averyPC = new RTCPeerConnection();
  const audio = new AudioContext(), tone = audio.createOscillator(), level = audio.createGain(), out = audio.createMediaStreamDestination();
  tone.frequency.value = 180; level.gain.value = 0; tone.connect(level).connect(out); tone.start();
  setInterval(() => { level.gain.value = level.gain.value ? 0 : 0.25; }, 900); // talk, pause, talk
  pc.addTrack(out.stream.getAudioTracks()[0], out.stream);
  pc.addTransceiver('video', { direction: 'sendrecv' });
  pc.addTransceiver(await demoScreen(12), { direction: 'sendrecv' });
  pc.addTransceiver('audio', { direction: 'sendrecv' });
  const channel = pc.createDataChannel('call-media');
  channel.onopen = () => channel.send(JSON.stringify({ camera: false, screen: true, e2ee: CALL_E2EE_MARKER }));
  await pc.setLocalDescription();
  if (pc.iceGatheringState !== 'complete') await new Promise(done => pc.addEventListener('icegatheringstatechange', () => pc.iceGatheringState === 'complete' && done()));
  const signal = { call_id: 'demo-call', from: 'fictional-avery', kind: 'offer', sdp: pc.localDescription.sdp };
  for (const callback of window.__captureEvents.event || []) callback(JSON.stringify({ type: 'private_call_signal', data: signal }));
}

// Runs in the page before the app: fictional native API plus a visible cursor.
function fixture() {
  const settings = { settings_version: 4, capture_device_id: '', playback_device_id: '',
    activation_mode: 'vad', vad_threshold: 25, volume: 100, chat_max_lines: 200, window_opacity: 100,
    camera_fps: 30, sound_volume: 0, auto_away_minutes: 0, notification_matrix: {}, bookmarks: [],
    onboarding_done: true, alpha_dismissed: 'demo', language: 'en', display_name: 'Rowan',
    ui_font: 'outfit', ui_font_size: 14,
    notify_matrix: { channel_message: { toast: false, sound: false, flash: false, native: false } } };
  const tabs = [{ id: 'demo-server', addr: 'community.example', name: 'The Common Room',
    nickname: 'Rowan', connected: true, active: true }];
  const call = () => ({ id: 'demo-call', revision: window.__demoCallState === 'accepted' ? 2 : 1,
    caller: 'fictional-avery', participants: [
      { unique_id: 'fictional-avery', client_id: 'avery', state: 'accepted' },
      { unique_id: 'fictional-rowan', client_id: 'rowan', state: window.__demoCallState || 'ringing' }] });
  window.__captureEvents = {};
  window.runtime = { EventsOn(name, callback) {
    (window.__captureEvents[name] ||= []).push(callback);
    return () => { window.__captureEvents[name] = window.__captureEvents[name].filter(item => item !== callback); };
  }, EventsEmit() {}, WindowIsFullscreen: async () => false, BrowserOpenURL() {} };
  const emitLocal = (name, ...args) => { for (const callback of window.__captureEvents[name] || []) callback(...args); };
  window.go = { main: { App: new Proxy({}, { get(_target, method) {
    return async (...args) => {
      if (method === 'GetSettings') return structuredClone(settings);
      if (method === 'ListTabs') return structuredClone(tabs);
      if (method === 'IdentityUID') return 'fictional-rowan';
      if (method === 'ClientVersionShort' || method === 'ClientVersion') return '1.8.2';
      if (method === 'IsAdmin') return true;
      if (method === 'IsGuest' || method === 'Connected') return false;
      if (method === 'SessionInfoForTab') return { connected: true, client_id: 'rowan',
        unique_id: 'fictional-rowan', is_admin: true, is_guest: false, authorization_model: 'roles-v1' };
      if (method === 'CheckForUpdate') return { available: true, version: '1.9.0', size: 18 * 1024 * 1024 };
      if (method === 'DownloadAndApply') {
        const total = 18 * 1024 * 1024;
        for (let step = 1; step <= 20; step++) {
          await new Promise(resolve => setTimeout(resolve, 120));
          emitLocal('update_progress', step * 5, { downloaded_bytes: Math.round(total * step / 20), total_bytes: total });
        }
        return '';
      }
      if (method === 'ServerInfoForTab') return { name: 'The Common Room', version: 'Demo data',
        clients_online: 6, max_clients: 100, channels_online: 4, uptime_seconds: 3600 };
      if (method === 'GetClientInfoForTab') return { ping_ms: 24 };
      if (method === 'JoinChannelForTab') {
        const app = window.__noxa;
        app.state.myChannelID = args[1];
        app.state.clients.find(c => c.client_id === 'rowan').channel_id = args[1];
        app.renderTree();
        return '';
      }
      // Loopback only: the demo never negotiates real media.
      if (method === 'GetICEServersForTab') return [{ urls: ['turn:127.0.0.1:3478'], username: 'demo', credential: 'demo' }];
      if (method === 'PrivateCallForTab') {
        if (args[1]?.action === 'accept') window.__demoCallState = 'accepted';
        return { call: call() };
      }
      if (method === 'DMHistoryContextForTab') return { tab_id: args[0], identity_uid: 'fictional-rowan', activation: '1', identity_revision: '0' };
      if (method === 'VideoStreamControlForTab') return args[1].action === 'list' ? { session: '1', streams: [{ publisher_id: 'sage',
        slot: 'screen', generation: '1', watch_revision: '0', quality_mode: 'auto', viewers: ['rowan', 'morgan'] }] } : {};
      // Call signaling between Rowan and the in-page Avery peer.
      if (method === 'OpenPrivateCallDescriptionForTab') return { type: args[1].kind, sdp: args[1].sdp };
      if (method === 'SendPrivateCallDescriptionForTab') {
        const [, , , kind, payload] = args, pc = window.__averyPC;
        if (kind === 'answer') await pc.setRemoteDescription({ type: 'answer', sdp: payload });
        if (kind === 'candidates') for (const candidate of JSON.parse(payload)) await pc.addIceCandidate(candidate);
        return '';
      }
      if (method === 'ConversationForTab') return { conversations: [], messages: [] };
      if (method === 'GetAvatarForTab' || method === 'IdentityInfo') return {};
      return '';
    };
  } }) } };
  addEventListener('DOMContentLoaded', () => {
    // Channel voice is not negotiated in the demo: hide the per-member media
    // spinners that would otherwise show everyone as still connecting.
    document.head.append(Object.assign(document.createElement('style'), { textContent: '.member-media-indicator{display:none!important}' }));
    const cursor = document.createElement('div');
    cursor.style.cssText = 'position:fixed;left:0;top:0;width:18px;height:18px;margin:-9px 0 0 -9px;border-radius:50%;'
      + 'background:rgba(255,255,255,.85);box-shadow:0 0 0 2px rgba(0,0,0,.45);pointer-events:none;z-index:2147483647;transition:transform .15s';
    document.body.append(cursor);
    addEventListener('mousemove', event => { cursor.style.left = event.clientX + 'px'; cursor.style.top = event.clientY + 'px'; }, true);
    window.__demoClick = () => { cursor.style.transform = 'scale(.6)'; setTimeout(() => { cursor.style.transform = ''; }, 160); };
  });
}
