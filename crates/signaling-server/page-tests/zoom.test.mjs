// Tests the picture's zoom: the arithmetic (the block between "zoom: begin" and "zoom: end" in
// static/index.html) and the gestures, on the whole page in the fake browser. Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { fakeBrowser } from './fake_browser.mjs';

const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
const block = page.match(/\/\/ zoom: begin[^\n]*\n([\s\S]*?)\/\/ zoom: end/);
assert.ok(block, 'the page has the zoom block');
const { NO_ZOOM, pictureSize, limitZoom, zoomTo, zoomInView } = new Function(
  `${block[1]}\nreturn { NO_ZOOM, pictureSize, limitZoom, zoomTo, zoomInView };`,
)();

const near = (a, b, what = '') => assert.ok(Math.abs(a - b) < 1e-6, `${what} ${a}, not ${b}`);
const nearZoom = (a, b) => ['scale', 'x', 'y'].forEach((k) => near(a[k], b[k], k));

const WIDE = 16 / 9;
const VIEWS = {
  exact: { width: 1600, height: 900, ratio: WIDE },
  upright: { width: 400, height: 800, ratio: WIDE }, // bars above and below
  onItsSide: { width: 900, height: 400, ratio: WIDE }, // bars left and right
  tallPicture: { width: 400, height: 225, ratio: 9 / 16 },
};

// The picture's edges in the container, zoomed
function edges(zoom, view) {
  const { width, height } = pictureSize(view);
  const left = zoom.x + zoom.scale * (view.width - width) / 2;
  const top = zoom.y + zoom.scale * (view.height - height) / 2;
  return { left, top, right: left + zoom.scale * width, bottom: top + zoom.scale * height };
}

test('the picture without the bars', () => {
  near(pictureSize(VIEWS.upright).height, 225);
  near(pictureSize(VIEWS.onItsSide).width, 400 * WIDE);
  near(pictureSize(VIEWS.exact).width, 1600);
});

test('the scale stays between 1x and 4x, and 1x is always the untouched picture', () => {
  for (const view of Object.values(VIEWS)) {
    nearZoom(limitZoom({ scale: 0.3, x: 50, y: -70 }, view), NO_ZOOM);
    nearZoom(limitZoom({ scale: 1, x: 50, y: -70 }, view), NO_ZOOM);
    assert.equal(limitZoom({ scale: 9, x: 0, y: 0 }, view).scale, 4);
  }
});

test('wherever it is moved, no bar shows at an edge the picture reaches; else it is centred', () => {
  for (const [name, view] of Object.entries(VIEWS)) {
    const picture = pictureSize(view);
    for (const scale of [1, 1.3, 2, 3.5, 4]) {
      for (const x of [-9999, -300, -10, 0, 9999]) {
        for (const y of [-9999, -300, -10, 0, 9999]) {
          const e = edges(limitZoom({ scale, x, y }, view), view);
          const at = `${name} ${scale}x ${x},${y}`;
          for (const [low, high, size, shown] of [
            [e.left, e.right, view.width, picture.width],
            [e.top, e.bottom, view.height, picture.height],
          ]) {
            if (scale * shown > size) {
              assert.ok(low <= 1e-6 && high >= size - 1e-6, at);
            } else {
              near(low, size - high, at);
            }
          }
        }
      }
    }
  }
});

test('the edges themselves can be reached, bars left out', () => {
  // 900x400: the picture is 711.1 wide, 94.4 of bar each side; at 2x it overflows both ways
  const view = VIEWS.onItsSide;
  near(edges(limitZoom({ scale: 2, x: 9999, y: 9999 }, view), view).left, 0);
  near(edges(limitZoom({ scale: 2, x: -9999, y: -9999 }, view), view).right, 900);
  near(edges(limitZoom({ scale: 2, x: -9999, y: -9999 }, view), view).bottom, 400);
});

test('what is between the fingers stays there, also as they move', () => {
  const view = VIEWS.exact;
  let zoom = NO_ZOOM;
  const from = { x: 700, y: 500 };
  for (const [scale, to] of [[1.5, from], [3, from], [2.5, { x: 760, y: 470 }], [9, from]]) {
    const next = zoomTo(zoom, view, scale, from, to);
    near((to.x - next.x) / next.scale, (from.x - zoom.x) / zoom.scale, 'x');
    near((to.y - next.y) / next.scale, (from.y - zoom.y) / zoom.scale, 'y');
    assert.ok(next.scale <= 4);
    // The next pinch starts with something else between the fingers
    zoom = next;
  }
});

test('in another view, what was in the middle stays in the middle, or as near as the limits let', () => {
  const upright = VIEWS.upright;
  const side = VIEWS.onItsSide;
  // The middle of the container, as a part of the picture
  const middle = (zoom, view) => {
    const e = edges(zoom, view);
    return [(view.width / 2 - e.left) / (e.right - e.left),
      (view.height / 2 - e.top) / (e.bottom - e.top)];
  };
  const zoom = limitZoom({ scale: 4, x: -700, y: -1250 }, upright);
  const turned = zoomInView(zoom, upright, side);
  assert.equal(turned.scale, 4);
  middle(turned, side).forEach((m, i) => near(m, middle(zoom, upright)[i], 'middle'));
  // At a corner: held by the new view's own limits
  const corner = limitZoom({ scale: 2, x: 9999, y: 9999 }, side);
  const back = zoomInView(corner, side, upright);
  nearZoom(back, limitZoom(back, upright));
  nearZoom(zoomInView(NO_ZOOM, upright, side), NO_ZOOM);
});

// The gestures. The fake container is 400x225 at the window's corner, the picture 16:9.
function touchScreen(browser) {
  const video = browser.elements.remoteVideo;
  let at = 1000;
  const send = (type, points, ms = 16, cancelable = true) => {
    at += ms;
    const event = {
      targetTouches: points.map(([clientX, clientY]) => ({ clientX, clientY })),
      timeStamp: at, cancelable, prevented: false,
      preventDefault() { this.prevented = true; },
    };
    video.listeners[type](event);
    return event;
  };
  const tap = (x, y, wait = 100) => {
    send('touchstart', [[x, y]], wait);
    return send('touchend', [], 50);
  };
  const shown = () => {
    const m = /^translate\((\S+)px, (\S+)px\) scale\((\S+)\)$/.exec(video.style.transform);
    return m ? { x: +m[1], y: +m[2], scale: +m[3] } : { ...NO_ZOOM };
  };
  return { send, tap, shown, video };
}

function ready(hash = '') {
  const browser = fakeBrowser(hash);
  browser.picture(1920, 1080);
  return { browser, ...touchScreen(browser) };
}

test('two fingers zoom around the point between them; the browser gets none of it', () => {
  const { send, shown, video } = ready();
  send('touchstart', [[180, 100]]);
  assert.equal(send('touchstart', [[180, 100], [220, 100]]).prevented, true);
  assert.equal(send('touchmove', [[160, 100], [240, 100]]).prevented, true);
  nearZoom(shown(), { scale: 2, x: -200, y: -100 });
  assert.equal(video.style.touchAction, 'none');
  send('touchmove', [[0, 100], [400, 100]]);
  assert.equal(shown().scale, 4);
  // One finger up: the other goes on moving the picture, without a jump
  const before = shown();
  send('touchend', [[400, 100]]);
  send('touchmove', [[390, 95]]);
  nearZoom(shown(), { scale: 4, x: before.x - 10, y: before.y - 5 });
});

test('one finger scrolls the page at 1x and moves the picture with zoom, up to its edges', () => {
  const { send, tap, shown } = ready();
  send('touchstart', [[200, 100]]);
  assert.equal(send('touchmove', [[200, 60]]).prevented, false);
  send('touchend', []);
  nearZoom(shown(), NO_ZOOM);
  tap(200, 112.5, 1000);
  tap(200, 112.5);
  nearZoom(shown(), { scale: 2, x: -200, y: -112.5 });
  send('touchstart', [[200, 100]], 1000);
  assert.equal(send('touchmove', [[230, 90]]).prevented, true);
  nearZoom(shown(), { scale: 2, x: -170, y: -122.5 });
  send('touchmove', [[900, 900]]);
  nearZoom(shown(), { scale: 2, x: 0, y: 0 });
  // Back from past the edge: it moves at once
  send('touchmove', [[890, 900]]);
  nearZoom(shown(), { scale: 2, x: -10, y: 0 });
});

test('a double tap goes to 2x there and back to 1x; one tap does nothing', () => {
  const { send, tap, shown, video } = ready();
  assert.equal(tap(100, 50).prevented, false);
  nearZoom(shown(), NO_ZOOM);
  assert.equal(tap(100, 50).prevented, true);
  nearZoom(shown(), { scale: 2, x: -100, y: -50 });
  tap(300, 200); // the first of two, not the third
  assert.equal(shown().scale, 2);
  tap(300, 200);
  assert.equal(video.style.transform, '');
  assert.equal(video.style.touchAction, '');
  // Too late, too far, held for long, or a finger that moved: none is a double tap
  tap(100, 50, 1000);
  tap(100, 50, 400);
  tap(300, 50);
  send('touchstart', [[300, 50]]);
  send('touchend', [], 500);
  tap(300, 50);
  send('touchstart', [[300, 50]]);
  send('touchmove', [[300, 70]]);
  send('touchend', []);
  // Nor two fingers
  tap(100, 50, 1000);
  send('touchstart', [[100, 50], [140, 50]]);
  send('touchend', [[100, 50]]);
  send('touchend', []);
  nearZoom(shown(), NO_ZOOM);
});

test('a second finger while the page scrolls: the pinch counts from the next move', () => {
  const { send, shown } = ready();
  send('touchstart', [[200, 100]]);
  send('touchmove', [[180, 100]], 16, false);
  // The first finger is at 160 by now, but the browser has not said so yet
  send('touchstart', [[180, 100], [240, 100]]);
  send('touchmove', [[160, 100], [240, 100]], 16, false);
  nearZoom(shown(), NO_ZOOM);
  send('touchmove', [[120, 100], [280, 100]], 16, false);
  nearZoom(shown(), { scale: 2, x: -200, y: -100 });
});

test('almost 1x at the end of a pinch is 1x', () => {
  const { send, video } = ready();
  send('touchstart', [[100, 100], [200, 100]]);
  send('touchmove', [[99, 100], [202, 100]]);
  assert.notEqual(video.style.transform, '');
  send('touchend', []);
  assert.equal(video.style.transform, '');
});

test('without a picture yet there is nothing to zoom', () => {
  const browser = fakeBrowser('');
  const { send, tap, video } = touchScreen(browser);
  tap(100, 50);
  tap(100, 50);
  assert.equal(send('touchstart', [[100, 50], [200, 50]]).prevented, false);
  send('touchmove', [[50, 50], [250, 50]]);
  send('touchend', []);
  assert.ok(!video.style.transform);
});

test('the phone turned: the zoom stays, within the new edges, and a pinch goes on', () => {
  const { browser, send, tap, shown } = ready();
  tap(400, 225);
  tap(400, 225);
  nearZoom(shown(), { scale: 2, x: -400, y: -225 });
  send('touchstart', [[100, 100], [200, 100]], 1000);
  browser.resize(900, 400);
  const view = { width: 900, height: 400, ratio: WIDE };
  assert.equal(shown().scale, 2);
  nearZoom(shown(), limitZoom(shown(), view));
  const before = shown();
  send('touchmove', [[500, 100], [600, 100]]); // where the fingers are in the new view
  nearZoom(shown(), before);
  // A picture of another shape (another screen shared)
  browser.picture(1080, 1920);
  nearZoom(shown(), limitZoom(shown(), { ...view, ratio: 9 / 16 }));
});

test('the zoom outlives the sound turned on and off, and a reconnection', async () => {
  const { browser, tap, shown, video } = ready();
  await browser.offer();
  browser.peers.at(-1).track('video');
  browser.peers.at(-1).track('audio');
  tap(100, 50, 1000);
  tap(100, 50);
  const zoom = shown();
  assert.equal(zoom.scale, 2);
  browser.elements.soundBtn.listeners.click();
  await browser.flush();
  nearZoom(shown(), zoom);
  browser.elements.soundBtn.listeners.click();
  await browser.flush();
  nearZoom(shown(), zoom);
  browser.sockets.at(-1).onclose({ code: 1006 });
  browser.picture(0, 0); // no picture between the connections
  browser.pass(1000);
  await browser.offer();
  browser.picture(1920, 1080);
  nearZoom(shown(), zoom);
  tap(100, 50, 1000);
  tap(100, 50);
  assert.equal(video.style.transform, '');
});
