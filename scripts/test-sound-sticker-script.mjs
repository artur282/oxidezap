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

console.log('sound sticker script: all format tests passed');