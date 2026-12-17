//! The start of a stream that reaches the hub as packets, for viewers that join mid-GOP.

use {
    super::define::{PacketData, PacketDataReceiver},
    std::collections::VecDeque,
    std::fmt,
    std::sync::Arc,
    tokio::sync::{Mutex, MutexGuard},
};

/// Video packets a start holds at most: the frame of the key frame and the frames after it.
const MAX_PACKETS: usize = 2_048;
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// The video packets since the last key frame of a stream that reaches the hub as packets.
///
/// The packet loop of the stream takes every video packet in, reads the viewers of the
/// stream, and fans the packet out to them under the lock of the cache. A viewer that
/// takes its start in between is served by the cache alone, so it gets every packet
/// exactly once.
#[derive(Clone)]
pub struct PacketCache {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
}

/// The start of a stream, as the packet loop of the stream holds it from taking a packet
/// in until it fanned the packet out.
#[derive(Default)]
pub(crate) struct State {
    /// The frame being received. Once another frame begins it joins the packets: a key
    /// frame replaces them, any other frame follows them.
    frame: VecDeque<PacketData>,
    frame_timestamp: Option<u32>,
    frame_is_key_frame: bool,
    /// The frame of the key frame and the frames after it. Empty until a key frame arrived.
    packets: VecDeque<PacketData>,
    /// The bytes of `packets` and `frame`.
    bytes: usize,
    /// A frame went beyond the limits. What is left of it is left out, as a frame no
    /// viewer gets whole cannot be started from.
    leaving_out_frame: bool,
    max_packets: usize,
    max_bytes: usize,
}

impl PacketCache {
    pub(crate) fn new() -> Self {
        Self::with_limits(MAX_PACKETS, MAX_BYTES)
    }

    fn with_limits(max_packets: usize, max_bytes: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    max_packets,
                    max_bytes,
                    ..State::default()
                }),
            }),
        }
    }

    pub(crate) fn reader(&self) -> PacketStart {
        PacketStart(Arc::clone(&self.shared))
    }

    /// Locks the start of the stream for the packet loop of the stream, from taking a
    /// packet in until it fanned the packet out.
    pub(crate) async fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().await
    }
}

impl State {
    /// The bytes of the video packets.
    fn bytes_of(packets: &VecDeque<PacketData>) -> usize {
        packets
            .iter()
            .filter_map(|packet| match packet {
                PacketData::Video { data, .. } => Some(data.len()),
                PacketData::Audio { .. } => None,
            })
            .sum()
    }

    /// Takes a packet into the start.
    pub(crate) fn store(&mut self, packet: &PacketData) {
        let PacketData::Video {
            timestamp,
            data,
            keyframe,
        } = packet
        else {
            // A viewer starts from where the video starts. The audio it gets from there on.
            return;
        };
        if self.leaving_out_frame {
            if self.frame_timestamp == Some(*timestamp) {
                return;
            }
            self.leaving_out_frame = false;
        }
        if self.frame_timestamp.is_some_and(|seen| seen != *timestamp) {
            // Another frame begins with this packet, so the one before it is complete.
            let frame = std::mem::take(&mut self.frame);
            if self.frame_is_key_frame {
                // The frame starts the GOP a viewer gets: the one before it leaves.
                self.bytes -= Self::bytes_of(&self.packets);
                self.packets = frame;
            } else if self.packets.is_empty() {
                // No GOP to start from holds it.
                self.bytes -= Self::bytes_of(&frame);
            } else {
                self.packets.extend(frame);
            }
            self.frame_is_key_frame = false;
        }
        self.frame_timestamp = Some(*timestamp);
        self.frame_is_key_frame |= *keyframe;
        self.bytes += data.len();
        self.frame.push_back(packet.clone());
        if self.bytes > self.max_bytes || self.packets.len() + self.frame.len() > self.max_packets {
            self.packets.clear();
            self.frame.clear();
            self.bytes = 0;
            self.frame_is_key_frame = false;
            self.leaving_out_frame = true;
        }
    }
}

/// The start of a stream that reaches the hub as packets, for a viewer of it.
#[derive(Clone)]
pub struct PacketStart(Arc<Shared>);

impl PacketStart {
    /// The video packets since the key frame before this moment, oldest first, for a
    /// viewer whose connection is up. What reached the viewer's channel before is
    /// dropped, since the packets include it: they reach back to the key frame.
    pub async fn start(&self, receiver: &mut PacketDataReceiver) -> VecDeque<PacketData> {
        let state = self.0.state.lock().await;
        while receiver.try_recv().is_ok() {}
        // Until a key frame arrives, or when the last one is too far back to be held,
        // there is nothing a viewer can start from: the viewer starts from the next one.
        if state.packets.is_empty() && !state.frame_is_key_frame {
            return VecDeque::new();
        }
        state
            .packets
            .iter()
            .chain(state.frame.iter())
            .cloned()
            .collect()
    }
}

impl fmt::Debug for PacketStart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PacketStart")
    }
}

#[cfg(test)]
mod tests {
    use {super::*, bytes::Bytes, tokio::sync::mpsc};

    /// The packets of a frame, which shares one timestamp.
    fn frame(timestamp: u32, key_frame: bool, packets: usize) -> Vec<PacketData> {
        (0..packets)
            .map(|position| PacketData::Video {
                timestamp,
                data: Bytes::from_static(b"packet"),
                // The producer states the frame with the packet that ends it.
                keyframe: key_frame && position + 1 == packets,
            })
            .collect()
    }

    fn video(timestamp: u32, keyframe: bool) -> PacketData {
        PacketData::Video {
            timestamp,
            data: Bytes::from_static(b"packet"),
            keyframe,
        }
    }

    async fn store_all(cache: &PacketCache, packets: &[PacketData]) {
        let mut state = cache.lock().await;
        for packet in packets {
            state.store(packet);
        }
    }

    fn timestamps(packets: &VecDeque<PacketData>) -> Vec<u32> {
        packets
            .iter()
            .map(|packet| match packet {
                PacketData::Video { timestamp, .. } | PacketData::Audio { timestamp, .. } => {
                    *timestamp
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn a_viewer_starts_from_the_key_frame_and_gets_the_frames_after_it() {
        let cache = PacketCache::new();
        let (_sender, mut receiver) = mpsc::channel(16);
        // A viewer joins mid-GOP: the key frame and a frame are complete, another is
        // being received.
        store_all(&cache, &frame(0, true, 3)).await;
        store_all(&cache, &frame(3_000, false, 2)).await;
        store_all(&cache, &frame(6_000, false, 1)).await;

        let start = cache.reader().start(&mut receiver).await;
        assert_eq!(timestamps(&start), [0, 0, 0, 3_000, 3_000, 6_000]);
    }

    #[tokio::test]
    async fn the_frames_before_the_first_key_frame_are_no_start() {
        let cache = PacketCache::new();
        let (_, mut receiver) = mpsc::channel::<PacketData>(16);
        store_all(&cache, &frame(0, false, 2)).await;
        assert!(cache.reader().start(&mut receiver).await.is_empty());
        // Not even the frame being received.
        store_all(&cache, &[video(3_000, false)]).await;
        assert!(cache.reader().start(&mut receiver).await.is_empty());

        store_all(&cache, &[video(3_000, true)]).await;
        // A key frame is a start as soon as its statement arrived, before it is complete.
        assert_eq!(
            timestamps(&cache.reader().start(&mut receiver).await),
            [3_000, 3_000]
        );
    }

    #[tokio::test]
    async fn a_key_frame_starts_a_new_start() {
        let cache = PacketCache::new();
        let (_, mut receiver) = mpsc::channel::<PacketData>(16);
        store_all(&cache, &frame(0, true, 1)).await;
        store_all(&cache, &frame(3_000, false, 1)).await;
        store_all(&cache, &frame(6_000, true, 2)).await;
        store_all(&cache, &frame(9_000, false, 1)).await;

        let start = cache.reader().start(&mut receiver).await;
        assert_eq!(timestamps(&start), [6_000, 6_000, 9_000]);
    }

    #[tokio::test]
    async fn a_frame_is_a_key_frame_when_any_of_its_packets_states_it() {
        let cache = PacketCache::new();
        let (_, mut receiver) = mpsc::channel::<PacketData>(16);
        store_all(&cache, &[video(0, false), video(0, true), video(0, false)]).await;

        let start = cache.reader().start(&mut receiver).await;
        assert_eq!(timestamps(&start), [0, 0, 0]);
    }

    #[tokio::test]
    async fn audio_is_no_part_of_a_start() {
        let cache = PacketCache::new();
        let (_, mut receiver) = mpsc::channel::<PacketData>(16);
        cache.lock().await.store(&PacketData::Audio {
            timestamp: 0,
            data: Bytes::from_static(b"audio"),
        });
        store_all(&cache, &frame(0, true, 1)).await;

        let start = cache.reader().start(&mut receiver).await;
        assert_eq!(timestamps(&start), [0]);
    }

    #[tokio::test]
    async fn what_reached_the_viewer_before_is_dropped_and_the_start_has_it() {
        let cache = PacketCache::new();
        let (sender, mut receiver) = mpsc::channel(16);
        store_all(&cache, &frame(0, true, 2)).await;
        // The packet loop takes a packet in and fans it out under the lock of the start.
        {
            let mut state = cache.lock().await;
            state.store(&video(3_000, true));
            sender.try_send(video(3_000, true)).unwrap();
        }
        assert_eq!(receiver.len(), 1);

        let start = cache.reader().start(&mut receiver).await;
        assert!(receiver.is_empty(), "nothing of before the start is left");
        assert_eq!(timestamps(&start), [0, 0, 3_000]);
    }

    #[tokio::test]
    async fn a_gop_beyond_the_limits_leaves_no_start_until_the_next_key_frame() {
        let cache = PacketCache::new();
        let (_, mut receiver) = mpsc::channel::<PacketData>(16);
        store_all(&cache, &frame(0, true, MAX_PACKETS + 10)).await;
        assert!(
            cache.reader().start(&mut receiver).await.is_empty(),
            "a start no viewer gets whole goes to no viewer"
        );
        // What is left of the frame that went beyond the limits is no start either.
        store_all(&cache, &[video(0, false)]).await;
        store_all(&cache, &frame(3_000, false, 2)).await;
        assert!(cache.reader().start(&mut receiver).await.is_empty());

        store_all(&cache, &frame(6_000, true, 2)).await;
        let start = cache.reader().start(&mut receiver).await;
        assert_eq!(timestamps(&start), [6_000, 6_000]);
    }

    #[tokio::test]
    async fn the_gop_that_left_is_no_longer_counted() {
        // Each GOP fits the limit of bytes; the GOPs of a stream together never would.
        let cache = PacketCache::with_limits(1_024, 1_000);
        let (_, mut receiver) = mpsc::channel::<PacketData>(16);
        let sized = |timestamp: u32, keyframe: bool| PacketData::Video {
            timestamp,
            data: vec![0_u8; 300].into(),
            keyframe,
        };
        store_all(&cache, &[sized(0, true), sized(3_000, false)]).await;
        store_all(&cache, &[sized(6_000, true), sized(9_000, false)]).await;

        let start = cache.reader().start(&mut receiver).await;
        assert_eq!(timestamps(&start), [6_000, 9_000]);
    }

    #[tokio::test]
    async fn the_frames_after_the_key_frame_follow_it_up_to_the_limit() {
        let cache = PacketCache::new();
        let (_, mut receiver) = mpsc::channel::<PacketData>(16);
        store_all(&cache, &frame(0, true, 10)).await;
        store_all(&cache, &frame(3_000, false, MAX_PACKETS - 10)).await;
        assert_eq!(cache.reader().start(&mut receiver).await.len(), MAX_PACKETS);
    }
}
