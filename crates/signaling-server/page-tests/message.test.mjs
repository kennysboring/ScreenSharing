// Tests what the viewer page says, always in the same small pill in the corner, and what is left once
// the transmission is over. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { fakeBrowser } from './fake_browser.mjs';

const status = (b) => b.elements.statusText.textContent;

async function connected(kinds = ['video']) {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  await b.offer();
  for (const kind of kinds) b.peers[0].track(kind);
  b.peers[0].become('connected');
  return b;
}

// The room is gone, and the video after it
function end(b) {
  b.sockets[0].onclose({ code: 4000 });
  b.peers[0].become('failed');
}

test('every message looks the same, with a picture or without', () => {
  const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
  assert.equal(page.match(/\.status-badge\b/g).length, 1, 'one rule for it, whatever the state');
});

test('it is live when the picture comes, not when the connection does', async () => {
  const b = await connected(['video', 'audio']);
  assert.equal(status(b), 'conectando...');
  // A size without a picture to show yet
  Object.assign(b.elements.remoteVideo, { videoWidth: 1920, videoHeight: 1080, readyState: 1 });
  b.elements.remoteVideo.listeners.resize();
  assert.equal(status(b), 'conectando...');
  b.elements.remoteVideo.readyState = 2;
  b.elements.remoteVideo.listeners.loadeddata();
  assert.equal(status(b), 'ao vivo');
});

test('the last picture stays while a lost connection mends itself, and goes with the connection', async () => {
  const b = await connected();
  b.picture(1920, 1080);
  b.peers[0].become('disconnected');
  assert.equal(status(b), 'conexão perdida, tentando voltar...');
  b.peers[0].become('connected');
  assert.equal(status(b), 'ao vivo');
  b.peers[0].become('failed');
  assert.equal(status(b), 'conectando...');
  // The new connection's own picture is waited for
  b.pass(1000);
  b.sockets.at(-1).onopen();
  await b.offer();
  b.peers.at(-1).track('video');
  b.peers.at(-1).become('connected');
  assert.equal(status(b), 'conectando...');
  b.picture(1920, 1080);
  assert.equal(status(b), 'ao vivo');
});

test('nothing to press once it is over', async () => {
  const b = await connected(['video', 'audio']);
  b.picture(1920, 1080);
  const { soundBtn, fullscreenBtn } = b.elements;
  assert.deepEqual([soundBtn.hidden, Boolean(fullscreenBtn.hidden)], [false, false]);
  end(b);
  assert.equal(status(b), 'A transmissão terminou');
  assert.deepEqual([soundBtn.hidden, fullscreenBtn.hidden], [true, true]);
});

test('over in fullscreen: the way out stays until it is used', async () => {
  const b = await connected();
  b.picture(1920, 1080);
  b.fullscreen(b.elements.videoContainer);
  end(b);
  assert.equal(b.elements.fullscreenBtn.hidden, false);
  let left = 0;
  b.document.exitFullscreen = async () => { left += 1; };
  b.elements.fullscreenBtn.listeners.click();
  assert.equal(left, 1);
  b.fullscreen(null);
  assert.equal(b.elements.fullscreenBtn.hidden, true);
});

test('over in the player of the iPhone, which hides the message: out of it', async () => {
  const b = await connected();
  b.picture(1920, 1080);
  let left = 0;
  Object.assign(b.elements.remoteVideo, {
    webkitDisplayingFullscreen: true,
    webkitExitFullscreen: () => { left += 1; },
  });
  end(b);
  assert.equal(left, 1);
});
