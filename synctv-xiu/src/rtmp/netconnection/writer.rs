use {
    super::errors::NetConnectionError,
    crate::bytesio::net_io::TNetIO,
    crate::flv::amf0::{amf0_writer::Amf0Writer, define::Amf0ValueType},
    crate::rtmp::{
        chunk::{ChunkInfo, define as chunk_define, packetizer::ChunkPacketizer},
        messages::define as messages_define,
    },
    indexmap::IndexMap,
    std::sync::Arc,
    tokio::sync::Mutex,
};
#[derive(Clone, Default, Debug)]
pub struct ConnectProperties {
    pub app: Option<String>,         // Server application name, e.g.: testapp
    pub flash_ver: Option<String>,   // Flash Player version, FMSc/1.0
    pub swf_url: Option<String>,     // URL of the source SWF file file://C:/FlvPlayer.swf
    pub tc_url: Option<String>,      // URL of the Server, rtmp://host:1935/testapp/instance1
    pub fpad: Option<bool>,          // True if proxy is being used.
    pub capabilities: Option<f64>,   // double default: 15
    pub audio_codecs: Option<f64>,   // double default: 4071
    pub video_codecs: Option<f64>,   // double default: 252
    pub video_function: Option<f64>, // double default: 1
    pub object_encoding: Option<f64>,
    pub page_url: Option<String>, // http://host/sample.html
    pub pub_type: Option<String>,
    /// Whether to state the Enhanced RTMP codecs this side decodes and forwards, which lets the
    /// peer send them in the enhanced format.
    pub announce_enhanced: bool,
}

/// The Enhanced RTMP video codecs the server accepts and forwards, by FourCC.
/// AV1 comes in the enhanced format only, so a publisher sends it at all only
/// when the server names it here.
pub const ENHANCED_VIDEO_FOUR_CCS: [&str; 3] = ["avc1", "hvc1", "av01"];

/// The Enhanced RTMP audio codecs the server accepts, by FourCC, with the
/// capabilities it has for each: AAC is decoded and forwarded, Opus is decoded
/// and carried on as AAC.
pub const ENHANCED_AUDIO_FOUR_CCS: [(&str, u32); 2] = [
    (
        "mp4a",
        four_cc_info_mask::CAN_DECODE | four_cc_info_mask::CAN_FORWARD,
    ),
    ("Opus", four_cc_info_mask::CAN_DECODE),
];

/// Capability flags of a FourCC in the `[audio|video]FourCcInfoMap` properties of a
/// `connect` command.
pub mod four_cc_info_mask {
    pub const CAN_DECODE: u32 = 0x01;
    pub const CAN_ENCODE: u32 = 0x02;
    pub const CAN_FORWARD: u32 = 0x04;
}

/// Whether the command object of a `connect` declares Enhanced RTMP support, with any of
/// the `fourCcList`, `[audio|video]FourCcInfoMap` and `capsEx` properties.
pub fn declares_enhanced_rtmp(command_obj: &IndexMap<String, Amf0ValueType>) -> bool {
    command_obj.iter().any(|(property, value)| {
        matches!(
            property.as_str(),
            "fourCcList" | "videoFourCcInfoMap" | "audioFourCcInfoMap" | "capsEx"
        ) && !matches!(value, Amf0ValueType::Null)
    })
}

/// Whether a peer decodes or forwards a FourCC, going by the Enhanced RTMP properties it
/// stated in the object of a `connect` command or of the `_result` that answers one. An entry
/// of `[audio|video]FourCcInfoMap` states the capabilities of the peer and takes precedence
/// over a `fourCcList` entry, which only names the codecs the peer handles.
pub fn peer_takes_four_cc(properties: &IndexMap<String, Amf0ValueType>, four_cc: &str) -> bool {
    const RECEIVING: [u32; 2] = [
        four_cc_info_mask::CAN_DECODE,
        four_cc_info_mask::CAN_FORWARD,
    ];
    for map in ["videoFourCcInfoMap", "audioFourCcInfoMap"] {
        let Some(Amf0ValueType::Object(codecs)) = properties.get(map) else {
            continue;
        };
        if let Some((_, Amf0ValueType::Number(mask))) = codecs
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(four_cc))
        {
            // Whether a capability flag is set in a mask that arrives as a number: the
            // remainder below twice the flag is at least the flag. A mask that is not a
            // non-negative whole number sets none.
            return RECEIVING.iter().any(|flag| {
                let flag = f64::from(*flag);
                *mask % (2.0 * flag) >= flag
            });
        }
    }
    matches!(properties.get("fourCcList"), Some(Amf0ValueType::StrictArray(list))
        if list.iter().any(|item| matches!(item, Amf0ValueType::UTF8String(value)
            if value.eq_ignore_ascii_case(four_cc))))
}

/// The Enhanced RTMP properties for the `_result` of a `connect` command: the
/// codecs the server accepts. Video goes on as it came, AAC goes on in the
/// classic form, and Opus goes on as AAC. The server has none of the extended
/// capabilities.
#[must_use]
pub fn enhanced_rtmp_properties() -> IndexMap<String, Amf0ValueType> {
    let forwards = Amf0ValueType::Number(f64::from(
        four_cc_info_mask::CAN_DECODE | four_cc_info_mask::CAN_FORWARD,
    ));
    let list = ENHANCED_VIDEO_FOUR_CCS
        .iter()
        .chain(ENHANCED_AUDIO_FOUR_CCS.iter().map(|(four_cc, _)| four_cc))
        .map(|four_cc| Amf0ValueType::UTF8String((*four_cc).to_owned()))
        .collect::<Vec<_>>();
    let video = ENHANCED_VIDEO_FOUR_CCS
        .iter()
        .map(|four_cc| ((*four_cc).to_owned(), forwards.clone()))
        .collect::<IndexMap<_, _>>();
    let audio = ENHANCED_AUDIO_FOUR_CCS
        .iter()
        .map(|(four_cc, mask)| {
            (
                (*four_cc).to_owned(),
                Amf0ValueType::Number(f64::from(*mask)),
            )
        })
        .collect::<IndexMap<_, _>>();
    IndexMap::from([
        (String::from("fourCcList"), Amf0ValueType::StrictArray(list)),
        (
            String::from("videoFourCcInfoMap"),
            Amf0ValueType::Object(video),
        ),
        (
            String::from("audioFourCcInfoMap"),
            Amf0ValueType::Object(audio),
        ),
        (String::from("capsEx"), Amf0ValueType::Number(0.0)),
    ])
}

pub struct ConnectResponse<'a> {
    pub transaction_id: f64,
    pub fmsver: &'a str,
    pub capabilities: f64,
    pub code: &'a str,
    pub level: &'a str,
    pub description: &'a str,
    pub encoding: f64,
    /// Whether to state the Enhanced RTMP support of the server.
    pub enhanced_rtmp: bool,
}

impl ConnectProperties {
    #[must_use]
    pub fn new(app_name: String) -> Self {
        Self {
            app: Some(app_name),
            flash_ver: Some("LNX 9,0,124,2".to_string()),
            swf_url: Some(String::new()),
            tc_url: Some(String::new()),
            fpad: Some(false),
            capabilities: Some(15_f64),
            audio_codecs: Some(4071_f64),
            video_codecs: Some(252_f64),
            video_function: Some(1_f64),
            object_encoding: Some(0_f64),
            page_url: Some(String::new()),
            pub_type: Some("nonprivate".to_string()),
            announce_enhanced: false,
        }
    }
    #[must_use]
    pub const fn new_none() -> Self {
        Self {
            app: None,
            flash_ver: None,
            swf_url: None,
            tc_url: None,
            fpad: None,
            capabilities: None,
            audio_codecs: None,
            video_codecs: None,
            video_function: None,
            object_encoding: None,
            page_url: None,
            pub_type: None,
            announce_enhanced: false,
        }
    }
}

pub struct NetConnection {
    amf0_writer: Amf0Writer,
    packetizer: ChunkPacketizer,
}

impl NetConnection {
    pub fn new(io: Arc<Mutex<Box<dyn TNetIO + Send + Sync>>>) -> Self {
        Self {
            amf0_writer: Amf0Writer::new(),
            packetizer: ChunkPacketizer::new(io),
        }
    }

    async fn write_chunk(&mut self) -> Result<(), NetConnectionError> {
        let data = self.amf0_writer.extract_current_bytes();
        let data_len = u32::try_from(data.len()).map_err(|_| NetConnectionError {
            value: super::errors::NetConnectionErrorValue::MessageTooLarge(data.len()),
        })?;
        let mut chunk_info = ChunkInfo::new(
            chunk_define::csid_type::COMMAND_AMF0_AMF3,
            chunk_define::chunk_type::TYPE_0,
            0,
            data_len,
            messages_define::msg_type_id::COMMAND_AMF0,
            0,
            data,
        );

        self.packetizer.write_chunk(&mut chunk_info).await?;
        Ok(())
    }

    pub async fn write_connect(
        &mut self,
        transaction_id: &f64,
        properties: &ConnectProperties,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string(&String::from("connect"))?;
        self.amf0_writer.write_number(transaction_id)?;

        let mut properties_map = IndexMap::new();

        if let Some(app) = properties.app.clone() {
            properties_map.insert(String::from("app"), Amf0ValueType::UTF8String(app));
        }

        if let Some(pub_type) = properties.pub_type.clone() {
            properties_map.insert(String::from("type"), Amf0ValueType::UTF8String(pub_type));
        }

        if let Some(flash_ver) = properties.flash_ver.clone() {
            properties_map.insert(
                String::from("flashVer"),
                Amf0ValueType::UTF8String(flash_ver),
            );
        }

        if let Some(tc_url) = properties.tc_url.clone() {
            properties_map.insert(String::from("tcUrl"), Amf0ValueType::UTF8String(tc_url));
        }

        if let Some(swf_url) = properties.swf_url.clone() {
            properties_map.insert(String::from("swfUrl"), Amf0ValueType::UTF8String(swf_url));
        }

        if let Some(page_url) = properties.page_url.clone() {
            properties_map.insert(String::from("pageUrl"), Amf0ValueType::UTF8String(page_url));
        }

        if let Some(fpad) = properties.fpad {
            properties_map.insert(String::from("fpad"), Amf0ValueType::Boolean(fpad));
        }

        if let Some(capabilities) = properties.capabilities {
            properties_map.insert(
                String::from("capabilities"),
                Amf0ValueType::Number(capabilities),
            );
        }

        if let Some(audio_codecs) = properties.audio_codecs {
            properties_map.insert(
                String::from("audioCodecs"),
                Amf0ValueType::Number(audio_codecs),
            );
        }

        if let Some(video_codecs) = properties.video_codecs {
            properties_map.insert(
                String::from("videoCodecs"),
                Amf0ValueType::Number(video_codecs),
            );
        }

        if let Some(video_function) = properties.video_function {
            properties_map.insert(
                String::from("videoFunction"),
                Amf0ValueType::Number(video_function),
            );
        }

        if let Some(object_encoding) = properties.object_encoding {
            properties_map.insert(
                String::from("objectEncoding"),
                Amf0ValueType::Number(object_encoding),
            );
        }

        if properties.announce_enhanced {
            properties_map.extend(enhanced_rtmp_properties());
        }
        self.amf0_writer.write_object(&properties_map)?;

        self.write_chunk().await
    }
    pub async fn write_connect_response(
        &mut self,
        response: ConnectResponse<'_>,
    ) -> Result<(), NetConnectionError> {
        let ConnectResponse {
            transaction_id,
            fmsver,
            capabilities,
            code,
            level,
            description,
            encoding,
            enhanced_rtmp,
        } = response;

        self.amf0_writer.write_string(&String::from("_result"))?;
        self.amf0_writer.write_number(&transaction_id)?;

        let mut properties_map_a = IndexMap::new();

        properties_map_a.insert(
            String::from("fmsVer"),
            Amf0ValueType::UTF8String(fmsver.to_owned()),
        );
        properties_map_a.insert(
            String::from("capabilities"),
            Amf0ValueType::Number(capabilities),
        );
        // A client reads the Enhanced RTMP properties from either object of the response.
        let enhanced_rtmp = enhanced_rtmp.then(enhanced_rtmp_properties);
        if let Some(enhanced_rtmp) = &enhanced_rtmp {
            properties_map_a.extend(enhanced_rtmp.clone());
        }

        self.amf0_writer.write_object(&properties_map_a)?;

        let mut properties_map_b = IndexMap::new();

        properties_map_b.insert(
            String::from("level"),
            Amf0ValueType::UTF8String(level.to_owned()),
        );
        properties_map_b.insert(
            String::from("code"),
            Amf0ValueType::UTF8String(code.to_owned()),
        );
        properties_map_b.insert(
            String::from("description"),
            Amf0ValueType::UTF8String(description.to_owned()),
        );
        properties_map_b.insert(
            String::from("objectEncoding"),
            Amf0ValueType::Number(encoding),
        );
        properties_map_b.extend(enhanced_rtmp.unwrap_or_default());

        self.amf0_writer.write_object(&properties_map_b)?;

        self.write_chunk().await
    }

    pub async fn write_create_stream(
        &mut self,
        transaction_id: &f64,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer
            .write_string(&String::from("createStream"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;

        self.write_chunk().await
    }

    pub async fn write_create_stream_response(
        &mut self,
        transaction_id: &f64,
        stream_id: &f64,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string(&String::from("_result"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_number(stream_id)?;

        self.write_chunk().await
    }

    pub async fn write_get_stream_length(
        &mut self,
        transaction_id: &f64,
        stream_name: &String,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer
            .write_string(&String::from("getStreamLength"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_string(stream_name)?;

        self.write_chunk().await
    }
}

#[cfg(test)]
mod tests {
    use super::{Amf0ValueType, Arc, ConnectProperties, ConnectResponse, IndexMap, Mutex};
    use super::{ENHANCED_AUDIO_FOUR_CCS, ENHANCED_VIDEO_FOUR_CCS, four_cc_info_mask};
    use super::{
        NetConnection, declares_enhanced_rtmp, enhanced_rtmp_properties, peer_takes_four_cc,
    };
    use crate::bytesio::bytesio_errors::BytesIOError;
    use crate::bytesio::net_io::{NetType, TNetIO};
    use crate::rtmp::chunk::define::CHUNK_SIZE;
    use crate::rtmp::chunk::unpacketizer::{ChunkUnpacketizer, UnpackResult};
    use crate::rtmp::messages::define::{Amf0CommandMessage, RtmpMessageData};
    use crate::rtmp::messages::parser::MessageParser;
    use async_trait::async_trait;
    use bytes::{Bytes, BytesMut};
    use std::sync::{Arc as StdArc, Mutex as StdMutex};
    use std::time::Duration;

    /// Keeps everything a session writes, to read it back as a chunk stream.
    struct RecordingNetIo(StdArc<StdMutex<Vec<u8>>>);

    #[async_trait]
    impl TNetIO for RecordingNetIo {
        async fn write(&mut self, bytes: Bytes) -> Result<(), BytesIOError> {
            self.0.lock().expect("write lock").extend_from_slice(&bytes);
            Ok(())
        }

        async fn read(&mut self) -> Result<BytesMut, BytesIOError> {
            std::future::pending().await
        }

        async fn read_timeout(&mut self, _duration: Duration) -> Result<BytesMut, BytesIOError> {
            self.read().await
        }

        async fn shutdown(&mut self) -> Result<(), BytesIOError> {
            Ok(())
        }

        fn get_net_type(&self) -> NetType {
            NetType::TCP
        }
    }

    /// The `_result` a session writes for a `connect` command.
    async fn connect_response(enhanced_rtmp: bool) -> Box<Amf0CommandMessage> {
        let written = StdArc::new(StdMutex::new(Vec::new()));
        let io: Arc<Mutex<Box<dyn TNetIO + Send + Sync>>> = Arc::new(Mutex::new(Box::new(
            RecordingNetIo(StdArc::clone(&written)),
        )));
        NetConnection::new(io)
            .write_connect_response(ConnectResponse {
                transaction_id: 1.0,
                fmsver: "FMS/3,0,1,123",
                capabilities: 31.0,
                level: "status",
                code: "NetConnection.Connect.Success",
                description: "Connection succeeded.",
                encoding: 0.0,
                enhanced_rtmp,
            })
            .await
            .expect("the connect response is written");

        let mut unpacketizer = ChunkUnpacketizer::new();
        // A client applies the chunk size of the server before any other message.
        unpacketizer.update_max_chunk_size(CHUNK_SIZE as usize);
        unpacketizer
            .extend_data(&written.lock().expect("written bytes"))
            .expect("a valid chunk stream");
        let chunks = unpacketizer
            .read_chunks()
            .unwrap_or_else(|error| panic!("the chunk stream is invalid: {error:?}"));
        let UnpackResult::Chunks(chunks) = chunks else {
            panic!("the connect response has no complete message");
        };
        let messages = chunks
            .into_iter()
            .filter_map(|chunk| MessageParser::new(chunk).parse().ok().flatten())
            .collect::<Vec<_>>();
        match messages.as_slice() {
            [RtmpMessageData::Amf0Command(command)] => Box::new(Amf0CommandMessage {
                command_name: command.command_name.clone(),
                transaction_id: command.transaction_id.clone(),
                command_object: command.command_object.clone(),
                others: command.others.clone(),
            }),
            _ => panic!("one command message is written"),
        }
    }

    /// The two property objects of a connect response.
    fn property_objects(
        response: &Amf0CommandMessage,
    ) -> (
        IndexMap<String, Amf0ValueType>,
        IndexMap<String, Amf0ValueType>,
    ) {
        let [second, ..] = response.others.as_slice() else {
            panic!("the response carries its information object");
        };
        match (&response.command_object, second) {
            (Amf0ValueType::Object(first), Amf0ValueType::Object(second)) => {
                (first.clone(), second.clone())
            }
            _ => panic!("the response carries two objects"),
        }
    }

    #[test]
    fn enhanced_rtmp_is_detected_from_any_of_its_connect_properties() {
        let mut command = IndexMap::new();
        command.insert(
            String::from("app"),
            Amf0ValueType::UTF8String("live".to_owned()),
        );
        assert!(!declares_enhanced_rtmp(&command));

        for (property, value) in [
            (
                "fourCcList",
                Amf0ValueType::StrictArray(vec![Amf0ValueType::UTF8String("hvc1".to_owned())]),
            ),
            ("videoFourCcInfoMap", Amf0ValueType::Object(IndexMap::new())),
            ("audioFourCcInfoMap", Amf0ValueType::Object(IndexMap::new())),
            ("capsEx", Amf0ValueType::Number(2.0)),
        ] {
            command.insert(String::from(property), value);
            assert!(
                declares_enhanced_rtmp(&command),
                "{property} declares support"
            );
            command.shift_remove(property);
        }

        command.insert(String::from("fourCcList"), Amf0ValueType::Null);
        assert!(!declares_enhanced_rtmp(&command));
    }

    #[test]
    fn enhanced_rtmp_properties_cover_the_codecs_the_server_takes() {
        let properties = enhanced_rtmp_properties();
        assert_eq!(
            properties.get("fourCcList"),
            Some(&Amf0ValueType::StrictArray(
                ENHANCED_VIDEO_FOUR_CCS
                    .iter()
                    .chain(ENHANCED_AUDIO_FOUR_CCS.iter().map(|(four_cc, _)| four_cc))
                    .map(|four_cc| Amf0ValueType::UTF8String((*four_cc).to_owned()))
                    .collect(),
            ))
        );
        let Some(Amf0ValueType::Object(video)) = properties.get("videoFourCcInfoMap") else {
            panic!("the server states the video codecs it handles");
        };
        for four_cc in ENHANCED_VIDEO_FOUR_CCS {
            assert_eq!(
                video.get(four_cc),
                Some(&Amf0ValueType::Number(f64::from(
                    four_cc_info_mask::CAN_DECODE | four_cc_info_mask::CAN_FORWARD
                ))),
                "{four_cc} is accepted and forwarded"
            );
        }
        let Some(Amf0ValueType::Object(audio)) = properties.get("audioFourCcInfoMap") else {
            panic!("the server states the audio codecs it handles");
        };
        for (four_cc, mask) in ENHANCED_AUDIO_FOUR_CCS {
            assert_eq!(
                audio.get(four_cc),
                Some(&Amf0ValueType::Number(f64::from(mask))),
                "{four_cc} is accepted with its capabilities"
            );
        }
        assert_eq!(properties.get("capsEx"), Some(&Amf0ValueType::Number(0.0)));
    }

    #[tokio::test]
    async fn connect_response_states_enhanced_rtmp_support_for_clients_that_declare_it() {
        let response = connect_response(true).await;
        let (first, second) = property_objects(&response);
        for (name, object) in [("fmsVer object", &first), ("information object", &second)] {
            for (property, value) in &enhanced_rtmp_properties() {
                assert_eq!(
                    object.get(property),
                    Some(value),
                    "{name} carries {property}"
                );
            }
        }
    }

    #[tokio::test]
    async fn connect_response_of_a_legacy_client_stays_unchanged() {
        let response = connect_response(false).await;
        let (first, second) = property_objects(&response);
        assert_eq!(first.keys().collect::<Vec<_>>(), ["fmsVer", "capabilities"]);
        assert_eq!(
            second.keys().collect::<Vec<_>>(),
            ["level", "code", "description", "objectEncoding"]
        );
    }

    #[test]
    fn four_cc_support_follows_the_properties_a_peer_states() {
        let mut properties = IndexMap::new();
        assert!(!peer_takes_four_cc(&properties, "hvc1"));

        properties.insert(
            String::from("fourCcList"),
            Amf0ValueType::StrictArray(vec![
                Amf0ValueType::UTF8String("avc1".to_owned()),
                Amf0ValueType::UTF8String("HVC1".to_owned()),
            ]),
        );
        assert!(peer_takes_four_cc(&properties, "hvc1"));
        assert!(!peer_takes_four_cc(&properties, "av01"));

        // A capability entry states what the peer does with the codec and wins over the list.
        for (mask, takes) in [
            (four_cc_info_mask::CAN_ENCODE, false),
            (four_cc_info_mask::CAN_DECODE, true),
            (four_cc_info_mask::CAN_FORWARD, true),
        ] {
            let mut video = IndexMap::new();
            video.insert(String::from("hvc1"), Amf0ValueType::Number(f64::from(mask)));
            properties.insert(
                String::from("videoFourCcInfoMap"),
                Amf0ValueType::Object(video),
            );
            assert_eq!(peer_takes_four_cc(&properties, "hvc1"), takes, "{mask}");
        }
        assert!(properties.shift_remove("videoFourCcInfoMap").is_some());
        assert!(
            peer_takes_four_cc(&properties, "hvc1"),
            "the list applies again"
        );

        let mut audio = IndexMap::new();
        audio.insert(
            String::from("Opus"),
            Amf0ValueType::Number(f64::from(four_cc_info_mask::CAN_ENCODE)),
        );
        properties.insert(
            String::from("audioFourCcInfoMap"),
            Amf0ValueType::Object(audio),
        );
        assert!(!peer_takes_four_cc(&properties, "Opus"));
    }

    /// The `connect` command a session writes for the given properties.
    async fn connect_command(announce_enhanced: bool) -> Box<Amf0CommandMessage> {
        let written = StdArc::new(StdMutex::new(Vec::new()));
        let io: Arc<Mutex<Box<dyn TNetIO + Send + Sync>>> = Arc::new(Mutex::new(Box::new(
            RecordingNetIo(StdArc::clone(&written)),
        )));
        NetConnection::new(io)
            .write_connect(
                &1.0,
                &ConnectProperties {
                    announce_enhanced,
                    ..ConnectProperties::new_none()
                },
            )
            .await
            .expect("the connect command is written");

        let mut unpacketizer = ChunkUnpacketizer::new();
        unpacketizer.update_max_chunk_size(CHUNK_SIZE as usize);
        unpacketizer
            .extend_data(&written.lock().expect("written bytes"))
            .expect("a valid chunk stream");
        let UnpackResult::Chunks(chunks) = unpacketizer
            .read_chunks()
            .unwrap_or_else(|error| panic!("the chunk stream is invalid: {error:?}"))
        else {
            panic!("the connect command has no complete message");
        };
        let messages = chunks
            .into_iter()
            .filter_map(|chunk| MessageParser::new(chunk).parse().ok().flatten())
            .collect::<Vec<_>>();
        match messages.into_iter().next() {
            Some(RtmpMessageData::Amf0Command(command)) => command,
            other => panic!("one command message is written, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn connect_announces_the_enhanced_codecs_when_asked_to() {
        let Amf0ValueType::Object(properties) = connect_command(false).await.command_object else {
            panic!("the connect command carries its command object");
        };
        assert!(properties.get("fourCcList").is_none());

        let Amf0ValueType::Object(properties) = connect_command(true).await.command_object else {
            panic!("the connect command carries its command object");
        };
        for (property, value) in enhanced_rtmp_properties() {
            assert_eq!(properties.get(&property), Some(&value), "{property}");
        }
    }
}
