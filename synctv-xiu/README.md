# synctv-xiu

Consolidated streaming library for SyncTV, providing RTMP, RTSP, HLS, and HTTP-FLV protocol support with FLV/MPEG-TS container formats.

This crate is derived from [xiu](https://github.com/harlanc/xiu) by HarlanC, restructured from 9 separate crates into a single unified crate with the following modules:

- **bytesio** - Async byte I/O utilities built on tokio
- **h264** - H.264 (AVC) bitstream parser (SPS/PPS)
- **av1** - AV1 bitstream helpers (OBU parsing, the sequence header, and the codec configuration record)
- **flv** - FLV container format (muxer, demuxer, AMF0)
- **mpegts** - MPEG-TS container format (PAT/PMT/PES)
- **fmp4** - Fragmented MP4 writer (initialization segment and media fragments)
- **streamhub** - Central event bus for stream distribution
- **storage** - Pluggable HLS segment storage (file, memory, S3-compatible object storage)
- **rtmp** - RTMP protocol (handshake, chunking, sessions, Enhanced RTMP video)
- **srt** - SRT publishing (handshake with SYN cookies, AES encryption, live ARQ
  transport, and the listener that turns the MPEG-TS a publisher sends into
  StreamHub frames)
- **rtsp** - RTSP client ingest, RTP over TCP/UDP, Basic/Digest authentication,
  multi-track selection, and H.264/H.265/AAC conversion to StreamHub frames
- **hls** - HLS protocol (RTMP-to-HLS remuxer in MPEG-TS and fragmented MP4,
  segment management, HTTP server)
- **httpflv** - HTTP-FLV streaming
- **webrtc** - WHIP ingest and WHEP playback (ICE/DTLS/SRTP sessions,
  H.264/H.265/AV1 RTP packetization, AAC to Opus conversion for WebRTC viewers)

## WebRTC playback

Every stream in `StreamHub` plays over WHEP, and every viewer starts from the last
key frame: once its connection is up, it is sent the video packets since that key
frame, then every packet of the stream from there on. While it connects it is sent
nothing. Streams published over WHIP or pulled from WHEP sources are forwarded as the
RTP packets they arrive as, and the hub keeps the packets since the last key frame of
each of them, at most 2,048 packets or 4 MiB; a GOP beyond that leaves a viewer waiting
for the next key frame. The cluster relay carries the key frame statement of a stream
on its packets, so the viewers of any node start the same way. RTMP, SRT, RTSP,
HTTP-FLV, and relay inputs arrive as FLV frames: one bridge per stream converts them
for all of its viewers, and keeps the packets since the last key frame for the viewers
that join.

| Stream input | WebRTC |
| --- | --- |
| H.264 | RTP H.264 (RFC 6184) |
| H.265 | RTP H.265 (RFC 7798) |
| AV1 | RTP AV1 (AV1 RTP payload format) |
| AAC | Opus, 48 kHz |
| Other video or audio codecs, video that reorders its frames | Refused; play over HLS or HTTP-FLV |

## WebRTC publishing

WHIP takes H.264 with Opus. A publisher that ranks AV1 first in its offer, or that
states no H.264, sends AV1: its temporal units become the Enhanced RTMP video
messages an RTMP AV1 publisher's arrive as, so every output gets the same stream.

The publisher states the video codec of its stream in a `MediaInfo` message. The hub
keeps that statement for the subscribers that pass the publisher's packets on: a WHEP
viewer is answered with the codec the stream carries, and a viewer that cannot decode
it is refused. The cluster relay carries the statement on the video packets.

## RTMP ingest

A publisher that states Enhanced RTMP support in `connect` is offered `avc1`,
`hvc1`, `av01`, `mp4a`, and `Opus`. H.264 and H.265 that arrive in the Enhanced
RTMP form are rewritten to the classic FLV video header at ingest, so every
viewer gets the same bytes whichever form the publisher used. AV1 has no
classic form: its messages stay in the Enhanced RTMP form through StreamHub,
HTTP-FLV, and RTMP playback, so those players read them as they came in.

Audio that arrives in the Enhanced RTMP form goes on as AAC, the one audio
format the outputs carry: `mp4a` in the classic FLV form, `Opus` decoded and
encoded to AAC, as it is from a WebRTC publisher.

Supported mappings:

| RTMP input | StreamHub / HTTP-FLV | HLS |
| --- | --- | --- |
| H.264 | AVC FLV tags | MPEG-TS H.264 |
| H.265 | HEVC FLV codec ID 12 | MPEG-TS H.265 |
| AV1 | Enhanced RTMP `av01` messages | Fragmented MP4 |
| AAC | AAC FLV tags | MPEG-TS AAC, or MP4 in a stream with AV1 video |
| Opus | AAC FLV tags, transcoded | MPEG-TS AAC |

HLS carries AV1 in fragmented MP4: the playlist names an initialization
segment that states the tracks, followed by `.mp4` fragments cut at key frames.
When the tracks change mid-stream, a discontinuity introduces a new
initialization segment.

## S3 storage feature flags

The S3 backend is enabled with `s3` and requires one Rustls crypto provider:
use `tls-aws-lc` or `tls-ring`. Certificate-root features such as
`tls-webpki-roots` and `tls-native-roots` remain application choices. The
provider feature is selected by the application so a workspace can choose its
required cryptographic backend.

## RTSP ingest

External `rtsp://` sources enter the same StreamHub pipeline as RTMP and
HTTP-FLV sources. Each SyncTV media item owns an independent pull session, so a
node can run multiple RTSP sources concurrently within its configured external
stream capacity. The default selects the first compatible video and audio
tracks and transports RTP over interleaved TCP. The public RTSP configuration
also supports exact SDP track indices, disabled audio/video tracks, and UDP.

Supported output mappings:

| RTSP input | StreamHub / HTTP-FLV | HLS |
| --- | --- | --- |
| H.264 | AVC FLV tags | MPEG-TS H.264 |
| H.265 | HEVC FLV codec ID 12 | MPEG-TS H.265 |
| AAC | AAC FLV tags | MPEG-TS AAC |

RTSP sources are published through the same live stream path as RTMP. HLS exposes a short sliding segment window,
and HTTP-FLV follows the live edge. The stream pipeline keeps live segments for
active playback and evicts them as the window advances.

## SRT ingest

`SrtServer` takes publishers on one UDP socket, which every session shares. A
publisher states the stream it pushes in the `StreamID` of its handshake, in
the access control form of SRT (`#!::r=<app>/<stream>,m=publish,s=<secret>`), as
a prefixed path (`publish:<app>/<stream>?token=...`), or as a plain path. It is
admitted through the publish authenticator the RTMP server uses, registers its
stream as a user push, and stops with the RTMP server when the stream hub
restarts. The listener takes no viewers: reading a stream over SRT is refused.

Supported input mappings:

| SRT input | StreamHub / HTTP-FLV | HLS |
| --- | --- | --- |
| H.264 | AVC FLV tags | MPEG-TS H.264 |
| H.265 | HEVC FLV codec ID 12 | MPEG-TS H.265 |
| AAC | AAC FLV tags | MPEG-TS AAC |
| Other codecs | Passed over | Passed over |

## License

MIT - see the [original project](https://github.com/harlanc/xiu) for details.
