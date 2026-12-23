// Tests the viewer page's #stats mode: the block between "viewer-stats: begin" and
// "viewer-stats: end" in static/index.html, taken from the page itself, and the whole page's
// script run against a fake browser (with and without #stats). Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
const block = page.match(/\/\/ viewer-stats: begin[^\n]*\n([\s\S]*?)\/\/ viewer-stats: end/);
assert.ok(block, 'the page has the viewer-stats block');
const { inboundVideo, createStatsRecorder, statsText, statsFileName, STATS_FIELDS } = new Function(
  `${block[1]}\nreturn { inboundVideo, createStatsRecorder, statsText, statsFileName, STATS_FIELDS };`,
)();

const video = (n, extra = {}) => ({
  type: 'inbound-rtp',
  kind: 'video',
  framesReceived: 30 * n,
  framesDecoded: 30 * n,
  framesDropped: 0,
  keyFramesDecoded: 1,
  freezeCount: 0,
  totalFreezesDuration: 0,
  pliCount: 0,
  firCount: 0,
  nackCount: n,
  packetsReceived: 100 * n,
  packetsLost: n,
  bytesReceived: 100_000 * n,
  jitter: 0.004,
  framesPerSecond: 30,
  ...extra,
});

test('inboundVideo takes only the video inbound stream, and only the listed fields', () => {
  const report = new Map([
    ['pair', { type: 'candidate-pair', remoteCandidateId: 'r', currentRoundTripTime: 0.05 }],
    ['remote', { type: 'remote-candidate', address: '100.64.1.2', port: 50000 }],
    ['audio', { type: 'inbound-rtp', kind: 'audio', packetsLost: 99 }],
    ['video', video(2, { trackIdentifier: 'secret-track', mid: '0', framesPerSecond: undefined })],
  ]);
  const fields = inboundVideo(report);
  assert.deepEqual(Object.keys(fields), STATS_FIELDS);
  assert.equal(fields.framesDecoded, 60);
  assert.equal(fields.packetsLost, 2, 'the video stream, not the audio one');
  assert.equal(fields.framesPerSecond, null, 'a field the browser does not give');
  assert.ok(!JSON.stringify(fields).includes('100.64'), 'no address');
  assert.equal(inboundVideo(new Map([['a', { type: 'outbound-rtp', kind: 'video' }]])), null);
  // Older browsers say mediaType
  assert.equal(inboundVideo([{ ...video(1), kind: undefined, mediaType: 'video' }]).framesDecoded, 30);
});

test('a reconnection sums the counters over the generations, not the gauges', () => {
  const r = createStatsRecorder();
  r.newGeneration();
  r.add(100.0, inboundVideo([video(1)]));
  r.add(100.5, inboundVideo([video(2)]));
  // The connection is gone: the counters stay, the gauges are empty
  r.add(101.0, null);
  // A new one, counting from 0 again
  r.newGeneration();
  r.add(101.5, inboundVideo([video(1, { jitter: 0.010 })]));
  const decoded = r.rows.map((row) => row.framesDecoded);
  assert.deepEqual(decoded, [30, 60, 60, 90]);
  assert.deepEqual(r.rows.map((row) => row.generation), [1, 1, 1, 2]);
  assert.deepEqual(r.rows.map((row) => row.jitter), [0.004, 0.004, null, 0.010]);
  const csv = r.csv().trim().split('\n');
  assert.equal(csv[0], ['wall', 'generation', ...STATS_FIELDS].join(','));
  assert.equal(csv.length, 5);
  assert.ok(csv[3].startsWith('101.000,1,60,60,'), csv[3]);
  assert.ok(csv[3].endsWith(',,'), 'no gauges without video');
});

test('nothing is kept before the first video, and a counter the browser never gave stays empty', () => {
  const r = createStatsRecorder();
  r.newGeneration();
  r.add(1, null);
  assert.equal(r.rows.length, 0);
  r.add(2, inboundVideo([video(1, { freezeCount: undefined, totalFreezesDuration: undefined })]));
  assert.equal(r.rows[0].freezeCount, null);
  assert.match(r.csv().split('\n')[1], /^2\.000,1,30,30,0,1,,,0,/);
  assert.match(statsText(r), /freezes - \(- s\)/);
});

test('sampling stops at the limit, and the overlay says so', () => {
  const r = createStatsRecorder(3);
  r.newGeneration();
  for (let i = 1; i <= 5; i++) r.add(i / 2, inboundVideo([video(i)]));
  assert.equal(r.rows.length, 3);
  assert.equal(r.full, true);
  assert.equal(r.add(10, inboundVideo([video(9)])), false);
  const text = statsText(r);
  assert.match(text, /3\/3 samples FULL: save/);
  // 30 frames in 0.5 s
  assert.match(text, /^decoded 60\.0\/s, 30 fps/);
  assert.match(text, /jitter 4 ms/);
  assert.equal(statsText(createStatsRecorder()), 'stats: waiting for video');
});

test('the file name has the local time and nothing else', () => {
  assert.equal(statsFileName(new Date(2026, 11, 23, 9, 5, 7)), 'viewer-stats-20261223-090507.csv');
});

// --- The whole page against a fake browser ---

const SCRIPT = page.match(/<script>([\s\S]*?)<\/script>/)[1];

function fakeBrowser(hash) {
  const seen = { getStats: 0, created: [], intervals: [], sent: [], fetch: 0, blobs: [], clicked: [] };
  class Element {
    constructor(tag) {
      this.tag = tag;
      this.children = [];
      this.listeners = {};
      this.text = '';
      this.classList = { add() {} };
    }
    set innerHTML(_) {
      throw new Error('innerHTML used');
    }
    set textContent(v) {
      this.text = String(v);
    }
    get textContent() {
      return this.text;
    }
    appendChild(child) {
      this.children.push(child);
      return child;
    }
    addEventListener(type, f) {
      this.listeners[type] = f;
    }
    click() {
      seen.clicked.push(this);
    }
    remove() {}
  }
  const elements = Object.fromEntries(
    ['remoteVideo', 'videoContainer', 'statusText', 'statusDot', 'unmuteBtn', 'fullscreenBtn'].map(
      (id) => [id, new Element('x')],
    ),
  );
  const controls = new Element('div');
  const sockets = [];
  const peers = [];
  class FakeWebSocket {
    constructor(url) {
      this.url = url;
      this.readyState = FakeWebSocket.OPEN;
      sockets.push(this);
    }
    send(message) {
      seen.sent.push(message);
    }
    close() {}
  }
  FakeWebSocket.OPEN = 1;
  class FakePeer {
    constructor() {
      this.samples = 0;
      peers.push(this);
    }
    async setRemoteDescription() {}
    async createAnswer() {
      return { type: 'answer', sdp: 'v=0 answer' };
    }
    async setLocalDescription(d) {
      this.localDescription = d;
    }
    async addIceCandidate() {}
    close() {}
    async getStats() {
      seen.getStats += 1;
      this.samples += 1;
      return new Map([
        ['remote', { type: 'remote-candidate', address: '100.64.1.2' }],
        ['video', video(this.samples)],
      ]);
    }
  }
  const context = vm.createContext({
    window: {
      location: { hash, pathname: '/room/room-abc-123', protocol: 'https:', host: 'pc.example.ts.net:8443' },
    },
    document: {
      getElementById: (id) => elements[id] ?? null,
      createElement: (tag) => {
        const e = new Element(tag);
        seen.created.push(e);
        return e;
      },
      querySelector: (selector) => (selector === '.controls' ? controls : null),
      body: new Element('body'),
    },
    WebSocket: FakeWebSocket,
    RTCPeerConnection: FakePeer,
    RTCSessionDescription: class {
      constructor(init) {
        Object.assign(this, init);
      }
    },
    MediaStream: class {
      addTrack() {}
    },
    setTimeout: () => 0,
    clearTimeout() {},
    setInterval: (f, ms) => {
      seen.intervals.push({ f, ms });
      return seen.intervals.length;
    },
    fetch: () => {
      seen.fetch += 1;
      return Promise.reject(new Error('no network in this test'));
    },
    XMLHttpRequest: class {
      constructor() {
        throw new Error('XMLHttpRequest used');
      }
    },
    navigator: {
      sendBeacon() {
        throw new Error('sendBeacon used');
      },
    },
    Blob: class {
      constructor(parts, options) {
        this.parts = parts;
        this.type = options.type;
        seen.blobs.push(this);
      }
    },
    URL: { createObjectURL: () => 'blob:local', revokeObjectURL() {} },
    console: {
      log: () => assert.fail('console.log'),
      warn: () => assert.fail('console.warn'),
      error: () => assert.fail('console.error'),
    },
  });
  vm.runInContext(SCRIPT, context);
  const flush = () => new Promise((resolve) => setImmediate(resolve));
  const offer = async () => {
    sockets[0].onmessage({
      data: JSON.stringify({ type: 'signalFromHost', message: { type: 'offer', sdp: 'v=0 offer' } }),
    });
    for (let i = 0; i < 5; i++) await flush();
  };
  return { seen, elements, controls, sockets, peers, offer };
}

test('without #stats the page never calls getStats nor creates the overlay', async () => {
  const b = fakeBrowser('');
  b.sockets[0].onopen();
  await b.offer();
  assert.equal(b.peers.length, 1);
  assert.equal(b.seen.intervals.length, 0, 'no sampling timer');
  assert.equal(b.seen.getStats, 0);
  assert.equal(b.seen.created.length, 0, 'no overlay, no button');
  assert.equal(b.elements.videoContainer.children.length, 0);
  assert.equal(b.controls.children.length, 0);
  // Other fragments do not turn it on either
  assert.equal(fakeBrowser('#stats=1').seen.intervals.length, 0);
  assert.equal(fakeBrowser('#other').seen.created.length, 0);
});

test('with #stats it samples every 500 ms, shows the overlay and saves a CSV, sending nothing', async () => {
  const b = fakeBrowser('#stats');
  b.sockets[0].onopen();
  assert.equal(b.seen.intervals.length, 1);
  assert.equal(b.seen.intervals[0].ms, 500);
  const tick = b.seen.intervals[0].f;
  const overlay = b.elements.videoContainer.children[0];
  assert.equal(overlay.id, 'statsOverlay');
  assert.equal(overlay.textContent, 'stats: waiting for video');
  // Before any connection: no sample, no getStats
  await tick();
  assert.equal(b.seen.getStats, 0);

  await b.offer();
  await tick();
  await tick();
  assert.equal(b.seen.getStats, 2);
  assert.match(overlay.textContent, /connection 1, 2\/14400 samples/);
  // A reconnection: a new peer connection, generation 2, the counters still growing
  await b.offer();
  await tick();
  assert.equal(b.peers.length, 2);
  assert.match(overlay.textContent, /connection 2, 3\/14400 samples/);

  const save = b.controls.children[0];
  assert.equal(save.id, 'saveStatsBtn');
  save.listeners.click();
  assert.equal(b.seen.blobs.length, 1);
  assert.match(b.seen.clicked[0].download, /^viewer-stats-\d{8}-\d{6}\.csv$/);
  const csv = b.seen.blobs[0].parts[0];
  const lines = csv.trim().split('\n');
  assert.equal(lines.length, 4);
  assert.deepEqual(lines.slice(1).map((l) => Number(l.split(',')[3])), [30, 60, 90]);
  for (const secret of ['room-abc-123', 'ts.net', '100.64', 'offer', 'answer']) {
    assert.ok(!csv.includes(secret), `${secret} in the CSV`);
  }
  // Only the two answers went out on the WebSocket, and no request was made
  assert.equal(b.seen.fetch, 0);
  assert.deepEqual(b.seen.sent.map((m) => JSON.parse(m).message.type), ['answer', 'answer']);
});
