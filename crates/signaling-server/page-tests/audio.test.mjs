// Tests what the viewer page does for the sound: the block between "audio-answer: begin" and
// "audio-answer: end" in static/index.html, taken from the page itself, and the buttons and the
// #stats columns on the whole page against a fake browser. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { fakeBrowser, video } from './fake_browser.mjs';

const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
const block = page.match(/\/\/ audio-answer: begin[^\n]*\n([\s\S]*?)\/\/ audio-answer: end/);
assert.ok(block, 'the page has the audio-answer block');
const { withStereo, applyAnswer } = new Function(
  `${block[1]}\nreturn { withStereo, applyAnswer };`,
)();

const lines = (...l) => l.join('\r\n') + '\r\n';
const VIDEO = lines('v=0', 'm=video 9 UDP/TLS/RTP/SAVPF 102', 'a=rtpmap:102 H264/90000',
  'a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f');
// As Chromium 158 answers
const AUDIO = lines('m=audio 9 UDP/TLS/RTP/SAVPF 111', 'a=rtpmap:111 opus/48000/2',
  'a=rtcp-fb:111 transport-cc', 'a=fmtp:111 minptime=10;useinbandfec=1', 'a=recvonly');

test('stereo=1 goes in the Opus parameters, and nowhere else', () => {
  assert.equal(withStereo(VIDEO + AUDIO),
    VIDEO + AUDIO.replace('useinbandfec=1', 'useinbandfec=1;stereo=1'));
  // Once is enough
  assert.equal(withStereo(withStereo(VIDEO + AUDIO)), withStereo(VIDEO + AUDIO));
  // Without a line of parameters, a new one
  const bare = AUDIO.replace('a=fmtp:111 minptime=10;useinbandfec=1\r\n', '');
  assert.equal(withStereo(bare),
    bare.replace('opus/48000/2\r\n', 'opus/48000/2\r\na=fmtp:111 stereo=1\r\n'));
});

test('an answer without Opus, or that says stereo or mono by itself, is left as it is', () => {
  const says = (value) => AUDIO.replace('minptime=10', `maxplaybackrate=48000;stereo=${value}`);
  for (const sdp of [VIDEO, VIDEO + says(1), VIDEO + says(0), 'v=0 answer', '']) {
    assert.equal(withStereo(sdp), sdp);
  }
  // sprop-stereo is what the other side sends: not the same
  const sprop = AUDIO.replace('useinbandfec=1', 'sprop-stereo=1');
  assert.match(withStereo(sprop), /sprop-stereo=1;stereo=1\r\n/);
});

test('a browser that refuses the changed answer gets its own', async () => {
  const peer = (refuse) => ({
    applied: [],
    async setLocalDescription(d) {
      if (refuse && d.sdp.includes(';stereo=1')) throw new Error('InvalidModificationError');
      this.applied.push(d);
    },
  });
  const answer = { type: 'answer', sdp: VIDEO + AUDIO };
  const takes = peer(false);
  await applyAnswer(takes, answer);
  assert.deepEqual(takes.applied, [{ type: 'answer', sdp: withStereo(answer.sdp) }]);
  const refuses = peer(true);
  await applyAnswer(refuses, answer);
  assert.deepEqual(refuses.applied, [answer]);
  // Without audio, the browser's own object, untouched
  const video = { type: 'answer', sdp: VIDEO };
  const plain = peer(false);
  await applyAnswer(plain, video);
  assert.equal(plain.applied.length, 1);
  assert.equal(plain.applied[0], video);
});

// --- The buttons, on the whole page ---

const OFFER = ['v=0', 'a=msid-semantic: WMS stream', 'm=video 9 UDP/TLS/RTP/SAVPF 102',
  'a=msid:stream track', 'a=ssrc:1 cname:x', 'a=ssrc:1 msid:stream track',
  'm=audio 9 UDP/TLS/RTP/SAVPF 111', 'a=msid:stream audio', 'a=ssrc:2 cname:x',
  'a=ssrc:2 msid:stream audio', ''].join('\r\n');
const APART = OFFER.replaceAll('msid:stream audio', 'msid:nosync audio');
const without = (...kinds) => OFFER.split(/(?=m=)/).map((part) => (
  kinds.some((k) => part.startsWith(`m=${k}`)) ? part.replace(/a=(ssrc|msid):.*\r\n/g, '') : part)).join('');
const TO_SYNC = [without('audio'), OFFER];
const TO_APART = [without('audio', 'video'), APART];

const settle = async (b) => {
  for (let i = 0; i < 30; i++) await b.flush();
};
async function called(hash = '', options = {}) {
  const b = fakeBrowser(hash, options);
  b.sockets[0].onopen();
  await b.offer(OFFER);
  for (const kind of ['video', 'audio']) b.peers[0].track(kind);
  return b;
}

const shown = ({ elements }) => ({
  button: !elements.soundBtn.hidden,
  off: elements.soundBtn.classList.contains('sound-off'),
  muted: elements.remoteVideo.muted,
});
const OFF = { button: true, off: true, muted: true };
const ON = { button: true, off: false, muted: false };

async function connected(kinds, options, hash = '') {
  const b = fakeBrowser(hash, options);
  b.sockets[0].onopen();
  await b.offer();
  for (const kind of kinds) b.peers.at(-1).track(kind);
  return b;
}

test('one button for the sound, there only with an audio track', async () => {
  assert.match(page, /<button id="soundBtn" class="sound-off"[^>]* hidden>/);
  assert.match(page, /when-off">[\s\S]*?<\/svg>\s*Ativar som\s*<\/span>/);
  assert.match(page, /when-on">\s*<svg[^>]*role="img" aria-label="Silenciar">/);
  assert.match(page, /button\[hidden\] \{\s*display: none;/);
  const b = await connected(['video']);
  assert.deepEqual(shown(b), { button: false, off: true, muted: true });
  assert.deepEqual(b.seen.plays, [], 'the video plays by itself, as before');
  b.peers[0].track('audio');
  assert.deepEqual(shown(b), OFF);
  // The host left: nothing to turn on
  b.sockets[0].onmessage({ data: JSON.stringify({ type: 'hostUnavailable' }) });
  assert.deepEqual(shown(b), { button: false, off: true, muted: true });
});

test('the sound goes on within the tap, and off again', async () => {
  const b = await connected(['video', 'audio']);
  b.elements.soundBtn.listeners.click();
  // Nothing awaited: still inside the tap
  assert.deepEqual(b.seen.plays, ['sound']);
  assert.deepEqual(shown(b), ON);
  await b.flush();
  assert.deepEqual(shown(b), ON);
  b.elements.soundBtn.listeners.click();
  assert.deepEqual(shown(b), OFF);
  assert.deepEqual(b.seen.plays, ['sound'], 'muting plays nothing again');
});

test('sound turned on elsewhere (the iPhone\'s player): the button says so, and turns it off', async () => {
  const b = await connected(['video', 'audio']);
  b.elements.remoteVideo.muted = false;
  b.elements.remoteVideo.listeners.volumechange();
  assert.deepEqual(shown(b), ON);
  b.elements.soundBtn.listeners.click();
  assert.deepEqual(shown(b), OFF);
});

test('blocked by the browser: muted again, still playing, with the button', async () => {
  let allowed = false;
  const b = await connected(['video', 'audio'], { allowSound: () => allowed });
  b.elements.soundBtn.listeners.click();
  await b.flush();
  assert.deepEqual(shown(b), OFF);
  assert.deepEqual(b.seen.plays, ['sound', 'muted'], 'the picture goes on');
  allowed = true;
  b.elements.soundBtn.listeners.click();
  await b.flush();
  assert.deepEqual(shown(b), ON);
});

test('a play() cut short by a new connection is not a block', async () => {
  const b = await connected(['video', 'audio']);
  b.elements.remoteVideo.play = async () => {
    throw new DOMException('interrupted by a new load request', 'AbortError');
  };
  b.elements.soundBtn.listeners.click();
  await b.flush();
  assert.deepEqual(shown(b), ON);
});

test('after a reconnection the sound is on again, or the button is back if it is blocked', async () => {
  for (const again of [true, false]) {
    let allowed = true;
    const b = await connected(['video', 'audio'], { allowSound: () => allowed });
    b.elements.soundBtn.listeners.click();
    await b.flush();
    allowed = again;
    await b.offer();
    assert.deepEqual(shown(b), { button: false, off: false, muted: false }, 'no track yet');
    for (const kind of ['video', 'audio']) b.peers[1].track(kind);
    await b.flush();
    assert.deepEqual(shown(b), again ? ON : OFF);
  }
});

test('the smallest jitter buffer is asked for the video alone', async () => {
  const b = await connected([]);
  assert.equal(b.peers[0].track('video').jitterBufferTarget, 0);
  assert.equal(b.peers[0].track('audio').jitterBufferTarget, null);
});

// --- The columns ---

// Second n: 50 packets of 20 ms a second, 1 lost; 40 ms in the buffer
const audio = (n, extra = {}) => ['audio', {
  type: 'inbound-rtp',
  kind: 'audio',
  packetsReceived: 50 * n,
  packetsLost: n,
  bytesReceived: 12_000 * n,
  totalSamplesReceived: 48_000 * n,
  concealedSamples: 1_200 * n,
  silentConcealedSamples: 240 * n,
  concealmentEvents: n,
  jitterBufferTargetDelay: 0.05 * 48_000 * n,
  jitterBufferMinimumDelay: 0.03 * 48_000 * n,
  insertedSamplesForDeceleration: 10 * n,
  removedSamplesForAcceleration: 20 * n,
  jitterBufferDelay: 0.04 * 48_000 * n,
  jitterBufferEmittedCount: 48_000 * n,
  jitter: 0.003,
  estimatedPlayoutTimestamp: 1000 * n,
  ...extra,
}];

function table(csv) {
  const [header, ...rows] = csv.trim().split('\n').map((l) => l.split(','));
  return rows.map((r) => Object.fromEntries(header.map((k, i) => [k, r[i]])));
}

function csvOf(b) {
  b.statsRow.children[0].listeners.click();
  return b.seen.blobs.at(-1).parts[0];
}

test('without audio the CSV has the columns it had, and the overlay no line for it', async () => {
  const b = await connected(['video'], {}, '#stats');
  await b.seen.intervals[0].f();
  await b.seen.intervals[0].f();
  assert.equal(csvOf(b).split('\n')[0], 'wall,generation,framesReceived,framesDecoded,framesDropped,'
    + 'keyFramesDecoded,freezeCount,totalFreezesDuration,pliCount,firCount,nackCount,'
    + 'packetsReceived,packetsLost,bytesReceived,jitter,framesPerSecond,'
    + 'localCandidateType,remoteCandidateType,relayProtocol');
  assert.doesNotMatch(b.elements.videoContainer.children[0].textContent, /audio|sound/);
});

test('with audio its columns come last, summed over a reconnection, and it shows', async () => {
  const b = await called('#stats');
  const tick = b.seen.intervals[0].f;
  const overlay = b.elements.videoContainer.children[0];
  const sample = async (n, extra) => {
    b.peers.at(-1).stats = [audio(n, extra), ['video', {
      type: 'inbound-rtp', kind: 'video', framesDecoded: 30 * n, packetsReceived: 100 * n,
      jitterBufferDelay: 0.07 * 30 * n, jitterBufferEmittedCount: 30 * n,
      jitterBufferTargetDelay: 0.08 * 30 * n, jitterBufferMinimumDelay: 0.015 * 30 * n,
      estimatedPlayoutTimestamp: 1000 * n + 25,
    }], ['playout', {
      type: 'media-playout', totalPlayoutDelay: 0.25 * 48_000 * n, totalSamplesCount: 48_000 * n,
    }]];
    await tick();
  };
  await sample(1);
  assert.match(overlay.textContent, /audio muted, lost - now, 1 in all/);
  assert.match(overlay.textContent, /SYNC OFF/);
  b.elements.soundBtn.listeners.click();
  await settle(b);
  await sample(2);
  // Of 1200 made up, 240 were silent
  assert.match(overlay.textContent, /audio on, lost 1 now, 2 in all/);
  assert.match(overlay.textContent, /audio made up 2\.0%, jitter 3 ms/);
  assert.match(overlay.textContent, /buffer: audio 40 ms, video 70 ms/);
  assert.match(overlay.textContent, /alone:  audio 30 ms, video 15 ms/);
  assert.match(overlay.textContent, /sound output 250 ms\n/);
  assert.match(overlay.textContent, /sound 25 ms after the picture/);
  await b.offer(OFFER);
  await sample(1, { estimatedPlayoutTimestamp: undefined });
  assert.match(overlay.textContent, /sound and picture: -/, 'no sender report yet');
  const rows = table(csvOf(b));
  assert.deepEqual(Object.keys(rows[0]).slice(-24), ['relayProtocol', 'audioPacketsReceived',
    'audioPacketsLost', 'audioBytesReceived', 'audioTotalSamples', 'audioConcealedSamples',
    'audioSilentConcealedSamples', 'audioConcealmentEvents', 'audioBufferDelay',
    'audioBufferEmitted', 'audioJitter', 'audioBufferTarget', 'audioBufferMinimum',
    'audioInserted', 'audioRemoved', 'videoBufferDelay', 'videoBufferEmitted',
    'videoBufferTarget', 'videoBufferMinimum', 'audioOutputDelay', 'audioOutputSamples',
    'audioAheadMs', 'soundOn', 'syncOff']);
  const column = (k) => rows.map((r) => r[k]);
  assert.deepEqual(column('audioPacketsReceived'), ['50', '100', '150']);
  assert.deepEqual(column('audioPacketsLost'), ['1', '2', '3']);
  assert.deepEqual(column('framesDecoded'), ['30', '60', '90'], 'the video as before');
  assert.deepEqual(column('audioAheadMs'), ['-25', '-25', '']);
  assert.deepEqual(column('soundOn'), ['0', '1', '1']);
  assert.deepEqual(column('syncOff'), ['1', '0', '0'], 'off until the sound is on');
  assert.deepEqual(column('audioOutputDelay'), ['12000', '24000', '36000']);
  assert.deepEqual(column('audioInserted'), ['10', '20', '30']);
  assert.deepEqual(column('audioJitter'), ['0.003', '0.003', '0.003']);
  // Nothing that identifies anyone, and nothing sent
  assert.equal(b.seen.fetch, 0);
  assert.ok(!csvOf(b).includes('100.64'));
});

test('a stream made again counts from 0, and the CSV goes on', async () => {
  const b = await connected(['video', 'audio'], {}, '#stats');
  const tick = b.seen.intervals[0].f;
  const sample = async (videoN, audioN) => {
    b.peers[0].stats = [audio(audioN), ['video', video(videoN)]];
    await tick();
  };
  await sample(10, 10);
  await sample(11, 1); // the sound alone
  await sample(1, 2); // the picture alone
  await sample(2, 1); // the sound again
  const rows = table(csvOf(b));
  const column = (k) => rows.map((r) => r[k]);
  assert.deepEqual(column('framesDecoded'), ['300', '330', '360', '390']);
  assert.deepEqual(column('packetsLost'), ['10', '11', '12', '13']);
  assert.deepEqual(column('audioPacketsReceived'), ['500', '550', '600', '650']);
  assert.deepEqual(column('generation'), ['1', '1', '1', '1']);
});

test('a sample with a picture and no sound loses nothing the sound had counted', async () => {
  const b = await connected(['video', 'audio'], {}, '#stats');
  const tick = b.seen.intervals[0].f;
  const buffer = (n) => video(n, { jitterBufferDelay: 2 * n, jitterBufferEmittedCount: 30 * n });
  const sample = async (videoN, audioN) => {
    b.peers.at(-1).stats = [...(audioN === null ? [] : [audio(audioN)]), ['video', buffer(videoN)]];
    await tick();
  };
  await sample(10, 10);
  await sample(11, null); // between the two offers, the picture left as it was
  await sample(12, 2); // the sound made again
  await sample(1, null); // between them again, the picture made again too
  await sample(2, 1);
  await sample(3, null);
  await b.offer(); // a reconnection right after such a sample
  await sample(1, 1);
  const rows = table(csvOf(b));
  const column = (k) => rows.map((r) => r[k]);
  assert.deepEqual(column('audioPacketsReceived'), ['500', '500', '600', '600', '650', '650', '700']);
  assert.deepEqual(column('audioPacketsLost'), ['10', '10', '12', '12', '13', '13', '14']);
  assert.deepEqual(column('framesDecoded'), ['300', '330', '360', '390', '420', '450', '480']);
  // The picture's buffer is only read with the sound there, and is not counted twice
  assert.deepEqual(column('videoBufferDelay'), ['20', '20', '24', '24', '28', '28', '30']);
  assert.deepEqual(column('audioJitter'), ['0.003', '', '0.003', '', '0.003', '', '0.003']);
});

// --- Sound and picture together only with the sound on ---

test('muted, the picture does not wait for the sound; with the sound on, it does', async () => {
  const b = await called();
  const [peer] = b.peers;
  assert.deepEqual(peer.offers, [APART]);
  const sent = b.seen.sent.length;
  b.elements.soundBtn.listeners.click();
  assert.deepEqual(b.seen.plays, ['sound'], 'within the tap, before anything else');
  await settle(b);
  assert.deepEqual(peer.offers, [APART, ...TO_SYNC]);
  b.elements.soundBtn.listeners.click();
  await settle(b);
  assert.deepEqual(peer.offers, [APART, ...TO_SYNC, ...TO_APART]);
  b.elements.soundBtn.listeners.click();
  await settle(b);
  assert.deepEqual(peer.offers.slice(-2), TO_SYNC);
  assert.equal(b.seen.sent.length, sent, 'the host is told nothing');
  assert.equal(b.peers.length, 1, 'the same connection');
});

test("the sound changed in the iPhone's player: sound and picture follow, asked once", async () => {
  const b = await called();
  const [peer] = b.peers;
  const video = b.elements.remoteVideo;
  // As a browser does: an event after each change, and for the volume alone
  const changed = (muted, times = 1) => {
    video.muted = muted;
    for (let i = 0; i < times; i++) video.listeners.volumechange();
  };
  changed(false, 5);
  await settle(b);
  changed(false, 5);
  await settle(b);
  assert.deepEqual(peer.offers, [APART, ...TO_SYNC]);
  changed(true, 5);
  await settle(b);
  assert.deepEqual(peer.offers, [APART, ...TO_SYNC, ...TO_APART]);
  // The page's own button, with the event that follows it: once too
  for (const want of [TO_SYNC, TO_APART]) {
    const before = peer.offers.length;
    b.elements.soundBtn.listeners.click();
    video.listeners.volumechange();
    await settle(b);
    video.listeners.volumechange();
    await settle(b);
    assert.deepEqual(peer.offers.slice(before), want);
  }
  assert.equal(b.peers.length, 1, 'the same connection');
  // Without one there is nothing to change
  b.sockets.at(-1).onclose({ code: 1006 });
  changed(false);
  await settle(b);
  assert.equal(b.peers.length, 1);
});

test('quick taps end in what the last one asked for', async () => {
  const b = await called();
  b.elements.soundBtn.listeners.click();
  b.elements.soundBtn.listeners.click();
  b.elements.soundBtn.listeners.click();
  await b.flush();
  b.elements.soundBtn.listeners.click();
  await settle(b);
  assert.equal(b.peers[0].offers.at(-1), APART);
  // Each change whole: never one's first offer without its second
  const changes = b.peers[0].offers.slice(1);
  for (let i = 0; i < changes.length; i += 2) {
    assert.ok([TO_SYNC, TO_APART].some((c) => c[0] === changes[i] && c[1] === changes[i + 1]));
  }
});

test('a reconnection starts as the sound is, and goes back if the browser blocks it', async () => {
  let allowed = true;
  const b = await called('', { allowSound: () => allowed });
  await b.offer(OFFER);
  assert.deepEqual(b.peers[1].offers, [APART], 'muted');
  for (const kind of ['video', 'audio']) b.peers[1].track(kind);
  b.elements.soundBtn.listeners.click();
  await settle(b);
  await b.offer(OFFER);
  assert.deepEqual(b.peers[2].offers, [OFFER], 'with the sound on, together from the start');
  allowed = false;
  for (const kind of ['video', 'audio']) b.peers[2].track(kind);
  await settle(b);
  assert.deepEqual(shown(b), OFF);
  assert.deepEqual(b.peers[2].offers, [OFFER, ...TO_APART]);
});

test('a new connection in the middle of a change is not touched by it', async () => {
  const b = await called();
  b.elements.soundBtn.listeners.click();
  await b.offer(OFFER);
  await settle(b);
  assert.ok(b.peers[0].offers.length < 3, 'the change stopped');
  assert.deepEqual(b.peers[1].offers, [OFFER]);
});

test('a browser that refuses the change gets a new connection, right from the start', async () => {
  const b = await called();
  b.peers[0].refuses = (sdp) => sdp === OFFER;
  b.elements.soundBtn.listeners.click();
  await settle(b);
  assert.ok(b.peers[0].closed);
  b.pass(1000);
  assert.equal(b.sockets.length, 2);
  b.sockets[1].onopen();
  await b.offer(OFFER);
  assert.deepEqual(b.peers[1].offers, [OFFER]);
});

test('without audio in the offer it is applied as it came, once', async () => {
  const b = await connected(['video']);
  assert.deepEqual(b.peers[0].offers, ['v=0 offer']);
});

test('nosync never keeps them together, not even with the sound on', async () => {
  const b = await called('#nosync');
  b.elements.soundBtn.listeners.click();
  await settle(b);
  await b.offer(OFFER);
  assert.deepEqual(b.peers.map((p) => p.offers), [[APART], [APART]]);
});

test('two offers almost at once: only the last one is answered, and it is the one changed', async () => {
  // The second comes while the first waits at each of its steps in turn, the last one included
  for (const step of ['setRemoteDescription', 'createAnswer', 'setLocalDescription']) {
    const b = await called();
    let second = null;
    const before = b.seen.sent.length;
    const Peer = b.peers[0].constructor;
    const real = Peer.prototype[step];
    let release;
    const held = new Promise((resolve) => { release = resolve; });
    Peer.prototype[step] = async function (...args) {
      if (this === b.peers[1]) {
        second ??= b.offer(OFFER);
        await held; // the first one goes on only after the second is all done
      }
      return real.apply(this, args);
    };
    await b.offer(OFFER);
    await second;
    assert.equal(b.seen.sent.length, before + 1, `${step}: the last one's answer`);
    release();
    await settle(b);
    assert.equal(b.peers.length, 3);
    assert.equal(b.seen.sent.length, before + 1, `${step}: the first one's is not sent`);
    const old = b.peers[1].offers.length;
    for (const kind of ['video', 'audio']) b.peers[2].track(kind);
    b.elements.soundBtn.listeners.click();
    await settle(b);
    assert.deepEqual(b.peers[2].offers, [APART, ...TO_SYNC], step);
    assert.equal(b.peers[1].offers.length, old, `${step}: the closed one is left alone`);
  }
});
