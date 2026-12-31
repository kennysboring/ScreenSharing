// Tests what the viewer page does when the relay's quota is over: who watches through the relay is
// told, who watches directly never notices, and nobody tries for ever. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { fakeBrowser } from './fake_browser.mjs';

const OVER = 'limite do servidor atingido para esta rede';
const TURN = { urls: ['turn:203.0.113.7:3478'], username: 'u', credential: 'c' };
const status = (b) => b.elements.statusText.textContent;
const settle = () => new Promise((r) => setImmediate(r));
const say = (b, message) => b.sockets.at(-1).onmessage({ data: JSON.stringify(message) });
const servers = (b, relayOver) => say(b, relayOver
  ? { type: 'iceServers', servers: [{ urls: ['stun:203.0.113.7:3478'] }], relayOver } : { type: 'iceServers', servers: [TURN] });

function path(b, type) {
  b.peers.at(-1).getStats = async () => new Map([
    ['t', { type: 'transport', selectedCandidatePairId: 'p' }],
    ['p', { type: 'candidate-pair', localCandidateId: 'l', remoteCandidateId: 'r', bytesReceived: 1 }],
    ['l', { type: 'local-candidate', candidateType: type }],
    ['r', { type: 'remote-candidate', candidateType: 'srflx' }],
  ]);
}

async function watching(type) {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  servers(b, false);
  await b.offer();
  path(b, type);
  b.peers.at(-1).become('connected');
  b.peers.at(-1).track('video');
  b.picture(1920, 1080);
  await settle();
  return b;
}

function stopped(b) {
  const sockets = b.sockets.length;
  assert.equal(status(b), OVER);
  assert.equal(b.elements.remoteVideo.srcObject, null);
  assert.equal(b.sockets.at(-1).closed, true, 'its place is free');
  assert.equal(b.peers.at(-1).closed, true);
  assert.equal(b.pending(), 0);
  b.events.document.visibilitychange();
  b.events.window.online();
  b.pass(3_600_000);
  assert.equal(b.sockets.length, sockets);
  assert.equal(status(b), OVER);
}

test('watching through the relay: over at once, and for good', async () => {
  const b = await watching('relay');
  say(b, { type: 'relayOver' });
  await settle();
  stopped(b);
});

test('watching directly: nothing changes, and it comes back however often it is cut', async () => {
  for (const type of ['host', 'srflx', 'prflx']) {
    const b = await watching(type);
    say(b, { type: 'relayOver' });
    await settle();
    b.pass(3_600_000);
    assert.equal(status(b), 'ao vivo');
    assert.equal(b.peers.length, 1);
    for (let i = 0; i < 10; i++) {
      b.peers.at(-1).become('failed');
      b.pass(1000);
      b.sockets.at(-1).onopen();
      servers(b, true);
      await b.offer();
      path(b, type);
      b.peers.at(-1).become('connected');
      b.peers.at(-1).track('video');
      b.picture(1920, 1080);
      await settle();
      assert.equal(status(b), 'ao vivo');
    }
  }
});

test('a network that needs the relay, with none to be had: two calls, and it says so', async () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  servers(b, true);
  await b.offer();
  assert.equal(b.peers[0].config.iceServers.length, 2, 'STUN alone')
  assert.ok(!JSON.stringify(b.peers[0].config).includes('turn:'));
  b.peers[0].become('failed');
  assert.equal(status(b), 'conectando...');
  b.pass(1000);
  b.sockets[1].onopen();
  servers(b, true);
  await b.offer();
  // This one never says that it failed
  b.pass(20_000);
  stopped(b);
});

test('one that did connect directly gets more tries before it gives up', async () => {
  const b = await watching('srflx');
  b.peers.at(-1).become('failed');
  for (let i = 1; i <= 5; i++) {
    assert.notEqual(status(b), OVER);
    b.pass(16_000);
    b.sockets.at(-1).onopen();
    servers(b, true);
    await b.offer();
    b.peers.at(-1).become('failed');
  }
  stopped(b);
});

test('without the server saying so, a call that fails is tried for ever', async () => {
  const b = fakeBrowser('');
  for (let i = 0; i < 20; i++) {
    b.sockets.at(-1).onopen();
    servers(b, false);
    await b.offer();
    b.peers.at(-1).become('failed');
    b.pass(16_000);
  }
  assert.ok(b.sockets.length > 20);
  assert.equal(status(b), 'conectando...');
});

test('the quota is over while the call connects, and it connects through the relay', async () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  servers(b, false);
  await b.offer();
  path(b, 'relay');
  say(b, { type: 'relayOver' });
  b.peers.at(-1).become('connected');
  await settle();
  stopped(b);
});

test('#relay with the quota over says so, and not that the server has none', async () => {
  const b = fakeBrowser('#relay');
  b.sockets[0].onopen();
  servers(b, true);
  await b.offer();
  assert.equal(status(b), OVER);
  assert.equal(b.pending(), 0);
});
