#[cfg(target_os = "linux")]
use std::{env, sync::Arc};

#[cfg(target_os = "linux")]
use catplay_mfi::{
    MfiDevice, MfiDeviceI2C, MfiResult,
    server::{MfiDeviceRemoteClient, MfiDeviceServer},
};

#[cfg(target_os = "linux")]
fn main() -> MfiResult<()> {
    let args: Vec<String> = env::args().collect();
    let bus_offset = 0;
    // MFi 2.0 diagnostic challenge (20 bytes); no credential dumps.
    let challenge = b"12211213131231231231";
    let dev_addr = 0x10;

    if args.get(1).map(String::as_str) == Some("test") {
        let mfi_device = MfiDeviceI2C::new(bus_offset, dev_addr)?;

        let cert: Vec<u8> = mfi_device.read_certificate()?;
        if cert.is_empty() {
            return Err("Empty MFi certificate".into());
        }

        let response = mfi_device.generate_challenge_response(challenge)?;
        if response.is_empty() {
            return Err("Empty MFi challenge response".into());
        }
        println!("MFi local self-test passed");

        return Ok(());
    } else if args.get(1).map(String::as_str) == Some("server") {
        let mfi_device = MfiDeviceI2C::new(bus_offset, dev_addr)?;
        let addr = args.get(2).ok_or("Missing server address")?;
        let mut server = MfiDeviceServer::new(addr.clone(), Arc::new(mfi_device));
        server.bind().map_err(|e| e.to_string())?;
        server.listen().map_err(|e| e.to_string())?;

        return Ok(());
    } else if args.get(1).map(String::as_str) == Some("client") {
        let addr = args.get(2).ok_or("Missing client address")?;
        let client = MfiDeviceRemoteClient::new(addr.clone())?;

        // Example 1: Read certificate
        let cert = client.read_certificate()?;
        if cert.is_empty() {
            return Err("Empty MFi certificate".into());
        }

        // Example 2: Generate challenge response
        let response = client.generate_challenge_response(challenge)?;
        if response.is_empty() {
            return Err("Empty MFi challenge response".into());
        }
        println!("MFi remote self-test passed");

        return Ok(());
    }

    println!("./catplay_mfi test|server|client <0.0.0.0:9000>");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("The MFi I2C diagnostic utility requires Linux; use the portable library with an authorized remote backend.");
    std::process::ExitCode::FAILURE
}
