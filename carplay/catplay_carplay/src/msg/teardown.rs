use crate::msg::StreamType;
use catplay_plist::plist_struct;

plist_struct! {
    pub struct TeardownPayload {
        #[plist(default)]
        pub streams: Vec<TeardownStream>,
    }
}

impl TeardownPayload {
    pub fn new(streams: &[StreamType]) -> Self {
        Self {
            streams: streams.iter().map(|s| TeardownStream::new(*s)).collect(),
        }
    }

    pub fn screen(stream_type: StreamType, uuid: impl Into<String>) -> Self {
        Self {
            streams: vec![TeardownStream::screen(stream_type, uuid)],
        }
    }

    pub fn playback(stream_id: Option<u64>) -> Self {
        Self {
            streams: vec![TeardownStream {
                stream_type: StreamType::VideoPlayback,
                uuid: None,
                stream_id,
            }],
        }
    }
}

plist_struct! {
    pub struct TeardownStream {
        #[plist(rename = "type", deserialize_with = "crate::msg::streams::decode_stream_type")]
        pub stream_type: StreamType,
        pub uuid: Option<String>,
        /// Playback-v2/stream-130 identifier, when present.
        #[plist(rename = "streamID")]
        pub stream_id: Option<u64>,
    }
}

impl TeardownStream {
    pub fn new(stream_type: StreamType) -> Self {
        Self {
            stream_type,
            uuid: None,
            stream_id: None,
        }
    }

    pub fn screen(stream_type: StreamType, uuid: impl Into<String>) -> Self {
        Self {
            stream_type,
            uuid: Some(uuid.into()),
            stream_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_plist::{Value, from_bytes, to_writer_binary};

    #[test]
    fn playback_teardown_preserves_stream_id() {
        let mut bytes = Vec::new();
        to_writer_binary(&mut bytes, &TeardownPayload::playback(Some(21474836481))).unwrap();
        let decoded: TeardownPayload = from_bytes(&bytes).unwrap();
        let [stream] = decoded.streams.as_slice() else {
            panic!("expected one teardown stream");
        };
        assert_eq!(stream.stream_type, StreamType::VideoPlayback);
        assert_eq!(stream.stream_id, Some(21474836481));
        let value: Value = from_bytes(&bytes).unwrap();
        assert!(value.as_dictionary().unwrap().get("streams").is_some());
    }
}
