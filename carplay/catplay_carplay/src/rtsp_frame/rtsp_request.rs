use std::{fmt, str::FromStr};

use bytes::BytesMut;
use catplay_plist::{PlistSerializable, Value};
use catplay_tracing::hexdump::pretty_hexdump_limited;

use super::RtspMethod;
use crate::{
    msg::{CommandType, StreamType},
    rtsp_frame::{HttpHeader, RtspResult, RtspString},
};

fn value_has_sensitive_playback_data(value: &Value) -> bool {
    match value {
        Value::Dictionary(dict) => {
            if let Some(kind) = dict.get("type") {
                if let Some(name) = kind.as_string()
                    && CommandType::from_str(name)
                        .map(|command| command.is_playback())
                        .unwrap_or(false)
                {
                    return true;
                }
                if kind.as_unsigned_integer() == Some(u64::from(StreamType::VideoPlayback as u8))
                    || kind.as_signed_integer() == Some(i64::from(StreamType::VideoPlayback as u8))
                {
                    return true;
                }
            }
            dict.values().any(value_has_sensitive_playback_data)
        }
        Value::Array(values) => values.iter().any(value_has_sensitive_playback_data),
        _ => false,
    }
}

/// Playback commands/stream-130 descriptors carry URLs, DRM keys and auth
/// material. Their wire payloads must never be hex/bplist-dumped in logs.
pub(super) fn payload_has_sensitive_playback_data(payload: &[u8]) -> bool {
    if payload.is_empty() {
        return false;
    }
    catplay_plist::from_bytes::<Value>(payload)
        .map(|value| value_has_sensitive_playback_data(&value))
        .unwrap_or(false)
}

#[derive(Clone)]
pub struct RtspRequest {
    pub method: RtspMethod,
    pub url: RtspString,
    pub proto: RtspString,
    pub headers: Vec<(HttpHeader, RtspString)>,
    pub payload: BytesMut,
    pub cseq: Option<u32>,
}

impl RtspRequest {
    pub const RTSP_DEFAULT_PROTO: RtspString = RtspString::from_static("RTSP/1.0");

    pub fn new(method: RtspMethod, url: impl Into<RtspString>) -> Self {
        RtspRequest {
            method,
            url: url.into(),
            proto: Self::RTSP_DEFAULT_PROTO,
            headers: Vec::new(),
            payload: BytesMut::new(),
            cseq: None,
        }
    }

    pub fn with_payload(method: RtspMethod, url: impl Into<RtspString>, payload: impl Into<BytesMut>) -> Self {
        RtspRequest {
            method,
            url: url.into(),
            proto: Self::RTSP_DEFAULT_PROTO,
            headers: Vec::new(),
            payload: payload.into(),
            cseq: None,
        }
    }

    pub fn with_plist<T: PlistSerializable>(method: RtspMethod, url: impl Into<RtspString>, payload: T) -> RtspResult<Self> {
        let mut req = RtspRequest {
            method,
            url: url.into(),
            proto: Self::RTSP_DEFAULT_PROTO,
            headers: Vec::new(),
            payload: BytesMut::new(),
            cseq: None,
        };

        req.set_plist(payload)?;
        Ok(req)
    }

    pub fn post(url: impl Into<RtspString>, payload: impl Into<BytesMut>) -> Self {
        Self::with_payload(RtspMethod::Post, url, payload)
    }

    pub fn get(url: impl Into<RtspString>) -> Self {
        Self::new(RtspMethod::Get, url)
    }

    pub fn extract_content_length(headers: &[(HttpHeader, RtspString)]) -> Option<usize> {
        let cseq = Self::extract_header(headers, &HttpHeader::ContentLength);
        match cseq {
            None => Some(0),                          // No payload
            Some(cseq) => cseq.parse::<usize>().ok(), // Return None if unparsable
        }
    }

    pub fn extract_cseq(headers: &[(HttpHeader, RtspString)]) -> Option<u32> {
        let cseq = Self::extract_header(headers, &HttpHeader::CSeq)?;
        cseq.parse::<u32>().ok()
    }

    pub fn extract_header<'a>(headers: &'a [(HttpHeader, RtspString)], header: &HttpHeader) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k == header)
            .map(|(_, v)| v.as_str())
    }

    pub fn get_header(&self, header: &HttpHeader) -> Option<&str> {
        Self::extract_header(&self.headers, header)
    }

    pub fn set_header(&mut self, header: HttpHeader, val: impl Into<RtspString>) {
        self.del_header(&header);
        self.headers.push((header, val.into()));
    }

    pub fn del_header(&mut self, header: &HttpHeader) {
        self.headers
            .retain_mut(|(_header, _value)| _header != header);
    }

    fn fix_dynamic_headers(&mut self) {
        self.del_header(&HttpHeader::ContentLength);
        self.del_header(&HttpHeader::CSeq);
    }

    pub fn serialize_header(key: impl AsRef<str>, value: impl AsRef<str>, out: &mut BytesMut) {
        for c in [key.as_ref().as_bytes(), b": ", value.as_ref().as_bytes(), b"\r\n"] {
            out.extend_from_slice(c);
        }
    }

    pub fn serialize_without_payload(&mut self, out: &mut BytesMut) {
        for c in [
            self.method.as_ref().as_bytes(),
            b" ",
            self.url.as_ref().as_bytes(),
            b" ",
            self.proto.as_ref().as_bytes(),
            b"\r\n",
        ] {
            out.extend_from_slice(c);
        }

        self.fix_dynamic_headers();

        for (k, v) in self.headers.iter() {
            Self::serialize_header(k, v, out);
        }

        if !self.payload.is_empty() {
            Self::serialize_header(HttpHeader::ContentLength, self.payload.len().to_string(), out);
        }
        if let Some(cseq) = self.cseq {
            Self::serialize_header(HttpHeader::CSeq, cseq.to_string(), out);
        }
        out.extend_from_slice(b"\r\n");
    }
}

impl RtspRequest {
    /// Whether this request carries playback-v2/stream-130 data that must not
    /// be dumped into logs.
    pub(crate) fn payload_is_sensitive(&self) -> bool {
        self.get_header(&HttpHeader::XAppleStreamID).is_some() || payload_has_sensitive_playback_data(&self.payload)
    }
}

struct PayloadDebug<'a> {
    payload: &'a [u8],
    redact: bool,
}

impl fmt::Debug for PayloadDebug<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.redact {
            write!(f, "<redacted {} bytes>", self.payload.len())
        } else {
            fmt::Debug::fmt(self.payload, f)
        }
    }
}

impl fmt::Debug for RtspRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtspRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("proto", &self.proto)
            .field("headers", &self.headers)
            .field(
                "payload",
                &PayloadDebug {
                    payload: &self.payload,
                    redact: self.payload_is_sensitive(),
                },
            )
            .field("cseq", &self.cseq)
            .finish()
    }
}

impl fmt::Display for RtspRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MAX_TRACE: usize = 256;

        writeln!(f, "{} {} {}", self.method, self.url, self.proto)?;

        let mut copy = self.clone();
        copy.fix_dynamic_headers();

        for (k, v) in copy.headers.iter() {
            writeln!(f, "{}: {}", k, v)?;
        }

        if !self.payload.is_empty() {
            writeln!(f, "Content-Length: {}", self.payload.len())?;
        }

        if let Some(cseq) = self.cseq {
            writeln!(f, "CSeq: {}", cseq)?;
        }

        if !self.payload.is_empty() {
            if self.payload_is_sensitive() {
                writeln!(
                    f,
                    "\n--- Payload redacted ({} bytes; playback data) ---",
                    self.payload.len()
                )?;
            } else {
                writeln!(f, "\n--- Payload ({} bytes) ---", self.payload.len())?;
                write!(f, "{}", pretty_hexdump_limited(&self.payload, MAX_TRACE))?;

                if let Ok(payload) = catplay_plist::from_bytes::<catplay_plist::Value>(&self.payload) {
                    use catplay_plist::pretty_plist_value;

                    writeln!(f, "\n--- bplist payload ---")?;
                    write!(f, "{:?}", pretty_plist_value(&payload))?;
                }
            }
        }
        Ok(())
    }
}


#[cfg(test)]
mod redaction_tests {
    use super::*;
    use crate::rtsp_frame::{HttpStatus, RtspResponse};
    use catplay_plist::{Dictionary, Value, to_writer_binary};

    fn playback_command() -> Vec<u8> {
        let value = Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from("insertPlayQueueItem")),
            (
                "params",
                Value::Dictionary(Dictionary::from_iter([
                    ("Content-Location", Value::from("https://media.invalid/SECRET_URL.m3u8")),
                    ("streamingKey", Value::from("SECRET_DRM_KEY")),
                    ("Authorization", Value::from("Bearer SECRET_AUTH")),
                ])),
            ),
        ]));
        let mut bytes = Vec::new();
        to_writer_binary(&mut bytes, &value).unwrap();
        bytes
    }

    fn stream130_setup() -> Vec<u8> {
        let value = Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from(130u64)),
            ("clientUUID", Value::from("SECRET_CLIENT_UUID")),
            ("clientTypeUUID", Value::from("SECRET_TYPE_UUID")),
        ]));
        let mut bytes = Vec::new();
        to_writer_binary(&mut bytes, &value).unwrap();
        bytes
    }

    #[test]
    fn playback_rtsp_payloads_are_redacted_in_display_and_debug() {
        for payload in [playback_command(), stream130_setup()] {
            let request = RtspRequest::with_payload(RtspMethod::Post, "/command", &payload[..]);
            for rendered in [request.to_string(), format!("{request:?}")] {
                assert!(rendered.contains("redacted"), "{rendered}");
                for secret in [
                    "SECRET_URL",
                    "SECRET_DRM_KEY",
                    "SECRET_AUTH",
                    "SECRET_CLIENT_UUID",
                    "SECRET_TYPE_UUID",
                ] {
                    assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
                }
            }

            let response = RtspResponse::with_payload(None, HttpStatus::Ok, payload);
            for rendered in [response.to_string(), format!("{response:?}")] {
                assert!(rendered.contains("redacted"), "{rendered}");
                for secret in [
                    "SECRET_URL",
                    "SECRET_DRM_KEY",
                    "SECRET_AUTH",
                    "SECRET_CLIENT_UUID",
                    "SECRET_TYPE_UUID",
                ] {
                    assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
                }
            }
        }
    }

    #[test]
    fn marked_response_without_playback_markers_is_redacted_after_clone() {
        let mut bytes = Vec::new();
        let value = Value::Dictionary(Dictionary::from_iter([("key", Value::from("SECRET_DRM_KEY"))]));
        to_writer_binary(&mut bytes, &value).unwrap();
        let mut response = RtspResponse::with_payload(None, HttpStatus::Ok, bytes);
        response.mark_sensitive();
        let response = response.clone();
        for rendered in [response.to_string(), format!("{response:?}")] {
            assert!(rendered.contains("redacted"), "{rendered}");
            assert!(!rendered.contains("SECRET_DRM_KEY"), "{rendered}");
        }
    }

    #[test]
    fn ordinary_command_payload_keeps_existing_dump() {
        let value = Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from("requestUI")),
            ("params", Value::Dictionary(Dictionary::from_iter([("url", Value::from("maps:/car/instrumentcluster"))]))),
        ]));
        let mut payload = Vec::new();
        to_writer_binary(&mut payload, &value).unwrap();
        let request = RtspRequest::with_payload(RtspMethod::Post, "/command", &payload[..]);
        let rendered = request.to_string();
        assert!(!request.payload_is_sensitive());
        assert!(rendered.contains("bplist payload"));
        assert!(rendered.contains("maps:/car/instrumentcluster"));
    }
}
