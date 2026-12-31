//! Log levels for RTSP request/response dumps.
//!
//! `POST /feedback` runs about once per second. Its dumps go to `trace` (below the
//! default `debug` filter) so they do not push SETUP/TEARDOWN out of bounded logs.

use log::Level;

use crate::rtsp_frame::{HttpStatus, RtspMethod, RtspRequest};

pub(super) fn is_feedback(req: &RtspRequest) -> bool {
    req.method == RtspMethod::Post && req.url.as_str() == "/feedback"
}

pub(super) fn request_level(req: &RtspRequest) -> Level {
    if is_feedback(req) { Level::Trace } else { Level::Warn }
}

/// `feedback` says whether the answered request was `POST /feedback`.
pub(super) fn response_level(feedback: bool, status: HttpStatus) -> Level {
    if feedback && status == HttpStatus::Ok {
        Level::Trace
    } else {
        Level::Warn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_successful_feedback_exchanges_are_quiet() {
        let feedback = RtspRequest::new(RtspMethod::Post, "/feedback");
        assert_eq!(request_level(&feedback), Level::Trace);
        assert_eq!(response_level(true, HttpStatus::Ok), Level::Trace);
        assert_eq!(response_level(true, HttpStatus::BadRequest), Level::Warn);

        for req in [
            RtspRequest::new(RtspMethod::Setup, "rtsp://host/1"),
            RtspRequest::new(RtspMethod::Teardown, "rtsp://host/1"),
            RtspRequest::new(RtspMethod::Post, "/command"),
            RtspRequest::new(RtspMethod::Get, "/feedback"),
        ] {
            assert_eq!(request_level(&req), Level::Warn);
        }
        assert_eq!(response_level(false, HttpStatus::Ok), Level::Warn);
    }
}
