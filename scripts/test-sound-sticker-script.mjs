import fs from 'node:fs';
import vm from 'node:vm';
import assert from 'node:assert/strict';

const source = fs.readFileSync(new URL('../src/sound_sticker_script.js', import.meta.url), 'utf8');
const sandbox = {
  window: { top: 'frame', self: 'frame', webkit: { messageHandlers: { oxidezapSoundSticker: { postMessage() {} } } } },
  document: { readyState: 'loading', addEventListener() {} },
  location: { hostname: 'web.whatsapp.com' },
  TextEncoder, TextDecoder, atob, btoa, crypto, console,
  setTimeout, clearTimeout, Date, Math, JSON,
};
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const api = sandbox.window.__oxidezapSoundSticker._internals;
const encoder = new TextEncoder();

function tag(bytes, offset) {
  return String.fromCharCode(...bytes.subarray(offset, offset + 4));
}

// RIFF chunks survive a parse/serialize round trip.
const sample = api.riff(api.concat([api.chunk('VP8X', new Uint8Array(10)), api.chunk('VP8 ', new Uint8Array([1, 2, 3]))]));
assert.equal(tag(sample, 0), 'RIFF');
assert.equal(tag(sample, 8), 'WEBP');
assert.deepEqual(api.webpChunks(sample).map((part) => part.type).join(','), 'VP8X,VP8 ');

// Animated WebP has the expected chunk order and per-frame durations.
const frames = [
  { payload: api.chunk('VP8 ', new Uint8Array([1])), durationMs: 100, alpha: false },
  { payload: api.chunk('VP8L', new Uint8Array([2])), durationMs: 200, alpha: true },
];
const metadata = { 'sticker-pack-id': 'id', 'sound-sha256': 'hash' };
const webp = api.buildAnimatedWebp(frames, 512, api.exifFor(metadata));
const parts = api.webpChunks(webp);
assert.deepEqual(parts.map((part) => part.type).join(','), 'VP8X,ANIM,ANMF,ANMF,EXIF');
assert.equal(parts[0].data[0] & 0x02, 0x02);
assert.equal(parts[0].data[0] & 0x10, 0x10);
assert.equal(parts[0].data[0] & 0x08, 0x08);
const duration = (data) => new DataView(data.buffer, data.byteOffset, data.byteLength).getUint8(12);
assert.equal(duration(parts[2].data), 100);
assert.equal(duration(parts[3].data), 200);
const exifJson = new TextDecoder().decode(parts[4].data.subarray(26));
assert.deepEqual(JSON.parse(exifJson), metadata);

// EXIF starts with a big-endian TIFF header and a single WA tag.
const exif = api.exifFor(metadata);
assert.equal(String.fromCharCode(...exif.subarray(0, 4)), 'MM\0*');
const exifView = new DataView(exif.buffer);
assert.equal(exifView.getUint16(10), 0x5741);
assert.equal(exifView.getUint32(18), 26);

// Ogg pages carry a valid CRC and the final granule position.
const packets = [new Uint8Array([10, 11]), new Uint8Array([20]), new Uint8Array([30, 31, 32])];
const ogg = api.oggOpus(packets, 312, 2880);
const first = ogg.subarray(0, 27 + 1 + 19);
assert.equal(String.fromCharCode(...first.subarray(0, 4)), 'OggS');
assert.equal(first[5], 2);
const crcView = new DataView(first.buffer, first.byteOffset, first.byteLength);
const storedCrc = crcView.getUint32(22, true);
const zeroed = first.slice();
new DataView(zeroed.buffer).setUint32(22, 0, true);
assert.equal(api.oggCrc(zeroed), storedCrc);
const last = ogg.subarray(ogg.length - (27 + 3 + 6));
assert.equal(last[5], 4);
assert.equal(new DataView(last.buffer, last.byteOffset, last.byteLength).getBigInt64(6, true), 3192n);

// OpusTags must end with the mandatory user-comment count. Omitting it makes
// Kaleidoscope reject the sticker audio as dangerous (WhatsApp refuses to play).
const pages = [];
for (let at = 0; at + 27 <= ogg.length;) {
  const segments = ogg[at + 26];
  const lacing = ogg.subarray(at + 27, at + 27 + segments);
  const bodyLength = lacing.reduce((sum, value) => sum + value, 0);
  pages.push({ flags: ogg[at + 5], body: ogg.subarray(at + 27 + segments, at + 27 + segments + bodyLength) });
  at += 27 + segments + bodyLength;
}
assert.ok(pages.length >= 2);
const tags = pages[1].body;
assert.equal(String.fromCharCode(...tags.subarray(0, 8)), 'OpusTags');
const tagsView = new DataView(tags.buffer, tags.byteOffset, tags.byteLength);
const vendorLength = tagsView.getUint32(8, true);
assert.equal(vendorLength, 'OxideZap'.length);
assert.equal(tags.length, 12 + vendorLength + 4);
assert.equal(tagsView.getUint32(12 + vendorLength, true), 0);

// Base64 helpers round trip binary data.
const binary = new Uint8Array([0, 1, 2, 250, 251, 255]);
assert.equal(api.bytesToBase64(binary), 'AAEC+vv/');

// Editor helpers: square crop math, request clamping and defaults.
const geometry = (width, height, zoom, x, y) => {
  const rect = api.cropGeometry(width, height, zoom, x, y);
  return { x: rect.x, y: rect.y, size: rect.size };
};
assert.deepEqual(geometry(640, 360, 1, 0.5, 0.5), { x: 140, y: 0, size: 360 });
assert.deepEqual(geometry(640, 360, 2, 0, 1), { x: 0, y: 180, size: 180 });
assert.deepEqual(geometry(100, 200, 4, 9, -3), { x: 75, y: 0, size: 25 });

const defaults = api.normalizeEditRequest({});
assert.equal(defaults.start, 0);
assert.equal(defaults.duration, 10);
assert.equal(defaults.cropX, 0.5);
assert.equal(defaults.zoom, 1);
assert.equal(defaults.volume, 1);
assert.equal(defaults.side, 512);
assert.equal(defaults.fps, 12);
assert.equal(defaults.quality, 62);
assert.equal(defaults.mute, false);

const clamped = api.normalizeEditRequest({
  start: -4, duration: 999, crop: { x: 2, y: -1, zoom: 9 }, audioStart: -2,
  volume: 8, mute: 1, preset: 'high', side: 9999, fps: 0, quality: 300,
});
assert.equal(clamped.start, 0);
assert.equal(clamped.duration, 60);
assert.equal(clamped.cropX, 1);
assert.equal(clamped.cropY, 0);
assert.equal(clamped.zoom, 4);
assert.equal(clamped.audioStart, 0);
assert.equal(clamped.volume, 2);
assert.equal(clamped.mute, true);
assert.equal(clamped.side, 512);
assert.equal(clamped.fps, 1);
assert.equal(clamped.quality, 100);

const preset = api.normalizeEditRequest({ preset: 'compact' });
assert.equal(preset.side, 384);
assert.equal(preset.fps, 10);
assert.equal(preset.quality, 50);

const override = api.normalizeEditRequest({ cropX: 0.25, cropY: 0.75, zoom: 1.5, volume: 0.5 });
assert.equal(override.cropX, 0.25);
assert.equal(override.cropY, 0.75);
assert.equal(override.zoom, 1.5);
assert.equal(override.volume, 0.5);

assert.equal(api.fmtTime(0), '0:00.0');
assert.equal(api.fmtTime(65.25), '1:05.3');
assert.equal(api.clamp(Number.NaN, 1, 4), 1);
assert.equal(api.clamp(10, 1, 4), 4);

console.log('sound sticker script: all format tests passed');