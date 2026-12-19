//! Scheduler and metadata unit tests.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use synctv_xiu::flv::amf0::{Amf0ValueType, amf0_reader::Amf0Reader, amf0_writer::Amf0Writer};
use synctv_xiu::streamhub::utils::Uuid;

use super::{
    RungLadder, RungStart, RungStarter, RungState, SourceState, TranscodeManager, TranscodePreset,
    parse_source_metadata, pick_most_demanded, rung_stream_name, split_rung_stream_name,
};
use crate::error::{StreamError, StreamResult};
use crate::relay::{StreamGeneration, StreamGenerationRegistration};

fn preset(name: &str, height: u32) -> TranscodePreset {
    TranscodePreset {
        name: name.to_string(),
        height,
        video_kbps: 1000,
        audio_kbps: 64,
        max_fps: 30,
    }
}

fn preset_with_fps(name: &str, height: u32, max_fps: u32) -> TranscodePreset {
    TranscodePreset {
        max_fps,
        ..preset(name, height)
    }
}

fn waiting(mut rung: RungState, viewers: u32) -> RungState {
    rung.waiting_viewers = viewers;
    rung
}

type SourceEntries = Vec<((String, String), Vec<(String, RungState)>)>;

fn sources(entries: SourceEntries) -> HashMap<(String, String), SourceState> {
    entries
        .into_iter()
        .map(|(key, rungs)| {
            (
                key,
                SourceState {
                    rungs: rungs.into_iter().collect(),
                    source_resolution: None,
                    source_frame_rate: None,
                    source_video_bitrate_kbps: None,
                    metadata_checked: false,
                    source_has_no_video: false,
                    leftovers_taken_back: false,
                },
            )
        })
        .collect()
}

#[test]
fn rung_stream_names_round_trip() {
    assert_eq!(rung_stream_name("123", "480p"), "123-480p");
    assert_eq!(split_rung_stream_name("123-480p"), Some(("123", "480p")));
    // Preset names may contain the separator; the numeric base makes the
    // first separator unambiguous.
    assert_eq!(
        split_rung_stream_name("123-high-quality"),
        Some(("123", "high-quality"))
    );
    assert_eq!(split_rung_stream_name("123"), None);
    assert_eq!(split_rung_stream_name("-480p"), None);
    assert_eq!(split_rung_stream_name("123-"), None);
    // A stream key with a non-numeric base is never a rung key.
    assert_eq!(split_rung_stream_name("media-480p"), None);
}

#[test]
fn pick_prefers_the_most_waiting_viewers() {
    let presets = vec![
        preset("720p", 720),
        preset("480p", 480),
        preset("360p", 360),
    ];
    let sources = sources(vec![(
        ("room".to_string(), "media".to_string()),
        vec![
            ("720p".to_string(), waiting(RungState::default(), 1)),
            ("480p".to_string(), waiting(RungState::default(), 5)),
            ("360p".to_string(), waiting(RungState::default(), 3)),
        ],
    )]);
    let (_, rung, demand) =
        pick_most_demanded(&sources, &presets, Instant::now()).expect("a pick exists");
    assert_eq!((rung, demand), ("480p", 5));
}

#[test]
fn pick_skips_running_unsupported_cooldown_and_low_value_rungs() {
    let presets = vec![
        preset("720p", 720),
        preset("480p", 480),
        preset("360p", 360),
    ];
    let mut running = RungState::default();
    running.running = Some(super::RunningRung {
        cancel: tokio_util::sync::CancellationToken::new(),
        idle_since: None,
        watched: false,
    });
    let mut unsupported = RungState::default();
    unsupported.unsupported = Some("no decoder".to_string());
    let mut cooling_down = waiting(RungState::default(), 9);
    cooling_down.last_failure = Some(Instant::now());
    let sources = sources(vec![(
        ("room".to_string(), "media".to_string()),
        vec![
            ("720p".to_string(), running),
            ("480p".to_string(), unsupported),
            ("360p".to_string(), cooling_down),
        ],
    )]);
    assert!(pick_most_demanded(&sources, &presets, Instant::now()).is_none());

    // After the cooldown lapses the rung becomes schedulable again.
    let mut elapsed_sources = sources;
    let rung = elapsed_sources
        .get_mut(&("room".to_string(), "media".to_string()))
        .and_then(|source| source.rungs.get_mut("360p"))
        .expect("rung exists");
    rung.last_failure = Instant::now().checked_sub(Duration::from_secs(31));
    let (_, rung, _) = pick_most_demanded(&elapsed_sources, &presets, Instant::now())
        .expect("pick after cooldown");
    assert_eq!(rung, "360p");
}

#[test]
fn pick_skips_rungs_at_or_above_source_resolution() {
    let presets = vec![
        preset("1080p", 1080),
        preset("720p", 720),
        preset("480p", 480),
    ];
    let mut sources = sources(vec![(
        ("room".to_string(), "media".to_string()),
        vec![
            ("1080p".to_string(), waiting(RungState::default(), 9)),
            ("720p".to_string(), waiting(RungState::default(), 8)),
            ("480p".to_string(), waiting(RungState::default(), 1)),
        ],
    )]);
    // A 720p source makes both the 1080p and 720p rungs pointless.
    sources
        .get_mut(&("room".to_string(), "media".to_string()))
        .expect("source exists")
        .source_resolution = Some((1280, 720));
    let (_, rung, _) =
        pick_most_demanded(&sources, &presets, Instant::now()).expect("a pick exists");
    assert_eq!(rung, "480p");
}

#[test]
fn pick_schedules_same_height_rung_that_caps_frame_rate() {
    // 1080p60 source, a same-height 1080p30 rung, and a lower 720p30 rung:
    // both genuinely re-encode (one caps fps, one steps down), so demand
    // decides.
    let presets = vec![preset("1080p", 1080), preset("720p", 720)];
    let mut sources = sources(vec![(
        ("room".to_string(), "media".to_string()),
        vec![
            ("1080p".to_string(), waiting(RungState::default(), 5)),
            ("720p".to_string(), waiting(RungState::default(), 2)),
        ],
    )]);
    let source = sources
        .get_mut(&("room".to_string(), "media".to_string()))
        .expect("source exists");
    source.source_resolution = Some((1920, 1080));
    source.source_frame_rate = Some(60.0);
    let (_, rung, _) =
        pick_most_demanded(&sources, &presets, Instant::now()).expect("a pick exists");
    assert_eq!(
        rung, "1080p",
        "the same-height fps-capping rung is schedulable"
    );
}

#[test]
fn pick_skips_same_height_rung_when_frame_rate_within_ceiling() {
    // 1080p30 source: a 1080p30 rung would only re-encode at the source's
    // own quality, so only the 720p rung can be picked.
    let presets = vec![preset("1080p", 1080), preset("720p", 720)];
    let mut sources = sources(vec![(
        ("room".to_string(), "media".to_string()),
        vec![
            ("1080p".to_string(), waiting(RungState::default(), 9)),
            ("720p".to_string(), waiting(RungState::default(), 1)),
        ],
    )]);
    let source = sources
        .get_mut(&("room".to_string(), "media".to_string()))
        .expect("source exists");
    source.source_resolution = Some((1920, 1080));
    source.source_frame_rate = Some(29.97);
    let (_, rung, _) =
        pick_most_demanded(&sources, &presets, Instant::now()).expect("a pick exists");
    assert_eq!(rung, "720p");
}

#[test]
fn pick_allows_taller_preset_that_caps_frame_rate() {
    // A 4K30 preset against a 1080p60 source never upscales (the ffmpeg
    // scale caps at the source height) while still halving the frame rate,
    // so it is worth scheduling.
    let presets = vec![preset_with_fps("4k", 2160, 30)];
    let mut sources = sources(vec![(
        ("room".to_string(), "media".to_string()),
        vec![("4k".to_string(), waiting(RungState::default(), 1))],
    )]);
    let source = sources
        .get_mut(&("room".to_string(), "media".to_string()))
        .expect("source exists");
    source.source_resolution = Some((1920, 1080));
    source.source_frame_rate = Some(59.94);
    let (_, rung, _) =
        pick_most_demanded(&sources, &presets, Instant::now()).expect("a pick exists");
    assert_eq!(rung, "4k");
}

#[test]
fn metadata_parses_real_amf_ecma_array() {
    let mut properties = IndexMap::new();
    properties.insert("width".to_string(), Amf0ValueType::Number(1920.0));
    properties.insert("height".to_string(), Amf0ValueType::Number(1080.0));
    properties.insert("framerate".to_string(), Amf0ValueType::Number(60.0));
    properties.insert("videocodecid".to_string(), Amf0ValueType::Number(7.0));
    let mut writer = Amf0Writer::new();
    writer
        .write_string(&"@setDataFrame".to_string())
        .expect("AMF0 string writes into an in-memory buffer");
    writer
        .write_string(&"onMetaData".to_string())
        .expect("AMF0 string writes into an in-memory buffer");
    writer
        .write_eacm_array(&properties)
        .expect("AMF0 array writes into an in-memory buffer");
    let body = writer.extract_current_bytes();

    // The script tag body starts at the "onMetaData" value, matching how
    // FrameData::MetaData arrives (see the RTMP message path).
    let values = Amf0Reader::new(synctv_xiu::bytesio::bytes_reader::BytesReader::new(
        body.clone(),
    ))
    .read_all()
    .expect("amf parse");
    assert_eq!(
        values.first(),
        Some(&Amf0ValueType::UTF8String("@setDataFrame".to_string()))
    );

    // The parser tolerates both a bare onMetaData body and the RTMP
    // @setDataFrame framing by scanning for the first ECMA array.
    assert_eq!(
        parse_source_metadata(&body),
        super::SourceMetadata {
            resolution: Some((1920, 1080)),
            frame_rate: Some(60.0),
            video_bitrate_kbps: None,
        }
    );

    assert_eq!(parse_source_metadata(b""), super::SourceMetadata::default());
    assert_eq!(
        parse_source_metadata(b"not amf at all"),
        super::SourceMetadata::default()
    );

    // The alternate `frame_rate` key and junk values.
    let mut properties = IndexMap::new();
    properties.insert("width".to_string(), Amf0ValueType::Number(1280.0));
    properties.insert("height".to_string(), Amf0ValueType::Number(720.0));
    properties.insert("frame_rate".to_string(), Amf0ValueType::Number(59.94));
    let mut writer = Amf0Writer::new();
    writer
        .write_string(&"onMetaData".to_string())
        .expect("AMF0 string writes into an in-memory buffer");
    writer
        .write_eacm_array(&properties)
        .expect("AMF0 array writes into an in-memory buffer");
    assert_eq!(
        parse_source_metadata(&writer.extract_current_bytes()),
        super::SourceMetadata {
            resolution: Some((1280, 720)),
            frame_rate: Some(59.94),
            video_bitrate_kbps: None,
        }
    );

    // Junk frame rates are dropped while resolution still parses.
    let mut properties = IndexMap::new();
    properties.insert("width".to_string(), Amf0ValueType::Number(1280.0));
    properties.insert("height".to_string(), Amf0ValueType::Number(720.0));
    properties.insert("framerate".to_string(), Amf0ValueType::Number(0.0));
    let mut writer = Amf0Writer::new();
    writer
        .write_string(&"onMetaData".to_string())
        .expect("AMF0 string writes into an in-memory buffer");
    writer
        .write_eacm_array(&properties)
        .expect("AMF0 array writes into an in-memory buffer");
    assert_eq!(
        parse_source_metadata(&writer.extract_current_bytes()),
        super::SourceMetadata {
            resolution: Some((1280, 720)),
            frame_rate: None,
            video_bitrate_kbps: None,
        }
    );
}

#[test]
fn uuid_generation_ids_are_distinct() {
    // Rung generations must never collide across jobs of the same source.
    assert_ne!(Uuid::new(), Uuid::new());
}

#[test]
fn eligible_presets_filter_by_resolution_and_verdicts() {
    use super::eligible_presets_for;

    let presets = vec![
        preset("1080p", 1080),
        preset("720p", 720),
        preset("480p", 480),
    ];

    // No local source state yet: the full ladder is offered.
    let offered = eligible_presets_for(&presets, None);
    assert_eq!(offered.len(), 3);

    // Source known to be 720p: rungs at or above it never re-encode usefully.
    let mut state = SourceState {
        rungs: HashMap::new(),
        source_resolution: Some((1280, 720)),
        source_frame_rate: None,
        source_video_bitrate_kbps: None,
        metadata_checked: false,
        source_has_no_video: false,
        leftovers_taken_back: false,
    };
    state.rungs.insert(
        "480p".to_string(),
        RungState {
            unsupported: Some("source has no decodable video track".to_string()),
            ..RungState::default()
        },
    );
    let offered = eligible_presets_for(&presets, Some(&state));
    assert_eq!(
        offered.len(),
        0,
        "1080p and 720p never re-encode a 720p source and 480p is unsupported"
    );

    // A rung that only failed (retryable cooldown) stays offered.
    state.rungs.insert(
        "480p".to_string(),
        RungState {
            last_failure: Some(Instant::now()),
            ..RungState::default()
        },
    );
    let offered = eligible_presets_for(&presets, Some(&state));
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0].name, "480p");

    // A same-height rung is offered when it caps a higher source frame
    // rate (1080p60 source, 1080p30 rung), and only the genuinely
    // pointless same-quality rung disappears.
    state.source_resolution = Some((1920, 1080));
    state.source_frame_rate = Some(60.0);
    state.rungs.clear();
    let offered = eligible_presets_for(&presets, Some(&state));
    assert_eq!(offered.len(), 3, "every rung caps or steps down");

    // 1080p30 source: the 1080p30 rung adds nothing.
    state.source_frame_rate = Some(29.97);
    let offered = eligible_presets_for(&presets, Some(&state));
    assert_eq!(
        offered.len(),
        2,
        "the same-height rung within the frame-rate ceiling is not offered"
    );
    assert!(offered.iter().all(|preset| preset.name != "1080p"));

    // A 480p source within the frame-rate ceiling offers nothing: every
    // rung would re-encode at the source's own quality. (A 480p60 source
    // would still be offered the fps-capping rungs.)
    state.source_resolution = Some((854, 480));
    state.source_frame_rate = Some(24.0);
    let offered = eligible_presets_for(&presets, Some(&state));
    assert_eq!(offered.len(), 0, "no rung improves on a 480p24 source");
}

#[test]
fn metadata_parses_videodatarate_and_rejects_junk() {
    let body = |props: Vec<(&str, Amf0ValueType)>| -> bytes::Bytes {
        let mut properties = IndexMap::new();
        for (key, value) in props {
            properties.insert(key.to_string(), value);
        }
        let mut writer = Amf0Writer::new();
        writer
            .write_string(&"onMetaData".to_string())
            .expect("AMF0 string writes into an in-memory buffer");
        writer
            .write_eacm_array(&properties)
            .expect("AMF0 array writes into an in-memory buffer");
        writer.extract_current_bytes().freeze()
    };

    assert_eq!(
        parse_source_metadata(&body(vec![
            ("width", Amf0ValueType::Number(1920.0)),
            ("height", Amf0ValueType::Number(1080.0)),
            ("videodatarate", Amf0ValueType::Number(8000.4)),
        ]))
        .video_bitrate_kbps,
        Some(8000)
    );

    // Out-of-envelope values are dropped rather than trusted.
    for junk in [0.0, -5.0, 100_001.0] {
        assert_eq!(
            parse_source_metadata(&body(vec![
                ("width", Amf0ValueType::Number(1920.0)),
                ("height", Amf0ValueType::Number(1080.0)),
                ("videodatarate", Amf0ValueType::Number(junk)),
            ]))
            .video_bitrate_kbps,
            None
        );
    }
}

#[test]
fn pick_skips_every_rung_when_source_bitrate_is_starved() {
    use super::eligible_presets_for;

    // The abusive shape: 1080p60 metadata with a near-zero video bitrate.
    // Every ladder rung would encode at a higher bitrate than the source
    // publishes, amplifying the stream; the scheduler must pick nothing.
    let presets = vec![
        preset("1080p", 1080),
        preset("720p", 720),
        preset("480p", 480),
    ];
    let mut sources = sources(vec![(
        ("room".to_string(), "media".to_string()),
        vec![
            ("1080p".to_string(), waiting(RungState::default(), 9)),
            ("720p".to_string(), waiting(RungState::default(), 5)),
            ("480p".to_string(), waiting(RungState::default(), 1)),
        ],
    )]);
    let source = sources
        .get_mut(&("room".to_string(), "media".to_string()))
        .expect("source exists");
    source.source_resolution = Some((1920, 1080));
    source.source_frame_rate = Some(60.0);
    source.source_video_bitrate_kbps = Some(100);

    assert!(pick_most_demanded(&sources, &presets, Instant::now()).is_none());
    let offered = eligible_presets_for(
        &presets,
        sources.get(&("room".to_string(), "media".to_string())),
    );
    assert_eq!(
        offered.len(),
        0,
        "no rung may up-transcode a starved source"
    );
}

#[test]
fn bitrate_gate_skips_rungs_at_or_above_source_bitrate() {
    use super::eligible_presets_for;

    // Without source dimensions the rung encodes at its reference bitrate:
    // 480p x 1000 kbps. An equal source bitrate leaves nothing to gain.
    let presets = vec![preset("480p", 480)];
    let mut state = SourceState {
        rungs: HashMap::new(),
        source_resolution: None,
        source_frame_rate: None,
        source_video_bitrate_kbps: Some(1000),
        metadata_checked: false,
        source_has_no_video: false,
        leftovers_taken_back: false,
    };
    assert_eq!(eligible_presets_for(&presets, Some(&state)).len(), 0);

    // One kbps below the rung: it genuinely reduces the data rate again.
    state.source_video_bitrate_kbps = Some(1001);
    assert_eq!(eligible_presets_for(&presets, Some(&state)).len(), 1);
}

#[test]
fn bitrate_gate_keeps_the_ladder_for_a_healthy_source() {
    use super::eligible_presets_for;

    // A real 1080p60 publish at 8000 kbps: every rung still encodes at a
    // lower effective bitrate, so the whole ladder stays offered.
    let presets = vec![
        preset("1080p", 1080),
        preset("720p", 720),
        preset("480p", 480),
    ];
    let state = SourceState {
        rungs: HashMap::new(),
        source_resolution: Some((1920, 1080)),
        source_frame_rate: Some(60.0),
        source_video_bitrate_kbps: Some(8000),
        metadata_checked: false,
        source_has_no_video: false,
        leftovers_taken_back: false,
    };
    assert_eq!(
        eligible_presets_for(&presets, Some(&state)).len(),
        3,
        "every rung steps the data rate down"
    );
}

fn lifecycle_test_manager() -> std::sync::Arc<super::TranscodeManager> {
    let (hub, _) = tokio::sync::mpsc::channel(1);
    lifecycle_manager_with_hub(hub, "ffmpeg")
}

fn lifecycle_manager_with_hub(
    hub: synctv_xiu::streamhub::define::StreamHubEventSender,
    binary: &str,
) -> std::sync::Arc<super::TranscodeManager> {
    use crate::relay::in_memory_registry::InMemoryStreamRegistry;

    let worker = super::FfmpegWorkerConfig {
        max_concurrent: 1,
        binary: binary.to_owned(),
        x264_preset: Default::default(),
    };
    let config = super::TranscodeConfig {
        enabled: true,
        workers: vec![super::WorkerConfig {
            name: None,
            priority: 100,
            engine: super::WorkerEngine::Ffmpeg(worker.clone()),
        }],
        presets: vec![preset("1080p", 1080), preset("480p", 480)],
    };
    assert!(config.validate().is_empty());
    super::TranscodeManager::new(
        config,
        vec![super::FfmpegWorker::new(&worker)],
        std::sync::Arc::new(InMemoryStreamRegistry::new()),
        hub,
        "node".to_string(),
        "127.0.0.1:1935".to_string(),
    )
}

#[tokio::test(start_paused = true)]
async fn dropping_manager_releases_background_tasks_in_a_live_runtime() {
    let (events, _) = tokio::sync::broadcast::channel(1);
    for _ in 0..2 {
        let manager = lifecycle_test_manager();
        let weak = std::sync::Arc::downgrade(&manager.inner);
        let tasks = manager.inner.tasks.clone();
        let watcher = manager.spawn_lifecycle_watcher(events.subscribe());
        tokio::task::yield_now().await;
        drop(manager);
        tokio::time::timeout(std::time::Duration::from_secs(1), tasks.wait())
            .await
            .expect("transcode tasks should stop");
        watcher.await.expect("lifecycle watcher should exit");
        assert!(weak.upgrade().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn rejected_transcode_job_releases_metadata_observer() {
    use synctv_xiu::streamhub::define::{DataReceiver, FrameDataReceiver, StreamHubEvent};

    let (hub, mut events) = tokio::sync::mpsc::channel(1);
    let manager = lifecycle_manager_with_hub(hub, "./missing-test-ffmpeg");
    manager
        .inner
        .add_viewer("room", "media", "480p", super::ViewerRole::WaitingSession);
    let Some(StreamHubEvent::Subscribe { result_sender, .. }) = events.recv().await else {
        panic!("expected source subscription");
    };
    let (frames, receiver) = tokio::sync::mpsc::unbounded_channel();
    assert!(
        result_sender
            .send(Ok((
                DataReceiver {
                    frame_receiver: Some(FrameDataReceiver::Unbounded(receiver)),
                    packet_receiver: None,
                    video_codec: None,
                    packet_start: None,
                },
                None
            )))
            .is_ok()
    );
    frames.closed().await;
    assert!(
        tokio::time::timeout(super::SCHEDULER_TICK * 2, events.recv())
            .await
            .is_err(),
        "the same demand must not resubscribe during the failure cooldown"
    );

    let inner = std::sync::Arc::downgrade(&manager.inner);
    manager.shutdown().await;
    drop(manager);
    assert!(inner.upgrade().is_none());
}

#[test]
fn late_supervisor_cannot_finish_a_replacement_job() {
    let manager = lifecycle_test_manager();
    let key = ("room".to_owned(), "media".to_owned());
    let _viewer = manager.attach_rung_viewer(&key.0, &key.1, "480p");
    let previous = manager.inner.shutdown.child_token();
    let current = manager.inner.shutdown.child_token();
    {
        let mut state = manager.inner.state.lock().expect("state");
        let rung = state
            .get_mut(&key)
            .and_then(|source| source.rungs.get_mut("480p"))
            .expect("viewer registered the rung");
        rung.running = Some(super::RunningRung {
            cancel: current.clone(),
            idle_since: None,
            watched: false,
        });
    }

    let outcome = Err(super::TranscodeError::Unsupported("codec".to_owned()));
    manager
        .inner
        .note_rung_finished(&key.0, &key.1, "480p", Some(&previous), &outcome);
    {
        let state = manager.inner.state.lock().expect("state");
        let rung = &state[&key].rungs["480p"];
        assert_eq!(rung.running.as_ref().map(|job| &job.cancel), Some(&current));
        assert!(rung.unsupported.is_none());
    }
    manager
        .inner
        .note_rung_finished(&key.0, &key.1, "480p", Some(&current), &outcome);
    let state = manager.inner.state.lock().expect("state");
    let rung = &state[&key].rungs["480p"];
    assert!(rung.running.is_none());
    assert_eq!(rung.unsupported.as_deref(), Some("codec"));
}

#[test]
fn last_viewer_preserves_source_metadata() {
    let manager = lifecycle_test_manager();
    let guard = manager.attach_rung_viewer("room", "media", "480p");
    let key = ("room".to_owned(), "media".to_owned());
    manager
        .inner
        .state
        .lock()
        .expect("state")
        .get_mut(&key)
        .expect("source")
        .source_resolution = Some((640, 360));
    drop(guard);
    let state = manager.inner.state.lock().expect("state");
    let source = state.get(&key).expect("metadata survives the last viewer");
    assert!(source.rungs.is_empty());
    assert_eq!(source.source_resolution, Some((640, 360)));
}

#[tokio::test(start_paused = true)]
async fn hls_master_keeps_rung_demand_while_resolving_generation() -> anyhow::Result<()> {
    use crate::{HlsStreamingApi, LiveStreamingInfrastructure, StreamTracker};
    use std::sync::Arc;

    let manager = lifecycle_test_manager();
    let generation = crate::util::TEST_GENERATION_ID;
    let rung = rung_stream_name("123", "480p");
    manager
        .inner
        .registry
        .try_activate_generation("room", &rung, "node", "", "127.0.0.1:1935", generation)
        .await?;
    // The scheduler sees the publisher before the HLS lookup observes it.
    let registry = crate::local_stream_registry();
    let infrastructure = LiveStreamingInfrastructure::new(
        registry.clone(),
        manager.inner.stream_hub_event_sender.clone(),
        Arc::new(StreamTracker::new()),
        "node".to_string(),
        synctv_common::ssrf::SsrfGuard::disabled(),
    )?
    .with_transcode(Some(Arc::clone(&manager)));
    let lookup =
        HlsStreamingApi::resolve_active_generation_with_pull(&infrastructure, "room", &rung, None);
    tokio::pin!(lookup);
    assert!(futures::poll!(&mut lookup).is_pending());
    let subscribers = || {
        let state = manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        state
            .get(&("room".to_string(), "123".to_string()))
            .and_then(|source| source.rungs.get("480p"))
            .map_or(0, |rung| rung.subscribers)
    };
    assert_eq!(subscribers(), 1);
    registry
        .try_activate_generation("room", &rung, "node", "", "127.0.0.1:1935", generation)
        .await?;
    assert_eq!(
        lookup.await?.map(|stream| stream.generation_id),
        Some(generation.to_string())
    );
    assert!(
        manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned")
            .is_empty(),
        "the last viewer releases a source with no local metadata"
    );
    Ok(())
}

fn seed_lifecycle_source(manager: &super::TranscodeManager) {
    let mut state = manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned");
    state.insert(
        ("room".to_string(), "media".to_string()),
        SourceState {
            rungs: [("1080p".to_string(), waiting(RungState::default(), 2))]
                .into_iter()
                .collect(),
            // A previous 720p session's metadata.
            source_resolution: Some((1280, 720)),
            source_frame_rate: Some(30.0),
            source_video_bitrate_kbps: Some(2500),
            metadata_checked: false,
            source_has_no_video: false,
            leftovers_taken_back: false,
        },
    );
}

#[test]
fn source_restart_resets_stale_session_metadata_but_keeps_demand() {
    let manager = lifecycle_test_manager();
    seed_lifecycle_source(&manager);

    // The stale 720p session blocks the 1080p rung: a fresh 1080p60
    // publish must not be judged against the earlier session's metadata.
    assert!(
        !manager
            .eligible_presets("room", "media")
            .iter()
            .any(|p| p.name == "1080p")
    );

    manager.note_source_started("room", "media");

    {
        let state = manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let source = state
            .get(&("room".to_string(), "media".to_string()))
            .expect("source entry survives a restart");
        assert_eq!(source.source_resolution, None);
        assert_eq!(source.source_frame_rate, None);
        assert_eq!(source.source_video_bitrate_kbps, None);
        assert_eq!(
            source.rungs.get("1080p").map(|r| r.waiting_viewers),
            Some(2),
            "waiting demand carries into the new session"
        );
    }
    assert!(
        manager
            .eligible_presets("room", "media")
            .iter()
            .any(|p| p.name == "1080p")
    );

    manager.note_source_ended("room", "media");
    let state = manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned");
    assert!(
        !state.contains_key(&("room".to_string(), "media".to_string())),
        "source end drops the bookkeeping entirely"
    );
}

#[tokio::test]
async fn lifecycle_watcher_follows_hub_publish_events() {
    use synctv_xiu::streamhub::define::{BroadcastEvent, PublishType};

    let manager = lifecycle_test_manager();
    seed_lifecycle_source(&manager);
    // This test runs inside a Tokio runtime, so the manager's scheduler is
    // live: zero out the seeded demand so a wake cannot try to subscribe to
    // a source that is not in the (absent) hub and legitimately clear the
    // entry under test.
    {
        let mut state = manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        state
            .get_mut(&("room".to_string(), "media".to_string()))
            .expect("seeded source")
            .rungs
            .get_mut("1080p")
            .expect("seeded rung")
            .waiting_viewers = 0;
    }

    let (events_tx, events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    let watcher = manager.spawn_lifecycle_watcher(events_rx);

    let identifier = |stream_name: &str| synctv_xiu::streamhub::stream::StreamIdentifier::Rtmp {
        app_name: "room".to_string(),
        stream_name: stream_name.to_string(),
    };

    // A new publish session resets the stale metadata...
    events_tx
        .send(BroadcastEvent::Publish {
            identifier: identifier("media"),
            pub_type: PublishType::RtmpPush,
            generation_id: Uuid::new(),
        })
        .expect("send publish");
    // ...while rung publications are no-ops on unrelated keys.
    events_tx
        .send(BroadcastEvent::Publish {
            identifier: identifier("media-480p"),
            pub_type: PublishType::Transcode,
            generation_id: Uuid::new(),
        })
        .expect("send rung publish");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    {
        let state = manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        assert_eq!(state.len(), 1, "rung publications create no source state");
        let source = state
            .get(&("room".to_string(), "media".to_string()))
            .expect("source entry kept");
        assert_eq!(source.source_resolution, None);
        assert_eq!(source.source_video_bitrate_kbps, None);
    }

    events_tx
        .send(BroadcastEvent::UnPublish {
            identifier: identifier("media"),
            generation_id: Uuid::new(),
        })
        .expect("send unpublish");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    {
        let state = manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        assert!(
            !state.contains_key(&("room".to_string(), "media".to_string())),
            "source unpublish clears the source state"
        );
    }

    watcher.abort();
}

/// The node that owns a source elsewhere in the cluster, as the node of a viewer
/// reaches it: it counts the requests, and brings the rung live before it
/// answers that it did.
struct RemoteOwner {
    registry: std::sync::Arc<dyn crate::relay::StreamRegistryTrait>,
    answer: Answer,
    asks: AtomicUsize,
    ladders: AtomicUsize,
    /// The waits of the ladder requests it was asked, in order.
    waits: std::sync::Mutex<Vec<Duration>>,
}

#[derive(Clone, Copy)]
enum Answer {
    Live,
    Refused,
    Unreachable,
}

#[async_trait::async_trait]
impl RungStarter for RemoteOwner {
    async fn start_rung(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
        rung: &str,
    ) -> StreamResult<RungStart> {
        self.asks.fetch_add(1, Ordering::SeqCst);
        assert_eq!(owner.node_id, "node-a", "the owner of the source is asked");
        assert_eq!((room_id, media_id, rung), ("12", "2001", "480p"));
        match self.answer {
            Answer::Live => {
                register(
                    self.registry.as_ref(),
                    "node-a",
                    &rung_stream_name(media_id, rung),
                )
                .await;
                Ok(RungStart::Live)
            }
            Answer::Refused => Ok(RungStart::Refused(
                "the source is smaller than the rung".to_string(),
            )),
            Answer::Unreachable => Err(StreamError::ConnectionFailed(
                "the owner did not answer".to_string(),
            )),
        }
    }

    async fn ladder(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
        wait: Duration,
    ) -> StreamResult<RungLadder> {
        self.ladders.fetch_add(1, Ordering::SeqCst);
        self.waits.lock().expect("waits").push(wait);
        assert_eq!(owner.node_id, "node-a", "the owner of the source is asked");
        assert_eq!((room_id, media_id), ("12", "2001"));
        match self.answer {
            Answer::Unreachable => Err(StreamError::ConnectionFailed(
                "the owner did not answer".to_string(),
            )),
            // The owner's rung of the source: offered to every viewer, and
            // live once a request waited for it.
            _ => Ok(RungLadder {
                offered: vec!["480p".to_string()],
                live: if wait.is_zero() {
                    Vec::new()
                } else {
                    vec!["480p".to_string()]
                },
            }),
        }
    }
}

async fn register(registry: &dyn crate::relay::StreamRegistryTrait, node_id: &str, media_id: &str) {
    let registered = registry
        .try_activate_generation_with_capabilities(StreamGenerationRegistration::new(
            "12",
            media_id,
            node_id,
            "7",
            "owner-address:50051",
            &Uuid::new().to_string(),
        ))
        .await
        .expect("the registry takes the generation");
    assert!(registered, "the generation takes its stream key");
}

/// The manager of a node that owns no part of the source `12/2001`, which the
/// node `node-a` publishes while it is live.
fn viewer_node(
    answer: Answer,
    starter: bool,
) -> (
    std::sync::Arc<TranscodeManager>,
    std::sync::Arc<RemoteOwner>,
) {
    let registry: std::sync::Arc<dyn crate::relay::StreamRegistryTrait> =
        std::sync::Arc::new(crate::relay::in_memory_registry::InMemoryStreamRegistry::new());
    let ffmpeg = super::FfmpegWorkerConfig {
        max_concurrent: 1,
        binary: "ffmpeg".to_owned(),
        x264_preset: Default::default(),
    };
    let config = super::TranscodeConfig {
        enabled: true,
        workers: vec![super::WorkerConfig {
            name: None,
            priority: 100,
            engine: super::WorkerEngine::Ffmpeg(ffmpeg.clone()),
        }],
        presets: vec![preset("480p", 480)],
    };
    assert!(config.validate().is_empty());
    let (hub, _hub_events) = tokio::sync::mpsc::channel(1);
    let manager = super::TranscodeManager::new(
        config,
        vec![super::FfmpegWorker::new(&ffmpeg)],
        std::sync::Arc::clone(&registry),
        hub,
        "node-b".to_string(),
        "viewer-address:50051".to_string(),
    );
    let owner = std::sync::Arc::new(RemoteOwner {
        registry,
        answer,
        asks: AtomicUsize::new(0),
        ladders: AtomicUsize::new(0),
        waits: std::sync::Mutex::new(Vec::new()),
    });
    if starter {
        manager.set_rung_starter(std::sync::Arc::clone(&owner) as std::sync::Arc<dyn RungStarter>);
    }
    (manager, owner)
}

/// The source `12/2001` goes live on the owner.
async fn source_is_live(owner: &RemoteOwner) {
    register(owner.registry.as_ref(), "node-a", "2001").await;
}

#[tokio::test]
async fn a_viewer_on_another_node_asks_the_owner_to_bring_a_rung_live() -> anyhow::Result<()> {
    let (manager, owner) = viewer_node(Answer::Live, true);
    source_is_live(&owner).await;

    let guard = manager.ensure_rung_stream("12", "2001", "480p").await?;
    assert!(manager.rung_is_registered("12", "2001-480p").await);
    assert_eq!(owner.asks.load(Ordering::SeqCst), 1);
    {
        // The viewer's node schedules nothing: the source is not its own.
        let state = manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let rung = &state
            .get(&("12".to_string(), "2001".to_string()))
            .expect("the viewer is counted")
            .rungs["480p"];
        assert_eq!(rung.waiting_viewers, 0);
        assert_eq!(rung.subscribers, 1);
        assert!(rung.running.is_none());
    }

    // Once the rung is live, the viewers of this node attach without asking again.
    let _second = manager.ensure_rung_stream("12", "2001", "480p").await?;
    assert_eq!(owner.asks.load(Ordering::SeqCst), 1);
    drop(guard);
    Ok(())
}

#[tokio::test]
async fn a_rung_the_owner_refuses_stays_unavailable_with_its_reason() -> anyhow::Result<()> {
    let (manager, owner) = viewer_node(Answer::Refused, true);
    source_is_live(&owner).await;

    let Err(error) = manager.ensure_rung_stream("12", "2001", "480p").await else {
        anyhow::bail!("a refused rung is not served");
    };
    let StreamError::ResourceExhausted(reason) = &error else {
        anyhow::bail!("expected the fallback to the source quality, got {error:?}");
    };
    assert!(
        reason.contains("the source is smaller than the rung"),
        "the reason of the owner reaches the viewer: {reason}"
    );
    assert_eq!(owner.asks.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_rung_the_owner_cannot_be_asked_for_stays_unavailable() -> anyhow::Result<()> {
    let (manager, owner) = viewer_node(Answer::Unreachable, true);
    source_is_live(&owner).await;

    let Err(error) = manager.ensure_rung_stream("12", "2001", "480p").await else {
        anyhow::bail!("an owner that did not answer brought no rung live");
    };
    assert!(
        matches!(&error, StreamError::ResourceExhausted(reason) if reason.contains("did not answer")),
        "{error:?}"
    );
    assert_eq!(owner.asks.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_node_with_no_way_to_the_owner_serves_no_rung_of_it() -> anyhow::Result<()> {
    let (manager, owner) = viewer_node(Answer::Live, false);
    source_is_live(&owner).await;

    let Err(error) = manager.ensure_rung_stream("12", "2001", "480p").await else {
        anyhow::bail!("a rung nobody brought live is not served");
    };
    assert!(matches!(error, StreamError::ResourceExhausted(_)));
    assert_eq!(owner.asks.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn the_ladder_of_a_stream_of_another_node_is_its_owner_s() -> anyhow::Result<()> {
    let (manager, owner) = viewer_node(Answer::Live, true);
    source_is_live(&owner).await;

    let wait = Duration::from_secs(3);
    assert_eq!(
        manager.ladder("12", "2001", wait).await?,
        ["480p"],
        "the rungs the owner states are the ladder"
    );
    assert_eq!(owner.ladders.load(Ordering::SeqCst), 1);
    assert_eq!(owner.asks.load(Ordering::SeqCst), 0);
    assert_eq!(
        *owner.waits.lock().expect("waits"),
        [wait],
        "the owner is asked to wait as long as the request does"
    );
    let state = manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned");
    assert!(
        state
            .get(&("12".to_string(), "2001".to_string()))
            .is_none_or(|source| source.rungs.is_empty()),
        "the viewer's node warms nothing itself"
    );
    Ok(())
}

#[tokio::test]
async fn the_qualities_of_a_stream_of_another_node_are_its_owner_s() -> anyhow::Result<()> {
    let (manager, owner) = viewer_node(Answer::Live, true);
    source_is_live(&owner).await;

    assert_eq!(
        manager.offered("12", "2001").await?,
        ["480p"],
        "the rungs the owner offers are the qualities a viewer may pick"
    );
    assert_eq!(owner.ladders.load(Ordering::SeqCst), 1);
    assert_eq!(
        *owner.waits.lock().expect("waits"),
        [Duration::ZERO],
        "the owner brings no rung live for the quality list"
    );
    assert_eq!(owner.asks.load(Ordering::SeqCst), 0);
    let state = manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned");
    assert!(
        state
            .get(&("12".to_string(), "2001".to_string()))
            .is_none_or(|source| source.rungs.is_empty()),
        "the quality list leaves no demand behind"
    );
    Ok(())
}

#[tokio::test]
async fn the_ladder_falls_back_to_the_registry_when_the_owner_cannot_be_asked() -> anyhow::Result<()>
{
    let (manager, owner) = viewer_node(Answer::Unreachable, true);
    source_is_live(&owner).await;

    assert!(
        manager
            .ladder("12", "2001", Duration::from_secs(3))
            .await?
            .is_empty()
    );
    assert!(manager.offered("12", "2001").await?.is_empty());
    register(owner.registry.as_ref(), "node-a", "2001-480p").await;
    assert_eq!(
        manager.ladder("12", "2001", Duration::from_secs(3)).await?,
        ["480p"],
        "a rung that is live is offered whatever the owner answers"
    );
    assert_eq!(
        manager.offered("12", "2001").await?,
        ["480p"],
        "a rung that is live can be picked whatever the owner answers"
    );
    Ok(())
}

#[tokio::test]
async fn a_stream_that_is_not_live_has_no_ladder() -> anyhow::Result<()> {
    let (manager, owner) = viewer_node(Answer::Live, true);

    assert!(
        manager
            .ladder("12", "2001", Duration::from_secs(3))
            .await?
            .is_empty()
    );
    assert!(manager.offered("12", "2001").await?.is_empty());
    assert_eq!(owner.ladders.load(Ordering::SeqCst), 0);
    Ok(())
}

/// A transcode engine with a fixed number of slots whose jobs run until they
/// are cancelled: what the scheduler needs to place, reject, and evict jobs.
struct SlotWorker {
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// When set, a cancelled job keeps its slot until a permit is added here:
    /// a worker that takes a moment to let go of a job it was told to stop.
    release: Option<std::sync::Arc<tokio::sync::Semaphore>>,
}

impl super::TranscodeWorker for SlotWorker {
    fn name(&self) -> &'static str {
        "test-slots"
    }

    fn start(
        &self,
        _job: super::TranscodeJob,
        input: super::TranscodeInput,
    ) -> Result<
        (super::TranscodeJobHandle, super::TranscodeOutputReceiver),
        (super::TranscodeError, super::TranscodeInput),
    > {
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_full| (super::TranscodeError::CapacityExhausted, input))?;
        let release = self.release.clone();
        let (output, receiver) = tokio::sync::mpsc::channel(4);
        let cancel = tokio_util::sync::CancellationToken::new();
        let job_cancel = cancel.clone();
        let (done, finished) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _guard = job_cancel.clone().drop_guard();
            let _permit = permit;
            job_cancel.cancelled().await;
            if let Some(release) = release {
                let _passed = release.acquire().await.expect("the gate is never closed");
            }
            drop(output);
            let _ = done.send(Ok(()));
        });
        Ok((
            super::TranscodeJobHandle {
                done: finished,
                cancel,
            },
            receiver,
        ))
    }
}

/// The node that owns the streams it is asked about: a live hub, a registry
/// that states so, and a worker with a fixed number of slots.
struct OwnerNode {
    manager: std::sync::Arc<TranscodeManager>,
    hub: synctv_xiu::streamhub::define::StreamHubEventSender,
    registry: std::sync::Arc<crate::relay::in_memory_registry::InMemoryStreamRegistry>,
    /// Keeps the published sources alive.
    sources: Vec<synctv_xiu::streamhub::define::FrameDataSender>,
    _hub_task: tokio::task::JoinHandle<()>,
}

impl OwnerNode {
    fn new(slots: usize, presets: &[(&str, u32)]) -> Self {
        Self::with_release_gate(slots, presets, false).0
    }

    /// A node whose worker keeps the slot of a job it was told to stop until
    /// a permit is added to the returned gate.
    fn new_slow_release(
        slots: usize,
        presets: &[(&str, u32)],
    ) -> (Self, std::sync::Arc<tokio::sync::Semaphore>) {
        Self::with_release_gate(slots, presets, true)
    }

    fn with_release_gate(
        slots: usize,
        presets: &[(&str, u32)],
        slow_release: bool,
    ) -> (Self, std::sync::Arc<tokio::sync::Semaphore>) {
        use crate::relay::in_memory_registry::InMemoryStreamRegistry;

        let (hub, events) = tokio::sync::mpsc::channel(256);
        let mut streams_hub = synctv_xiu::streamhub::StreamsHub::new(hub.clone(), events);
        let hub_task = tokio::spawn(async move { streams_hub.event_loop().await });
        let registry = std::sync::Arc::new(InMemoryStreamRegistry::new());
        let config = super::TranscodeConfig {
            enabled: true,
            workers: vec![super::WorkerConfig {
                name: None,
                priority: 100,
                engine: super::WorkerEngine::Ffmpeg(super::FfmpegWorkerConfig {
                    max_concurrent: 1,
                    binary: "ffmpeg".to_owned(),
                    x264_preset: Default::default(),
                }),
            }],
            presets: presets
                .iter()
                .map(|&(name, height)| preset(name, height))
                .collect(),
        };
        assert!(config.validate().is_empty());
        let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let manager = super::TranscodeManager::new(
            config,
            // The engine above only labels the worker; the slot worker runs.
            vec![std::sync::Arc::new(SlotWorker {
                slots: std::sync::Arc::new(tokio::sync::Semaphore::new(slots)),
                release: slow_release.then(|| std::sync::Arc::clone(&release)),
            })],
            registry.clone(),
            hub.clone(),
            "node".to_string(),
            "127.0.0.1:1935".to_string(),
        );
        (
            Self {
                manager,
                hub,
                registry,
                sources: Vec::new(),
                _hub_task: hub_task,
            },
            release,
        )
    }

    /// Publishes a 30 fps source of `resolution` into the hub and registers
    /// it as this node's, the way a live source of the room is.
    async fn publish(
        &mut self,
        room: &str,
        media: &str,
        resolution: (u32, u32),
    ) -> anyhow::Result<()> {
        use synctv_xiu::streamhub::define::FrameData;

        let (width, height) = resolution;
        let mut properties = IndexMap::new();
        properties.insert("width".to_string(), Amf0ValueType::Number(f64::from(width)));
        properties.insert(
            "height".to_string(),
            Amf0ValueType::Number(f64::from(height)),
        );
        properties.insert("framerate".to_string(), Amf0ValueType::Number(30.0));
        self.publish_source(room, media, properties, |timestamp| FrameData::Video {
            timestamp,
            data: bytes::Bytes::from_static(b"key frame"),
        })
        .await
    }

    /// Publishes a 30 fps source of `resolution` the way a puller brings it
    /// to this node: into the hub first, registered as this node's a moment
    /// later. The hub's word of the publish goes out in between.
    async fn publish_pulled(
        &mut self,
        events: &tokio::sync::broadcast::Sender<synctv_xiu::streamhub::define::BroadcastEvent>,
        room: &str,
        media: &str,
        resolution: (u32, u32),
    ) -> anyhow::Result<()> {
        use synctv_xiu::streamhub::define::FrameData;

        let (width, height) = resolution;
        let mut properties = IndexMap::new();
        properties.insert("width".to_string(), Amf0ValueType::Number(f64::from(width)));
        properties.insert(
            "height".to_string(),
            Amf0ValueType::Number(f64::from(height)),
        );
        properties.insert("framerate".to_string(), Amf0ValueType::Number(30.0));
        self.start_in_hub(room, media, properties, |timestamp| FrameData::Video {
            timestamp,
            data: bytes::Bytes::from_static(b"key frame"),
        })
        .await?;
        source_published(events, room, media);
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.register_source(room, media, "node").await
    }

    /// Registers qualities of `room`/`media` the way an owner that went away
    /// without unregistering them leaves them.
    async fn register_leftover_qualities(
        &self,
        room: &str,
        media: &str,
        rungs: &[(&str, &str)],
    ) -> anyhow::Result<()> {
        use crate::relay::registry_trait::StreamRegistryTrait as _;

        for (rung, registered_by) in rungs {
            assert!(
                self.registry
                    .try_activate_generation(
                        room,
                        &rung_stream_name(media, rung),
                        registered_by,
                        "7",
                        "127.0.0.1:1936",
                        &Uuid::new().to_string(),
                    )
                    .await?,
                "the leftover quality takes its stream key"
            );
        }
        Ok(())
    }

    /// Registers a source as `owner`'s.
    async fn register_source(&self, room: &str, media: &str, owner: &str) -> anyhow::Result<()> {
        use crate::relay::registry_trait::StreamRegistryTrait as _;

        let registered = self
            .registry
            .try_activate_generation(
                room,
                media,
                owner,
                "7",
                "127.0.0.1:1935",
                &Uuid::new().to_string(),
            )
            .await?;
        assert!(registered, "the source takes its stream key");
        Ok(())
    }

    /// Publishes a source without video the way encoders do: its metadata
    /// names no video field, and only audio frames follow it.
    async fn publish_audio_only(&mut self, room: &str, media: &str) -> anyhow::Result<()> {
        use synctv_xiu::streamhub::define::FrameData;

        let mut properties = IndexMap::new();
        properties.insert("audiocodecid".to_string(), Amf0ValueType::Number(10.0));
        properties.insert(
            "audiosamplerate".to_string(),
            Amf0ValueType::Number(44_100.0),
        );
        self.publish_source(room, media, properties, |timestamp| FrameData::Audio {
            timestamp,
            data: bytes::Bytes::from_static(b"audio frame"),
        })
        .await
    }

    /// Registers a source as this node's, then publishes it into the hub, the
    /// way an encoder's push arrives.
    async fn publish_source(
        &mut self,
        room: &str,
        media: &str,
        properties: IndexMap<String, Amf0ValueType>,
        first_frame: fn(u32) -> synctv_xiu::streamhub::define::FrameData,
    ) -> anyhow::Result<()> {
        self.register_source(room, media, "node").await?;
        self.start_in_hub(room, media, properties, first_frame)
            .await
    }

    async fn start_in_hub(
        &mut self,
        room: &str,
        media: &str,
        properties: IndexMap<String, Amf0ValueType>,
        first_frame: fn(u32) -> synctv_xiu::streamhub::define::FrameData,
    ) -> anyhow::Result<()> {
        use synctv_xiu::rtmp::session::common::RtmpStreamHandler;
        use synctv_xiu::streamhub::define::{
            FrameData, NotifyInfo, PubDataType, PublishType, PublisherInfo, StreamHubEvent,
        };

        let mut writer = Amf0Writer::new();
        writer
            .write_string(&"onMetaData".to_string())
            .expect("AMF0 string writes into an in-memory buffer");
        writer
            .write_eacm_array(&properties)
            .expect("AMF0 array writes into an in-memory buffer");

        let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
        synctv_xiu::streamhub::send_event_with_backpressure_timeout_for(
            &self.hub,
            StreamHubEvent::Publish {
                identifier: synctv_xiu::streamhub::stream::StreamIdentifier::Rtmp {
                    app_name: room.to_string(),
                    stream_name: media.to_string(),
                },
                info: PublisherInfo {
                    id: Uuid::new(),
                    pub_type: PublishType::RtmpPush,
                    pub_data_type: PubDataType::Frame,
                    notify_info: NotifyInfo {
                        request_url: format!("rtmp://{room}/{media}"),
                        remote_addr: String::new(),
                    },
                },
                stream_handler: std::sync::Arc::new(RtmpStreamHandler::new()),
                result_sender,
            },
            Duration::from_secs(5),
        )
        .await?;
        let (frames, _, _) = match result_receiver.await {
            Ok(Ok(published)) => published,
            Ok(Err(error)) => anyhow::bail!("the hub publishes the source: {error}"),
            Err(_) => anyhow::bail!("the hub does not answer the publish"),
        };
        let frames = frames.ok_or_else(|| anyhow::anyhow!("a frame publisher gets a sender"))?;
        frames
            .send(FrameData::MetaData {
                timestamp: 0,
                data: bytes::Bytes::from(writer.extract_current_bytes()),
            })
            .await
            .map_err(|_| anyhow::anyhow!("the source's metadata goes out"))?;
        frames
            .send(first_frame(0))
            .await
            .map_err(|_| anyhow::anyhow!("the source's first frame goes out"))?;
        self.sources.push(frames);
        Ok(())
    }

    async fn rung_is_live(&self, room: &str, media: &str, rung: &str) -> bool {
        self.manager
            .rung_is_registered(room, &rung_stream_name(media, rung))
            .await
    }
}

/// Waits for a rung to be registered on its owner.
async fn wait_until_live(
    node: &OwnerNode,
    room: &str,
    media: &str,
    rung: &str,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !node.rung_is_live(room, media, rung).await {
        if Instant::now() >= deadline {
            anyhow::bail!("rung {rung} of {room}/{media} did not come live");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// A viewer's pick of the 480p quality of `room`/`media`, on its own until it
/// is waited on.
fn pick_quality(
    node: &OwnerNode,
    room: &str,
    media: &str,
) -> tokio::task::JoinHandle<StreamResult<()>> {
    let manager = std::sync::Arc::clone(&node.manager);
    let (room, media) = (room.to_string(), media.to_string());
    tokio::spawn(async move {
        manager
            .ensure_rung_stream(&room, &media, "480p")
            .await
            .map(|_guard| ())
    })
}

/// Lets the scheduler and the requests in flight run while the paused clock
/// passes `elapsed`, in steps short enough for each of their timers.
async fn pass(elapsed: Duration) {
    let mut left = elapsed;
    while !left.is_zero() {
        let step = left.min(Duration::from_millis(20));
        tokio::time::sleep(step).await;
        left -= step;
    }
}

const LADDER_WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn the_ladder_brings_the_best_rung_worth_running_live_and_offers_it() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(2, &[("1080p", 1080), ("720p", 720), ("480p", 480)]);
    // A 1080p source: its 1080p rung would only re-encode at its own quality.
    node.publish("room", "media", (1920, 1080)).await?;

    let rungs = node.manager.ladder("room", "media", LADDER_WAIT).await?;
    assert_eq!(
        rungs,
        ["720p"],
        "the first rung chosen is the best one the source needs"
    );
    assert!(!node.rung_is_live("room", "media", "1080p").await);

    // Each further request warms the next rung, and the live ones stay listed.
    assert_eq!(
        node.manager.ladder("room", "media", LADDER_WAIT).await?,
        ["720p", "480p"]
    );
    Ok(())
}

#[tokio::test]
async fn the_qualities_name_every_rung_the_source_needs_and_start_nothing() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("720p", 720), ("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    // A 720p30 source has nothing to gain from its 720p rung.
    node.publish("room", "small", (1280, 720)).await?;

    let started = Instant::now();
    assert_eq!(
        node.manager.offered("room", "media").await?,
        ["720p", "480p"],
        "every quality the source needs is offered, transcoding or not"
    );
    assert_eq!(
        node.manager.offered("room", "small").await?,
        ["480p"],
        "a rung that would only re-encode at the source's own quality is left out"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the qualities are answered without waiting for a rung"
    );
    assert!(
        node.manager
            .ladder("room", "media", Duration::ZERO)
            .await?
            .is_empty(),
        "nothing is live until a viewer picks a quality"
    );

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !node.rung_is_live("room", "media", "720p").await
            && !node.rung_is_live("room", "media", "480p").await
            && !node.rung_is_live("room", "small", "480p").await,
        "asking for the qualities starts no rung"
    );
    let state = node
        .manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned");
    assert!(
        state
            .get(&("room".to_string(), "media".to_string()))
            .is_none_or(|source| source.rungs.is_empty()),
        "the quality list leaves no demand behind"
    );
    Ok(())
}

#[tokio::test]
async fn the_shape_of_a_source_is_read_as_it_publishes() -> anyhow::Result<()> {
    use synctv_xiu::streamhub::define::{BroadcastEvent, PublishType};

    let mut node = OwnerNode::new(1, &[("720p", 720), ("480p", 480)]);
    let (events, events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    let watcher = node.manager.spawn_lifecycle_watcher(events_rx);

    // A 720p30 source has nothing to gain from its 720p rung.
    node.publish("room", "media", (1280, 720)).await?;
    events
        .send(BroadcastEvent::Publish {
            identifier: synctv_xiu::streamhub::stream::StreamIdentifier::Rtmp {
                app_name: "room".to_string(),
                stream_name: "media".to_string(),
            },
            pub_type: PublishType::RtmpPush,
            generation_id: Uuid::new(),
        })
        .expect("send publish");

    // The shape is read before anyone asks for the stream's qualities.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let known = {
            let state = node
                .manager
                .inner
                .state
                .lock()
                .expect("transcode state poisoned");
            state
                .get(&("room".to_string(), "media".to_string()))
                .is_some_and(|source| source.metadata_checked)
        };
        if known || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let state = node
            .manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let source = state
            .get(&("room".to_string(), "media".to_string()))
            .expect("the source is known once it publishes");
        assert_eq!(source.source_resolution, Some((1280, 720)));
    }

    assert_eq!(
        node.manager.offered("room", "media").await?,
        ["480p"],
        "the first request for the qualities gets the rungs the source needs"
    );
    watcher.abort();
    Ok(())
}

/// The hub's word that a source of the room is published on this node.
fn source_published(
    events: &tokio::sync::broadcast::Sender<synctv_xiu::streamhub::define::BroadcastEvent>,
    room: &str,
    media: &str,
) {
    use synctv_xiu::streamhub::define::{BroadcastEvent, PublishType};

    events
        .send(BroadcastEvent::Publish {
            identifier: synctv_xiu::streamhub::stream::StreamIdentifier::Rtmp {
                app_name: room.to_string(),
                stream_name: media.to_string(),
            },
            pub_type: PublishType::RtmpPush,
            generation_id: Uuid::new(),
        })
        .expect("send publish");
}

/// Waits until no rung of the presets is registered for a source.
async fn wait_until_no_rung_is_live(
    node: &OwnerNode,
    room: &str,
    media: &str,
) -> anyhow::Result<()> {
    let presets: Vec<String> = node
        .manager
        .inner
        .config
        .presets
        .iter()
        .map(|preset| preset.name.clone())
        .collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut any_live = false;
        for rung in &presets {
            any_live |= node.rung_is_live(room, media, rung).await;
        }
        if !any_live {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("the leftover qualities of {room}/{media} stay registered");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Only the owner of a source runs its qualities. An owner that goes away
/// without unregistering leaves its qualities registered until their lease
/// expires, which can be a heartbeat later than the source's: the next owner
/// takes them back as the source is published to it, and a pick starts the
/// quality there instead of failing on the leftover.
#[tokio::test]
async fn an_owner_takes_back_the_qualities_an_earlier_owner_left() -> anyhow::Result<()> {
    use synctv_xiu::streamhub::define::BroadcastEvent;

    let mut node = OwnerNode::new(1, &[("480p", 480), ("360p", 360)]);
    let (events, events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    let watcher = node.manager.spawn_lifecycle_watcher(events_rx);

    // The earlier owner's leftovers: one under its own node name, one under
    // this node's name from an earlier process of this node.
    node.register_leftover_qualities(
        "room",
        "media",
        &[("480p", "node-that-went-away"), ("360p", "node")],
    )
    .await?;
    node.publish("room", "media", (1280, 720)).await?;
    source_published(&events, "room", "media");
    wait_until_no_rung_is_live(&node, "room", "media").await?;
    assert_eq!(
        node.manager.offered("room", "media").await?,
        ["480p", "360p"],
        "every quality is offered and none is live"
    );

    // The next viewer's pick starts the quality on its new owner, and a
    // further word of the source being published leaves it alone.
    let _viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;
    wait_until_live(&node, "room", "media", "480p").await?;
    source_published(&events, "room", "media");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        node.rung_is_live("room", "media", "480p").await,
        "a quality this node runs is no leftover"
    );
    watcher.abort();
    Ok(())
}

/// A puller publishes a source into its node's hub before the node registers
/// as the owner, so the word of the publish is too early to take the qualities
/// an earlier owner left back. The node that pulled the source takes them back
/// as soon as its ladder is asked for, and lists none of them.
#[tokio::test]
async fn a_pulled_source_takes_back_the_leftover_qualities_as_its_ladder_is_asked_for()
-> anyhow::Result<()> {
    use synctv_xiu::streamhub::define::BroadcastEvent;

    let mut node = OwnerNode::new(1, &[("480p", 480), ("360p", 360)]);
    let (events, events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    let watcher = node.manager.spawn_lifecycle_watcher(events_rx);
    node.register_leftover_qualities(
        "room",
        "media",
        &[("480p", "node-that-went-away"), ("360p", "node")],
    )
    .await?;

    node.publish_pulled(&events, "room", "media", (1280, 720))
        .await?;
    assert!(
        node.rung_is_live("room", "media", "480p").await,
        "the word of the publish came before the node was the owner"
    );

    assert_eq!(
        node.manager.offered("room", "media").await?,
        ["480p", "360p"],
        "the leftover qualities are taken back as the ladder is asked for, and none is live"
    );
    assert!(!node.rung_is_live("room", "media", "480p").await);
    assert!(!node.rung_is_live("room", "media", "360p").await);
    watcher.abort();
    Ok(())
}

/// The first viewer after the takeover of a pulled source may pick a quality
/// without asking for the ladder first: the pick takes the leftover back and
/// starts the quality on the node that pulled the source.
#[tokio::test]
async fn a_pick_takes_back_the_leftover_quality_of_a_pulled_source_and_starts_it_here()
-> anyhow::Result<()> {
    use crate::relay::registry_trait::StreamRegistryTrait as _;
    use synctv_xiu::streamhub::define::BroadcastEvent;

    let mut node = OwnerNode::new(1, &[("480p", 480)]);
    let (events, _events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    node.register_leftover_qualities("room", "media", &[("480p", "node-that-went-away")])
        .await?;
    let leftover = node
        .registry
        .get_active_generation("room", &rung_stream_name("media", "480p"))
        .await?
        .expect("the leftover quality is registered");

    node.publish_pulled(&events, "room", "media", (1280, 720))
        .await?;
    let _viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;
    wait_until_live(&node, "room", "media", "480p").await?;

    let live = node
        .registry
        .get_active_generation("room", &rung_stream_name("media", "480p"))
        .await?
        .expect("the quality is live");
    assert_eq!(live.node_id, "node", "the quality is the new owner's");
    assert_ne!(
        live.generation_id, leftover.generation_id,
        "the quality was started here, not left as the earlier owner's registration"
    );
    Ok(())
}

/// A player that fetched its ladder before a replica went away asks the node
/// that pulled the source since for the playlist of a quality that replica left
/// registered: the registration is taken back instead of being served, and the
/// quality is started where the player asks for it.
#[tokio::test]
async fn a_rung_playlist_takes_back_the_quality_a_gone_node_left() -> anyhow::Result<()> {
    use crate::relay::registry_trait::StreamRegistryTrait as _;
    use crate::{HlsStreamingApi, LiveStreamingInfrastructure, StreamTracker};
    use std::sync::Arc;
    use synctv_xiu::streamhub::define::BroadcastEvent;

    let mut node = OwnerNode::new(1, &[("480p", 480)]);
    let (events, _events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    node.register_leftover_qualities("room", "media", &[("480p", "node-that-went-away")])
        .await?;
    node.publish_pulled(&events, "room", "media", (1280, 720))
        .await?;
    let rung = rung_stream_name("media", "480p");
    let leftover = node
        .registry
        .get_active_generation("room", &rung)
        .await?
        .expect("the leftover quality is registered");

    let infrastructure = LiveStreamingInfrastructure::new(
        node.manager.inner.registry.clone(),
        node.manager.inner.stream_hub_event_sender.clone(),
        std::sync::Arc::new(StreamTracker::new()),
        "node".to_string(),
        synctv_common::ssrf::SsrfGuard::disabled(),
    )?
    .with_transcode(Some(Arc::clone(&node.manager)));
    let generation = HlsStreamingApi::rung_generation(
        &infrastructure,
        "room",
        "media",
        "480p",
        "listed-generation",
    )
    .await?;

    let live = node
        .registry
        .get_active_generation("room", &rung)
        .await?
        .expect("the quality is live on its new owner");
    assert_eq!(live.node_id, "node", "the quality is the new owner's");
    assert_ne!(
        generation, leftover.generation_id,
        "the leftover is not served"
    );
    assert_eq!(
        generation, live.generation_id,
        "the playlist names the quality started here"
    );
    Ok(())
}

/// A node that relays a source of another node publishes it into its own hub
/// as well: the qualities of the owner are left alone there, when the source
/// publishes and when they are relied on.
#[tokio::test]
async fn a_node_that_relays_a_source_leaves_its_qualities_alone() -> anyhow::Result<()> {
    use synctv_xiu::streamhub::define::BroadcastEvent;

    let node = OwnerNode::new(1, &[("480p", 480)]);
    let (events, events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    let watcher = node.manager.spawn_lifecycle_watcher(events_rx);

    // The source is the other node's, and so is its live quality.
    node.register_leftover_qualities("room", "media", &[("480p", "other-node")])
        .await?;
    node.register_source("room", "media", "other-node").await?;

    source_published(&events, "room", "media");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        node.rung_is_live("room", "media", "480p").await,
        "the relay takes no quality back from the owner of the stream"
    );

    // A viewer on the relay node relying on the quality changes nothing.
    let _viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;
    assert_eq!(
        node.manager.offered("room", "media").await?,
        ["480p"],
        "the owner's live quality is what a viewer on the relay may pick"
    );
    assert!(
        node.rung_is_live("room", "media", "480p").await,
        "a quality relied on is no leftover when its stream is another node's"
    );
    watcher.abort();
    Ok(())
}

#[tokio::test]
async fn a_rung_that_failed_lately_is_not_offered_until_it_cools_down() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("720p", 720), ("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    let key = ("room".to_string(), "media".to_string());
    let cooled_down = std::time::Instant::now()
        .checked_sub(super::RUNG_FAILURE_COOLDOWN + Duration::from_secs(1))
        .expect("the clock reads from before the cooldown");
    {
        let mut state = node
            .manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let rungs = &mut state.entry(key.clone()).or_default().rungs;
        rungs.entry("480p".to_string()).or_default().last_failure = Some(std::time::Instant::now());
        rungs.entry("720p".to_string()).or_default().unsupported = Some("the codec".to_string());
    }
    assert!(
        node.manager.offered("room", "media").await?.is_empty(),
        "a rung cooling down after a failure and a rung the source cannot provide are left out"
    );
    {
        let mut state = node
            .manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let rungs = &mut state.get_mut(&key).expect("the source").rungs;
        rungs.get_mut("720p").expect("the rung").unsupported = None;
        rungs.get_mut("480p").expect("the rung").last_failure = Some(cooled_down);
    }
    assert_eq!(
        node.manager.offered("room", "media").await?,
        ["720p", "480p"],
        "a rung is offered again once it cooled down"
    );

    // A live rung is offered whatever its state: picking it needs no scheduling.
    let _viewer = node
        .manager
        .ensure_rung_stream("room", "media", "720p")
        .await?;
    wait_until_live(&node, "room", "media", "720p").await?;
    {
        let mut state = node
            .manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let rungs = &mut state.get_mut(&key).expect("the source").rungs;
        let failed_now = std::time::Instant::now();
        rungs.get_mut("480p").expect("the rung").last_failure = Some(failed_now);
        rungs.get_mut("720p").expect("the live rung").last_failure = Some(failed_now);
    }
    assert_eq!(
        node.manager.offered("room", "media").await?,
        ["720p"],
        "the live rung stays offered, the failed one does not"
    );
    Ok(())
}

#[tokio::test]
async fn a_ladder_request_does_not_wait_for_a_rung_no_worker_can_take() -> anyhow::Result<()> {
    // A worker without a slot rejects every job.
    let mut node = OwnerNode::new(0, &[("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;

    let started = Instant::now();
    assert!(
        node.manager
            .ladder("room", "media", LADDER_WAIT)
            .await?
            .is_empty()
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the answer does not wait out the whole warm-up"
    );
    // The next request knows better than to wait at all.
    let started = Instant::now();
    assert!(
        node.manager
            .ladder("room", "media", LADDER_WAIT)
            .await?
            .is_empty()
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let state = node
        .manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned");
    assert!(
        state
            .get(&("room".to_string(), "media".to_string()))
            .is_none_or(|source| source.rungs.is_empty()),
        "no demand outlives the request that made it"
    );
    Ok(())
}

#[tokio::test]
async fn a_viewer_naming_a_rung_takes_the_slot_of_a_rung_nobody_watches() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    node.publish("room", "other", (1920, 1080)).await?;
    assert_eq!(
        node.manager.ladder("room", "media", LADDER_WAIT).await?,
        ["480p"]
    );

    // The one slot is taken: a ladder request neither waits nor evicts.
    let started = Instant::now();
    assert!(
        node.manager
            .ladder("room", "other", LADDER_WAIT)
            .await?
            .is_empty()
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(node.rung_is_live("room", "media", "480p").await);

    // A viewer naming a rung does.
    let _viewer = node
        .manager
        .ensure_rung_stream("room", "other", "480p")
        .await?;
    wait_until_live(&node, "room", "other", "480p").await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while node.rung_is_live("room", "media", "480p").await {
        if Instant::now() >= deadline {
            anyhow::bail!("the rung nobody watched kept the slot of a viewer's rung");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_rung_someone_watches_keeps_its_slot() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    node.publish("room", "other", (1920, 1080)).await?;
    assert_eq!(
        node.manager.ladder("room", "media", LADDER_WAIT).await?,
        ["480p"]
    );
    let viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;

    // The single slot belongs to a rung someone watches: nothing can give it
    // up, so the pick fails at once instead of waiting out its timeout.
    let started = Instant::now();
    let Err(error) = node
        .manager
        .ensure_rung_stream("room", "other", "480p")
        .await
    else {
        anyhow::bail!("the single slot was taken by a rung someone watches");
    };
    assert!(
        error.to_string().contains("every transcode worker is busy"),
        "the viewer learns why the quality cannot start: {error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a pick nothing can serve fails at once, took {:?}",
        started.elapsed()
    );
    assert!(node.rung_is_live("room", "media", "480p").await);
    assert!(!node.rung_is_live("room", "other", "480p").await);

    // The refused pick leaves no demand behind.
    {
        let state = node
            .manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        assert!(
            state
                .get(&("room".to_string(), "other".to_string()))
                .is_none_or(|source| source.rungs.is_empty()),
            "no demand outlives the refused pick"
        );
    }

    // Once the watched rung idles out, the quality starts for the next pick.
    // The scheduler measures the idle grace on the system clock, which the
    // paused clock of this test does not move: the rung is aged by hand.
    drop(viewer);
    {
        let mut state = node
            .manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let rung = state
            .get_mut(&("room".to_string(), "media".to_string()))
            .and_then(|source| source.rungs.get_mut("480p"))
            .expect("the rung somebody watched");
        rung.running
            .as_mut()
            .expect("the rung runs until the scheduler stops it")
            .idle_since = Some(
            std::time::Instant::now()
                .checked_sub(super::RUNG_IDLE_GRACE)
                .expect("the clock reads from before the grace period"),
        );
    }
    tokio::time::advance(super::SCHEDULER_TICK).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while node.rung_is_live("room", "media", "480p").await {
        if Instant::now() >= deadline {
            anyhow::bail!("the idle rung kept its slot");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _next = node
        .manager
        .ensure_rung_stream("room", "other", "480p")
        .await?;
    wait_until_live(&node, "room", "other", "480p").await?;
    Ok(())
}

/// A quality that is stopping has left the registry but still holds its
/// worker's slot for a moment. A viewer who picks a quality in that moment is
/// not told that every worker is busy: the pick waits for the slot, and the
/// quality starts as soon as the worker has let go of it.
#[tokio::test(start_paused = true)]
async fn a_pick_waits_for_the_slot_of_a_quality_that_is_stopping() -> anyhow::Result<()> {
    let (mut node, release) = OwnerNode::new_slow_release(1, &[("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    node.publish("room", "other", (1920, 1080)).await?;
    assert_eq!(
        node.manager.ladder("room", "media", LADDER_WAIT).await?,
        ["480p"]
    );
    let viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;

    // The watched quality idles out and is told to stop. Its worker keeps the
    // slot: the scheduler measures the idle grace on the system clock, which
    // the paused clock of this test does not move, so the rung is aged by hand.
    drop(viewer);
    {
        let mut state = node
            .manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned");
        let rung = state
            .get_mut(&("room".to_string(), "media".to_string()))
            .and_then(|source| source.rungs.get_mut("480p"))
            .expect("the rung somebody watched");
        rung.running
            .as_mut()
            .expect("the rung runs until the scheduler stops it")
            .idle_since = Some(
            std::time::Instant::now()
                .checked_sub(super::RUNG_IDLE_GRACE)
                .expect("the clock reads from before the grace period"),
        );
    }
    let is_stopping = || {
        node.manager
            .inner
            .state
            .lock()
            .expect("transcode state poisoned")
            .get(&("room".to_string(), "media".to_string()))
            .and_then(|source| source.rungs.get("480p"))
            .is_some_and(|rung| {
                rung.running
                    .as_ref()
                    .is_some_and(|running| running.cancel.is_cancelled())
            })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !is_stopping() {
        if Instant::now() >= deadline {
            anyhow::bail!("the idle rung was not stopped");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !node.rung_is_live("room", "media", "480p").await,
        "a stopping quality is no longer listed"
    );

    // Another viewer picks a quality while the slot is still held. The
    // scheduler weighs the pick and finds no slot; the pick asks again
    // instead of being refused.
    let pick = pick_quality(&node, "room", "other");
    pass(Duration::from_millis(1200)).await;
    assert!(
        !pick.is_finished(),
        "a pick is not refused while a worker is letting go of a stopped quality"
    );
    assert!(
        is_stopping(),
        "the worker keeps the slot until it has let go of the job"
    );

    // The worker lets go of the slot: the quality starts for the waiting viewer.
    release.add_permits(1);
    tokio::time::timeout(LADDER_WAIT, pick)
        .await
        .expect("the pick did not end")
        .expect("the pick task panicked")?;
    wait_until_live(&node, "room", "other", "480p").await?;
    Ok(())
}

/// A stream that ends takes its qualities with it, but the worker of a quality
/// holds its slot for a moment longer. A viewer who picks a quality of another
/// stream in that moment is not told that every worker is busy either.
#[tokio::test(start_paused = true)]
async fn a_pick_waits_for_the_slot_of_a_quality_of_a_stream_that_ended() -> anyhow::Result<()> {
    let (mut node, release) = OwnerNode::new_slow_release(1, &[("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    node.publish("room", "other", (1920, 1080)).await?;
    assert_eq!(
        node.manager.ladder("room", "media", LADDER_WAIT).await?,
        ["480p"]
    );
    let viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;

    // The stream ends: its quality is told to stop at once, and its worker
    // keeps the slot.
    drop(viewer);
    node.manager.note_source_ended("room", "media");
    pass(Duration::from_millis(400)).await;
    assert!(
        !node.rung_is_live("room", "media", "480p").await,
        "the quality of an ended stream is no longer listed"
    );

    let pick = pick_quality(&node, "room", "other");
    pass(Duration::from_millis(1200)).await;
    assert!(
        !pick.is_finished(),
        "a pick is not refused while a worker is letting go of the quality of a stream that ended"
    );
    assert_eq!(
        *node
            .manager
            .inner
            .ended_source_jobs
            .lock()
            .expect("transcode state poisoned"),
        1,
        "the worker keeps the slot until it has let go of the job"
    );

    // The worker lets go of the slot: the quality starts for the waiting viewer.
    release.add_permits(1);
    tokio::time::timeout(LADDER_WAIT, pick)
        .await
        .expect("the pick did not end")
        .expect("the pick task panicked")?;
    wait_until_live(&node, "room", "other", "480p").await?;
    assert_eq!(
        *node
            .manager
            .inner
            .ended_source_jobs
            .lock()
            .expect("transcode state poisoned"),
        0,
        "a job that let go of its slot is not counted any longer"
    );
    Ok(())
}

#[tokio::test]
async fn a_rung_the_source_does_not_need_fails_at_once() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("720p", 720), ("480p", 480)]);
    // A 720p30 source has nothing to gain from its 720p rung.
    node.publish("room", "media", (1280, 720)).await?;

    let started = Instant::now();
    let Err(error) = node
        .manager
        .ensure_rung_stream("room", "media", "720p")
        .await
    else {
        anyhow::bail!("a rung the source does not need is not served");
    };
    assert!(
        error.to_string().contains("would only re-encode"),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!node.rung_is_live("room", "media", "720p").await);
    Ok(())
}

#[tokio::test]
async fn a_capacity_verdict_from_before_the_pick_does_not_refuse_it() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    // What a busy moment earlier in the process left behind: every worker was
    // at capacity then, and nothing has started or ended since.
    *node
        .manager
        .inner
        .capacity_saturated
        .lock()
        .expect("transcode capacity poisoned") =
        std::time::Instant::now().checked_sub(Duration::from_secs(5));

    // The worker has a free slot, and only a placement that weighs this
    // viewer's demand can say otherwise.
    let _viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;
    wait_until_live(&node, "room", "media", "480p").await?;
    assert!(
        node.manager
            .inner
            .capacity_saturated
            .lock()
            .expect("transcode capacity poisoned")
            .is_none(),
        "the job that started clears the verdict"
    );
    Ok(())
}

#[tokio::test]
async fn a_job_ending_with_its_stream_clears_the_capacity_verdict() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("480p", 480)]);
    node.publish("room", "media", (1920, 1080)).await?;
    node.publish("room", "other", (1920, 1080)).await?;
    let _viewer = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await?;
    wait_until_live(&node, "room", "media", "480p").await?;
    // A viewer of the other stream found every worker busy while this one ran.
    let Err(busy) = node
        .manager
        .ensure_rung_stream("room", "other", "480p")
        .await
    else {
        anyhow::bail!("the single slot was taken");
    };
    assert!(
        busy.to_string().contains("every transcode worker is busy"),
        "{busy}"
    );
    assert!(node.manager.inner.capacity_saturated());

    // The stream ends with the verdict standing: the bookkeeping of its rungs
    // goes at once, the job follows, and the slot it held is free again.
    node.manager.note_source_ended("room", "media");
    let deadline = Instant::now() + Duration::from_secs(5);
    while node
        .manager
        .inner
        .capacity_saturated
        .lock()
        .expect("transcode capacity poisoned")
        .is_some()
    {
        if Instant::now() >= deadline {
            anyhow::bail!("the verdict outlived the job that caused it");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _next = node
        .manager
        .ensure_rung_stream("room", "other", "480p")
        .await?;
    wait_until_live(&node, "room", "other", "480p").await?;
    Ok(())
}

#[tokio::test]
async fn a_pick_of_a_rung_of_a_stream_that_is_not_live_says_so() -> anyhow::Result<()> {
    let node = OwnerNode::new(1, &[("480p", 480)]);
    let started = Instant::now();
    let Err(error) = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await
    else {
        anyhow::bail!("no rung of a stream that is not live");
    };
    // The error of the stream itself, which clients know as "not available".
    assert!(matches!(error, StreamError::NoPublisher(_)), "{error}");
    assert!(started.elapsed() < Duration::from_secs(1));
    Ok(())
}

#[test]
fn a_waiter_is_refused_at_once_when_its_stream_ends() {
    let manager = lifecycle_test_manager();
    let key = ("room".to_owned(), "media".to_owned());
    let _waiter = manager.attach_rung_viewer(&key.0, &key.1, "480p");
    let presets = [preset("480p", 480)];
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    assert!(
        manager
            .inner
            .waiting_refusal(&key, "480p", &presets, deadline)
            .is_none(),
        "nothing is known against the rung while its stream is live"
    );

    manager.inner.clear_source(&key.0, &key.1);
    assert!(
        matches!(
            manager
                .inner
                .waiting_refusal(&key, "480p", &presets, deadline),
            Some(StreamError::NoPublisher(_))
        ),
        "a waiter learns at once that its stream ended"
    );
}

#[test]
fn a_failed_rung_is_kept_through_its_cooldown_and_dropped_after_it() {
    let key = ("room".to_owned(), "media".to_owned());
    let mut state = HashMap::new();
    state
        .entry(key.clone())
        .or_insert_with(SourceState::default)
        .rungs
        .insert(
            "480p".to_string(),
            RungState {
                last_failure: Some(std::time::Instant::now()),
                ..RungState::default()
            },
        );

    // The last viewer left: a rung that failed lately stays out of the
    // qualities for as long as it cools down.
    super::prune_source(&mut state, &key);
    assert!(
        state
            .get(&key)
            .and_then(|source| source.rungs.get("480p"))
            .is_some_and(|rung| rung.last_failure.is_some())
    );

    let source = state.get_mut(&key).expect("the source is kept");
    source
        .rungs
        .get_mut("480p")
        .expect("the failed rung is kept")
        .last_failure = Some(
        std::time::Instant::now()
            .checked_sub(super::RUNG_FAILURE_COOLDOWN + Duration::from_secs(1))
            .expect("the clock reads from before the cooldown"),
    );
    source.metadata_checked = true;
    super::prune_source(&mut state, &key);
    assert!(
        state
            .get(&key)
            .is_none_or(|source| !source.rungs.contains_key("480p")),
        "nothing is left to remember once the cooldown is over"
    );
}

#[test]
fn a_source_without_video_offers_no_quality() {
    let presets = [preset("720p", 720), preset("480p", 480)];
    let key = ("room".to_owned(), "media".to_owned());
    let audio_only = || {
        let mut source = SourceState {
            source_has_no_video: true,
            ..SourceState::default()
        };
        source
            .rungs
            .insert("480p".to_string(), waiting(RungState::default(), 2));
        source
    };
    assert!(
        super::eligible_presets_for(&presets, Some(&audio_only())).is_empty(),
        "a rung has nothing to transcode"
    );
    assert!(
        pick_most_demanded(
            &HashMap::from([(key.clone(), audio_only())]),
            &presets,
            Instant::now()
        )
        .is_none(),
        "however many viewers wait for it"
    );

    // The pick of one is refused with the reason.
    let manager = lifecycle_test_manager();
    manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned")
        .insert(key.clone(), audio_only());
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let refusal = manager
        .inner
        .waiting_refusal(&key, "480p", &presets, deadline)
        .expect("the pick is refused");
    assert!(
        refusal.to_string().contains("the source has no video"),
        "{refusal}"
    );
}

#[test]
fn metadata_states_no_video_only_when_the_codec_id_is_zero() {
    let body = |video_codec: Option<f64>| {
        let mut properties = IndexMap::new();
        properties.insert("audiocodecid".to_string(), Amf0ValueType::Number(10.0));
        if let Some(video_codec) = video_codec {
            properties.insert(
                "videocodecid".to_string(),
                Amf0ValueType::Number(video_codec),
            );
        }
        let mut writer = Amf0Writer::new();
        writer
            .write_string(&"onMetaData".to_string())
            .expect("AMF0 string writes into an in-memory buffer");
        writer
            .write_eacm_array(&properties)
            .expect("AMF0 array writes into an in-memory buffer");
        writer.extract_current_bytes()
    };
    assert!(super::source_metadata_states_no_video(&body(Some(0.0))));
    assert!(!super::source_metadata_states_no_video(&body(Some(7.0))));
    assert!(!super::source_metadata_states_no_video(&body(None)));
    assert!(!super::source_metadata_states_no_video(b"not amf at all"));
}

/// Waits until the state of a source of the node records something.
async fn wait_for_source(
    node: &OwnerNode,
    room: &str,
    media: &str,
    what: impl Fn(&SourceState) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        {
            let state = node
                .manager
                .inner
                .state
                .lock()
                .expect("transcode state poisoned");
            if state
                .get(&(room.to_string(), media.to_string()))
                .is_some_and(&what)
            {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_source_without_video_offers_no_quality_once_it_publishes() -> anyhow::Result<()> {
    use synctv_xiu::streamhub::define::{BroadcastEvent, PublishType};

    let mut node = OwnerNode::new(1, &[("720p", 720), ("480p", 480)]);
    let (events, events_rx) = tokio::sync::broadcast::channel::<BroadcastEvent>(8);
    let watcher = node.manager.spawn_lifecycle_watcher(events_rx);

    // Encoders state a stream without video by sending audio frames only.
    node.publish_audio_only("room", "media").await?;
    events
        .send(BroadcastEvent::Publish {
            identifier: synctv_xiu::streamhub::stream::StreamIdentifier::Rtmp {
                app_name: "room".to_string(),
                stream_name: "media".to_string(),
            },
            pub_type: PublishType::RtmpPush,
            generation_id: Uuid::new(),
        })
        .expect("send publish");
    let learned =
        wait_for_source(&node, "room", "media", |source| source.source_has_no_video).await;
    assert!(
        learned,
        "the source is known to carry no video once it publishes"
    );
    assert!(
        node.manager.offered("room", "media").await?.is_empty(),
        "there is no quality to offer"
    );

    let started = Instant::now();
    let Err(error) = node
        .manager
        .ensure_rung_stream("room", "media", "480p")
        .await
    else {
        anyhow::bail!("no rung of a source without video");
    };
    assert!(
        error.to_string().contains("the source has no video"),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!node.rung_is_live("room", "media", "480p").await);
    watcher.abort();
    Ok(())
}

#[tokio::test]
async fn a_source_that_ends_while_its_shape_is_read_decides_nothing() -> anyhow::Result<()> {
    let mut node = OwnerNode::new(1, &[("480p", 480)]);
    // Audio frames only: had it stayed, it would have been read as a source
    // without video.
    node.publish_audio_only("room", "media").await?;
    let manager = std::sync::Arc::clone(&node.manager);
    let started = Instant::now();
    let read = tokio::spawn(async move {
        manager.learn_source_metadata("room", "media", true).await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The publisher goes before the read is over.
    node.sources.clear();
    tokio::time::timeout(super::SOURCE_VIDEO_WAIT, read)
        .await
        .map_err(|_| anyhow::anyhow!("the read ends with the stream"))??;
    assert!(
        started.elapsed() < super::SOURCE_VIDEO_WAIT,
        "the read does not wait out its window for a stream that ended"
    );
    let state = node
        .manager
        .inner
        .state
        .lock()
        .expect("transcode state poisoned");
    assert!(
        state
            .get(&("room".to_string(), "media".to_string()))
            .is_none_or(|source| !source.source_has_no_video),
        "a stream that ended says nothing about the source"
    );
    Ok(())
}
