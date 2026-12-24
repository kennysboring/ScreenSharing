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
const { inboundVideo, selectedPath, createStatsRecorder, statsText, statsFileName, STATS_FIELDS,
  PATH_FIELDS } = new Function(
  `${block[1]}\nreturn { inboundVideo, selectedPath, createStatsRecorder, statsText, statsFileName,
    STATS_FIELDS, PATH_FIELDS };`,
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
  assert.equal(csv[0], ['wall', 'generation', ...STATS_FIELDS, ...PATH_FIELDS].join(','));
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
  // A browser that gives neither frames nor losses: no zeros in the overlay
  r.add(2.5, inboundVideo([video(2, { framesDecoded: undefined, packetsLost: undefined })]));
  const s = createStatsRecorder();
  s.newGeneration();
  for (const w of [1, 1.5]) s.add(w, inboundVideo([{ type: 'inbound-rtp', kind: 'video' }]));
  assert.match(statsText(s), /^decoded -\/s, - fps/);
  assert.match(statsText(s), /lost - now, - of -/);
  assert.equal(s.csv().split('\n')[1], `1.000,1${','.repeat(STATS_FIELDS.length + PATH_FIELDS.length)}`);
});

const candidates = (local, remote) => [
  ['L', { id: 'L', type: 'local-candidate', address: '100.64.9.9', ...local }],
  ['R', { id: 'R', type: 'remote-candidate', address: '100.64.1.2', ...remote }],
];
const PAIR = { type: 'candidate-pair', localCandidateId: 'L', remoteCandidateId: 'R' };

test('selectedPath gives the types of both ends, and relayProtocol only for a local relay', () => {
  const report = (local, remote) => new Map([
    ['other', { ...PAIR, id: 'other', localCandidateId: 'R', nominated: true, state: 'succeeded' }],
    ['P', { ...PAIR, id: 'P' }],
    ['T', { id: 'T', type: 'transport', selectedCandidatePairId: 'P' }],
    ...candidates(local, remote),
  ]);
  assert.deepEqual(
    selectedPath(report({ candidateType: 'relay', relayProtocol: 'tls' }, { candidateType: 'srflx' })),
    { localCandidateType: 'relay', remoteCandidateType: 'srflx', relayProtocol: 'tls' },
  );
  // The streamer's relay: its protocol is not ours to know, whatever the report says
  assert.deepEqual(
    selectedPath(report({ candidateType: 'host' }, { candidateType: 'relay', relayProtocol: 'udp' })),
    { localCandidateType: 'host', remoteCandidateType: 'relay', relayProtocol: null },
  );
  // Only the known words pass: anything else, an address included, is empty
  assert.deepEqual(
    selectedPath(report({ candidateType: '100.64.9.9' }, {})),
    { localCandidateType: null, remoteCandidateType: null, relayProtocol: null },
  );
});

test('selectedPath without transport stats: the selected flag, then the nominated pair', () => {
  const ends = candidates({ candidateType: 'srflx' }, { candidateType: 'prflx' });
  const want = { localCandidateType: 'srflx', remoteCandidateType: 'prflx', relayProtocol: null };
  const wrong = { ...PAIR, localCandidateId: 'R' };
  assert.deepEqual(selectedPath(new Map([
    ['a', { ...wrong, nominated: true, state: 'succeeded' }], ['b', { ...PAIR, selected: true }], ...ends,
  ])), want);
  assert.deepEqual(selectedPath(new Map([
    ['a', { ...wrong, nominated: true, state: 'succeeded', bytesReceived: 10 }],
    ['b', { ...PAIR, nominated: true, state: 'succeeded', bytesReceived: 999 }],
    ['c', { ...wrong, state: 'in-progress', bytesReceived: 9999 }], ...ends,
  ])), want);
  assert.equal(selectedPath(new Map(ends)), null);
  assert.equal(selectedPath(new Map([['a', { ...PAIR, state: 'waiting' }], ...ends])), null);
});

test('the path follows the sample, empty without a connection, and shows in the overlay', () => {
  const r = createStatsRecorder();
  r.newGeneration();
  const relay = { localCandidateType: 'relay', remoteCandidateType: 'prflx', relayProtocol: 'udp' };
  r.add(1, inboundVideo([video(1)]), relay);
  assert.match(statsText(r), /path: local relay \(udp\), remote prflx/);
  r.add(1.5, null, null);
  const lines = r.csv().trim().split('\n');
  assert.ok(lines[1].endsWith(',relay,prflx,udp'), lines[1]);
  assert.ok(lines[2].endsWith(',,,,,'), lines[2]);
  assert.match(statsText(r), /path: local -, remote -/);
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
  const seen = { getStats: 0, created: [], intervals: [], sent: [], fetch: 0, timeouts: 0, blobs: [], clicked: [] };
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
    close() {
      this.closed = true;
      this.onclose({ code: 1005 });
    }
  }
  FakeWebSocket.OPEN = 1;
  class FakePeer {
    constructor(config) {
      this.config = config;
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
        ['remote', { type: 'remote-candidate', candidateType: 'relay', address: '100.64.1.2' }],
        ['local', { type: 'local-candidate', candidateType: 'host', address: '100.64.9.9', port: 5 }],
        ['pair', { type: 'candidate-pair', localCandidateId: 'local', remoteCandidateId: 'remote' }],
        ['transport', { type: 'transport', selectedCandidatePairId: 'pair' }],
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
    setTimeout: () => {
      seen.timeouts += 1;
      return 1;
    },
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
  const turn = (servers) =>
    sockets[0].onmessage({ data: JSON.stringify({ type: 'iceServers', servers }) });
  return { seen, elements, controls, sockets, peers, offer, turn };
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
  for (const line of lines.slice(1)) assert.ok(line.endsWith(',host,relay,'), line);
  assert.ok(!overlay.textContent.includes('100.64'));
  for (const secret of ['room-abc-123', 'ts.net', '100.64', 'offer', 'answer']) {
    assert.ok(!csv.includes(secret), `${secret} in the CSV`);
  }
  // Only the two answers went out on the WebSocket, and no request was made
  assert.equal(b.seen.fetch, 0);
  assert.deepEqual(b.seen.sent.map((m) => JSON.parse(m).message.type), ['answer', 'answer']);
});

// --- #relay and #relay-tls on the whole page ---

const TURN = {
  urls: ['turn:turn.example:3478?transport=udp', 'turns:turn.example:5349?transport=tcp'],
  username: '1:fake-user',
  credential: 'fake-password',
};

test('without a relay option the connection is as before: STUN, TURN and no policy', async () => {
  for (const hash of ['', '#stats']) {
    const b = fakeBrowser(hash);
    b.sockets[0].onopen();
    b.turn([TURN]);
    await b.offer();
    const config = JSON.parse(JSON.stringify(b.peers[0].config));
    assert.deepEqual(Object.keys(config), ['iceServers']);
    assert.equal(config.iceServers.length, 2);
    assert.match(config.iceServers[0].urls, /^stun:/);
    assert.deepEqual(config.iceServers[1], TURN);
  }
});

test('#stats,relay forces the relay and samples; #relay-tls uses only turns:', async () => {
  const b = fakeBrowser('#stats,relay');
  b.sockets[0].onopen();
  b.turn([TURN]);
  await b.offer();
  assert.equal(b.seen.intervals.length, 1, 'stats on too');
  assert.deepEqual(JSON.parse(JSON.stringify(b.peers[0].config)),
    { iceServers: [TURN], iceTransportPolicy: 'relay' });
  await b.seen.intervals[0].f();
  b.controls.children[0].listeners.click();
  for (const secret of ['fake-user', 'fake-password', 'turn.example']) {
    assert.ok(!b.seen.blobs[0].parts[0].includes(secret));
    assert.ok(!b.elements.videoContainer.children[0].textContent.includes(secret));
  }
  const tls = fakeBrowser('#relay-tls');
  tls.sockets[0].onopen();
  tls.turn([TURN]);
  await tls.offer();
  assert.equal(tls.seen.intervals.length, 0, 'no stats');
  assert.deepEqual(JSON.parse(JSON.stringify(tls.peers[0].config)),
    { iceServers: [{ ...TURN, urls: [TURN.urls[1]] }], iceTransportPolicy: 'relay' });
});

test('a relay option the server cannot serve: a clear error, no connection, no retry', async () => {
  const udpOnly = { ...TURN, urls: [TURN.urls[0]] };
  for (const [hash, servers, want] of [
    ['#relay', null, 'relay: this server offers no TURN server'],
    ['#relay-tls', [udpOnly], 'relay-tls: this server offers no TURN over TLS (turns:)'],
  ]) {
    const b = fakeBrowser(hash);
    b.sockets[0].onopen();
    if (servers) b.turn(servers);
    await b.offer();
    assert.equal(b.peers.length, 0);
    assert.equal(b.elements.statusText.textContent, want);
    assert.equal(b.sockets[0].closed, true, 'the place in the room is free');
    assert.equal(b.seen.timeouts, 0, 'no reconnection');
    assert.deepEqual(b.seen.sent, []);
  }
});
