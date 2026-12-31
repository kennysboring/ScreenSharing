// Tests how the viewer page comes back when the network went away without a word, as when a phone
// locks: the whole page, against a fake browser with its own clock. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { fakeBrowser } from './fake_browser.mjs';

async function live() {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  await b.offer();
  watch(b);
  return b;
}
// The latest connection comes up, and its first picture with it
function watch(b) {
  b.peers.at(-1).become('connected');
  b.peers.at(-1).track('video');
  b.picture(1920, 1080);
}
// The same, and then the network goes, and the video with it: the page tries again 1 s later
async function lost() {
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
  b.peers[0].become('failed');
  return b;
}
const status = (b) => b.elements.statusText.textContent;
const look = (b) => b.events.document.visibilitychange();

test('a connection that works is left alone, however long and however often it is looked at', async () => {
  const b = await live();
  assert.equal(b.pending(), 0);
  b.pass(3_600_000);
  look(b);
  b.events.window.online();
  assert.equal(b.sockets.length, 1);
  assert.equal(b.peers[0].closed, undefined);
});

test('a WebSocket that never opens is given up for another', async () => {
  const b = await lost();
  // The phone locks: the socket drops, and the next one goes nowhere
  b.pass(1000);
  assert.equal(b.sockets.length, 2);
  b.pass(8000);
  assert.equal(b.sockets[1].closed, true);
  b.pass(2000);
  assert.equal(b.sockets.length, 3);
  // The one given up says nothing more
  assert.equal(b.sockets[1].onclose, null);
  b.sockets[2].onopen();
  await b.offer();
  watch(b);
  assert.equal(status(b), 'ao vivo');
  assert.equal(b.pending(), 0);
});

test('unlocked with a socket still opening: another at once', async () => {
  const b = await lost();
  b.pass(1000);
  b.pass(1000);
  look(b);
  assert.equal(b.sockets.length, 2, 'the attempt has just started');
  b.pass(4000);
  look(b);
  assert.equal(b.sockets.length, 3);
  assert.equal(b.sockets[1].closed, true);
});

test('unlocked just after an attempt began: it gets 3 s to open, not 8', async () => {
  const b = await lost();
  b.pass(1000);
  b.sockets[1].readyState = 0;
  look(b);
  b.pass(4000);
  assert.equal(b.sockets.length, 3);
});

test('unlocked while waiting to try again: no more waiting', async () => {
  const b = await lost();
  b.events.window.online();
  assert.equal(b.sockets.length, 2);
});

test('a connection that failed starts again, though the WebSocket looks open', async () => {
  const b = await live();
  b.peers[0].become('failed');
  assert.equal(b.peers[0].closed, true);
  assert.equal(b.sockets[0].closed, true, 'the place in the room is free');
  b.pass(1000);
  assert.equal(b.sockets.length, 2);
});

test('disconnected mends itself in time, or starts again', async () => {
  const b = await live();
  b.peers[0].become('disconnected');
  b.pass(9000);
  b.peers[0].become('connected');
  b.pass(60_000);
  assert.equal(b.sockets.length, 1);
  b.peers[0].become('disconnected');
  b.pass(11_000);
  assert.equal(b.sockets.length, 2);
});

test('a host that never makes the call, or a call that never connects: again', async () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  b.pass(21_000);
  assert.equal(b.sockets.length, 2);
  b.sockets[1].onopen();
  await b.offer();
  b.pass(23_000);
  assert.equal(b.sockets.length, 3);
});

// Nothing brings it back: not time, nor looking at the page, nor the network
function over(b, sockets) {
  assert.equal(status(b), 'A transmissão terminou');
  assert.equal(b.elements.remoteVideo.srcObject, null);
  assert.equal(b.pending(), 0);
  look(b);
  b.events.window.online();
  b.pass(3_600_000);
  assert.equal(b.sockets.length, sockets);
  assert.equal(status(b), 'A transmissão terminou');
}

test('without a host the page waits, and an expired room stays so', () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  b.sockets[0].onmessage({ data: JSON.stringify({ type: 'hostUnavailable' }) });
  b.pass(3_600_000);
  assert.equal(b.sockets.length, 1);
  assert.equal(status(b), 'aguardando a transmissão...');
  b.sockets[0].onclose({ code: 4000 });
  over(b, 1);
});

test('a room its host closed is over, for who waits for it', () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  b.sockets[0].onmessage({ data: JSON.stringify({ type: 'hostUnavailable' }) });
  b.sockets[0].onclose({ code: 4002, reason: 'room closed' });
  over(b, 1);
});

test('the picture lost just before the room closes: the way back finds it over', async () => {
  const b = await live();
  b.peers[0].become('failed');
  b.pass(1000);
  assert.equal(b.sockets.length, 2);
  b.sockets[1].onopen();
  b.sockets[1].onclose({ code: 4002, reason: 'no such room' });
  over(b, 2);
});

test('a room the administrator ended is over at once, with the video still coming', async () => {
  const b = await live();
  assert.equal(status(b), 'ao vivo');
  b.sockets[0].onclose({ code: 4002, reason: 'ended by the administrator' });
  assert.equal(b.peers[0].closed, true);
  over(b, 1);
});

test('the same for who is waiting, and for who had lost the server behind the video', async () => {
  const waiting = fakeBrowser('');
  waiting.sockets[0].onopen();
  waiting.sockets[0].onclose({ code: 4002, reason: 'ended by the administrator' });
  over(waiting, 1);
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
  assert.equal(status(b), 'ao vivo');
  b.pass(1000);
  b.sockets[1].onopen();
  b.sockets[1].onclose({ code: 4002, reason: 'ended by the administrator' });
  assert.equal(b.peers[0].closed, true);
  over(b, 2);
});

test('the link of a room that is not there is over at once', () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  b.sockets[0].onclose({ code: 4002 });
  over(b, 1);
});

test('a server that does not answer is not the end: the page goes on trying', async () => {
  const b = fakeBrowser('');
  for (const [n, wait] of [1000, 2000, 4000, 8000, 15_000, 15_000].entries()) {
    b.sockets.at(-1).onerror();
    b.sockets.at(-1).onclose({ code: 1006 });
    assert.equal(status(b), 'não foi possível entrar, tentando de novo...');
    b.pass(wait);
    assert.equal(b.sockets.length, n + 2);
  }
  // Nor is one that stops, for a page without a video
  for (const code of [1006, 1001]) {
    const waiting = fakeBrowser('');
    waiting.sockets[0].onopen();
    waiting.sockets[0].onclose({ code });
    assert.equal(status(waiting), 'conectando...');
    waiting.pass(1000);
    assert.equal(waiting.sockets.length, 2);
  }
});
