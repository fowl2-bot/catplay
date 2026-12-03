//! Local Windows WLAN profile access, only after explicit setup Start.
//! Never print the profile XML, key material or XML parser errors.
use std::error::Error;
use windows::{
    core::{HSTRING, PCWSTR, PWSTR},
    Data::Xml::Dom::{XmlDocument, XmlLoadSettings},
    Networking::Connectivity::{NetworkInformation, NetworkConnectivityLevel, NetworkAuthenticationType},
    Win32::{Foundation::HANDLE, NetworkManagement::WiFi::{
        WlanOpenHandle, WlanGetProfile, WlanCloseHandle, WlanFreeMemory,
    }},
};

struct Client(HANDLE);
impl Drop for Client {
    fn drop(&mut self) { unsafe { WlanCloseHandle(self.0,None); } }
}
struct ProfileXml(PWSTR);
impl Drop for ProfileXml {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { WlanFreeMemory(self.0.0.cast()); } }
    }
}

/// Require the exact active adapter and SSID and personal WPA2/3.
/// When no manual key was entered, request the saved password from Windows.
/// Errors are deliberately generic, since XML parser errors can contain secrets.
pub fn password(iface: &str, ssid: &str, manual: String) -> Result<String,Box<dyn Error>> {
    let before=super::lan::snapshot(iface,ssid)?;
    let id=catplay_netif::adapter_id(iface)?;
    let mut matched=None;
    for profile in NetworkInformation::GetConnectionProfiles()? {
        if !profile.IsWlanConnectionProfile().unwrap_or(false) ||
            profile.GetNetworkConnectivityLevel()?==NetworkConnectivityLevel::None {continue;}
        let guid=profile.NetworkAdapter()?.NetworkAdapterId()?;
        if !format!("{guid:?}").trim_matches(['{','}']).eq_ignore_ascii_case(id.trim_matches(['{','}'])) {continue;}
        if profile.WlanConnectionProfileDetails()?.GetConnectedSsid()?.to_string()!=ssid {continue;}
        if matched.is_some() {return Err("Ambiguous active WLAN profile".into());}
        let auth=profile.NetworkSecuritySettings()?.NetworkAuthenticationType()?;
        if !matches!(auth,NetworkAuthenticationType::RsnaPsk|NetworkAuthenticationType::Wpa3Sae) {
            return Err("Setup requires a WPA2 or WPA3 personal Wi-Fi network".into());
        }
        matched=Some((guid,profile.ProfileName()?));
    }
    let (guid,name)=matched.ok_or("Cannot find the selected active WLAN profile")?;
    let value=if manual.is_empty() {
        read_saved(guid,&name,ssid).ok_or("Windows did not provide a usable saved passphrase. Enter the Wi-Fi password manually.")?
    } else {manual};
    let value=super::lan::validate_password(Some(value))?;
    if before!=super::lan::snapshot(iface,ssid)? {return Err("Wi-Fi changed during setup; try again".into());}
    Ok(value)
}

fn read_saved(guid:windows::core::GUID,name:&HSTRING,ssid:&str)->Option<String> {
    let mut handle=HANDLE::default();
    let mut version=0;
    if unsafe{WlanOpenHandle(2,None,&mut version,&mut handle)}!=0 {return None;}
    let client=Client(handle);
    let mut xml=ProfileXml(PWSTR::null());
    let mut flags=4u32; // WLAN_PROFILE_GET_PLAINTEXT_KEY
    let mut access=0;
    if unsafe{WlanGetProfile(client.0,&guid,PCWSTR(name.as_ptr()),None,&mut xml.0,Some(&mut flags),Some(&mut access))}!=0 || xml.0.is_null() {return None;}
    let text=unsafe{xml.0.to_hstring()}.ok()?;
    parse_xml(&text,ssid)
}

fn parse_xml(xml:&HSTRING,ssid:&str)->Option<String> {
    let doc=XmlDocument::new().ok()?;
    let settings=XmlLoadSettings::new().ok()?;
    settings.SetProhibitDtd(true).ok()?;
    settings.SetResolveExternals(false).ok()?;
    settings.SetValidateOnParse(false).ok()?;
    doc.LoadXmlWithSettings(xml,&settings).ok()?;
    let read=|xpath:&str|->Option<String> {
        let namespace=HSTRING::from("xmlns:w='http://www.microsoft.com/networking/WLAN/profile/v1'");
        doc.SelectSingleNodeNS(&HSTRING::from(xpath),&windows::Foundation::PropertyValue::CreateString(&namespace).ok()?).ok()?.InnerText().ok().map(|s|s.to_string())
    };
    if read("/w:WLANProfile/w:SSIDConfig/w:SSID/w:name")?.as_str()!=ssid {return None;}
    if !matches!(read("/w:WLANProfile/w:MSM/w:security/w:authEncryption/w:authentication")?.as_str(),"WPA2PSK"|"WPA3SAE") {return None;}
    if read("/w:WLANProfile/w:MSM/w:security/w:sharedKey/w:protected")?!="false" ||
        read("/w:WLANProfile/w:MSM/w:security/w:sharedKey/w:keyType")?!="passPhrase" {return None;}
    read("/w:WLANProfile/w:MSM/w:security/w:sharedKey/w:keyMaterial")
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIXTURE: &str = r#"<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
      <name>Fixture</name><SSIDConfig><SSID><name>Fixture</name></SSID></SSIDConfig>
      <MSM><security><authEncryption><authentication>WPA2PSK</authentication></authEncryption>
      <sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>test&amp;fixture</keyMaterial></sharedKey>
      </security></MSM>
    </WLANProfile>"#;

    #[test]
    fn saved_profile_parser_is_exact_and_fails_closed() {
        assert_eq!(parse_xml(&HSTRING::from(FIXTURE), "Fixture").as_deref(), Some("test&fixture"));
        assert!(parse_xml(&HSTRING::from(FIXTURE), "Different SSID").is_none());
        for (old,new) in [
            ("WPA2PSK","WPA2"),
            ("<protected>false","<protected>true"),
            ("passPhrase","networkKey"),
            ("http://www.microsoft.com/networking/WLAN/profile/v1","urn:wrong"),
        ] {
            assert!(parse_xml(&HSTRING::from(FIXTURE.replace(old,new)), "Fixture").is_none());
        }
        let sae=FIXTURE.replace("WPA2PSK","WPA3SAE");
        assert_eq!(parse_xml(&HSTRING::from(sae),"Fixture").as_deref(),Some("test&fixture"));
        assert!(parse_xml(&HSTRING::from("<malformed>"),"Fixture").is_none());
        assert!(parse_xml(&HSTRING::from(format!("<!DOCTYPE WLANProfile [<!ENTITY x 'fixture'>]>{FIXTURE}")),"Fixture").is_none());
    }
}
