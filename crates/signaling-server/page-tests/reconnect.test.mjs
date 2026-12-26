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
  b.peers[0].become('connected');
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
  const b = await live();
  // The phone locks: the socket drops, and the next one goes nowhere
  b.sockets[0].onclose({ code: 1006 });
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
  b.peers.at(-1).become('connected');
  assert.equal(status(b), 'live');
  assert.equal(b.pending(), 0);
});

test('unlocked with a socket still opening: another at once', async () => {
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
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
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
  b.pass(1000);
  b.sockets[1].readyState = 0;
  look(b);
  b.pass(4000);
  assert.equal(b.sockets.length, 3);
});

test('unlocked while waiting to try again: no more waiting', async () => {
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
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

test('without a host the page waits, and an expired room stays so', async () => {
  const b = await live();
  b.sockets[0].onmessage({ data: JSON.stringify({ type: 'hostUnavailable' }) });
  b.pass(3_600_000);
  assert.equal(b.sockets.length, 1);
  b.sockets[0].onclose({ code: 4000 });
  look(b);
  b.pass(60_000);
  assert.equal(b.sockets.length, 1);
  assert.equal(status(b), 'room expired');
});
