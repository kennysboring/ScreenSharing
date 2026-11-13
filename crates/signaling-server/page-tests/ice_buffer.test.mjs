// Tests the viewer page's ICE buffer (the block between "ice-buffer: begin" and "ice-buffer: end"
// in static/index.html), taken from the page itself. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
const block = page.match(/\/\/ ice-buffer: begin[^\n]*\n([\s\S]*?)\/\/ ice-buffer: end/);
assert.ok(block, 'the page has the ice-buffer block');
const createIceBuffer = new Function(`${block[1]}\nreturn createIceBuffer;`)();

// A peer connection that records what it is given; each call takes a turn of the event loop,
// as the browser's does, so candidates can arrive while it drains.
function fakePeer(refuse = () => false) {
  const applied = [];
  return {
    applied,
    async addIceCandidate(init) {
      await new Promise((resolve) => setTimeout(resolve, 0));
      if (refuse(init)) throw new Error('refused');
      applied.push(init.candidate);
    },
  };
}
const ice = (candidate) => ({ candidate, sdpMid: '0', sdpMLineIndex: 0, usernameFragment: 'u' });
const END = '';

test('candidates before the offer are kept, then applied in order', async () => {
  const buffer = createIceBuffer();
  const pc = fakePeer();
  buffer.newConnection();
  await buffer.add(ice('a'));
  await buffer.add(ice('b'));
  assert.deepEqual(pc.applied, []);
  assert.equal(buffer.size, 2);
  await buffer.ready(pc);
  assert.deepEqual(pc.applied, ['a', 'b']);
  assert.equal(buffer.size, 0);
});

test('after the offer, candidates go straight in and the end stays last', async () => {
  const buffer = createIceBuffer();
  const pc = fakePeer();
  await buffer.add(ice('a'));
  const draining = buffer.ready(pc);
  // These arrive while the kept one is still being applied
  buffer.add(ice('b'));
  buffer.add(ice(END));
  await draining;
  await new Promise((resolve) => setTimeout(resolve, 10));
  assert.deepEqual(pc.applied, ['a', 'b', END]);
});

test('a refused candidate does not stop the rest', async () => {
  const buffer = createIceBuffer();
  const pc = fakePeer((init) => init.candidate === 'bad');
  await buffer.ready(pc);
  await buffer.add(ice('bad'));
  await buffer.add(ice('good'));
  await buffer.add(ice(END));
  assert.deepEqual(pc.applied, ['good', END]);
});

test('a new offer keeps the waiting candidates; a closed connection drops them', async () => {
  const buffer = createIceBuffer();
  const old = fakePeer();
  await buffer.ready(old);
  // A new offer arrives: the next connection has no remote description yet
  buffer.newConnection();
  await buffer.add(ice('next'));
  assert.deepEqual(old.applied, [], 'not given to the old connection');
  const next = fakePeer();
  await buffer.ready(next);
  assert.deepEqual(next.applied, ['next']);

  buffer.newConnection();
  await buffer.add(ice('stale'));
  buffer.clear();
  const later = fakePeer();
  await buffer.ready(later);
  assert.deepEqual(later.applied, [], 'dropped with the connection');
});
