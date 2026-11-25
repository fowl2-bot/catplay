//! Test-only bridge for host browser-to-firmware contract acceptance.
//!
//! This file is appended to a COPY of firmware's `src/web/mod.rs` with a
//! `#[cfg(test)] mod host_e2e;` declaration. It exercises the real firmware
//! `parse_http_request`, `route_request`, `route_request_with_tools`,
//! `host_matches_local_socket`, and `write_response_internal` functions.
//! It cannot be included in target builds or wired into the live listener.
use super::*;
use std::os::unix::io::AsRawFd;
use std::{ffi::CString, net::TcpListener, time::{SystemTime, UNIX_EPOCH}};

#[test]
#[ignore = "only run by real-backend-e2e.py on 127.0.0.1"]
fn serve_loopback_until_terminated() {
    let port: u16 = std::env::var("CATPLAY_E2E_PORT").unwrap().parse().unwrap();
    assert!(port >= 1024);
    let dir = std::env::var("CATPLAY_E2E_PRIVATE_DIR").unwrap();
    let dir = CString::new(dir).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    println!("CATPLAY_E2E_READY 127.0.0.1:{port}");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue; };
        let fd = stream.as_raw_fd();
        assert!(set_client_timeouts(fd));
        let mut buf = [0u8; 8192];
        let Some(read) = read_request(fd, &mut buf) else {
            let _ = write_response(fd, "400 Bad Request", "application/json", b"{\"error\":\"bad_request\"}");
            continue;
        };
        let Some(req) = parse_http_request(&buf[..read]) else {
            let _ = write_response(fd, "400 Bad Request", "application/json", b"{\"error\":\"bad_request\"}");
            continue;
        };
        if !host_matches_local_socket(fd, req.host) {
            let _ = write_response(fd, "403 Forbidden", "application/json", b"{\"error\":\"forbidden\"}");
            continue;
        }
        let response = if std::env::var("CATPLAY_E2E_CONTEXT").as_deref() == Ok("enabled") {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
            let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) }, 0);
            let boot = ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000;
            let host = format!("127.0.0.1:{port}");
            let mut ctx = tools::DeviceToolsContext {
                expected_local_host: &host,
                now_unix: now,
                now_monotonic_ms: boot,
                snapshot_dir: Some(&dir),
                usb_udc_dir: None,
                phone_session_only: false,
                phone_identifiers_enabled: false,
                expected_uid: unsafe { libc::geteuid() },
                platform_radio: None,
                event_ring: None,
                headunit_json: None,
                wifi_json: None,
                firmware_json: None,
                actions: None,
            };
            route_request_with_tools(&req, Some(&mut ctx))
        } else {
            // Actual unwired production behaviour, included as a control.
            route_request(&req)
        };
        let _ = write_response_internal(fd, &response);
    }
}
