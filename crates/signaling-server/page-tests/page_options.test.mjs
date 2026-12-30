// Tests the viewer page's fragment options: the block between "page-options: begin" and
// "page-options: end" in static/index.html, taken from the page itself (the whole page with them
// is in viewer_stats.test.mjs). Run with:
//   node --test crates/signaling-server/page-tests/
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const page = readFileSync(new URL('../static/index.html', import.meta.url), 'utf8');
const block = page.match(/\/\/ page-options: begin[^\n]*\n([\s\S]*?)\/\/ page-options: end/);
assert.ok(block, 'the page has the page-options block');
const { parsePageOptions, peerConfig } = new Function(
  `${block[1]}\nreturn { parsePageOptions, peerConfig };`,
)();

test('the options combine with commas, in any order; anything else is ignored', () => {
  const cases = [
    ['', false, null],
    ['#', false, null],
    ['#stats', true, null],
    ['#relay', false, 'any'],
    ['#relay-tls', false, 'tls'],
    ['#stats,relay', true, 'any'],
    ['#relay-tls,stats', true, 'tls'],
    ['#relay-tls,relay', false, 'tls'],
    ['#stats=1', false, null],
    ['#other,norelay,STATS', false, null],
  ];
  for (const [hash, stats, relay] of cases) {
    assert.deepEqual(parsePageOptions(hash), { stats, relay, nosync: false }, hash);
  }
});

test('nosync is off unless asked for, alone or with the others', () => {
  assert.equal(parsePageOptions('#nosync').nosync, true);
  assert.deepEqual(parsePageOptions('#stats,nosync'), { stats: true, relay: null, nosync: true });
});

const STUN = { urls: 'stun:stun.example:19302' };
const UDP = 'turn:turn.example:3478?transport=udp';
const TLS = 'turns:turn.example:5349?transport=tcp';
const turn = (...urls) => ({ urls, username: 'u', credential: 'c' });

test('without a relay option the servers go through untouched', () => {
  const servers = [STUN, turn(UDP, TLS)];
  const { config, error } = peerConfig(servers, null);
  assert.equal(error, undefined);
  assert.deepEqual(Object.keys(config), ['iceServers']);
  assert.equal(config.iceServers, servers);
});

test('relay keeps every TURN URL, relay-tls only turns:, both with the relay policy', () => {
  assert.deepEqual(peerConfig([STUN, turn(UDP, TLS)], 'any').config,
    { iceServers: [turn(UDP, TLS)], iceTransportPolicy: 'relay' });
  assert.deepEqual(peerConfig([STUN, turn(UDP), turn(UDP, TLS)], 'tls').config,
    { iceServers: [turn(TLS)], iceTransportPolicy: 'relay' });
});

test('with no TURN server the option allows, an error and no configuration', () => {
  assert.match(peerConfig([STUN], 'any').error, /não oferece TURN/);
  assert.match(peerConfig([STUN, turn(UDP)], 'tls').error, /não oferece TURN por TLS/);
  assert.equal(peerConfig([STUN], 'any').config, undefined);
});
