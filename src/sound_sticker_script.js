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
  const MAX_FRAMES = 180;

  const report = (level, event, data) => {
    const payload = { kind: 'report', level, event, data: data || null };
    try {
      window.webkit.messageHandlers.oxidezapSoundSticker.postMessage(JSON.stringify(payload));
    } catch (_error) {
      // No WebKit handler (WebCodecs path).
    }
    try {
      if (window.ipc && window.ipc.postMessage) {
        window.ipc.postMessage(JSON.stringify({
          kind: 'report',
          level,
          event,
          message: data ? JSON.stringify(data) : undefined,
        }));
      }
    } catch (_error) {
      // No host bridge during standalone tests.
    }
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

  const drawFilled = (source, canvas, context) => {
    const width = source.displayWidth || source.videoWidth || source.width || canvas.width;
    const height = source.displayHeight || source.videoHeight || source.height || canvas.height;
    const scale = Math.max(canvas.width / width, canvas.height / height);
    const drawWidth = width * scale;
    const drawHeight = height * scale;
    context.clearRect(0, 0, canvas.width, canvas.height);
    context.drawImage(source, (canvas.width - drawWidth) / 2, (canvas.height - drawHeight) / 2,
      drawWidth, drawHeight);
  };

  const encodeFrame = async (source, canvas, context, quality) => {
    drawFilled(source, canvas, context);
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

  const createFrameEncoder = async (side, fps, durationSeconds, stepUs, bitrateOverride) => {
    if (typeof VideoEncoder === 'undefined') return null;
    // The bitrate is chosen from the requested duration so a long sticker still
    // fits in WhatsApp's 1 MB limit without dropping frames or resolution.
    const targetBits = MAX_STICKER_BYTES * 8 * 0.45;
    const bitrate = bitrateOverride || Math.max(60000, Math.min(400000,
      Math.round(targetBits / Math.max(0.3, durationSeconds))));
    const candidates = [
      { codec: 'vp8', width: side, height: side, bitrate, framerate: fps, latencyMode: 'quality' },
      { codec: 'vp8', width: side, height: side, bitrate, framerate: fps },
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
    // The encoder config does not scale the source: a 1280x720 video would be
    // encoded at full resolution and every candidate would still exceed 1 MB.
    // Draw each frame into the square sticker canvas first.
    if (typeof OffscreenCanvas === 'undefined') return null;
    const canvas = new OffscreenCanvas(side, side);
    const context = canvas.getContext('2d');
    if (!context) return null;
    let index = 0;
    return {
      async encode(source) {
        // WebCodecs drops frames if the encoder queue is flooded. Waiting for
        // it to drain keeps every captured frame and preserves the full range.
        const deadline = Date.now() + 30000;
        while (typeof encoder.encodeQueueSize === 'number' && encoder.encodeQueueSize > 2) {
          if (failure) throw failure;
          if (Date.now() > deadline) throw new Error('The video encoder stalled');
          await new Promise((resolve) => setTimeout(resolve, 4));
        }
        drawFilled(source, canvas, context);
        const frame = new VideoFrame(canvas, { timestamp: Math.round(index * stepUs) });
        index += 1;
        encoder.encode(frame, { keyFrame: true });
        frame.close();
        if (failure) throw failure;
      },
      async finish(expected, durationMs) {
        try {
          await withTimeout(encoder.flush(), 30000, 'The video encoder did not finish in time');
        } finally {
          encoder.close();
        }
        if (failure) throw failure;
        if (!outputs.length) throw new Error('The video encoder produced no frames');
        report('info', 'frame-encoder-result', { expected, encoded: outputs.length });
        // Distribute the requested duration over the frames we actually got so
        // the WebP never loops early, even if a platform encoder drops one.
        const total = Math.max(1, Math.round(durationMs));
        const base = Math.floor(total / outputs.length);
        let remainder = total - base * outputs.length;
        return outputs.map((bytes) => {
          const extra = remainder > 0 ? 1 : 0;
          if (remainder > 0) remainder -= 1;
          return { payload: chunk('VP8 ', bytes), alpha: false, durationMs: Math.max(1, base + extra) };
        });
      },
    };
  };

  const captureFrames = async (blob, mime, options, onProgress) => {
    const durationMs = Math.max(300, Math.round(options.duration * 1000));
    const count = Math.min(MAX_FRAMES, Math.max(1, Math.round(options.duration * options.fps)));
    const stepMs = durationMs / count;
    const effectiveFps = Math.max(1, Math.min(60, count / Math.max(0.3, options.duration)));
    const stepUs = Math.max(1, Math.round((options.duration * 1e6) / count));
    const encoder = await createFrameEncoder(options.side, effectiveFps, options.duration, stepUs,
      options.bitrate);
    const canvas = encoder ? null : new OffscreenCanvas(options.side, options.side);
    const context = encoder ? null : canvas.getContext('2d');
    const frames = [];

    const addFrame = async (source) => {
      if (encoder) {
        await encoder.encode(source);
      } else {
        frames.push({ ...await encodeFrame(source, canvas, context, options.quality), durationMs: Math.round(stepMs) });
      }
    };
    const finish = () => {
      if (!encoder) return frames;
      return encoder.finish(count, durationMs);
    };

    if (mime.startsWith('video/')) {
      const loaded = await loadVideo(blob);
      try {
        const video = loaded.video;
        const start = Math.max(0, Number(options.start) || 0);
        if (Number.isFinite(video.duration) && start + options.duration > video.duration + 0.05) {
          throw new Error('The selected range is outside the video');
        }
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
                  await encoder.encode(frame.image);
                } else {
                  lastEncoded = await encodeFrame(frame.image, canvas, context, options.quality);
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
      await encoder.encode(bitmap);
    } else {
      frames.push({ ...await encodeFrame(bitmap, canvas, context, options.quality), durationMs });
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

  // A video may carry an audio track that is completely silent. Treat it as
  // "no audio" so the user is asked for a soundtrack instead of sending silence.
  // Only the selected range matters: a silent intro does not invalidate a
  // soundtrack that starts later in the video.
  const bufferHasSignal = (buffer, startSeconds = 0, durationSeconds = null) => {
    if (!buffer) return false;
    const start = Math.max(0, Math.round(startSeconds * buffer.sampleRate));
    const requested = durationSeconds == null
      ? buffer.length - start
      : Math.round(durationSeconds * buffer.sampleRate);
    const end = Math.min(buffer.length, start + Math.max(0, requested));
    if (end - start <= buffer.sampleRate * 0.05) return false;
    for (let channel = 0; channel < buffer.numberOfChannels; channel += 1) {
      const data = buffer.getChannelData(channel);
      for (let index = start; index < end; index += 64) {
        if (Math.abs(data[index]) > 0.0005) return true;
      }
    }
    return false;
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
    // OpusTags = magic (8) + vendor length (4) + vendor + user comment count (4).
    // The trailing comment count is mandatory; without it Kaleidoscope flags the
    // file as dangerous and WhatsApp refuses to play the sticker audio.
    const tags = new Uint8Array(16 + vendor.length);
    tags.set(encoder.encode('OpusTags'), 0);
    new DataView(tags.buffer).setUint32(8, vendor.length, true);
    tags.set(vendor, 12);
    new DataView(tags.buffer).setUint32(12 + vendor.length, 0, true);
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

  const encodeOpus = async (buffer, startSeconds = 0, durationSeconds = null) => {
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
    const total = buffer.length;
    const start = Math.max(0, Math.min(total, Math.round(startSeconds * SAMPLE_RATE)));
    const requested = durationSeconds == null
      ? total - start
      : Math.round(durationSeconds * SAMPLE_RATE);
    const length = Math.max(1, Math.min(total - start, requested));
    const data = buffer.getChannelData(0).subarray(start, start + length);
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
    return oggOpus(packets, preSkip, length);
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
    let enabled = false;
    try {
      const ab = waModule('WAWebABProps');
      const original = ab.getABPropConfigValue;
      if (!original.__oxidezap) {
        // Only force the boolean feature flags. Blindly returning `true` for
        // every sound_sticker prop also overwrote numeric limits (the maximum
        // sound duration became 1 s), which made playback stop immediately.
        const forced = new Set([
          'sound_stickers_consumption_enabled',
          'sound_stickers_creation_enabled',
          'sound_stickers_audio_playing_enabled',
          'sticker_pack_sound_sharing_enabled',
          'sound_stickers_channels_send_enabled',
        ]);
        const patched = function (name) {
          if (typeof name === 'string' && forced.has(name)) return true;
          const value = original.apply(this, arguments);
          if (name === 'sound_sticker_max_sound_duration_ms'
              && !(typeof value === 'number' && Number.isFinite(value) && value > 0)) {
            return 30000;
          }
          return value;
        };
        patched.__oxidezap = true;
        ab.getABPropConfigValue = patched;
      }
      enabled = true;
    } catch (_error) { /* gating module may not be loaded yet */ }
    try {
      const gating = waModule('WAWebSoundStickerGating');
      for (const key of Object.keys(gating)) {
        if (typeof gating[key] === 'function'
            && /^is.*(Sticker|Sound).*Enabled$/i.test(key)) {
          gating[key] = () => true;
        }
      }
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
      result = await withTimeout(
        waDefault('WAWebUploadManagerMainThread').encryptAndUpload(params, metrics),
        90000, 'WhatsApp did not upload the sticker audio in time'
      );
    } catch (_error) {
      result = await withTimeout(
        waDefault('WAWebUploadManager').encryptAndUpload(params),
        90000, 'WhatsApp did not upload the sticker audio in time'
      );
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

  // WhatsApp's media pipeline occasionally leaves a promise pending (for
  // example when the chat changed while uploading). Never leave the modal
  // disabled forever: surface a bounded error instead.
  const withTimeout = (promise, ms, message) => new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(message)), ms);
    promise.then((value) => { clearTimeout(timer); resolve(value); },
      (error) => { clearTimeout(timer); reject(error); });
  });

  const sendSticker = async (webp, stickerAudio, metadata, targetChat) => {
    const chat = targetChat || waModule('WAWebChatCollection').ChatCollection.getActive();
    report('info', 'send-start', { chat: chat && chat.id ? chat.id._serialized : null });
    if (!chat) throw new Error('Open a chat before creating a sound sticker');
    const opaque = await withTimeout(
      waDefault('WAWebMediaOpaqueData').createFromData(
        new Blob([webp], { type: 'image/webp' }), 'image/webp'
      ), 30000, 'WhatsApp did not accept the sticker image in time');
    report('info', 'opaque-ready', { bytes: webp.length });
    const prep = new (waDefault('WAWebMediaPrep'))('sticker', Promise.resolve({
      type: 'sticker', mediaBlob: opaque, mimetype: 'image/webp', size: webp.length,
      fullWidth: metadata.side, fullHeight: metadata.side, isAnimated: true,
      emojis: metadata.emojis || ['🔊'],
    }));
    report('info', 'send-upload', { chat: chat.id._serialized });
    const result = await withTimeout(
      prep.sendToChat({ chat, options: { stickerAudio }, stickerAudio }),
      90000, 'WhatsApp did not send the sound sticker in time'
    );
    report('info', 'send-returned', { chat: chat.id._serialized });
    const ok = waModule('WAWebSendMsgResultAction').SendMsgResult.OK;
    if (result && result.messageSendResult !== ok) throw new Error('WhatsApp rejected the sticker');
    const msg = result && result.msg;
    // The sender's own copy is never downloaded/decoded, so WhatsApp never
    // fills `mediaData.stickerSoundSha256` from the WebP metadata. Without it
    // the local bubble is treated as a plain sticker even though the audio
    // upload succeeded. Linking the audio hash here makes the sent sticker
    // playable (and shows the sound affordance) immediately.
    if (msg && msg.mediaData) {
      if (stickerAudio && stickerAudio.filehash != null) {
        try {
          msg.mediaData.stickerSoundSha256 = stickerAudio.filehash;
        } catch (_error) { /* older WhatsApp Web builds */ }
      }
      if (metadata && metadata.animationMs) {
        try {
          msg.mediaData.animationDuration = metadata.animationMs;
        } catch (_error) { /* older WhatsApp Web builds */ }
      }
    }
    const hasStickerAudio = !!(msg && (msg.stickerAudio
      || (msg.attributes && msg.attributes.stickerAudio)));
    let linked = false;
    try {
      linked = !!(msg && waModule('WAWebStickerSoundLink').isStickerSoundLinked(msg));
    } catch (_error) { /* link module unavailable */ }
    report('info', 'message-audio', { hasStickerAudio, linked });
    if (!hasStickerAudio) {
      throw new Error('WhatsApp sent the sticker without audio. This WhatsApp Web build may not support sound stickers yet.');
    }
    return result;
  };

  // Exposed for the Node-based format tests; not used by the page itself.
  API._internals = {
    buildAnimatedWebp, exifFor, oggOpus, oggPage, oggCrc, bytesToBase64,
    concat, chunk, webpChunks, riff,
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
    window.webkit.messageHandlers.oxidezapSoundSticker.postMessage(JSON.stringify(payload));
  };

  const convertViaRust = async (request, seconds) => {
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

  const sendPrepared = async (webp, ogg, seconds, mime, pack, author, chat, side) => {
    await waitForWhatsApp();
    const gating = enableSoundStickers();
    report('info', 'gating', { enabled: gating });
    if (!gating) {
      throw new Error('This WhatsApp Web build did not enable sound stickers. Try updating WhatsApp Web.');
    }
    const stickerAudio = await uploadAudio(ogg, seconds, mime);
    await sendSticker(webp, stickerAudio, {
      side: side || 512,
      animationMs: Math.round(seconds * 1000),
    }, chat);
    report('info', 'sent', {
      stickerBytes: webp.length, audioBytes: ogg.length, seconds,
    });
    return { ok: true, stickerBytes: webp.length, audioBytes: ogg.length, seconds };
  };

  API.run = async (request) => {
    try {
      const visualBlob = request.visual;
      if (!(visualBlob instanceof Blob)) throw new Error('A visual file is required');
      const visualName = request.visualName || '';
      const visualIsVideo = /^video\//i.test(visualBlob.type || '')
        || /\.(mp4|webm|mov|m4v|mkv)$/i.test(visualName);
      const seconds = Math.max(0.3, Math.min(60, Number(request.duration) || 10));
      const videoStart = visualIsVideo ? Math.max(0, Number(request.start) || 0) : 0;
      report('info', 'start', {
        bytes: visualBlob.size, video: visualIsVideo, start: videoStart, duration: seconds,
      });

      // Keep the chat that was active when the user pressed Create. Converting
      // a long video can take a while, and sending must not depend on whatever
      // chat happens to be active afterwards (or blow up when none is).
      const targetChat = request.dryRun ? null : (() => {
        try {
          return waModule('WAWebChatCollection').ChatCollection.getActive();
        } catch (_error) {
          return null;
        }
      })();
      if (!request.dryRun && !targetChat) {
        throw new Error('Open a chat before creating a sound sticker.');
      }

      // A video's own soundtrack wins; a separate audio file is only used for
      // silent videos, GIFs and images. The selected range must fit inside the
      // video instead of being silently clamped.
      let videoDuration = null;
      let videoTrackPresent = false;
      let audioBuffer = null;
      let audioName = null;
      if (visualIsVideo) {
        const loaded = await loadVideo(visualBlob);
        videoDuration = loaded.video.duration;
        loaded.video.remove();
        URL.revokeObjectURL(loaded.url);
        if (Number.isFinite(videoDuration) && videoStart + seconds > videoDuration + 0.05) {
          throw new Error('The video is ' + videoDuration.toFixed(1)
            + ' s long; choose a range that ends at or before '
            + (Math.floor(videoDuration * 10) / 10).toFixed(1) + ' s.');
        }
        try {
          const buffer = await decodeAudio(visualBlob, SAMPLE_RATE, 1);
          videoTrackPresent = true;
          if (bufferHasSignal(buffer, videoStart, seconds)) {
            audioBuffer = buffer;
            audioName = visualName;
          }
        } catch (_error) {
          // No audio track: fall back to the explicit audio file below.
        }
      }
      if (!audioBuffer && request.audio) {
        audioName = request.audioName || null;
        audioBuffer = await decodeAudio(request.audio, SAMPLE_RATE, 1);
      }
      if (!audioBuffer) {
        throw new Error(visualIsVideo
          ? (videoTrackPresent
            ? 'The selected range has no sound; choose another range or an audio file.'
            : 'This video has no audio; choose an audio file or a video with sound.')
          : 'Choose an audio file for GIF and image stickers.');
      }
      const fromVideo = visualIsVideo && audioName === visualName;
      const audioStart = fromVideo ? videoStart : 0;
      const availableAudio = Math.max(0, audioBuffer.duration - audioStart);
      const effectiveSeconds = Math.min(seconds, availableAudio);
      if (effectiveSeconds < 0.3) {
        throw new Error('The selected range has no usable audio; choose another range or an audio file.');
      }
      report('info', 'audio-source', {
        fromVideo, start: audioStart, duration: effectiveSeconds,
      });
      const direct = /\.webp$/i.test(visualName)
        && /\.(ogg|opus)$/i.test(request.audioName || '');
      let webpBytes;
      let oggBytes;
      let audioMime = 'audio/ogg; codecs=opus';
      let audioSeconds = effectiveSeconds;
      let stickerSide = 512;
      if (direct) {
        webpBytes = new Uint8Array(await visualBlob.arrayBuffer());
        oggBytes = new Uint8Array(await request.audio.arrayBuffer());
        audioMime = /\.(m4a|mp4|aac)$/i.test(request.audioName || '')
          ? 'audio/m4a' : 'audio/ogg; codecs=opus';
        const vp8x = webpChunks(webpBytes).find((part) => part.type === 'VP8X');
        if (vp8x && vp8x.data.length >= 10) {
          stickerSide = 1 + (vp8x.data[4] | (vp8x.data[5] << 8) | (vp8x.data[6] << 16));
        }
      } else if (window.webkit && window.webkit.messageHandlers
        && window.webkit.messageHandlers.oxidezapSoundSticker) {
        const videoAudioSelected = fromVideo;
        const rustRequest = Object.assign({}, request, {
          audio: videoAudioSelected ? visualBlob : request.audio,
          audioName: audioName || request.audioName || null,
        });
        const converted = await convertViaRust(rustRequest, effectiveSeconds);
        webpBytes = base64ToBytes(converted.webp);
        oggBytes = base64ToBytes(converted.ogg);
        audioMime = converted.mime || audioMime;
        audioSeconds = converted.seconds || effectiveSeconds;
      } else {
        oggBytes = await encodeOpus(audioBuffer, audioStart, effectiveSeconds);
        audioMime = 'audio/ogg; codecs=opus';
        for (const candidate of request.sizes || [{ side: 512, fps: 15, quality: 0.72 }]) {
          const frames = await captureFrames(visualBlob, visualBlob.type, {
            side: candidate.side, fps: candidate.fps, quality: candidate.quality,
            bitrate: candidate.bitrate,
            start: videoStart, duration: effectiveSeconds,
          }, (done, total) => report('info', 'frames', { done, total }));
          if (!frames.length) throw new Error('No frames could be extracted');
          const metadata = await stickerMetadata(request.pack, request.author,
            await sha256Base64(oggBytes));
          webpBytes = buildAnimatedWebp(frames, candidate.side, exifFor(metadata));
          report('info', 'webp-built', {
            side: candidate.side,
            fps: candidate.fps,
            frames: frames.length,
            animationMs: frames.reduce((sum, frame) => sum + frame.durationMs, 0),
            bytes: webpBytes.length,
          });
          if (webpBytes.length <= MAX_STICKER_BYTES) {
            stickerSide = candidate.side;
            break;
          }
          webpBytes = null;
        }
        if (!webpBytes) throw new Error('The animation does not fit in 1 MB');
      }
      if (oggBytes.length > MAX_AUDIO_BYTES) throw new Error('The audio is too large for a sound sticker');
      const prepared = await prepareWebp(webpBytes, oggBytes, request.pack, request.author);
      if (request.dryRun) {
        return {
          ok: true,
          dryRun: true,
          stickerBytes: prepared.webp.length,
          audioBytes: prepared.ogg.length,
          seconds: audioSeconds,
        };
      }
      return sendPrepared(prepared.webp, prepared.ogg, audioSeconds, audioMime, request.pack,
        request.author, targetChat, stickerSide);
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
      #oxidezap-sound-sticker-button { position: fixed; right: 22px; bottom: 156px; z-index: 2147483000;
        width: 48px; height: 48px; border: 0; border-radius: 50%; background: #6740d6; color: #fff;
        cursor: pointer; display: grid; place-items: center; box-shadow: 0 8px 24px rgba(0,0,0,.35);
        transition: transform .15s ease, box-shadow .15s ease; }
      #oxidezap-sound-sticker-button:hover { transform: translateY(-1px) scale(1.03);
        box-shadow: 0 10px 28px rgba(0,0,0,.42); }
      #oxidezap-sound-sticker-button svg { width: 24px; height: 24px; }
      #oxidezap-sound-sticker-panel { position: fixed; right: 22px; bottom: 214px; z-index: 2147483001;
        box-sizing: border-box; width: min(380px, calc(100vw - 32px));
        max-height: calc(100vh - 254px); overflow: auto; padding: 18px;
        border-radius: 16px; background: rgba(32,44,51,.98); color: #e9edef;
        box-shadow: 0 24px 64px rgba(0,0,0,.5); border: 1px solid rgba(233,237,239,.08);
        font: 13px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif; backdrop-filter: blur(18px); }
      #oxidezap-sound-sticker-panel[hidden] { display: none; }
      .oz-head { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px;
        margin-bottom: 14px; }
      .oz-title { font-size: 16px; font-weight: 700; letter-spacing: .1px; }
      .oz-sub { color: #8696a0; margin-top: 2px; }
      .oz-close { border: 0; background: transparent; color: #8696a0; font-size: 18px; cursor: pointer;
        padding: 4px 6px; border-radius: 8px; }
      .oz-close:hover { background: rgba(255,255,255,.08); color: #e9edef; }
      .oz-file { box-sizing: border-box; display: flex; flex-direction: column; gap: 4px;
        margin-bottom: 12px; padding: 12px; border: 1px dashed #3b4a54; border-radius: 12px;
        cursor: pointer; transition: border-color .15s, background .15s; }
      .oz-file:hover { border-color: #6740d6; background: rgba(103,64,214,.08); }
      .oz-file-title { font-weight: 600; }
      .oz-file-hint { color: #8696a0; font-size: 12px; }
      .oz-file-name { margin-top: 6px; color: #8696a0; font-size: 12px; overflow: hidden;
        text-overflow: ellipsis; white-space: nowrap; }
      .oz-file-name.selected { color: #00a884; }
      .oz-note { margin: 2px 0 14px; padding: 10px 12px; border-radius: 10px;
        background: rgba(0,168,132,.08); color: #9fb3ad; font-size: 12px; }
      .oz-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 10px; }
      .oz-grid .oz-wide { grid-column: 1 / -1; }
      .oz-field { display: flex; flex-direction: column; gap: 5px; color: #8696a0; font-size: 12px; }
      .oz-field input { width: 100%; box-sizing: border-box; padding: 8px 10px; border: 1px solid #3b4a54;
        border-radius: 9px; background: #111b21; color: #e9edef; font: inherit; }
      .oz-field input:focus { outline: none; border-color: #6740d6;
        box-shadow: 0 0 0 3px rgba(103,64,214,.18); }
      #oxidezap-duration-hint { color: #8696a0; font-size: 11px; min-height: 14px; }
      #oxidezap-trim[hidden], #oz-seconds-field[hidden] { display: none; }
      .oz-trim { margin: 2px 0 14px; }
      .oz-trim-head { display: flex; justify-content: space-between; gap: 10px; color: #8696a0;
        font-size: 12px; margin-bottom: 6px; }
      #oxidezap-trim-label { color: #a78bfa; font-weight: 600; }
      .oz-trim-track { position: relative; height: 64px; border-radius: 12px; overflow: hidden;
        background: #111b21; border: 1px solid #3b4a54; user-select: none; }
      .oz-trim-thumbs { position: absolute; inset: 0; display: flex; opacity: .55;
        pointer-events: none; }
      .oz-trim-thumbs span { flex: 1; background-size: cover; background-position: center; }
      .oz-trim-highlight { position: absolute; top: 0; bottom: 0; background: rgba(103,64,214,.3);
        border-left: 2px solid #a78bfa; border-right: 2px solid #a78bfa; pointer-events: none; }
      .oz-trim-track input[type="range"] { position: absolute; left: 0; right: 0; bottom: -2px;
        width: 100%; height: 24px; margin: 0; background: transparent; pointer-events: none;
        -webkit-appearance: none; appearance: none; }
      .oz-trim-track input[type="range"]::-webkit-slider-runnable-track { height: 24px;
        background: transparent; }
      .oz-trim-track input[type="range"]::-webkit-slider-thumb { -webkit-appearance: none;
        appearance: none; pointer-events: auto; width: 16px; height: 16px; border-radius: 50%;
        background: #a78bfa; border: 2px solid #fff; box-shadow: 0 1px 4px rgba(0,0,0,.45);
        cursor: ew-resize; margin-top: 4px; }
      .oz-trim-track input[type="range"]::-moz-range-track { background: transparent; }
      .oz-trim-track input[type="range"]::-moz-range-thumb { pointer-events: auto; width: 14px;
        height: 14px; border-radius: 50%; background: #a78bfa; border: 2px solid #fff;
        box-shadow: 0 1px 4px rgba(0,0,0,.45); cursor: ew-resize; }
      .oz-trim-hint { color: #8696a0; font-size: 11px; margin-top: 4px; }
      .oz-trim-track input[type="range"] { display: none; }
      .oz-trim-handle { position: absolute; top: 50%; width: 18px; height: 18px;
        margin-top: -9px; border-radius: 50%; background: #a78bfa; border: 2px solid #fff;
        box-shadow: 0 1px 4px rgba(0,0,0,.45); cursor: ew-resize; touch-action: none;
        z-index: 2; }
      .oz-trim-handle:hover { transform: scale(1.08); }
      #oxidezap-sound-sticker-panel button.create { width: 100%; margin-top: 14px; padding: 11px;
        border: 0; border-radius: 22px; background: #00a884; color: #fff; font-weight: 700;
        cursor: pointer; }
      #oxidezap-sound-sticker-panel button.create:hover { background: #00c298; }
      #oxidezap-sound-sticker-panel button.create:disabled { opacity: .5; cursor: default; }
      #oxidezap-sound-sticker-panel button.clear { margin: 0 0 10px; padding: 4px 10px;
        border: 1px solid #3b4a54; border-radius: 6px; background: transparent;
        color: #8696a0; cursor: pointer; font: inherit; font-size: 12px; }
      #oxidezap-sound-sticker-panel button.clear:hover { color: #e9edef; border-color: #8696a0; }
      #oxidezap-sound-sticker-status { margin-top: 10px; min-height: 18px; color: #8696a0; font-size: 12px; }
      #oxidezap-sound-sticker-status.error { color: #ff6b6b; }
      @media (prefers-color-scheme: light) {
        #oxidezap-sound-sticker-panel { background: rgba(255,255,255,.98); color: #111b21;
          border-color: rgba(17,27,33,.08); box-shadow: 0 24px 64px rgba(17,27,33,.18); }
        .oz-sub, .oz-file-hint, .oz-file-name, .oz-field, #oxidezap-sound-sticker-status,
        #oxidezap-duration-hint, .oz-trim-head, .oz-trim-hint { color: #54656f; }
        #oxidezap-trim-label { color: #6740d6; }
        .oz-trim-track { background: #f0f2f5; border-color: #d1d7db; }
        .oz-close { color: #54656f; }
        .oz-close:hover { background: rgba(17,27,33,.06); color: #111b21; }
        .oz-file { border-color: #d1d7db; }
        .oz-file:hover { background: rgba(103,64,214,.06); }
        .oz-field input { background: #f0f2f5; color: #111b21; border-color: #d1d7db; }
        .oz-note { background: rgba(0,168,132,.08); color: #3b4a54; }
      }
    `;
    document.head.append(style);
  };

  const mountUI = () => {
    if (location.hostname !== 'web.whatsapp.com' || document.getElementById('oxidezap-sound-sticker-button')) return;
    addStyles();

    const fileRow = (id, title, hint, accept) => {
      const input = element('input', { type: 'file', id, accept, hidden: 'hidden' });
      const name = element('span', { class: 'oz-file-name', text: 'Choose a file' });
      const label = element('label', { class: 'oz-file' },
        element('span', { class: 'oz-file-title', text: title }),
        element('span', { class: 'oz-file-hint', text: hint }),
        name, input);
      input.addEventListener('change', () => {
        const file = input.files && input.files[0];
        name.textContent = file ? file.name : 'Choose a file';
        name.classList.toggle('selected', !!file);
      });
      return { label, input };
    };

    const status = element('div', { id: 'oxidezap-sound-sticker-status' });
    const visualRow = fileRow('oxidezap-visual', 'Video, GIF or image',
      'MP4, WebM, GIF, WebP, PNG or JPG',
      'video/*,image/gif,image/webp,image/png,image/jpeg');
    const audioRow = fileRow('oxidezap-audio', 'Audio (optional)',
      'Used for silent videos, GIFs and images', 'audio/*,video/*');
    const duration = element('input', { type: 'number', id: 'oxidezap-duration', min: '0.3', max: '60', step: '0.5', value: '10' });
    const durationHint = element('span', { id: 'oxidezap-duration-hint' });
    const secondsField = element('label', { class: 'oz-field oz-wide', id: 'oz-seconds-field' },
      element('span', { text: 'Seconds' }), duration, durationHint);
    const trimStartInput = element('input', { type: 'range', id: 'oxidezap-trim-start', min: '0', max: '10', step: '0.1', value: '0' });
    const trimEndInput = element('input', { type: 'range', id: 'oxidezap-trim-end', min: '0', max: '10', step: '0.1', value: '10' });
    const trimHighlight = element('div', { class: 'oz-trim-highlight', id: 'oxidezap-trim-highlight' });
    const trimThumbs = element('div', { class: 'oz-trim-thumbs', id: 'oxidezap-trim-thumbs' });
    const trimStartHandle = element('div', {
      class: 'oz-trim-handle start', role: 'slider', 'aria-label': 'Sticker start', tabindex: '0',
    });
    const trimEndHandle = element('div', {
      class: 'oz-trim-handle end', role: 'slider', 'aria-label': 'Sticker end', tabindex: '0',
    });
    const trimLabel = element('span', { id: 'oxidezap-trim-label', text: '0.0 s – 10.0 s' });
    const trimHint = element('div', { class: 'oz-trim-hint', text: 'Drag the handles to choose the part of the video.' });
    const trimTrack = element('div', { class: 'oz-trim-track', id: 'oxidezap-trim-track' },
      trimThumbs, trimHighlight, trimStartHandle, trimEndHandle, trimStartInput, trimEndInput);
    const trim = element('div', { class: 'oz-trim', id: 'oxidezap-trim', hidden: 'hidden' },
      element('div', { class: 'oz-trim-head' },
        element('span', { text: 'Sticker range' }), trimLabel),
      trimTrack,
      trimHint);
    const pack = element('input', { type: 'text', id: 'oxidezap-pack', placeholder: 'Sticker pack (optional)' });
    const author = element('input', { type: 'text', id: 'oxidezap-author', placeholder: 'Author (optional)' });
    const create = element('button', { class: 'create', type: 'button', text: 'Create and send' });
    const clear = element('button', {
      class: 'clear', type: 'button', title: 'Clear selected files', text: 'Clear files',
      onclick: () => {
        visualRow.input.value = '';
        audioRow.input.value = '';
        visualRow.input.dispatchEvent(new Event('change', { bubbles: true }));
        audioRow.input.dispatchEvent(new Event('change', { bubbles: true }));
        selectedVideoDuration = null;
        trim.hidden = true;
        secondsField.hidden = false;
        trimThumbs.textContent = '';
        status.textContent = '';
        status.classList.remove('error');
        create.disabled = false;
      },
    });
    const panel = element('div', { id: 'oxidezap-sound-sticker-panel', hidden: 'hidden' },
      element('div', { class: 'oz-head' },
        element('div', {},
          element('div', { class: 'oz-title', text: 'Sound sticker' }),
          element('div', { class: 'oz-sub', text: 'Turn a video, GIF or image into a sticker with audio.' })),
        element('button', { class: 'oz-close', type: 'button', text: '✕', onclick: () => { panel.hidden = true; } })),
      visualRow.label,
      trim,
      audioRow.label,
      clear,
      element('div', { class: 'oz-note', text: 'If the video has sound, it is used automatically. Silent videos, GIFs and images need an audio file.' }),
      element('div', { class: 'oz-grid' },
        secondsField,
        element('label', { class: 'oz-field' }, element('span', { text: 'Pack' }), pack),
        element('label', { class: 'oz-field' }, element('span', { text: 'Author' }), author)),
      create, status,
    );
    const button = element('button', {
      id: 'oxidezap-sound-sticker-button', type: 'button', title: 'Create a sound sticker',
      onclick: () => {
        panel.hidden = !panel.hidden;
        if (!panel.hidden && selectedVideoDuration) updateTrimUI();
      },
    });
    button.innerHTML = '<svg viewBox="0 0 24 24" fill="none" aria-hidden="true">'
      + '<path d="M4 4h16v11l-5 5H4z" stroke="currentColor" stroke-width="1.8"/>'
      + '<path d="M15 20v-5h5" stroke="currentColor" stroke-width="1.8"/>'
      + '<circle cx="9" cy="10" r="1.4" fill="currentColor"/>'
      + '<circle cx="15" cy="10" r="1.4" fill="currentColor"/>'
      + '<path d="M8.5 14c1.8 1.4 5.2 1.4 7 0" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>'
      + '</svg>';
    document.body.append(button, panel);

    const MIN_TRIM = 0.3;
    const MAX_TRIM = 60;
    // The Linux WebKit bridge converts from the beginning of the clip with
    // ffmpeg; the graphical trim is wired for the WebCodecs path (Windows).
    const canTrim = !(window.webkit && window.webkit.messageHandlers
      && window.webkit.messageHandlers.oxidezapSoundSticker);
    let selectedVideoDuration = null;
    let trimToken = 0;

    const updateTrimUI = () => {
      if (!selectedVideoDuration) return;
      const total = selectedVideoDuration;
      const start = Math.max(0, Math.min(total, Number(trimStartInput.value) || 0));
      const end = Math.max(start, Math.min(total, Number(trimEndInput.value) || 0));
      trimHighlight.style.left = (start / total * 100) + '%';
      trimHighlight.style.width = Math.max(0, ((end - start) / total * 100)) + '%';
      trimLabel.textContent = start.toFixed(1) + ' s – ' + end.toFixed(1)
        + ' s · ' + (end - start).toFixed(1) + ' s';
      duration.value = String(Math.max(MIN_TRIM, end - start));
      const width = trimTrack.clientWidth || 0;
      const place = (handle, value) => {
        const fraction = total > 0 ? Math.max(0, Math.min(1, value / total)) : 0;
        handle.style.left = (9 + Math.max(0, width - 18) * fraction) + 'px';
        handle.setAttribute('aria-valuemin', '0');
        handle.setAttribute('aria-valuemax', total.toFixed(1));
        handle.setAttribute('aria-valuenow', value.toFixed(1));
      };
      place(trimStartHandle, start);
      place(trimEndHandle, end);
    };

    const setTrimValues = (start, end) => {
      if (!selectedVideoDuration) return;
      const total = selectedVideoDuration;
      const min = Math.min(MIN_TRIM, total);
      let from = Math.max(0, Math.min(start, total - min));
      let to = Math.max(from, Math.min(end, total));
      if (to - from > MAX_TRIM) to = from + MAX_TRIM;
      if (to - from < min) from = Math.max(0, to - min);
      trimStartInput.value = String(from);
      trimEndInput.value = String(to);
      updateTrimUI();
    };

    const buildTrimThumbnails = async (file, token) => {
      trimThumbs.textContent = '';
      let loaded;
      try {
        loaded = await loadVideo(file);
      } catch (_error) {
        return;
      }
      const video = loaded.video;
      try {
        const canvas = document.createElement('canvas');
        canvas.width = 160;
        canvas.height = 90;
        const context = canvas.getContext('2d');
        const slices = 8;
        for (let index = 0; index < slices; index += 1) {
          if (token !== trimToken) return;
          const at = Math.min(Math.max(0, video.duration - 0.05),
            (index + 0.5) * video.duration / slices);
          await seekVideo(video, at);
          context.drawImage(video, 0, 0, canvas.width, canvas.height);
          const thumb = document.createElement('span');
          thumb.style.backgroundImage = 'url("' + canvas.toDataURL('image/jpeg', 0.5) + '")';
          trimThumbs.append(thumb);
        }
      } catch (_error) {
        // Thumbnails are optional; the handles still work without them.
      } finally {
        video.remove();
        URL.revokeObjectURL(loaded.url);
      }
    };

    trimStartInput.addEventListener('input', () => {
      if (!selectedVideoDuration) return;
      const start = Number(trimStartInput.value) || 0;
      let end = Number(trimEndInput.value) || 0;
      if (end - start < MIN_TRIM) end = start + MIN_TRIM;
      if (end - start > MAX_TRIM) end = start + MAX_TRIM;
      setTrimValues(start, end);
    });
    trimEndInput.addEventListener('input', () => {
      if (!selectedVideoDuration) return;
      const end = Number(trimEndInput.value) || 0;
      let start = Number(trimStartInput.value) || 0;
      if (end - start < MIN_TRIM) start = end - MIN_TRIM;
      if (end - start > MAX_TRIM) start = end - MAX_TRIM;
      setTrimValues(start, end);
    });

    let trimDrag = null;
    let trimDragRect = null;
    const trimValueAt = (clientX) => {
      const total = selectedVideoDuration || 0;
      const rect = trimDragRect || trimTrack.getBoundingClientRect();
      if (!total || !rect.width) return 0;
      return Math.max(0, Math.min(1, (clientX - rect.left) / rect.width)) * total;
    };
    const moveTrimDrag = (event) => {
      if (!trimDrag || !selectedVideoDuration) return;
      const value = trimValueAt(event.clientX);
      const start = Number(trimStartInput.value) || 0;
      const end = Number(trimEndInput.value) || 0;
      if (trimDrag === 'start') setTrimValues(Math.min(value, end - MIN_TRIM), end);
      else setTrimValues(start, Math.max(value, start + MIN_TRIM));
    };
    const startTrimDrag = (which) => (event) => {
      if (!selectedVideoDuration) return;
      event.preventDefault();
      trimDrag = which;
      trimDragRect = trimTrack.getBoundingClientRect();
      if (event.pointerId != null && trimTrack.setPointerCapture) {
        try { trimTrack.setPointerCapture(event.pointerId); } catch (_error) { /* ignore */ }
      }
      moveTrimDrag(event);
    };
    const endTrimDrag = () => {
      trimDrag = null;
      trimDragRect = null;
    };
    trimStartHandle.addEventListener('pointerdown', startTrimDrag('start'));
    trimEndHandle.addEventListener('pointerdown', startTrimDrag('end'));
    trimTrack.addEventListener('pointermove', moveTrimDrag);
    trimTrack.addEventListener('pointerup', endTrimDrag);
    trimTrack.addEventListener('pointercancel', endTrimDrag);

    const nudgeTrim = (which) => (event) => {
      if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
      if (!selectedVideoDuration) return;
      event.preventDefault();
      const step = event.shiftKey ? 1 : 0.1;
      const delta = event.key === 'ArrowLeft' ? -step : step;
      const start = Number(trimStartInput.value) || 0;
      const end = Number(trimEndInput.value) || 0;
      if (which === 'start') {
        setTrimValues(Math.min(Math.max(0, start + delta), end - MIN_TRIM), end);
      } else {
        setTrimValues(start,
          Math.max(start + MIN_TRIM, Math.min(selectedVideoDuration, end + delta)));
      }
    };
    trimStartHandle.addEventListener('keydown', nudgeTrim('start'));
    trimEndHandle.addEventListener('keydown', nudgeTrim('end'));

    visualRow.input.addEventListener('change', async () => {
      const file = visualRow.input.files && visualRow.input.files[0];
      selectedVideoDuration = null;
      trimToken += 1;
      const token = trimToken;
      durationHint.textContent = '';
      duration.max = '60';
      trim.hidden = true;
      secondsField.hidden = false;
      trimThumbs.textContent = '';
      trimHint.textContent = 'Drag the handles to choose the part of the video.';
      if (!file) return;
      const isVideo = /^video\//i.test(file.type || '')
        || /\.(mp4|webm|mov|m4v|mkv)$/i.test(file.name || '');
      if (!isVideo) return;
      try {
        const loaded = await loadVideo(file);
        if (token !== trimToken) {
          loaded.video.remove();
          URL.revokeObjectURL(loaded.url);
          return;
        }
        selectedVideoDuration = loaded.video.duration;
        loaded.video.remove();
        URL.revokeObjectURL(loaded.url);
        if (Number.isFinite(selectedVideoDuration)) {
          durationHint.textContent = 'Video duration: ' + selectedVideoDuration.toFixed(1) + ' s';
          duration.max = String(Math.max(0.3, Math.floor(selectedVideoDuration * 10) / 10));
          if (canTrim) {
            trim.hidden = false;
            secondsField.hidden = true;
            trimStartInput.max = String(selectedVideoDuration);
            trimEndInput.max = String(selectedVideoDuration);
            trimStartInput.min = '0';
            trimEndInput.min = '0';
            trimStartInput.step = '0.1';
            trimEndInput.step = '0.1';
            trimHint.textContent = 'Video: ' + selectedVideoDuration.toFixed(1)
              + ' s · drag the handles to choose the range.';
            setTrimValues(0, Math.min(selectedVideoDuration, 10));
            buildTrimThumbnails(file, token);
          } else if ((Number(duration.value) || 0) > selectedVideoDuration) {
            duration.value = duration.max;
          }
        }
      } catch (_error) {
        durationHint.textContent = 'Could not read the video duration.';
      }
    });

    API.onStatus = (level, event, data) => {
      if (event === 'frames' && data) status.textContent = 'Reading frames: ' + data.done + '/' + data.total;
      else if (event === 'audio-ready' && data) status.textContent = 'Audio ready: ' + data.seconds.toFixed(1) + ' s';
      else if (event === 'webp-ready' && data) status.textContent = 'Sticker ready: ' + Math.round(data.bytes / 1000) + ' KB';
      else if (level === 'error' && data && data.message) {
        status.textContent = data.message;
        status.classList.add('error');
      }
    };

    create.addEventListener('click', async () => {
      const file = visualRow.input.files && visualRow.input.files[0];
      if (!file) {
        status.textContent = 'Choose a video, GIF or image first.';
        status.classList.add('error');
        return;
      }
      const activeChat = (() => {
        try {
          return window.require('WAWebChatCollection').ChatCollection.getActive();
        } catch (_error) {
          return null;
        }
      })();
      if (!activeChat) {
        status.textContent = 'Open a chat first, then create the sticker.';
        status.classList.add('error');
        return;
      }
      const useTrim = !!selectedVideoDuration && !trim.hidden;
      const start = useTrim ? Math.max(0, Number(trimStartInput.value) || 0) : 0;
      const seconds = useTrim
        ? Math.max(MIN_TRIM, (Number(trimEndInput.value) || 0) - start)
        : (Number(duration.value) || 10);
      if (selectedVideoDuration && start + seconds > selectedVideoDuration + 0.05) {
        status.textContent = 'The video is ' + selectedVideoDuration.toFixed(1)
          + ' s long; choose a range that ends at or before '
          + (Math.floor(selectedVideoDuration * 10) / 10).toFixed(1) + ' s.';
        status.classList.add('error');
        return;
      }
      create.disabled = true;
      status.textContent = 'Creating sound sticker…';
      status.classList.remove('error');
      const result = await API.run({
        visual: file,
        visualName: file.name,
        audio: audioRow.input.files && audioRow.input.files[0],
        audioName: audioRow.input.files && audioRow.input.files[0] ? audioRow.input.files[0].name : null,
        start,
        duration: seconds,
        pack: pack.value,
        author: author.value,
        sizes: [
          { side: 512, fps: 15, quality: 0.72 },
          { side: 384, fps: 12, quality: 0.7 },
          { side: 256, fps: 10, quality: 0.65 },
          { side: 384, fps: 8, quality: 0.65, bitrate: 160000 },
          { side: 256, fps: 8, quality: 0.6, bitrate: 120000 },
          { side: 192, fps: 8, quality: 0.55, bitrate: 100000 },
          { side: 192, fps: 6, quality: 0.5, bitrate: 80000 },
          { side: 160, fps: 6, quality: 0.5, bitrate: 70000 },
        ],
      });
      status.textContent = result.ok
        ? 'Sent (' + Math.round(result.stickerBytes / 1000) + ' KB sticker, '
          + Math.round(result.audioBytes / 1000) + ' KB audio, '
          + result.seconds.toFixed(1) + ' s)'
        : result.error;
      status.classList.toggle('error', !result.ok);
      create.disabled = false;
    });
  };

  report('info', 'capabilities', API.capabilities());

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', mountUI, { once: true });
  } else {
    mountUI();
  }

})();
