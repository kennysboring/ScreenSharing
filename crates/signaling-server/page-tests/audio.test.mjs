// Tests what the viewer page does for the sound: the block between "audio-answer: begin" and
// "audio-answer: end" in static/index.html, taken from the page itself. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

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
