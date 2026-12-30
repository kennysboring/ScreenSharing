// Tests that a video goes on without the server, and that the page gets back behind it. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { fakeBrowser } from './fake_browser.mjs';

const status = (b) => b.elements.statusText.textContent;
const OFFER = 'v=0 offer\r\na=ice-ufrag:Ab+/\r\n';

// The latest connection comes up, and its first picture with it
function watch(b) {
  b.peers.at(-1).become('connected');
  b.peers.at(-1).track('video');
  b.picture(1920, 1080);
}
async function live(transport) {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  await b.offer(OFFER);
  b.peers[0].transport = transport;
  watch(b);
  return b;
}
// The video of the first connection goes on, and nothing shows
function untouched(b, what) {
  assert.equal(b.peers.length, 1, what);
  assert.equal(b.peers[0].closed, undefined, what);
  assert.equal(status(b), 'ao vivo', what);
  assert.ok(b.elements.videoContainer.classList.contains('with-picture'), what);
  assert.equal(b.elements.remoteVideo.srcObject === null, false, what);
}
// Time with what waits for a promise in between
async function settle(b, ms) {
  for (let passed = 0; passed < ms; passed += 100) {
    b.pass(100);
    await b.flush();
  }
}
const unavailable = (b) =>
  b.sockets.at(-1).onmessage({ data: JSON.stringify({ type: 'hostUnavailable' }) });

test('the server goes away for long: the page tries behind the video, and is back as who it was', async () => {
  const b = await live();
  assert.equal(b.sockets[0].url.includes('?'), false);
  b.sockets[0].onclose({ code: 1001 });
  // Refused, or without an answer
  for (const [n, wait] of [1000, 2000, 4000, 8000, 15_000].entries()) {
    untouched(b, `attempt ${n}`);
    b.pass(wait);
    assert.equal(b.sockets.length, n + 2);
    if (n % 2) b.sockets.at(-1).onclose({ code: 1006 });
    else b.pass(8000);
    assert.equal(b.sockets.at(-1).onclose, null, 'let go of');
  }
  b.pass(15_000);
  const back = b.sockets.at(-1);
  assert.match(back.url, /\/ws\/viewer\/room-abc-123\?call=Ab%2B%2F&live=1$/);
  back.onopen();
  untouched(b, 'back');
  assert.equal(b.pending(), 0);
  b.pass(3_600_000);
  assert.equal(back.closed, undefined);
  assert.equal(b.seen.sent.length, 1, 'only the answer to the first offer');
});

test('a host that does not know the call makes another, and there is one connection', async () => {
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
  b.pass(1000);
  b.sockets[1].onopen();
  await b.offer('v=0 offer\r\na=ice-ufrag:EfGh\r\n');
  assert.equal(b.peers.length, 2);
  assert.equal(b.peers[0].closed, true);
  watch(b);
  assert.equal(status(b), 'ao vivo');
  // And that is the one it has
  b.sockets[1].onclose({ code: 1006 });
  b.pass(1000);
  assert.match(b.sockets[2].url, /call=EfGh&live=1$/);
});

test('the video is lost while the server is away: it says so, and tries soon', async () => {
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
  for (const wait of [1000, 2000, 4000]) {
    b.pass(wait);
    b.sockets.at(-1).onclose({ code: 1006 });
  }
  const { length } = b.sockets;
  b.peers[0].become('disconnected');
  assert.equal(status(b), 'conexão perdida, tentando voltar...');
  b.peers[0].become('failed');
  assert.equal(status(b), 'conectando...');
  b.pass(1000);
  assert.equal(b.sockets.length, length + 1, 'without the 8 s it was waiting');
  assert.match(b.sockets.at(-1).url, /call=Ab%2B%2F&live=0$/);
});

test('a phone looked at again gets the server back at once', async () => {
  const b = await live();
  b.sockets[0].onclose({ code: 1006 });
  b.events.window.online();
  assert.equal(b.sockets.length, 2);
  untouched(b);
});

test('a room that is not there: the video goes on, and its end is the end', async () => {
  for (const [code, reason] of [[4002, 'no such room'], [4000, 'room expired']]) {
    const b = await live();
    b.sockets[0].onclose({ code, reason });
    await settle(b, 60_000);
    untouched(b, reason);
    assert.equal(b.sockets.length, 1, 'nothing to try');
    b.peers[0].become('disconnected');
    b.pass(9000);
    b.peers[0].become('connected');
    untouched(b, reason);
    b.peers[0].become('disconnected');
    b.pass(10_000);
    assert.equal(status(b), 'A transmissão terminou');
    assert.equal(b.pending(), 0);
    b.events.window.online();
    b.pass(3_600_000);
    assert.equal(b.sockets.length, 1);
  }
});

test('the host closed the room: over as soon as the video stops, and not before', async () => {
  const b = await live();
  b.sockets[0].onclose({ code: 4002, reason: 'room closed' });
  await settle(b, 2000);
  untouched(b);
  b.peers[0].silent = true;
  await settle(b, 700);
  assert.equal(status(b), 'A transmissão terminou');
  assert.equal(b.peers[0].closed, true);
  assert.equal(b.pending(), 0);
});

test('the server lost the host: nothing changes if the video comes, and the page waits if not', async () => {
  const there = await live();
  unavailable(there);
  await settle(there, 60_000);
  untouched(there);
  assert.equal(there.sockets.length, 1);
  assert.equal(there.pending(), 0, 'and it stops looking');
  const gone = await live();
  unavailable(gone);
  gone.peers[0].silent = true;
  await settle(gone, 4000);
  assert.equal(gone.peers[0].closed, true);
  gone.pass(1000);
  assert.equal(gone.sockets.length, 2);
  gone.sockets[1].onopen();
  unavailable(gone);
  gone.sockets[1].onclose({ code: 4001 });
  assert.equal(status(gone), 'aguardando a transmissão...');
});

test('the host goes in the middle of a call: from the start', async () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  await b.offer(OFFER);
  b.peers[0].become('connecting');
  unavailable(b);
  assert.equal(b.peers[0].closed, true);
  b.pass(1000);
  assert.match(b.sockets[1].url, /live=0$/);
});

test('the host ends the connection itself: over at once, or from the start if there may be more', async () => {
  const hangUp = (b) => {
    const { transport } = b.peers[0];
    transport.state = 'closed';
    transport.onstatechange();
  };
  // Without a room, the video was all there was
  const alone = await live({});
  alone.sockets[0].onclose({ code: 4002, reason: 'no such room' });
  hangUp(alone);
  assert.equal(status(alone), 'A transmissão terminou');
  // The server says that the room is closed, before or after
  for (const first of [true, false]) {
    const b = await live({});
    const closed = () => b.sockets[0].onclose({ code: 4002, reason: 'room closed' });
    if (first) closed();
    hangUp(b);
    if (!first) closed();
    assert.equal(status(b), 'A transmissão terminou');
    assert.equal(b.pending(), 0);
  }
  // Or says nothing
  const b = await live({});
  hangUp(b);
  b.pass(500);
  assert.equal(b.peers[0].closed, true);
  b.pass(1000);
  assert.match(b.sockets[1].url, /live=0$/);
});
