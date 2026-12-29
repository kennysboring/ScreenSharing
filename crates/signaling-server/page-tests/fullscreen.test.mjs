// Tests fullscreen on the whole page in the fake browser: the phone turned to the side of the
// picture, and the button's name. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { fakeBrowser } from './fake_browser.mjs';

// A screen.orientation that writes down what is asked of it. `answer`: what lock() returns.
function screenOrientation(answer = () => Promise.resolve()) {
  const calls = [];
  return {
    calls,
    lock(to) {
      calls.push(to);
      return answer();
    },
    unlock() {
      calls.push('unlock');
    },
  };
}

function ready(orientation, picture = [1920, 1080]) {
  const b = fakeBrowser('', { orientation });
  if (picture) b.picture(...picture);
  return { b, calls: orientation?.calls, box: b.elements.videoContainer };
}

test('a wide picture: turned once fullscreen has begun, and let go when it ends', async () => {
  const { b, calls, box } = ready(screenOrientation());
  let asked = 0;
  box.requestFullscreen = async () => { asked += 1; };
  b.elements.fullscreenBtn.listeners.click();
  await b.flush();
  assert.equal(asked, 1);
  assert.deepEqual(calls, [], 'asked for, not begun');
  b.fullscreen(box);
  await b.flush();
  assert.deepEqual(calls, ['landscape']);
  // The phone's back button: only the event says so
  b.fullscreen(null);
  assert.deepEqual(calls, ['landscape', 'unlock']);
  b.fullscreen(box);
  assert.deepEqual(calls, ['landscape', 'unlock', 'landscape'], 'and again the next time');
});

test('an upright or square picture does not turn the phone', async () => {
  for (const shape of [[1080, 1920], [1000, 1000]]) {
    const { b, calls, box } = ready(screenOrientation(), shape);
    b.fullscreen(box);
    await b.flush();
    b.fullscreen(null);
    assert.deepEqual(calls, []);
  }
});

test('outside fullscreen the picture turns nothing', () => {
  const { b, calls } = ready(screenOrientation());
  b.picture(1080, 1920);
  b.picture(1920, 1080);
  assert.deepEqual(calls, []);
});

test('fullscreen before the picture: turned when it comes', () => {
  const { b, calls, box } = ready(screenOrientation(), null);
  b.fullscreen(box);
  assert.deepEqual(calls, []);
  b.picture(1920, 1080);
  assert.deepEqual(calls, ['landscape']);
});

test('the shape changes in fullscreen; between two connections nothing does', () => {
  const { b, calls, box } = ready(screenOrientation());
  b.fullscreen(box);
  b.picture(1280, 720);
  b.picture(0, 0);
  b.picture(1920, 1080);
  assert.deepEqual(calls, ['landscape'], 'asked once');
  b.picture(1080, 1920);
  assert.deepEqual(calls, ['landscape', 'unlock']);
  b.picture(1920, 1080);
  assert.deepEqual(calls, ['landscape', 'unlock', 'landscape']);
});

test('fullscreen ends before the answer: let go again when it comes', async () => {
  let grant;
  const { b, calls, box } = ready(screenOrientation(() => new Promise((ok) => { grant = ok; })));
  b.fullscreen(box);
  b.fullscreen(null);
  assert.deepEqual(calls, ['landscape', 'unlock']);
  grant();
  await b.flush();
  assert.deepEqual(calls, ['landscape', 'unlock', 'unlock']);
});

test('out and in again before the first answer: the second one stays turned', async () => {
  const grants = [];
  const { b, calls, box } = ready(
    screenOrientation(() => new Promise((ok) => { grants.push(ok); })));
  b.fullscreen(box);
  b.fullscreen(null);
  b.fullscreen(box);
  for (const grant of grants) grant();
  await b.flush();
  assert.deepEqual(calls, ['landscape', 'unlock', 'landscape']);
});

test('without the function, or refused, fullscreen goes on and nothing is said', async () => {
  const refusals = [
    () => Promise.reject(new DOMException('no', 'NotSupportedError')),
    () => { throw new DOMException('no', 'SecurityError'); },
    () => undefined, // an old one that returns nothing
  ];
  const without = [undefined, {}, { type: 'portrait-primary', unlock() { throw new Error(); } }];
  for (const orientation of [...without, ...refusals.map(screenOrientation)]) {
    const { b, box } = ready(orientation);
    const before = b.elements.statusText.textContent;
    b.fullscreen(box);
    await b.flush(); // an unhandled rejection would fail the test
    b.picture(1080, 1920);
    b.fullscreen(null);
    await b.flush();
    assert.equal(b.elements.statusText.textContent, before);
    if (orientation?.calls) assert.equal(orientation.calls[0], 'landscape');
  }
  // unlock() that throws, after a lock that was granted
  const orientation = { lock: async () => {}, unlock() { throw new Error('no'); } };
  const { b, box } = ready(orientation);
  b.fullscreen(box);
  b.fullscreen(null);
  await b.flush();
});

test('the iPhone: its own player on the video, and no orientation asked for', () => {
  const { b, calls } = ready(screenOrientation());
  let entered = 0;
  b.elements.remoteVideo.webkitEnterFullscreen = () => { entered += 1; };
  b.elements.fullscreenBtn.listeners.click();
  assert.equal(entered, 1);
  assert.deepEqual(calls, []);
});

test("Safari's older name for the event and the element works the same", () => {
  const { b, calls, box } = ready(screenOrientation());
  b.document.webkitFullscreenElement = box;
  b.events.document.webkitfullscreenchange();
  b.document.webkitFullscreenElement = null;
  b.events.document.webkitfullscreenchange();
  assert.deepEqual(calls, ['landscape', 'unlock']);
});

test('the zoom stays as the phone turns', () => {
  const { b, box } = ready(screenOrientation());
  const video = b.elements.remoteVideo;
  const touch = (type, touches, timeStamp) => video.listeners[type]({
    targetTouches: touches.map(([clientX, clientY]) => ({ clientX, clientY })),
    timeStamp, cancelable: true, preventDefault() {},
  });
  for (const at of [1000, 1100]) {
    touch('touchstart', [[200, 112]], at);
    touch('touchend', [], at + 40);
  }
  assert.match(video.style.transform, /scale\(2\)/);
  b.fullscreen(box);
  b.resize(400, 800); // fullscreen begins upright
  b.resize(800, 400); // and the phone turns
  assert.match(video.style.transform, /scale\(2\)/);
});

test('one button goes in and out, with the face and the name of what it does', () => {
  const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
  assert.match(page, /when-out">\s*<svg[^>]*role="img" aria-label="Tela cheia">/);
  assert.match(page, /when-full">\s*<svg[^>]*role="img" aria-label="Sair da tela cheia">/);
  const { b, box } = ready(screenOrientation());
  const button = b.elements.fullscreenBtn;
  let exits = 0;
  b.document.exitFullscreen = async () => { exits += 1; };
  box.requestFullscreen = async () => {};
  button.listeners.click();
  assert.equal(button.classList.contains('full'), false, 'not before it begins');
  b.fullscreen(box);
  assert.equal(button.classList.contains('full'), true);
  assert.equal(exits, 0);
  button.listeners.click();
  assert.equal(exits, 1);
  b.fullscreen(null);
  assert.equal(button.classList.contains('full'), false);
});
