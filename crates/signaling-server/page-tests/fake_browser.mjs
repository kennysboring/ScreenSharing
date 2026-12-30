// The viewer page's script run against a fake browser: no network, no media. For the tests here.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

// The video stream's entry of a getStats() report, `n` seconds in
export const video = (n, extra = {}) => ({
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

const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
const SCRIPT = page.match(/<script>([\s\S]*?)<\/script>/)[1];

// `allowSound`: whether play() with the sound on is allowed now, as the browser's policy says.
// `orientation`: the page's screen.orientation, none unless given.
export function fakeBrowser(hash, { allowSound = () => true, orientation } = {}) {
  const seen = { getStats: 0, created: [], intervals: [], sent: [], fetch: 0, blobs: [], clicked: [],
    plays: [] };
  class Element {
    constructor(tag) {
      this.tag = tag;
      this.children = [];
      this.listeners = {};
      this.text = '';
      const classes = new Set();
      this.classList = {
        add: (name) => classes.add(name),
        toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)),
        contains: (name) => classes.has(name),
      };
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
      child.parentNode = this;
      return child;
    }
    after(element) {
      this.next = element;
    }
    // Every listener of a type runs, in order
    addEventListener(type, f) {
      const before = this.listeners[type];
      this.listeners[type] = before ? (event) => { before(event); f(event); } : f;
    }
    click() {
      seen.clicked.push(this);
    }
    remove() {}
  }
  class Video extends Element {
    constructor() {
      super('video');
      this.muted = true;
      this.style = {};
      this.videoWidth = 0;
      this.videoHeight = 0;
      this.readyState = 0;
    }
    // Another stream, or none: the picture of the one before is gone
    set srcObject(stream) {
      this.stream = stream;
      Object.assign(this, { videoWidth: 0, videoHeight: 0, readyState: 0 });
    }
    get srcObject() {
      return this.stream ?? null;
    }
    async play() {
      seen.plays.push(this.muted ? 'muted' : 'sound');
      if (!this.muted && !allowSound()) throw new DOMException('blocked', 'NotAllowedError');
    }
  }
  const elements = Object.fromEntries(
    ['videoContainer', 'statusText', 'statusDot', 'soundBtn', 'fullscreenBtn'].map(
      (id) => [id, new Element('x')],
    ),
  );
  elements.remoteVideo = new Video();
  // As the page's HTML has them
  elements.soundBtn.hidden = true;
  // The container's place in the window; `resize` changes its size, `picture` the picture's
  const box = { left: 0, top: 0, width: 400, height: 225 };
  elements.videoContainer.getBoundingClientRect = () => ({ ...box });
  const observers = [];
  class FakeResizeObserver {
    constructor(f) {
      this.f = f;
    }
    observe() {
      observers.push(this.f);
    }
  }
  const resize = (width, height) => {
    Object.assign(box, { width, height });
    for (const f of observers) f();
  };
  const picture = (width, height) => {
    Object.assign(elements.remoteVideo, { videoWidth: width, videoHeight: height, readyState: 4 });
    elements.remoteVideo.listeners.resize();
  };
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
      if (this.onclose) this.onclose({ code: 1005 });
    }
  }
  FakeWebSocket.CONNECTING = 0;
  FakeWebSocket.OPEN = 1;
  class FakePeer {
    constructor(config) {
      this.config = config;
      this.samples = 0;
      this.offers = []; // every remote description, in order
      peers.push(this);
    }
    async setRemoteDescription(d) {
      if (this.refuses && this.refuses(d.sdp)) throw new Error('InvalidAccessError');
      this.remoteDescription = d;
      this.offers.push(d.sdp);
    }
    async createAnswer() {
      return { type: 'answer', sdp: 'v=0 answer' };
    }
    async setLocalDescription(d) {
      this.localDescription = d;
    }
    async addIceCandidate() {}
    close() {
      this.closed = true;
    }
    become(state) {
      this.connectionState = state;
      if (this.onconnectionstatechange) this.onconnectionstatechange();
    }
    // One transport for all, not there before the answer
    getReceivers() {
      return [{ transport: this.localDescription ? this.transport : null }];
    }
    // A track of the host's, as the browser announces it
    track(kind) {
      const receiver = { jitterBufferTarget: null };
      this.ontrack({ track: { kind }, receiver });
      return receiver;
    }
    async getStats() {
      seen.getStats += 1;
      // `silent`: nothing comes any more
      if (!this.silent) this.samples += 1;
      return new Map([
        ['remote', { type: 'remote-candidate', candidateType: 'relay', address: '100.64.1.2' }],
        ['local', { type: 'local-candidate', candidateType: 'host', address: '100.64.9.9', port: 5 }],
        ['pair', { type: 'candidate-pair', localCandidateId: 'local', remoteCandidateId: 'remote' }],
        ['transport', { type: 'transport', selectedCandidatePairId: 'pair' }],
        ['video', video(this.samples)],
        ...(this.stats ?? []),
      ]);
    }
  }
  // The page's time and timers: `pass(ms)` moves them
  let time = Date.now();
  let timers = [];
  let timerId = 0;
  const pass = (ms) => {
    const end = time + ms;
    for (;;) {
      const due = timers.filter((t) => t.at <= end).sort((a, b) => a.at - b.at)[0];
      if (!due) break;
      timers = timers.filter((t) => t !== due);
      time = due.at;
      due.f();
    }
    time = end;
  };
  const events = { document: {}, window: {} };
  let fakeDocument;
  // Fullscreen begins (`element`) or ends (null), however it came about
  const fullscreen = (element) => {
    fakeDocument.fullscreenElement = element;
    events.document.fullscreenchange();
  };
  const context = vm.createContext({
    Date: class extends Date {
      static now() {
        return time;
      }
    },
    window: {
      location: { hash, pathname: '/room/room-abc-123', protocol: 'https:', host: 'pc.example.ts.net:8443' },
      addEventListener: (type, f) => { events.window[type] = f; },
      ResizeObserver: FakeResizeObserver,
      screen: { orientation },
    },
    ResizeObserver: FakeResizeObserver,
    document: fakeDocument = {
      visibilityState: 'visible',
      fullscreenElement: null,
      addEventListener: (type, f) => { events.document[type] = f; },
      getElementById: (id) => elements[id] ?? null,
      createElement: (tag) => {
        const e = new Element(tag);
        seen.created.push(e);
        return e;
      },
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
      tracks = [];
      addTrack(track) {
        this.tracks.push(track);
      }
      getAudioTracks() {
        return this.tracks.filter((t) => t.kind === 'audio');
      }
    },
    setTimeout: (f, ms) => {
      timers.push({ id: ++timerId, f, at: time + ms });
      return timerId;
    },
    clearTimeout: (id) => {
      timers = timers.filter((t) => t.id !== id);
    },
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
  const offer = async (sdp = 'v=0 offer') => {
    sockets.at(-1).onmessage({
      data: JSON.stringify({ type: 'signalFromHost', message: { type: 'offer', sdp } }),
    });
    for (let i = 0; i < 5; i++) await flush();
  };
  const turn = (servers) =>
    sockets[0].onmessage({ data: JSON.stringify({ type: 'iceServers', servers }) });
  return { seen, elements, sockets, peers, offer, turn, flush, pass, events,
    box, resize, picture, fullscreen, document: fakeDocument,
    // What #stats puts under the picture
    get statsRow() {
      return elements.videoContainer.next;
    },
    pending: () => timers.length };
}
