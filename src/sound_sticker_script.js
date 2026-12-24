// Sound stickers for OxideZap.
//
// Injected into the WhatsApp Web page. It converts a video, GIF or image plus
// an audio track into the two media objects WhatsApp uses for a sound sticker
// (an animated WebP and an Ogg/Opus file), then sends them through WhatsApp
// Web's own media pipeline. Nothing is uploaded anywhere except WhatsApp.
//
// Protocol notes: the WebP carries a TIFF/EXIF tag 0x5741 with a JSON object
// containing "sound-sha256"; the audio itself travels as a separate encrypted
// upload referenced by the nested audioMessage inside stickerMessage.

(() => {
  if (window.top !== window.self || location.hostname !== 'web.whatsapp.com') return;
  const API = (window.__oxidezapSoundSticker = window.__oxidezapSoundSticker || {});
  const encoder = new TextEncoder();
  const SAMPLE_RATE = 48000;
  const MAX_STICKER_BYTES = 950000;
  const MAX_AUDIO_BYTES = 1000000;
  const MAX_DURATION = 120;
  const MAX_FRAMES = 900;

  // Candidates tried in order until the animated WebP fits in the sticker
  // budget: the requested preset first, then progressively smaller side,
  // frame rate and quality down to the lowest quality this editor emits.
  const QUALITY_LADDER = [
    [512, 15, 78],
    [512, 12, 62],
    [448, 12, 56],
    [384, 10, 55],
    [384, 10, 45],
    [320, 10, 45],
    [256, 10, 45],
    [256, 8, 40],
    [192, 8, 38],
    [192, 6, 30],
    [160, 6, 26],
    [128, 6, 22],
    [128, 4, 15],
    [128, 3, 10],
  ];

  const PRESETS = {
    high: { label: 'High', side: 512, fps: 15, quality: 78 },
    balanced: { label: 'Balanced', side: 512, fps: 12, quality: 62 },
    compact: { label: 'Compact', side: 384, fps: 10, quality: 50 },
  };

  const clamp = (value, low, high) => {
    const number = Number(value);
    if (!Number.isFinite(number)) return low;
    return Math.min(high, Math.max(low, number));
  };

  const fmtTime = (seconds) => {
    const safe = Math.max(0, Number(seconds) || 0);
    const minutes = Math.floor(safe / 60);
    const rest = safe - minutes * 60;
    return minutes + ':' + rest.toFixed(1).padStart(4, '0');
  };

  // Square crop shared by the editor preview and the ffmpeg filter. zoom 1
  // uses the largest square; zoom 2 halves it. cropX/cropY choose where the
  // square sits inside the free space (0 = left/top, 1 = right/bottom).
  const cropGeometry = (width, height, zoom, cropX, cropY) => {
    const w = Math.max(0, Number(width) || 0);
    const h = Math.max(0, Number(height) || 0);
    const size = Math.min(w, h) / clamp(zoom, 1, 4);
    return {
      x: (w - size) * clamp(cropX, 0, 1),
      y: (h - size) * clamp(cropY, 0, 1),
      size,
    };
  };

  // Keeps the whole source visible inside the square sticker; the remaining
  // space is filled with black bars. Used when the user does not crop.
  const fitGeometry = (width, height, side) => {
    const w = Math.max(0, Number(width) || 0);
    const h = Math.max(0, Number(height) || 0);
    const box = Math.max(1, Number(side) || 1);
    if (w <= 0 || h <= 0) return { x: 0, y: 0, width: 0, height: 0 };
    const scale = Math.min(box / w, box / h);
    const drawWidth = w * scale;
    const drawHeight = h * scale;
    return {
      x: (box - drawWidth) / 2,
      y: (box - drawHeight) / 2,
      width: drawWidth,
      height: drawHeight,
    };
  };

  const valueInRange = (value, fallback, low, high) => {
    const number = Number(value);
    if (value === undefined || value === null || value === '' || !Number.isFinite(number)) return fallback;
    return Math.min(high, Math.max(low, number));
  };

  const qualityCandidates = (edit) => {
    const source = edit || {};
    const base = {
      side: Math.round(valueInRange(source.side, PRESETS.balanced.side, 128, 512)),
      fps: Math.round(valueInRange(source.fps, PRESETS.balanced.fps, 1, 30)),
      quality: Math.round(valueInRange(source.quality, PRESETS.balanced.quality, 1, 100)),
    };
    const candidates = [base];
    for (const [side, fps, quality] of QUALITY_LADDER) {
      if (side > base.side || fps > base.fps || quality > base.quality) continue;
      if (side === base.side && fps === base.fps && quality === base.quality) continue;
      if (candidates.some((c) => c.side === side && c.fps === fps && c.quality === quality)) continue;
      candidates.push({ side, fps, quality });
    }
    return candidates;
  };

  const normalizeEditRequest = (request) => {
    const input = request || {};
    const preset = PRESETS[input.preset] || PRESETS.balanced;
    const crop = input.crop || {};
    const fitSource = input.fit !== undefined ? input.fit : crop.fit;
    return {
      start: valueInRange(input.start, 0, 0, 3600),
      duration: valueInRange(input.duration, 10, 0.3, MAX_DURATION),
      cropX: valueInRange(input.cropX !== undefined ? input.cropX : crop.x, 0.5, 0, 1),
      cropY: valueInRange(input.cropY !== undefined ? input.cropY : crop.y, 0.5, 0, 1),
      zoom: valueInRange(input.zoom !== undefined ? input.zoom : crop.zoom, 1, 1, 4),
      fit: fitSource === undefined ? true : Boolean(fitSource),
      audioStart: valueInRange(input.audioStart, 0, 0, 3600),
      volume: valueInRange(input.volume, 1, 0, 2),
      mute: Boolean(input.mute),
      side: Math.round(valueInRange(input.side !== undefined ? input.side : preset.side, preset.side, 128, 512)),
      fps: Math.round(valueInRange(input.fps !== undefined ? input.fps : preset.fps, preset.fps, 1, 30)),
      quality: Math.round(valueInRange(input.quality !== undefined ? input.quality : preset.quality, preset.quality, 1, 100)),
    };
  };

  const postHandler = (name, payload) => {
    const text = JSON.stringify(payload);
    try {
      const handlers = window.webkit && window.webkit.messageHandlers;
      if (handlers && handlers[name]) {
        handlers[name].postMessage(text);
        return true;
      }
    } catch (_error) { /* fall through to the IPC bridge */ }
    try {
      if (window.ipc) {
        window.ipc.postMessage(JSON.stringify({ handler: name, message: text }));
        return true;
      }
    } catch (_error) { /* no host during standalone tests */ }
    return false;
  };

  const hasRustStickerHost = () => {
    const handlers = window.webkit && window.webkit.messageHandlers;
    if (handlers && handlers.oxidezapSoundSticker) return true;
    return Boolean(window.__oxidezapHost && window.__oxidezapHost.rustSticker && window.ipc);
  };

  const report = (level, event, data) => {
    postHandler('oxidezapSoundSticker', { kind: 'report', level, event, data: data || null });
    if (typeof API.onStatus === 'function') API.onStatus(level, event, data);
  };

  const concat = (parts) => {
    let length = 0;
    for (const part of parts) length += part.length;
    const result = new Uint8Array(length);
    let offset = 0;
    for (const part of parts) {
      result.set(part, offset);
      offset += part.length;
    }
    return result;
  };

  const chunk = (type, data) => {
    const out = new Uint8Array(8 + data.length + (data.length & 1));
    out.set(encoder.encode(type), 0);
    new DataView(out.buffer).setUint32(4, data.length, true);
    out.set(data, 8);
    return out;
  };

  const writeU24 = (bytes, offset, value) => {
    bytes[offset] = value & 0xff;
    bytes[offset + 1] = (value >>> 8) & 0xff;
    bytes[offset + 2] = (value >>> 16) & 0xff;
  };

  const riff = (body) => concat([
    encoder.encode('RIFF'),
    (() => {
      const size = new Uint8Array(4);
      new DataView(size.buffer).setUint32(0, 4 + body.length, true);
      return size;
    })(),
    encoder.encode('WEBP'),
    body,
  ]);

  const webpChunks = (bytes) => {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const tag = (at) => String.fromCharCode(bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]);
    if (tag(0) !== 'RIFF' || tag(8) !== 'WEBP') throw new Error('Not a WebP file');
    const chunks = [];
    let at = 12;
    while (at + 8 <= bytes.length) {
      const size = view.getUint32(at + 4, true);
      if (at + 8 + size > bytes.length) break;
      chunks.push({ type: tag(at), data: bytes.subarray(at + 8, at + 8 + size) });
      at += 8 + size + (size & 1);
    }
    return chunks;
  };

  const bytesToBase64 = (value) => {
    if (typeof value === 'string') return value;
    const bytes = ArrayBuffer.isView(value)
      ? new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
      : new Uint8Array(value);
    let binary = '';
    for (let index = 0; index < bytes.length; index += 4096) {
      binary += String.fromCharCode.apply(null, bytes.subarray(index, index + 4096));
    }
    return btoa(binary);
  };

  const sha256Base64 = async (bytes) => {
    const digest = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
    return bytesToBase64(digest);
  };

  // WhatsApp reads a single TIFF tag holding the sticker metadata.
  const exifFor = (metadata) => {
    const json = encoder.encode(JSON.stringify(metadata));
    const out = new Uint8Array(26 + json.length);
    const view = new DataView(out.buffer);
    out.set([0x4d, 0x4d, 0x00, 0x2a], 0);
    view.setUint32(4, 8);
    view.setUint16(8, 1);
    view.setUint16(10, 0x5741);
    view.setUint16(12, 7);
    view.setUint32(14, json.length);
    view.setUint32(18, 26);
    view.setUint32(22, 0);
    out.set(json, 26);
    return out;
  };

  const packIdFor = async (name, author) => {
    if (!name && !author) return crypto.randomUUID();
    const seed = encoder.encode('oxidezap|' + name + '|' + author);
    const digest = new Uint8Array(await crypto.subtle.digest('SHA-256', seed));
    const hex = Array.from(digest.subarray(0, 16), (byte) => byte.toString(16).padStart(2, '0')).join('');
    return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20, 32)].join('-');
  };

  const buildAnimatedWebp = (frames, side, exif) => {
    const hasAlpha = frames.some((frame) => frame.alpha);
    const flags = 0x02 | (hasAlpha ? 0x10 : 0) | (exif ? 0x08 : 0);
    const vp8x = new Uint8Array(10);
    vp8x[0] = flags;
    writeU24(vp8x, 4, side - 1);
    writeU24(vp8x, 7, side - 1);
    const parts = [chunk('VP8X', vp8x), chunk('ANIM', new Uint8Array(6))];
    for (const frame of frames) {
      const header = new Uint8Array(16);
      writeU24(header, 0, 0);
      writeU24(header, 3, 0);
      writeU24(header, 6, side - 1);
      writeU24(header, 9, side - 1);
      writeU24(header, 12, Math.max(1, Math.min(0xffffff, frame.durationMs)));
      header[15] = 0x02;
      parts.push(chunk('ANMF', concat([header, frame.payload])));
    }
    if (exif) parts.push(chunk('EXIF', exif));
    return riff(concat(parts));
  };

  const sourceSize = (source) => ({
    width: source.videoWidth || source.displayWidth || source.naturalWidth || source.width || 0,
    height: source.videoHeight || source.displayHeight || source.naturalHeight || source.height || 0,
  });

  const drawCropped = (context, source, canvas, crop) => {
    const size = sourceSize(source);
    context.clearRect(0, 0, canvas.width, canvas.height);
    if (size.width <= 0 || size.height <= 0) return false;
    if (crop && crop.fit) {
      context.fillStyle = '#000';
      context.fillRect(0, 0, canvas.width, canvas.height);
      const fitted = fitGeometry(size.width, size.height, canvas.width);
      context.drawImage(source, 0, 0, size.width, size.height,
        fitted.x, fitted.y, fitted.width, fitted.height);
      return true;
    }
    const rect = crop
      ? cropGeometry(size.width, size.height, crop.zoom, crop.x, crop.y)
      : { x: 0, y: 0, size: Math.min(size.width, size.height) };
    context.drawImage(source, rect.x, rect.y, rect.size, rect.size, 0, 0, canvas.width, canvas.height);
    return true;
  };

  const encodeFrame = async (source, canvas, context, quality, crop) => {
    if (!drawCropped(context, source, canvas, crop)) throw new Error('Cannot read the visual frame');
    const blob = await canvas.convertToBlob({ type: 'image/webp', quality });
    if (blob.type !== 'image/webp') throw new Error('WebKit cannot encode WebP');
    const payload = webpChunks(new Uint8Array(await blob.arrayBuffer()))
      .filter((part) => part.type === 'ALPH' || part.type === 'VP8 ' || part.type === 'VP8L')
      .map((part) => chunk(part.type, part.data));
    if (!payload.some((part) => part.type === 'VP8 ' || part.type === 'VP8L')) {
      throw new Error('Encoded WebP has no image data');
    }
    return { payload: concat(payload), alpha: payload.some((part) => part.type === 'ALPH' || part.type === 'VP8L') };
  };

  const seekVideo = (video, time) => new Promise((resolve, reject) => {
    if (Math.abs(video.currentTime - time) < 0.001 && video.readyState >= 2) return resolve();
    const timeout = setTimeout(() => {
      video.removeEventListener('seeked', done);
      reject(new Error('Video seek timed out'));
    }, 8000);
    const done = () => { clearTimeout(timeout); resolve(); };
    video.addEventListener('seeked', done, { once: true });
    video.currentTime = time;
  });

  const loadVideo = (blob) => new Promise((resolve, reject) => {
    const video = document.createElement('video');
    video.muted = true;
    video.preload = 'auto';
    const url = URL.createObjectURL(blob);
    video.onloadeddata = () => resolve({ video, url });
    video.onerror = () => { URL.revokeObjectURL(url); reject(new Error('Cannot read this video')); };
    video.src = url;
  });

  const createFrameEncoder = async (side, fps) => {
    if (typeof VideoEncoder === 'undefined') return null;
    const candidates = [
      { codec: 'vp8', width: side, height: side, bitrate: 250000, framerate: fps, latencyMode: 'quality' },
      { codec: 'vp8', width: side, height: side, bitrate: 250000, framerate: fps },
    ];
    const outputs = [];
    let failure = null;
    let encoder = null;
    let config = null;
    for (const candidate of candidates) {
      try {
        const support = await VideoEncoder.isConfigSupported(candidate);
        if (!support.supported) continue;
        const attempt = new VideoEncoder({
          output: (encoded) => {
            const bytes = new Uint8Array(encoded.byteLength);
            encoded.copyTo(bytes);
            outputs.push(bytes);
            encoded.close();
          },
          error: (error) => {
            failure = error;
            report('error', 'frame-encoder-error', { message: String(error && error.message || error) });
          },
        });
        attempt.configure(candidate);
        encoder = attempt;
        config = candidate;
        break;
      } catch (error) {
        report('warn', 'frame-encoder-config', { message: String(error && error.message || error) });
      }
    }
    report('info', 'frame-encoder', { configured: !!encoder, config });
    if (!config) return null;
    let index = 0;
    return {
      async encode(source) {
        const frame = new VideoFrame(source, { timestamp: Math.round(index * 1e6 / fps) });
        index += 1;
        encoder.encode(frame, { keyFrame: true });
        frame.close();
        if (failure) throw failure;
      },
      async finish() {
        await encoder.flush();
        encoder.close();
        if (failure) throw failure;
        return outputs.map((bytes) => ({ payload: chunk('VP8 ', bytes), alpha: false }));
      },
    };
  };

  const captureFrames = async (blob, mime, options, onProgress) => {
    const durationMs = Math.max(300, Math.round(options.duration * 1000));
    const count = Math.min(MAX_FRAMES, Math.max(1, Math.round(options.duration * options.fps)));
    const stepMs = durationMs / count;
    const encoder = await createFrameEncoder(options.side, options.fps);
    const canvas = new OffscreenCanvas(options.side, options.side);
    const context = canvas.getContext('2d');
    const frames = [];
    const durations = [];

    const addFrame = async (source) => {
      if (encoder) {
        if (!drawCropped(context, source, canvas, options.crop)) throw new Error('Cannot read the visual frame');
        await encoder.encode(canvas);
        durations.push(Math.round(stepMs));
      } else {
        frames.push({ ...await encodeFrame(source, canvas, context, options.quality, options.crop), durationMs: Math.round(stepMs) });
      }
    };
    const finish = () => {
      if (!encoder) return frames;
      return encoder.finish().then((encoded) => encoded.map((frame, index) => ({
        ...frame, durationMs: index === encoded.length - 1
          ? Math.max(1, durationMs - Math.round(stepMs) * (encoded.length - 1))
          : Math.round(stepMs),
      })));
    };

    if (mime.startsWith('video/')) {
      const loaded = await loadVideo(blob);
      try {
        const video = loaded.video;
        const start = Math.max(0, options.start || 0);
        for (let index = 0; index < count; index += 1) {
          await seekVideo(video, Math.min(start + (index + 0.5) * stepMs / 1000,
            Math.max(0, video.duration - 0.001)));
          await addFrame(video);
          if (onProgress && index % 10 === 0) onProgress(index + 1, count);
        }
      } finally {
        URL.revokeObjectURL(loaded.url);
      }
      return finish();
    }

    if (typeof ImageDecoder !== 'undefined') {
      const types = [mime, 'image/gif', 'image/webp', 'image/png'];
      let decoder = null;
      for (const type of types) {
        try {
          if (await ImageDecoder.isTypeSupported(type)) {
            decoder = new ImageDecoder({ data: await blob.arrayBuffer(), type });
            break;
          }
        } catch (_error) { /* try the next type */ }
      }
      if (decoder) {
        let exhausted = false;
        let lastEncoded = null;
        try {
          for (let index = 0; index < count; index += 1) {
            if (!exhausted) {
              try {
                const frame = await decoder.decode();
                if (encoder) {
                  if (!drawCropped(context, frame.image, canvas, options.crop)) throw new Error('Cannot read the visual frame');
                  await encoder.encode(canvas);
                  durations.push(Math.round(stepMs));
                } else {
                  lastEncoded = await encodeFrame(frame.image, canvas, context, options.quality, options.crop);
                  frames.push({ ...lastEncoded, durationMs: Math.round(stepMs) });
                }
                frame.image.close();
              } catch (_error) {
                exhausted = true;
              }
            }
            if (!encoder && lastEncoded) frames.push({ ...lastEncoded, durationMs: Math.round(stepMs) });
            if (onProgress && index % 10 === 0) onProgress(index + 1, count);
          }
        } finally {
          decoder.close();
        }
        if (encoder || frames.length) return finish();
      }
    }

    const bitmap = await createImageBitmap(blob);
    if (encoder) {
      if (!drawCropped(context, bitmap, canvas, options.crop)) throw new Error('Cannot read the visual frame');
      await encoder.encode(canvas);
      durations.push(durationMs);
    } else {
      frames.push({ ...await encodeFrame(bitmap, canvas, context, options.quality, options.crop), durationMs });
    }
    bitmap.close();
    return finish();
  };

  const decodeAudio = async (blob, sampleRate, channels) => {
    const context = new OfflineAudioContext(channels, 1, sampleRate);
    let buffer;
    try {
      buffer = await context.decodeAudioData(await blob.arrayBuffer());
    } catch (error) {
      throw new Error('Cannot decode this audio track: ' + error.message);
    }
    if (channels === 1 && buffer.sampleRate === sampleRate && buffer.numberOfChannels === 1) return buffer;
    const resampled = new OfflineAudioContext(1, Math.ceil(buffer.duration * sampleRate), sampleRate);
    const source = resampled.createBufferSource();
    source.buffer = buffer;
    source.connect(resampled.destination);
    source.start();
    return resampled.startRendering();
  };

  // Applies audio start offset, volume and trim to a decoded mono buffer for
  // the browser-only fallback path. Returns an AudioBuffer of `seconds`.
  const editAudioBuffer = (buffer, edit, seconds) => {
    const context = new OfflineAudioContext(1, 1, SAMPLE_RATE);
    const length = Math.max(1, Math.round(clamp(seconds, 0.3, MAX_DURATION) * SAMPLE_RATE));
    const output = context.createBuffer(1, length, SAMPLE_RATE);
    const channel = output.getChannelData(0);
    if (!edit.mute && buffer) {
      const input = buffer.getChannelData(0);
      const offset = Math.round(clamp(edit.audioStart, 0, 3600) * SAMPLE_RATE);
      const gain = clamp(edit.volume, 0, 2);
      for (let index = 0; index < length; index += 1) {
        const sourceIndex = offset + index;
        if (sourceIndex >= input.length) break;
        channel[index] = Math.min(1, Math.max(-1, input[sourceIndex] * gain));
      }
    }
    return output;
  };

  const CRC_TABLE = (() => {
    const table = new Uint32Array(256);
    for (let index = 0; index < 256; index += 1) {
      let value = index << 24;
      for (let bit = 0; bit < 8; bit += 1) {
        value = value & 0x80000000 ? (value << 1) ^ 0x04c11db7 : value << 1;
      }
      table[index] = value >>> 0;
    }
    return table;
  })();

  const oggCrc = (bytes) => {
    let crc = 0;
    for (let index = 0; index < bytes.length; index += 1) {
      crc = ((crc << 8) ^ CRC_TABLE[((crc >>> 24) ^ bytes[index]) & 0xff]) >>> 0;
    }
    return crc >>> 0;
  };

  const oggPage = (headerType, granule, serial, sequence, packets) => {
    const lacing = [];
    for (const packet of packets) {
      let remaining = packet.length;
      while (remaining >= 255) { lacing.push(255); remaining -= 255; }
      lacing.push(remaining);
    }
    if (lacing.length > 255) throw new Error('Ogg packet too large');
    const bodyLength = packets.reduce((sum, packet) => sum + packet.length, 0);
    const page = new Uint8Array(27 + lacing.length + bodyLength);
    const view = new DataView(page.buffer);
    page.set(encoder.encode('OggS'), 0);
    page[5] = headerType;
    view.setBigInt64(6, BigInt(granule), true);
    view.setUint32(14, serial, true);
    view.setUint32(18, sequence, true);
    page[26] = lacing.length;
    page.set(lacing, 27);
    let offset = 27 + lacing.length;
    for (const packet of packets) { page.set(packet, offset); offset += packet.length; }
    view.setUint32(22, oggCrc(page), true);
    return page;
  };

  const oggOpus = (packets, preSkip, samples) => {
    const serial = (Math.random() * 0xffffffff) >>> 0;
    const head = new Uint8Array(19);
    head.set(encoder.encode('OpusHead'), 0);
    head[8] = 1;
    head[9] = 1;
    new DataView(head.buffer).setUint16(10, preSkip, true);
    new DataView(head.buffer).setUint32(12, SAMPLE_RATE, true);
    const vendor = encoder.encode('OxideZap');
    const tags = new Uint8Array(12 + vendor.length);
    tags.set(encoder.encode('OpusTags'), 0);
    new DataView(tags.buffer).setUint32(8, vendor.length, true);
    tags.set(vendor, 12);
    const pages = [oggPage(2, 0, serial, 0, [head]), oggPage(0, 0, serial, 1, [tags])];
    const finalGranule = preSkip + samples;
    let sequence = 2;
    for (let index = 0; index < packets.length; index += 50) {
      const group = packets.slice(index, index + 50);
      const last = index + 50 >= packets.length;
      const granule = last ? finalGranule : Math.min(finalGranule, preSkip + (index + group.length) * 960);
      pages.push(oggPage(last ? 4 : 0, granule, serial, sequence, group));
      sequence += 1;
    }
    return concat(pages);
  };

  const encodeOpus = async (buffer) => {
    if (typeof AudioEncoder === 'undefined') throw new Error('WebCodecs AudioEncoder is unavailable');
    const candidates = [
      { codec: 'opus', sampleRate: SAMPLE_RATE, numberOfChannels: 1, bitrate: 32000,
        bitrateMode: 'variable', opus: { frameDuration: 20000 } },
      { codec: 'opus', sampleRate: SAMPLE_RATE, numberOfChannels: 1, bitrate: 32000 },
    ];
    let config = null;
    for (const candidate of candidates) {
      try {
        if ((await AudioEncoder.isConfigSupported(candidate)).supported) { config = candidate; break; }
      } catch (_error) { /* try the next configuration */ }
    }
    if (!config) throw new Error('Opus encoding is unavailable');
    const packets = [];
    let description = null;
    let failure = null;
    const audioEncoder = new AudioEncoder({
      output: (chunk, metadata) => {
        const bytes = new Uint8Array(chunk.byteLength);
        chunk.copyTo(bytes);
        packets.push(bytes);
        const header = metadata && metadata.decoderConfig && metadata.decoderConfig.description;
        if (header && !description) description = new Uint8Array(header);
      },
      error: (error) => { failure = error; },
    });
    audioEncoder.configure(config);
    const data = buffer.getChannelData(0);
    const BLOCK = 960;
    for (let offset = 0; offset < data.length; offset += BLOCK) {
      const sampleCount = Math.min(BLOCK, data.length - offset);
      const audioData = new AudioData({
        format: 'f32-planar', sampleRate: SAMPLE_RATE, numberOfFrames: sampleCount,
        numberOfChannels: 1, timestamp: Math.round((offset / SAMPLE_RATE) * 1e6),
        data: new Float32Array(data.subarray(offset, offset + sampleCount)),
      });
      audioEncoder.encode(audioData);
      audioData.close();
    }
    await audioEncoder.flush();
    audioEncoder.close();
    if (failure) throw failure;
    let preSkip = 312;
    if (description && description.length >= 12) {
      const marker = String.fromCharCode.apply(null, description.subarray(0, 8));
      if (marker === 'OpusHead') preSkip = description[10] | (description[11] << 8);
    }
    return oggOpus(packets, preSkip, data.length);
  };

  const waModule = (name) => {
    if (typeof window.importNamespace === 'function') {
      try {
        const module = window.importNamespace(name);
        if (module) return module;
      } catch (_error) { /* fall through to require */ }
    }
    return window.require(name);
  };

  const waDefault = (name) => {
    const module = waModule(name);
    return module && module.default !== undefined ? module.default : module;
  };

  const waitForWhatsApp = async () => {
    const deadline = Date.now() + 180000;
    while (Date.now() < deadline) {
      try {
        if (typeof window.require === 'function' && waModule('WAWebChatCollection')) return;
      } catch (_error) { /* still loading */ }
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
    throw new Error('WhatsApp Web did not finish loading');
  };

  const enableSoundStickers = () => {
    const props = [
      'sound_stickers_consumption_enabled',
      'sound_stickers_creation_enabled',
      'sound_stickers_audio_playing_enabled',
      'sound_stickers_channels_send_enabled',
    ];
    let enabled = false;
    try {
      const ab = waModule('WAWebABProps');
      const original = ab.getABPropConfigValue;
      if (!original.__oxidezap) {
        const patched = function (name) {
          if (props.includes(name)) return true;
          return original.apply(this, arguments);
        };
        patched.__oxidezap = true;
        ab.getABPropConfigValue = patched;
      }
      enabled = true;
    } catch (_error) { /* gating module may not be loaded yet */ }
    try {
      const gating = waModule('WAWebSoundStickerGating');
      gating.isSoundStickerConsumptionEnabled = () => true;
      gating.isSoundStickerCreationEnabled = () => true;
      gating.isSoundStickerPlaybackEnabled = () => true;
      enabled = true;
    } catch (_error) { /* gating module may not be loaded yet */ }
    return enabled;
  };

  const uploadAudio = async (ogg, seconds, mime) => {
    const mediaTypes = waModule('WAWebMmsMediaTypes').MEDIA_TYPES;
    let origin = 1;
    try { origin = waDefault('WAWebMediaGetUploadOriginForChat')(waModule('WAWebChatCollection').ChatCollection.getActive()); }
    catch (_error) { /* default origin */ }
    const params = {
      blob: new Blob([ogg], { type: mime }),
      type: mediaTypes.AUDIO,
      signal: new AbortController().signal,
      uploadQpl: new Proxy({}, { get: () => () => undefined }),
      uploadOrigin: origin,
      userUploadAttemptCount: 0,
      forwardedFromWeb: false,
      isViewOnce: false,
      isHdPhoto: false,
    };
    let result;
    try {
      const metrics = waDefault('WAWebCreateMediaUploadMetrics')(params);
      result = await waDefault('WAWebUploadManagerMainThread').encryptAndUpload(params, metrics);
    } catch (_error) {
      result = await waDefault('WAWebUploadManager').encryptAndUpload(params);
    }
    const stickerAudio = {
      deprecatedMms3Url: result.url || undefined,
      directPath: result.directPath,
      mediaKey: bytesToBase64(result.mediaKey),
      mediaKeyTimestamp: result.mediaKeyTimestamp,
      filehash: await sha256Base64(ogg),
      encFilehash: bytesToBase64(result.encFilehash),
      size: ogg.length,
      mimetype: mime,
      duration: seconds,
    };
    const probe = document.createElement('audio');
    report('info', 'audio-support', {
      ogg: probe.canPlayType('audio/ogg; codecs=opus'),
      m4a: probe.canPlayType('audio/mp4; codecs=mp4a.40.2'),
    });
    let complete = 'unavailable';
    try {
      complete = waModule('WAWebSoundStickerUtils').isCompleteStickerAudio(stickerAudio);
      report('info', 'audio-valid', { complete });
      if (complete !== true) throw new Error('WhatsApp rejected the audio attachment');
    } catch (error) {
      if (error.message === 'WhatsApp rejected the audio attachment') throw error;
      report('warn', 'audio-valid', { message: String(error) });
    }
    return stickerAudio;
  };

  const sendSticker = async (webp, stickerAudio, metadata) => {
    const chat = waModule('WAWebChatCollection').ChatCollection.getActive();
    if (!chat) throw new Error('Open a chat before creating a sound sticker');
    const opaque = await waDefault('WAWebMediaOpaqueData').createFromData(
      new Blob([webp], { type: 'image/webp' }), 'image/webp'
    );
    const prep = new (waDefault('WAWebMediaPrep'))('sticker', Promise.resolve({
      type: 'sticker', mediaBlob: opaque, mimetype: 'image/webp', size: webp.length,
      fullWidth: metadata.side, fullHeight: metadata.side, isAnimated: true,
      emojis: metadata.emojis || ['🔊'],
    }));
    const result = await prep.sendToChat({ chat, options: { stickerAudio } });
    const ok = waModule('WAWebSendMsgResultAction').SendMsgResult.OK;
    if (result && result.messageSendResult !== ok) throw new Error('WhatsApp rejected the sticker');
    const msg = result && result.msg;
    report('info', 'message-audio', {
      hasStickerAudio: !!(msg && (msg.stickerAudio || (msg.attributes && msg.attributes.stickerAudio))),
    });
    return result;
  };

  // Exposed for the Node-based format tests; not used by the page itself.
  API._internals = {
    buildAnimatedWebp, exifFor, oggOpus, oggPage, oggCrc, bytesToBase64,
    concat, chunk, webpChunks, riff, clamp, cropGeometry, fitGeometry,
    qualityCandidates, normalizeEditRequest, fmtTime, PRESETS, MAX_DURATION,
    MAX_FRAMES,
  };

  API.capabilities = () => ({
    offscreenCanvas: typeof OffscreenCanvas !== 'undefined',
    audioEncoder: typeof AudioEncoder !== 'undefined',
    imageDecoder: typeof ImageDecoder !== 'undefined',
    videoEncoder: typeof VideoEncoder !== 'undefined',
    opus: typeof AudioEncoder !== 'undefined',
    webkit: !!window.webkit,
  });

  const stickerMetadata = async (pack, author, soundSha) => {
    const metadata = {
      'sticker-pack-id': await packIdFor(pack || '', author || ''),
      'emojis': ['🔊'],
      'sound-sha256': soundSha,
    };
    if (pack) metadata['sticker-pack-name'] = pack;
    if (author) metadata['sticker-pack-publisher'] = author;
    return metadata;
  };

  const base64ToBytes = (value) => {
    const binary = atob(value);
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index);
    return bytes;
  };

  const pendingConversions = new Map();
  API._deliverConversion = (result) => {
    const resolve = pendingConversions.get(result && result.id);
    if (!resolve) return;
    pendingConversions.delete(result.id);
    resolve(result);
  };

  const postToHost = (payload) => {
    postHandler('oxidezapSoundSticker', payload);
  };

  const convertViaRust = async (request, seconds, edit) => {
    const id = crypto.randomUUID();
    const result = new Promise((resolve, reject) => {
      pendingConversions.set(id, resolve);
      setTimeout(() => {
        if (pendingConversions.delete(id)) reject(new Error('Media conversion timed out'));
      }, 120000);
    });
    postToHost({
      kind: 'convert-begin',
      id,
      visualName: request.visualName || 'visual',
      visualMime: request.visual.type || 'application/octet-stream',
      audioName: request.audioName || null,
      audioMime: request.audio ? request.audio.type : null,
      seconds,
      pack: request.pack || '',
      author: request.author || '',
      start: edit.start,
      cropX: edit.cropX,
      cropY: edit.cropY,
      zoom: edit.zoom,
      audioStart: edit.audioStart,
      volume: edit.volume,
      mute: edit.mute,
      side: edit.side,
      fps: edit.fps,
      quality: edit.quality,
      fit: edit.fit,
    });
    const sendBytes = async (field, blob) => {
      const encoded = bytesToBase64(new Uint8Array(await blob.arrayBuffer()));
      for (let offset = 0; offset < encoded.length; offset += 65536) {
        postToHost({ kind: 'convert-chunk', id, field, data: encoded.slice(offset, offset + 65536) });
      }
    };
    await sendBytes('visual', request.visual);
    if (request.audio) await sendBytes('audio', request.audio);
    postToHost({ kind: 'convert-end', id });
    const converted = await result;
    if (converted.error) throw new Error(converted.error);
    return converted;
  };

  const prepareWebp = async (webpBytes, oggBytes, pack, author) => {
    const soundSha = await sha256Base64(oggBytes);
    const parts = webpChunks(webpBytes).filter((part) => part.type !== 'EXIF');
    const vp8x = parts.find((part) => part.type === 'VP8X');
    if (vp8x) {
      const data = new Uint8Array(vp8x.data);
      data[0] |= 0x08;
      vp8x.data = data;
    }
    const metadata = await stickerMetadata(pack, author, soundSha);
    const webp = riff(concat(parts.map((part) => chunk(part.type, part.data))
      .concat([chunk('EXIF', exifFor(metadata))])));
    return { webp, ogg: oggBytes };
  };

  const sendPrepared = async (webp, ogg, seconds, mime, pack, author) => {
    await waitForWhatsApp();
    const gating = enableSoundStickers();
    report('info', 'gating', { enabled: gating });
    const stickerAudio = await uploadAudio(ogg, seconds, mime);
    await sendSticker(webp, stickerAudio, { side: 512 });
    report('info', 'sent', {
      stickerBytes: webp.length, audioBytes: ogg.length, seconds,
    });
    return { ok: true, stickerBytes: webp.length, audioBytes: ogg.length, seconds };
  };

  API.run = async (request) => {
    try {
      const edit = normalizeEditRequest(request);
      const visualBlob = request.visual;
      if (!(visualBlob instanceof Blob)) throw new Error('A visual file is required');
      report('info', 'start', { bytes: visualBlob.size });
      const seconds = edit.duration;
      const direct = /\.webp$/i.test(request.visualName || '')
        && /\.(ogg|opus)$/i.test(request.audioName || '');
      let webpBytes;
      let oggBytes;
      let audioMime = 'audio/ogg; codecs=opus';
      const audioSeconds = seconds;
      if (direct) {
        webpBytes = new Uint8Array(await visualBlob.arrayBuffer());
        oggBytes = new Uint8Array(await (request.audio || visualBlob).arrayBuffer());
        audioMime = /\.(m4a|mp4|aac)$/i.test(request.audioName || '')
          ? 'audio/m4a' : 'audio/ogg; codecs=opus';
      } else if (hasRustStickerHost()) {
        const converted = await convertViaRust(request, seconds, edit);
        webpBytes = base64ToBytes(converted.webp);
        oggBytes = base64ToBytes(converted.ogg);
        audioMime = converted.mime || audioMime;
      } else {
        let audioBuffer = null;
        try {
          audioBuffer = await decodeAudio(request.audio || visualBlob, SAMPLE_RATE, 1);
        } catch (error) {
          if (request.audio) throw error;
          report('warn', 'audio-decode', { message: String(error && error.message || error) });
          audioBuffer = null;
        }
        const edited = editAudioBuffer(audioBuffer, edit, seconds);
        oggBytes = await encodeOpus(edited);
        const candidates = qualityCandidates(edit);
        for (const candidate of candidates) {
          const frames = await captureFrames(visualBlob, visualBlob.type, {
            side: candidate.side, fps: candidate.fps, quality: candidate.quality / 100,
            start: edit.start, duration: seconds,
            crop: { fit: edit.fit, zoom: edit.zoom, x: edit.cropX, y: edit.cropY },
          }, (done, total) => report('info', 'frames', { done, total }));
          if (!frames.length) throw new Error('No frames could be extracted');
          const metadata = await stickerMetadata(request.pack, request.author,
            await sha256Base64(oggBytes));
          webpBytes = buildAnimatedWebp(frames, candidate.side, exifFor(metadata));
          if (webpBytes.length <= MAX_STICKER_BYTES) break;
          webpBytes = null;
        }
        if (!webpBytes) {
          throw new Error('The animation does not fit in 1 MB even at the lowest quality. Try a shorter duration.');
        }
      }
      if (oggBytes.length > MAX_AUDIO_BYTES) throw new Error('The audio is too large for a sound sticker');
      const prepared = await prepareWebp(webpBytes, oggBytes, request.pack, request.author);
      return sendPrepared(prepared.webp, prepared.ogg, audioSeconds, audioMime, request.pack, request.author);
    } catch (error) {
      report('error', 'failed', { message: error && error.message ? error.message : String(error) });
      return { ok: false, error: error && error.message ? error.message : String(error) };
    }
  };

  const element = (tag, attributes, ...children) => {
    const node = document.createElement(tag);
    for (const [key, value] of Object.entries(attributes || {})) {
      if (key === 'class') node.className = value;
      else if (key === 'text') node.textContent = value;
      else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
      else node.setAttribute(key, String(value));
    }
    for (const child of children.flat()) {
      if (child == null) continue;
      node.append(child.nodeType ? child : document.createTextNode(String(child)));
    }
    return node;
  };

  const addStyles = () => {
    if (document.getElementById('oxidezap-sound-sticker-style')) return;
    const style = document.createElement('style');
    style.id = 'oxidezap-sound-sticker-style';
    style.textContent = `
      #oxidezap-sound-sticker-button { position: fixed; right: 18px; bottom: 84px; z-index: 2147483000;
        width: 46px; height: 46px; border: 0; border-radius: 50%; background: #6740d6; color: #fff;
        font-size: 22px; cursor: pointer; box-shadow: 0 4px 16px rgba(0,0,0,.3); }
      #oxidezap-sound-sticker-panel { position: fixed; right: 18px; bottom: 140px; z-index: 2147483001;
        width: 380px; max-height: calc(100vh - 168px); overflow: auto; padding: 16px; border-radius: 12px;
        background: #202c33; color: #e9edef; box-shadow: 0 8px 32px rgba(0,0,0,.45);
        font: 13px/1.4 system-ui, sans-serif; box-sizing: border-box; }
      #oxidezap-sound-sticker-panel * { box-sizing: border-box; }
      .oz-title-row { display: flex; align-items: center; justify-content: space-between; margin-bottom: 8px; }
      .oz-title-row strong { font-size: 15px; }
      .oz-close { border: 0; background: transparent; color: #8696a0; font-size: 20px; line-height: 1;
        cursor: pointer; padding: 0 4px; }
      .oz-close:hover { color: #e9edef; }
      .oz-field { margin: 10px 0 0; }
      .oz-label { display: block; margin-bottom: 4px; color: #8696a0; font-size: 12px; }
      #oxidezap-sound-sticker-panel input[type=text], #oxidezap-sound-sticker-panel input[type=number],
      #oxidezap-sound-sticker-panel input[type=file], #oxidezap-sound-sticker-panel select {
        width: 100%; padding: 6px 8px; border: 1px solid #3b4a54; border-radius: 6px;
        background: #111b21; color: #e9edef; font: inherit; }
      #oxidezap-sound-sticker-panel input[type=range] { flex: 1; accent-color: #00a884; min-width: 0; }
      .oz-slider-row { display: flex; align-items: center; gap: 8px; }
      .oz-value { min-width: 58px; text-align: right; color: #8696a0; font-variant-numeric: tabular-nums; font-size: 12px; }
      .oz-preview-host { position: relative; width: 100%; margin-top: 8px; border-radius: 10px;
        overflow: hidden; background: #111b21; border: 1px solid #3b4a54; }
      #oxidezap-preview-canvas { display: block; width: 100%; aspect-ratio: 1 / 1; touch-action: none;
        cursor: grab; background: #111b21; }
      #oxidezap-preview-canvas:active { cursor: grabbing; }
      .oz-preview-hint { position: absolute; inset: 0; display: flex; align-items: center; justify-content: center;
        padding: 24px; text-align: center; color: #8696a0; pointer-events: none; }
      .oz-preview-hint[hidden] { display: none; }
      .oz-preview-badge { position: absolute; left: 8px; bottom: 8px; padding: 2px 7px; border-radius: 10px;
        background: rgba(11,20,26,.75); color: #e9edef; font-size: 11px; font-variant-numeric: tabular-nums;
        pointer-events: none; }
      .oz-hidden-media { position: absolute; width: 1px; height: 1px; opacity: 0; pointer-events: none;
        overflow: hidden; left: 0; top: 0; }
      .oz-row { display: flex; align-items: center; gap: 8px; margin-top: 8px; }
      .oz-row .oz-secondary { flex: 1; }
      .oz-secondary { padding: 6px 10px; border: 1px solid #3b4a54; border-radius: 6px;
        background: transparent; color: #e9edef; cursor: pointer; font: inherit; }
      .oz-secondary:hover { border-color: #8696a0; }
      .oz-secondary:disabled { opacity: .5; cursor: default; }
      .oz-hint { margin-top: 4px; color: #8696a0; font-size: 11px; }
      #oxidezap-sound-sticker-panel button.create { width: 100%; margin-top: 14px; padding: 9px;
        border: 0; border-radius: 18px; background: #00a884; color: #fff; font-weight: 600; cursor: pointer; }
      #oxidezap-sound-sticker-panel button.create:disabled { opacity: .5; cursor: default; }
      #oxidezap-sound-sticker-panel button.clear { flex: 1; padding: 8px 10px;
        border: 1px solid #3b4a54; border-radius: 18px; background: transparent;
        color: #8696a0; cursor: pointer; }
      #oxidezap-sound-sticker-panel button.clear:hover { color: #e9edef; border-color: #8696a0; }
      #oxidezap-sound-sticker-status { margin-top: 10px; min-height: 18px; color: #8696a0; }
      #oxidezap-sound-sticker-status.error { color: #ff6b6b; }
      #oxidezap-sound-sticker-button.in-header { position: static; width: 40px; height: 40px;
        margin: 0 4px; background: transparent; color: currentColor; box-shadow: none; font-size: 20px; }
      #oxidezap-sound-sticker-panel.near-header { top: 78px; bottom: auto; }
    `;
    document.head.append(style);
  };

  const mountUI = () => {
    if (location.hostname !== 'web.whatsapp.com' || document.getElementById('oxidezap-sound-sticker-button')) return;
    addStyles();

    const status = element('div', { id: 'oxidezap-sound-sticker-status' });
    const visualInput = element('input', {
      type: 'file', id: 'oxidezap-visual',
      accept: 'video/*,image/gif,image/webp,image/png,image/jpeg',
    });
    const audioInput = element('input', {
      type: 'file', id: 'oxidezap-audio', accept: 'audio/*,video/*',
    });
    const previewCanvas = element('canvas', { id: 'oxidezap-preview-canvas', width: 320, height: 320 });
    const previewHint = element('div', {
      class: 'oz-preview-hint',
      text: 'Choose a video, GIF or image to preview and frame it.',
    });
    const previewBadge = element('div', { class: 'oz-preview-badge' });
    const previewHost = element('div', { class: 'oz-preview-host' },
      previewCanvas, previewHint, previewBadge);
    const framingHint = element('div', { class: 'oz-hint' });
    const framingSelect = element('select', { id: 'oxidezap-framing' },
      element('option', { value: 'fit', text: 'Fit whole frame (no crop)' }),
      element('option', { value: 'crop', text: 'Crop to square' }),
    );
    const playButton = element('button', { class: 'oz-secondary', type: 'button', text: '▶ Preview' });
    const centerButton = element('button', { class: 'oz-secondary', type: 'button', text: 'Center crop' });
    const zoomRange = element('input', { type: 'range', id: 'oxidezap-zoom', min: '1', max: '3', step: '0.05', value: '1' });
    const zoomLabel = element('span', { class: 'oz-value', text: '1.00×' });
    const startRange = element('input', { type: 'range', id: 'oxidezap-start', min: '0', max: '0', step: '0.05', value: '0' });
    const startLabel = element('span', { class: 'oz-value', text: '0:00.0' });
    const durationRange = element('input', { type: 'range', id: 'oxidezap-duration', min: '0.3', max: String(MAX_DURATION), step: '0.1', value: '10' });
    const durationLabel = element('span', { class: 'oz-value', text: '0:10.0' });
    const audioSourceSelect = element('select', { id: 'oxidezap-audio-source' },
      element('option', { value: 'video', text: 'Video sound' }),
      element('option', { value: 'file', text: 'Custom audio file' }),
      element('option', { value: 'silent', text: 'Silent' }),
    );
    const audioStartRange = element('input', { type: 'range', id: 'oxidezap-audio-start', min: '0', max: '0', step: '0.05', value: '0' });
    const audioStartLabel = element('span', { class: 'oz-value', text: '0:00.0' });
    const volumeRange = element('input', { type: 'range', id: 'oxidezap-volume', min: '0', max: '2', step: '0.05', value: '1' });
    const volumeLabel = element('span', { class: 'oz-value', text: '100%' });
    const qualitySelect = element('select', { id: 'oxidezap-quality' },
      element('option', { value: 'high', text: 'High' }),
      element('option', { value: 'balanced', text: 'Balanced' }),
      element('option', { value: 'compact', text: 'Compact' }),
    );
    const qualityHint = element('div', { class: 'oz-hint' });
    const packInput = element('input', { type: 'text', id: 'oxidezap-pack', placeholder: 'Sticker pack (optional)' });
    const authorInput = element('input', { type: 'text', id: 'oxidezap-author', placeholder: 'Author (optional)' });
    const createButton = element('button', { class: 'create', type: 'button', text: 'Create and send' });
    const clearButton = element('button', { class: 'clear', type: 'button', title: 'Reset all files and edits', text: 'Reset' });
    const closeButton = element('button', { class: 'oz-close', type: 'button', title: 'Close editor', text: '×' });

    const state = {
      ...normalizeEditRequest({}),
      preset: 'balanced',
      audioSource: 'video',
      visualKind: null,
      visualUrl: null,
      visualElement: null,
      sourceWidth: 0,
      sourceHeight: 0,
      visualDuration: 0,
      audioUrl: null,
      audioElement: null,
      audioDuration: 0,
      playing: false,
      playStop: 0,
      playMonitor: 0,
      audioContext: null,
      mediaNodes: new WeakMap(),
    };

    const releaseVisual = () => {
      stopPlayback();
      if (state.visualUrl) {
        URL.revokeObjectURL(state.visualUrl);
        state.visualUrl = null;
      }
      if (state.visualElement && state.visualElement.parentElement) {
        state.visualElement.parentElement.removeChild(state.visualElement);
      }
      state.visualElement = null;
      state.visualKind = null;
      state.sourceWidth = 0;
      state.sourceHeight = 0;
      state.visualDuration = 0;
    };

    const releaseAudio = () => {
      stopPlayback();
      if (state.audioUrl) {
        URL.revokeObjectURL(state.audioUrl);
        state.audioUrl = null;
      }
      if (state.audioElement && state.audioElement.parentElement) {
        state.audioElement.parentElement.removeChild(state.audioElement);
      }
      state.audioElement = null;
      state.audioDuration = 0;
    };

    const visualMaxDuration = () => {
      if (state.visualKind === 'video' && state.visualDuration > 0) {
        return Math.min(MAX_DURATION, state.visualDuration);
      }
      return MAX_DURATION;
    };

    const drawPreview = () => {
      const context = previewCanvas.getContext('2d');
      context.clearRect(0, 0, previewCanvas.width, previewCanvas.height);
      const source = state.visualElement;
      if (!source) return;
      const width = state.sourceWidth || source.videoWidth || source.naturalWidth || 0;
      const height = state.sourceHeight || source.videoHeight || source.naturalHeight || 0;
      if (width > 0 && height > 0) {
        try {
          if (state.fit) {
            context.fillStyle = '#000';
            context.fillRect(0, 0, previewCanvas.width, previewCanvas.height);
            const fitted = fitGeometry(width, height, previewCanvas.width);
            context.drawImage(source, 0, 0, width, height,
              fitted.x, fitted.y, fitted.width, fitted.height);
          } else {
            const rect = cropGeometry(width, height, state.zoom, state.cropX, state.cropY);
            context.drawImage(source, rect.x, rect.y, rect.size, rect.size,
              0, 0, previewCanvas.width, previewCanvas.height);
          }
        } catch (_error) { /* the frame is not ready yet */ }
      }
      if (!state.fit) {
        context.save();
        context.strokeStyle = 'rgba(255,255,255,0.22)';
        context.lineWidth = 1;
        for (let line = 1; line < 3; line += 1) {
          const at = Math.round((previewCanvas.width / 3) * line) + 0.5;
          context.beginPath();
          context.moveTo(at, 0);
          context.lineTo(at, previewCanvas.height);
          context.stroke();
          context.beginPath();
          context.moveTo(0, at);
          context.lineTo(previewCanvas.width, at);
          context.stroke();
        }
        context.restore();
      }
      const time = state.visualKind === 'video' ? source.currentTime : 0;
      previewBadge.textContent = fmtTime(time)
        + (state.visualDuration > 0 ? ' / ' + fmtTime(state.visualDuration) : '');
    };

    const syncControls = () => {
      const maxDuration = visualMaxDuration();
      const maxStart = state.visualKind === 'video' && state.visualDuration > 0
        ? Math.max(0, Math.min(MAX_DURATION - 0.3, state.visualDuration - 0.3))
        : 0;
      state.start = clamp(state.start, 0, maxStart);
      const remaining = Math.max(0.3, Math.min(maxDuration - state.start, MAX_DURATION));
      state.duration = clamp(state.duration, 0.3, remaining);
      startRange.max = String(maxStart);
      startRange.value = String(state.start);
      startRange.disabled = maxStart <= 0;
      startLabel.textContent = fmtTime(state.start);
      durationRange.max = String(remaining);
      durationRange.value = String(state.duration);
      durationLabel.textContent = fmtTime(state.duration);
      framingSelect.value = state.fit ? 'fit' : 'crop';
      framingHint.textContent = state.fit
        ? 'The whole frame is kept; black bars fill the square sticker.'
        : 'Drag the preview to frame the square sticker.';
      zoomRange.disabled = state.fit;
      centerButton.disabled = state.fit;
      zoomRange.value = String(state.zoom);
      zoomLabel.textContent = state.zoom.toFixed(2) + '×';
      let audioMax = 0;
      if (state.audioSource === 'file') {
        audioMax = Math.max(0, (state.audioDuration || 0) - 0.3);
      } else if (state.audioSource === 'video' && state.visualKind === 'video') {
        audioMax = Math.max(0, remaining - 0.3);
      }
      state.audioStart = clamp(state.audioStart, 0, audioMax);
      audioStartRange.max = String(audioMax);
      audioStartRange.value = String(state.audioStart);
      audioStartRange.disabled = audioMax <= 0 || state.audioSource === 'silent';
      audioStartLabel.textContent = fmtTime(state.audioStart);
      volumeRange.value = String(state.volume);
      volumeRange.disabled = state.audioSource === 'silent';
      volumeLabel.textContent = Math.round(state.volume * 100) + '%';
      audioInput.style.display = state.audioSource === 'file' ? '' : 'none';
      const videoSound = Array.from(audioSourceSelect.options)
        .find((option) => option.value === 'video');
      if (videoSound) videoSound.disabled = state.visualKind !== 'video';
      if (state.visualKind === 'image' && state.audioSource === 'video') state.audioSource = 'silent';
      audioSourceSelect.value = state.audioSource;
      const preset = PRESETS[state.preset] || PRESETS.balanced;
      qualityHint.textContent = preset.side + ' px · ' + preset.fps + ' fps · quality ' + preset.quality;
      qualitySelect.value = state.preset;
      createButton.disabled = !state.visualElement;
    };

    const applyVolume = (media, volume) => {
      const context = ensureAudioContext();
      if (!context) {
        media.volume = Math.min(1, Math.max(0, volume));
        return;
      }
      try {
        let entry = state.mediaNodes.get(media);
        if (!entry) {
          const source = context.createMediaElementSource(media);
          const gain = context.createGain();
          source.connect(gain);
          gain.connect(context.destination);
          entry = { source, gain };
          state.mediaNodes.set(media, entry);
        }
        entry.gain.gain.value = Math.max(0, volume);
        media.volume = 1;
      } catch (_error) {
        media.volume = Math.min(1, Math.max(0, volume));
      }
    };

    const ensureAudioContext = () => {
      if (!state.audioContext) {
        const Ctor = window.AudioContext || window.webkitAudioContext;
        if (!Ctor) return null;
        try {
          state.audioContext = new Ctor();
        } catch (_error) {
          return null;
        }
      }
      if (state.audioContext.state === 'suspended') {
        state.audioContext.resume().catch(() => undefined);
      }
      return state.audioContext;
    };

    const stopPlayback = () => {
      if (state.playStop) {
        clearTimeout(state.playStop);
        state.playStop = 0;
      }
      if (state.playMonitor) {
        cancelAnimationFrame(state.playMonitor);
        state.playMonitor = 0;
      }
      if (!state.playing) return;
      state.playing = false;
      if (state.visualElement && typeof state.visualElement.pause === 'function') {
        state.visualElement.pause();
      }
      if (state.audioElement) state.audioElement.pause();
      if (state.visualKind === 'video' && state.visualElement) {
        state.visualElement.muted = true;
      }
      playButton.textContent = '▶ Preview';
    };

    const seekHiddenVideo = (video, time) => new Promise((resolve) => {
      if (Math.abs(video.currentTime - time) < 0.02 && video.readyState >= 2) {
        resolve();
        return;
      }
      let settled = false;
      const done = () => {
        if (settled) return;
        settled = true;
        video.removeEventListener('seeked', done);
        resolve();
      };
      video.addEventListener('seeked', done);
      video.currentTime = time;
      setTimeout(done, 2000);
    });

    const startPreview = async () => {
      if (!state.visualElement) return;
      if (state.playing) {
        stopPlayback();
        return;
      }
      stopPlayback();
      const source = state.visualElement;
      const duration = state.duration;
      state.playing = true;
      playButton.textContent = '■ Stop';
      try {
        if (state.visualKind === 'video') {
          const target = clamp(state.start, 0, Math.max(0, state.visualDuration - 0.05));
          await seekHiddenVideo(source, target);
          if (state.audioSource === 'video') {
            applyVolume(source, state.volume);
            source.muted = false;
          } else {
            source.muted = true;
          }
          if (state.audioSource === 'file' && state.audioElement) {
            state.audioElement.currentTime = Math.min(
              state.audioStart, Math.max(0, state.audioDuration - 0.05));
            applyVolume(state.audioElement, state.volume);
            await state.audioElement.play();
          }
          await source.play();
        } else {
          source.muted = true;
          if (state.audioSource === 'file' && state.audioElement) {
            state.audioElement.currentTime = Math.min(
              state.audioStart, Math.max(0, state.audioDuration - 0.05));
            applyVolume(state.audioElement, state.volume);
            await state.audioElement.play();
          }
        }
      } catch (error) {
        stopPlayback();
        status.textContent = 'Preview failed: ' + (error && error.message || error);
        status.classList.add('error');
        return;
      }
      state.playStop = setTimeout(stopPlayback, Math.max(100, duration * 1000));
      const monitor = () => {
        if (!state.playing) return;
        if (state.visualKind === 'video') {
          const elapsed = source.currentTime - state.start;
          if (elapsed >= duration - 0.01 || source.ended) {
            stopPlayback();
            return;
          }
        }
        state.playMonitor = requestAnimationFrame(monitor);
      };
      state.playMonitor = requestAnimationFrame(monitor);
    };

    const loadVisual = (file) => {
      releaseVisual();
      if (!file) {
        previewHint.hidden = false;
        syncControls();
        drawPreview();
        return;
      }
      const url = URL.createObjectURL(file);
      state.visualUrl = url;
      previewHint.hidden = true;
      if (String(file.type || '').startsWith('video/')) {
        const video = document.createElement('video');
        video.className = 'oz-hidden-media';
        video.preload = 'auto';
        video.muted = true;
        video.playsInline = true;
        video.setAttribute('playsinline', '');
        video.src = url;
        previewHost.append(video);
        state.visualKind = 'video';
        state.visualElement = video;
        video.addEventListener('loadedmetadata', () => {
          state.sourceWidth = video.videoWidth || 0;
          state.sourceHeight = video.videoHeight || 0;
          const duration = Number.isFinite(video.duration) && video.duration > 0 ? video.duration : MAX_DURATION;
          state.visualDuration = duration;
          state.start = 0;
          state.duration = Math.min(MAX_DURATION, duration);
          syncControls();
          drawPreview();
        }, { once: true });
        video.addEventListener('seeked', () => drawPreview());
        video.load();
      } else {
        const image = document.createElement('img');
        image.className = 'oz-hidden-media';
        image.alt = '';
        previewHost.append(image);
        state.visualKind = 'image';
        state.visualElement = image;
        image.addEventListener('load', () => {
          state.sourceWidth = image.naturalWidth || 0;
          state.sourceHeight = image.naturalHeight || 0;
          state.visualDuration = 0;
          state.start = 0;
          state.duration = Math.min(state.duration, MAX_DURATION);
          syncControls();
          drawPreview();
        }, { once: true });
        image.addEventListener('error', () => {
          status.textContent = 'Cannot read this image.';
          status.classList.add('error');
        }, { once: true });
        image.src = url;
      }
      syncControls();
    };

    let drag = null;
    previewCanvas.addEventListener('pointerdown', (event) => {
      if (!state.visualElement || state.fit) return;
      if (previewCanvas.setPointerCapture) previewCanvas.setPointerCapture(event.pointerId);
      drag = { x: event.clientX, y: event.clientY, cropX: state.cropX, cropY: state.cropY };
      event.preventDefault();
    });
    previewCanvas.addEventListener('pointermove', (event) => {
      if (!drag) return;
      const width = state.sourceWidth || 0;
      const height = state.sourceHeight || 0;
      if (width <= 0 || height <= 0) return;
      const rect = cropGeometry(width, height, state.zoom, 0.5, 0.5);
      const freeX = Math.max(0, width - rect.size);
      const freeY = Math.max(0, height - rect.size);
      const cssWidth = previewCanvas.getBoundingClientRect().width || 320;
      const sourcePerCss = rect.size / cssWidth;
      const dx = (event.clientX - drag.x) * sourcePerCss;
      const dy = (event.clientY - drag.y) * sourcePerCss;
      state.cropX = freeX > 0 ? clamp(drag.cropX - dx / freeX, 0, 1) : 0.5;
      state.cropY = freeY > 0 ? clamp(drag.cropY - dy / freeY, 0, 1) : 0.5;
      drawPreview();
    });
    const endDrag = () => { drag = null; };
    previewCanvas.addEventListener('pointerup', endDrag);
    previewCanvas.addEventListener('pointercancel', endDrag);

    visualInput.addEventListener('change', () => {
      status.textContent = '';
      status.classList.remove('error');
      loadVisual(visualInput.files && visualInput.files[0]);
    });
    audioInput.addEventListener('change', () => {
      releaseAudio();
      const file = audioInput.files && audioInput.files[0];
      if (!file) {
        syncControls();
        return;
      }
      const url = URL.createObjectURL(file);
      state.audioUrl = url;
      const audio = document.createElement('audio');
      audio.className = 'oz-hidden-media';
      audio.preload = 'auto';
      audio.src = url;
      previewHost.append(audio);
      state.audioElement = audio;
      audio.addEventListener('loadedmetadata', () => {
        state.audioDuration = Number.isFinite(audio.duration) ? audio.duration : 0;
        syncControls();
      }, { once: true });
      audio.load();
      syncControls();
    });
    audioSourceSelect.addEventListener('change', () => {
      stopPlayback();
      state.audioSource = audioSourceSelect.value;
      syncControls();
    });
    qualitySelect.addEventListener('change', () => {
      state.preset = PRESETS[qualitySelect.value] ? qualitySelect.value : 'balanced';
      syncControls();
    });
    framingSelect.addEventListener('change', () => {
      state.fit = framingSelect.value !== 'crop';
      drawPreview();
      syncControls();
    });
    zoomRange.addEventListener('input', () => {
      state.zoom = clamp(Number(zoomRange.value) || 1, 1, 4);
      drawPreview();
      syncControls();
    });
    centerButton.addEventListener('click', () => {
      state.zoom = 1;
      state.cropX = 0.5;
      state.cropY = 0.5;
      drawPreview();
      syncControls();
    });
    startRange.addEventListener('input', () => {
      stopPlayback();
      state.start = clamp(Number(startRange.value) || 0, 0, 3600);
      if (state.visualKind === 'video' && state.visualElement) {
        state.visualElement.currentTime = state.start;
      }
      syncControls();
      drawPreview();
    });
    durationRange.addEventListener('input', () => {
      stopPlayback();
      state.duration = clamp(Number(durationRange.value) || 10, 0.3, MAX_DURATION);
      syncControls();
    });
    audioStartRange.addEventListener('input', () => {
      stopPlayback();
      state.audioStart = clamp(Number(audioStartRange.value) || 0, 0, 3600);
      syncControls();
    });
    volumeRange.addEventListener('input', () => {
      state.volume = clamp(Number(volumeRange.value) || 0, 0, 2);
      syncControls();
    });
    playButton.addEventListener('click', startPreview);

    clearButton.addEventListener('click', () => {
      stopPlayback();
      releaseVisual();
      releaseAudio();
      visualInput.value = '';
      audioInput.value = '';
      Object.assign(state, normalizeEditRequest({}), {
        preset: 'balanced',
        audioSource: 'video',
        visualKind: null,
        visualDuration: 0,
        sourceWidth: 0,
        sourceHeight: 0,
        audioDuration: 0,
      });
      previewHint.hidden = false;
      previewBadge.textContent = '';
      status.textContent = '';
      status.classList.remove('error');
      drawPreview();
      syncControls();
    });

    let previewLoop = 0;
    let lastDraw = 0;
    const previewTick = (now) => {
      if (panel.hidden) {
        previewLoop = 0;
        return;
      }
      if (state.playing || state.visualKind === 'image' || now - lastDraw > 120) {
        lastDraw = now;
        drawPreview();
      }
      previewLoop = requestAnimationFrame(previewTick);
    };
    const startPreviewLoop = () => {
      if (!previewLoop) previewLoop = requestAnimationFrame(previewTick);
    };

    const field = (label, ...children) => element('div', { class: 'oz-field' },
      element('label', { class: 'oz-label', text: label }), ...children);
    const sliderRow = (range, label) => element('div', { class: 'oz-slider-row' }, range, label);

    const panel = element('div', { id: 'oxidezap-sound-sticker-panel', hidden: 'hidden' },
      element('div', { class: 'oz-title-row' },
        element('strong', { text: 'Sound sticker' }),
        closeButton,
      ),
      field('Visual (video, GIF or image)', visualInput),
      previewHost,
      framingHint,
      element('div', { class: 'oz-row' }, playButton, centerButton),
      field('Framing', framingSelect),
      field('Zoom', sliderRow(zoomRange, zoomLabel)),
      field('Timeline start', sliderRow(startRange, startLabel)),
      field('Duration', sliderRow(durationRange, durationLabel)),
      field('Audio', audioSourceSelect),
      audioInput,
      field('Audio start', sliderRow(audioStartRange, audioStartLabel)),
      field('Volume', sliderRow(volumeRange, volumeLabel)),
      field('Output quality', qualitySelect, qualityHint),
      field('Pack', packInput),
      field('Author', authorInput),
      element('div', { class: 'oz-row' }, clearButton),
      createButton,
      status,
    );
    const button = element('button', {
      id: 'oxidezap-sound-sticker-button', type: 'button', title: 'Create a sound sticker', text: '🔊',
      onclick: () => {
        panel.hidden = !panel.hidden;
        if (!panel.hidden) {
          startPreviewLoop();
          syncControls();
          drawPreview();
        } else {
          stopPlayback();
        }
      },
    });
    closeButton.addEventListener('click', () => {
      panel.hidden = true;
      stopPlayback();
    });
    panel.addEventListener('keydown', (event) => {
      event.stopPropagation();
      if (event.key === 'Escape') {
        panel.hidden = true;
        stopPlayback();
      }
    });
    panel.addEventListener('pointerdown', (event) => event.stopPropagation());
    panel.addEventListener('wheel', (event) => event.stopPropagation(), { passive: true });
    document.body.append(button, panel);

    const settingsSelectors = [
      '[data-testid*="settings" i]',
      '[data-testid*="config" i]',
      '[aria-label*="settings" i]',
      '[aria-label*="configuraci" i]',
      '[aria-label*="ajustes" i]',
      '[title*="settings" i]',
      '[title*="configuraci" i]',
    ];
    const headerRow = () => {
      const wordmark = Array.from(document.querySelectorAll('span'))
        .find((candidate) => (candidate.textContent || '').trim() === 'wa-wordmark'
          && candidate.getBoundingClientRect().top < 120);
      if (!wordmark) return null;
      let row = wordmark.parentElement && wordmark.parentElement.parentElement;
      while (row && row.parentElement) {
        const rect = row.getBoundingClientRect();
        if (rect.width >= 500 && rect.width <= 900
          && rect.height >= 24 && rect.height <= 100) return row;
        row = row.parentElement;
      }
      return wordmark.parentElement;
    };
    const placeButton = () => {
      const row = headerRow();
      if (!row) return false;
      if (button.parentElement !== row) row.appendChild(button);
      button.classList.add('in-header');
      panel.classList.add('near-header');
      return true;
    };
    setInterval(() => {
      if (!placeButton() && !button.isConnected) document.body.append(button);
    }, 2000);
    placeButton();

    API.onStatus = (level, event, data) => {
      if (event === 'frames' && data) status.textContent = 'Reading frames: ' + data.done + '/' + data.total;
      else if (event === 'audio-ready' && data) status.textContent = 'Audio ready: ' + data.seconds.toFixed(1) + ' s';
      else if (event === 'webp-ready' && data) status.textContent = 'Sticker ready: ' + Math.round(data.bytes / 1000) + ' KB';
      else if (level === 'error' && data && data.message) {
        status.textContent = data.message;
        status.classList.add('error');
      }
    };

    createButton.addEventListener('click', async () => {
      const visualFile = visualInput.files && visualInput.files[0];
      if (!visualFile) {
        status.textContent = 'Choose a video, GIF or image first.';
        status.classList.add('error');
        return;
      }
      if (state.audioSource === 'file' && !(audioInput.files && audioInput.files[0])) {
        status.textContent = 'Choose an audio file or pick another audio source.';
        status.classList.add('error');
        return;
      }
      stopPlayback();
      const preset = PRESETS[state.preset] || PRESETS.balanced;
      const edit = normalizeEditRequest({
        start: state.start,
        duration: state.duration,
        cropX: state.cropX,
        cropY: state.cropY,
        zoom: state.zoom,
        audioStart: state.audioStart,
        volume: state.volume,
        mute: state.audioSource === 'silent',
        fit: state.fit,
        side: preset.side,
        fps: preset.fps,
        quality: preset.quality,
      });
      const audioFile = state.audioSource === 'file' ? audioInput.files[0] : null;
      createButton.disabled = true;
      status.textContent = 'Creating sound sticker…';
      status.classList.remove('error');
      const result = await API.run({
        visual: visualFile,
        visualName: visualFile.name,
        audio: audioFile,
        audioName: audioFile ? audioFile.name : null,
        start: edit.start,
        duration: edit.duration,
        cropX: edit.cropX,
        cropY: edit.cropY,
        zoom: edit.zoom,
        audioStart: edit.audioStart,
        volume: edit.volume,
        mute: edit.mute,
        side: edit.side,
        fps: edit.fps,
        quality: edit.quality,
        pack: packInput.value,
        author: authorInput.value,
        sizes: [
          { side: preset.side, fps: preset.fps, quality: preset.quality / 100 },
          { side: 512, fps: 12, quality: 0.62 },
          { side: 384, fps: 10, quality: 0.55 },
          { side: 256, fps: 10, quality: 0.45 },
        ],
      });
      status.textContent = result.ok
        ? 'Sent (' + Math.round(result.stickerBytes / 1000) + ' KB sticker, '
          + Math.round(result.audioBytes / 1000) + ' KB audio)'
        : result.error;
      status.classList.toggle('error', !result.ok);
      createButton.disabled = !state.visualElement;
    });

    syncControls();
  };

  report('info', 'capabilities', API.capabilities());

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', mountUI, { once: true });
  } else {
    mountUI();
  }

})();
