# Sound stickers

OxideZap can create WhatsApp sound stickers directly from the open WhatsApp Web
page. A speaker button next to the green settings icon opens a panel where you
pick a video, GIF or image, optionally an audio file, and press
"Create and send". "Clear files" resets both selections.

## How it works

The feature is an injected WebKit user script (src/sound_sticker_script.js)
running in the main world of web.whatsapp.com, next to OxideZap's existing
connection and media scripts. It:

1. enables WhatsApp Web's local sound-sticker gates
   (sound_stickers_consumption_enabled, sound_stickers_creation_enabled,
   sound_stickers_audio_playing_enabled) so the client does not drop the
   audio track;
2. sends the selected visual and audio files to the Rust side in base64 chunks
   through the oxidezapSoundSticker WebKit message handler;
3. Rust runs ffmpeg to produce an animated WebP (512 px, 12 fps) and an M4A/AAC
   audio file, then injects both back into the page;
4. the page rewrites the WebP EXIF TIFF tag 0x5741 with sticker-pack-id, emojis
   and sound-sha256, uploads the audio through WhatsApp's encrypted media
   upload and sends the WebP with stickerAudio attached.

The sticker and its audio are two separate encrypted files linked by the
audioStickerMessage (field 134) inside the WhatsApp message. Nothing is sent
to any server other than WhatsApp.

WebCodecs/WebAudio conversion is kept only as a fallback for builds where the
native message handler is unavailable. WebKitGTK builds in this environment
report canvas WebP and VP8 VideoEncoder support but fail at encode time, which
is why ffmpeg is the default path.

## Accepted inputs

- Visual: MP4, WebM, MOV, M4V, AVI, MKV, GIF, PNG, JPG, JPEG, WebP, BMP.
- Audio: OGG/Opus, Opus, MP3, M4A, AAC, WAV, FLAC, MP4.
- With no audio file, the creator uses the visual's own audio for videos and
  generates silence for still images.
- Duration: 0.3 to 60 seconds.

## Direct mode (pre-converted media)

Selecting an already converted `.webp` visual with an `.ogg` or `.m4a`
audio file skips ffmpeg. Use this when ffmpeg is not installed:

    ffmpeg -i input.mp4 -vf 'fps=12,scale=512:512' -c:v libwebp_anim -quality 62 -loop 0 sticker.webp
    ffmpeg -i input.mp4 -vn -ac 1 -ar 48000 -c:a aac -b:a 48k sticker.m4a

## Why M4A/AAC

WhatsApp accepts Ogg/Opus, but some WebKitGTK/GStreamer builds report
`canPlayType('audio/ogg; codecs=opus')` as supported and still fail to decode
it, showing "No se pudo reproducir el sonido del sticker". AAC in M4A plays
correctly on those builds and is accepted by the sound-sticker protocol.

## Requirements and limits

- ffmpeg and ffprobe must be on PATH for the conversion path.
- Sticker: at most 1 MB (WhatsApp rejects larger uploads with HTTP 413).
- Audio: at most 1 MB (roughly 10 minutes at 32 kbps).
- The recipient needs a WhatsApp version that plays sound stickers; older
  clients show an "unsupported message" notice.
- This uses undocumented internals of WhatsApp Web and can break when
  WhatsApp changes its code. It is unofficial and not endorsed by Meta.

## Implementation notes

The code was written from the wire-format description of sound stickers, not
copied from third-party extensions: OxideZap is MIT-licensed, while the public
Chrome extension that inspired the protocol notes is PolyForm Noncommercial.

Rust owns script registration, the conversion jobs and the progress/error
reports. The page owns file selection, EXIF rewriting and sending. File bytes
travel from the page to Rust in 64 KB base64 chunks; the converted media is
injected back as a single base64 payload.

Run the format-level checks of the injected script with:

    node scripts/test-sound-sticker-script.mjs

Run the Rust test suite as documented in AGENTS.md.
