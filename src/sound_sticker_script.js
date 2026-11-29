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
    try {
      window.webkit.messageHandlers.oxidezapSoundSticker.postMessage(
        JSON.stringify({ kind: 'report', level, event, data: data || null })
      );
    } catch (_error) {
      // No host handler during standalone tests.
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

  const encodeFrame = async (source, canvas, context, quality) => {
    context.clearRect(0, 0, canvas.width, canvas.height);
    context.drawImage(source, 0, 0, canvas.width, canvas.height);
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
    const canvas = encoder ? null : new OffscreenCanvas(options.side, options.side);
    const context = encoder ? null : canvas.getContext('2d');
    const frames = [];
    const durations = [];

    const addFrame = async (source) => {
      if (encoder) {
        await encoder.encode(source);
        durations.push(Math.round(stepMs));
      } else {
        frames.push({ ...await encodeFrame(source, canvas, context, options.quality), durationMs: Math.round(stepMs) });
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
                  await encoder.encode(frame.image);
                  durations.push(Math.round(stepMs));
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
      durations.push(durationMs);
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
      const visualBlob = request.visual;
      const audioBlob = request.audio || visualBlob;
      if (!(visualBlob instanceof Blob)) throw new Error('A visual file is required');
      report('info', 'start', { bytes: visualBlob.size });
      const seconds = Math.max(0.3, Math.min(60, Number(request.duration) || 10));
      const direct = /\.webp$/i.test(request.visualName || '')
        && /\.(ogg|opus)$/i.test(request.audioName || '');
      let webpBytes;
      let oggBytes;
      let audioMime = 'audio/ogg; codecs=opus';
      let audioSeconds = seconds;
      if (direct) {
        webpBytes = new Uint8Array(await visualBlob.arrayBuffer());
        oggBytes = new Uint8Array(await audioBlob.arrayBuffer());
        audioMime = /\.(m4a|mp4|aac)$/i.test(request.audioName || '')
          ? 'audio/m4a' : 'audio/ogg; codecs=opus';
      } else if (window.webkit && window.webkit.messageHandlers
        && window.webkit.messageHandlers.oxidezapSoundSticker) {
        const converted = await convertViaRust(request, seconds);
        webpBytes = base64ToBytes(converted.webp);
        oggBytes = base64ToBytes(converted.ogg);
        audioMime = converted.mime || audioMime;
        audioSeconds = converted.seconds || seconds;
      } else {
        const audioBuffer = await decodeAudio(audioBlob, SAMPLE_RATE, 1);
        oggBytes = await encodeOpus(audioBuffer);
        audioMime = 'audio/ogg; codecs=opus';
        for (const candidate of request.sizes || [{ side: 512, fps: 15, quality: 0.72 }]) {
          const frames = await captureFrames(visualBlob, visualBlob.type, {
            side: candidate.side, fps: candidate.fps, quality: candidate.quality,
            start: Number(request.start) || 0, duration: Math.min(seconds, audioBuffer.duration),
          }, (done, total) => report('info', 'frames', { done, total }));
          if (!frames.length) throw new Error('No frames could be extracted');
          const metadata = await stickerMetadata(request.pack, request.author,
            await sha256Base64(oggBytes));
          webpBytes = buildAnimatedWebp(frames, candidate.side, exifFor(metadata));
          if (webpBytes.length <= MAX_STICKER_BYTES) break;
          webpBytes = null;
        }
        if (!webpBytes) throw new Error('The animation does not fit in 1 MB');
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
        width: 320px; max-height: 70vh; overflow: auto; padding: 16px; border-radius: 12px;
        background: #202c33; color: #e9edef; box-shadow: 0 8px 32px rgba(0,0,0,.45);
        font: 13px/1.4 system-ui, sans-serif; }
      #oxidezap-sound-sticker-panel label { display: block; margin: 10px 0 4px; color: #8696a0; }
      #oxidezap-sound-sticker-panel input[type=text], #oxidezap-sound-sticker-panel input[type=number] {
        width: 100%; padding: 6px 8px; border: 1px solid #3b4a54; border-radius: 6px;
        background: #111b21; color: #e9edef; }
      #oxidezap-sound-sticker-panel button.create { width: 100%; margin-top: 14px; padding: 9px;
        border: 0; border-radius: 18px; background: #00a884; color: #fff; font-weight: 600; cursor: pointer; }
      #oxidezap-sound-sticker-panel button.create:disabled { opacity: .5; cursor: default; }
      #oxidezap-sound-sticker-panel button.clear { margin-top: 6px; padding: 4px 10px;
        border: 1px solid #3b4a54; border-radius: 6px; background: transparent;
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
    const visual = element('input', {
      type: 'file', id: 'oxidezap-visual', accept: 'video/*,image/gif,image/webp,image/png,image/jpeg',
    });
    const audio = element('input', {
      type: 'file', id: 'oxidezap-audio', accept: 'audio/*,video/*',
    });
    const duration = element('input', { type: 'number', id: 'oxidezap-duration', min: '0.3', max: '60', step: '0.5', value: '10' });
    const pack = element('input', { type: 'text', id: 'oxidezap-pack', placeholder: 'Sticker pack (optional)' });
    const author = element('input', { type: 'text', id: 'oxidezap-author', placeholder: 'Author (optional)' });
    const create = element('button', { class: 'create', type: 'button', text: 'Create and send' });
    const clear = element('button', {
      class: 'clear', type: 'button', title: 'Clear selected files', text: 'Clear files',
      onclick: () => {
        visual.value = '';
        audio.value = '';
        status.textContent = '';
        status.classList.remove('error');
        create.disabled = false;
      },
    });
    const panel = element('div', { id: 'oxidezap-sound-sticker-panel', hidden: 'hidden' },
      element('strong', { text: 'Sound sticker' }),
      element('label', { text: 'Video, GIF or image' }), visual,
      element('label', { text: 'Audio (optional — defaults to the video sound)' }), audio,
      clear,
      element('label', { text: 'Seconds' }), duration,
      element('label', { text: 'Pack' }), pack,
      element('label', { text: 'Author' }), author,
      create, status,
    );
    const button = element('button', {
      id: 'oxidezap-sound-sticker-button', type: 'button', title: 'Create a sound sticker', text: '🔊',
      onclick: () => { panel.hidden = !panel.hidden; },
    });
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
        .find((element) => (element.textContent || '').trim() === 'wa-wordmark'
          && element.getBoundingClientRect().top < 120);
      if (!wordmark) return null;
      let row = wordmark.parentElement?.parentElement;
      while (row && row.parentElement) {
        const rect = row.getBoundingClientRect();
        if (rect.width >= 500 && rect.width <= 900
          && rect.height >= 24 && rect.height <= 100) return row;
        row = row.parentElement;
      }
      return wordmark.parentElement;
    };
    const headerButtons = () => {
      const row = headerRow();
      if (!row) return [];
      return Array.from(row.querySelectorAll('[data-testid], [aria-label], [title], button, [role="button"], span, div'))
        .filter((element) => element !== button && !panel.contains(element)
          && element.getBoundingClientRect().width >= 16)
        .sort((left, right) =>
          right.getBoundingClientRect().right - left.getBoundingClientRect().right);
    };
    const placeButton = () => {
      const settings = settingsSelectors
        .map((selector) => document.querySelector(selector))
        .find((candidate) => candidate && candidate.isConnected);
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

    create.addEventListener('click', async () => {
      if (!visual.files || !visual.files[0]) {
        status.textContent = 'Choose a video, GIF or image first.';
        status.classList.add('error');
        return;
      }
      create.disabled = true;
      status.textContent = 'Creating sound sticker…';
      status.classList.remove('error');
      const result = await API.run({
        visual: visual.files[0],
        visualName: visual.files[0].name,
        audio: audio.files && audio.files[0],
        audioName: audio.files && audio.files[0] ? audio.files[0].name : null,
        start: 0,
        duration: Number(duration.value) || 10,
        pack: pack.value,
        author: author.value,
        sizes: [
          { side: 512, fps: 15, quality: 0.72 },
          { side: 384, fps: 12, quality: 0.7 },
          { side: 256, fps: 10, quality: 0.65 },
        ],
      });
      status.textContent = result.ok
        ? 'Sent (' + Math.round(result.stickerBytes / 1000) + ' KB sticker, '
          + Math.round(result.audioBytes / 1000) + ' KB audio)'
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
