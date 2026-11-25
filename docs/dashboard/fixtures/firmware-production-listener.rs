//! Host test setup only. All socket handling and routing uses WebServer itself.
//! Never bind a real AP, enable a daemon or read the production snapshot path.
use super::*;

#[test]
#[ignore = "explicit host-only loopback acceptance"]
fn serve_loopback_until_terminated() {
    let dir = std::ffi::CString::new(std::env::var("CATPLAY_E2E_PRIVATE_DIR").unwrap()).unwrap();
    let config = match std::env::var("CATPLAY_E2E_CONTEXT").as_deref() {
        Ok("enabled") => Some(LocalDiagnostics {
            ip: [127, 0, 0, 1],
            snapshot_dir: std::boxed::Box::leak(dir.into_boxed_c_str()),
            expected_uid: unsafe { libc::geteuid() },
        }),
        Ok("disabled") => None,
        _ => panic!("explicit context mode required"),
    };
    // In the disabled control use the same loopback binding, then remove
    // context before accepting requests. Never bind INADDR_ANY.
    let binding = config.unwrap_or(LocalDiagnostics {
        ip: [127, 0, 0, 1],
        snapshot_dir: c"/nonexistent-catplay-test",
        expected_uid: unsafe { libc::geteuid() },
    });
    let mut server = WebServer::bind(0, Some(c"lo"), Some(binding)).unwrap();
    if std::env::var("CATPLAY_E2E_CONTEXT").as_deref() == Ok("disabled") {
        server.diagnostics = None;
    }
    let (ip, port) = socket_ipv4(server.listen_fd.fd, false).unwrap();
    assert_eq!(ip, [127, 0, 0, 1]);
    std::println!("CATPLAY_E2E_READY 127.0.0.1:{port}");
    server.run();
}
