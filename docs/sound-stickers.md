# Sound stickers

OxideZap can create WhatsApp sound stickers directly from the open WhatsApp Web
page. A small speaker button appears at the bottom right of the page; clicking
it opens a panel where you pick a video, GIF or image, optionally an audio file,
and press "Create and send".

## How it works

The feature is an injected WebKit user script (src/sound_sticker_script.js)
running in the main world of web.whatsapp.com, next to OxideZap's existing
connection and media scripts. It:

1. enables WhatsApp Web's local sound-sticker gates
   (sound_stickers_consumption_enabled, sound_stickers_creation_enabled,
   sound_stickers_audio_playing_enabled) so the client does not drop the
   audio track;
2. captures frames with a canvas and encodes them as an animated WebP, with a
   TIFF/EXIF tag 0x5741 containing sticker-pack-id, emojis and sound-sha256;
3. decodes the audio with WebAudio, resamples it to 48 kHz mono, encodes Opus
   with WebCodecs AudioEncoder and muxes it into Ogg/Opus;
4. uploads the audio through WhatsApp's own encrypted media upload and sends
   the WebP with stickerAudio attached.

The sticker and its audio are two separate encrypted files linked by the
audioStickerMessage (field 134) inside the WhatsApp message. Nothing is sent
to any server other than WhatsApp.

## Direct mode (pre-converted media)

Some WebKitGTK builds cannot encode WebP from a canvas and cannot encode VP8
with VideoEncoder, even though both APIs are exposed. When that happens,
convert the media with ffmpeg and select the two generated files in the panel:

    ffmpeg -i input.mp4 -vf 'fps=12,scale=512:512' -c:v libwebp_anim -quality 62 -loop 0 sticker.webp
    ffmpeg -i input.mp4 -vn -ac 1 -ar 48000 -c:a libopus -b:a 32k sticker.ogg

Pick sticker.webp as the visual file and sticker.ogg as the audio file. The
creator detects the extensions, rewrites the WebP EXIF with the correct
sound-sha256, and sends the sticker without trying to convert anything.

## Requirements and limits

- WebKitGTK with WebCodecs (AudioEncoder), WebAudio, OffscreenCanvas and WebP
  canvas encoding. The script feature-detects them and reports a clear error
  when unavailable.
- Sticker: at most 1 MB (WhatsApp rejects larger uploads with HTTP 413). The
  creator retries at 512, 384 and 256 px with decreasing frame rates.
- Audio: at most 1 MB (roughly 10 minutes at 32 kbps).
- Duration: 0.3 to 60 seconds. If no audio file is selected, the creator
  decodes the sound of the chosen video; for silent or unsupported containers,
  pick a separate audio file.
- The recipient needs a WhatsApp version that plays sound stickers; older
  clients show an "unsupported message" notice.
- This uses undocumented internals of WhatsApp Web and can break when
  WhatsApp changes its code. It is unofficial and not endorsed by Meta.

## Implementation notes

The code was written from the wire-format description of sound stickers, not
copied from third-party extensions: OxideZap is MIT-licensed, while the public
Chrome extension that inspired the protocol notes is PolyForm Noncommercial.

Rust owns the script registration and parses progress/error reports sent by
the page through the oxidezapSoundSticker WebKit message handler. The page
itself owns file selection, conversion and sending, so no file bytes ever
travel through the GTK/GPUI layers.

Run the format-level checks of the injected script with:

    node scripts/test-sound-sticker-script.mjs

Run the Rust test suite as documented in AGENTS.md.
