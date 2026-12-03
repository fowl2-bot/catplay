//! First-run configuration. Only non-secret launch choices are persisted.
//! Live startup still uses the same CLI, preflight and logging paths.
use std::{error::Error, path::{Path, PathBuf}};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    adapter: String,
    iface: String,
    ssid: String,
    mfi: String,
    state: String,
    microphone: bool,
    multitouch: bool,
    choose_phone: bool,
    all_paired: bool,
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        let state = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local")).join("CatPlay").join("receiver");
        Self {
            adapter: "default".into(), iface: "WiFi".into(), ssid: String::new(),
            mfi: home.join("catplay-certs").join("mfi").to_string_lossy().into_owned(),
            state: state.to_string_lossy().into_owned(),
            microphone: false, multitouch: false, choose_phone: false, all_paired: false,
        }
    }
}

impl Config {
    fn args(&self) -> Result<Vec<String>, Box<dyn Error>> {
        for (value, label) in [(&self.adapter, "Bluetooth adapter"), (&self.iface, "Network interface"),
            (&self.ssid, "Wi-Fi SSID"), (&self.mfi, "MFi directory"), (&self.state, "State directory")] {
            if value.trim().is_empty() || value.starts_with("--") || value.contains('\0') {
                return Err(format!("{label} is required and must be a valid value").into());
            }
        }
        if self.ssid.len() > 32 { return Err("Wi-Fi SSID exceeds 32 bytes".into()); }
        if !Path::new(&self.mfi).is_absolute() || !Path::new(&self.state).is_absolute() {
            return Err("MFi and state directories must be absolute paths".into());
        }
        let mut args = vec!["--live".into(), self.adapter.clone(), self.iface.clone(), self.ssid.clone(),
            "--local-mfi-dir".into(), self.mfi.clone(), "--state-dir".into(), self.state.clone(),
            "--existing-lan".into(), "--gui-phone-picker".into()];
        if self.microphone { args.push("--microphone".into()); }
        if self.multitouch { args.push("--multitouch".into()); }
        if self.choose_phone { args.push("--choose-phone".into()); }
        if self.all_paired { args.push("--all-paired-peers".into()); }
        super::parse_args(&args)?;
        Ok(args)
    }

    fn load(path: &Path) -> Result<Self, Box<dyn Error>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let v: serde_json::Value = serde_json::from_slice(&bytes)?;
        if v["version"].as_u64() != Some(1) { return Err("Unsupported setup configuration version".into()); }
        let string = |key: &str| -> Result<String, Box<dyn Error>> {
            Ok(v[key].as_str().ok_or_else(|| format!("Invalid setup field: {key}"))?.into())
        };
        let boolean = |key: &str| -> Result<bool, Box<dyn Error>> {
            v[key].as_bool().ok_or_else(|| format!("Invalid setup field: {key}").into())
        };
        Ok(Self { adapter: string("adapter")?, iface: string("iface")?, ssid: string("ssid")?,
            mfi: string("mfi")?, state: string("state")?, microphone: boolean("microphone")?,
            multitouch: boolean("multitouch")?, choose_phone: false, all_paired: false })
    }

    fn save(&self, path: &Path) -> Result<(), Box<dyn Error>> {
        let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1, "adapter": self.adapter, "iface": self.iface, "ssid": self.ssid,
            "mfi": self.mfi, "state": self.state, "microphone": self.microphone,
            "multitouch": self.multitouch,
        }))?;
        bytes.push(b'\n');
        catplay_desktop::settings::atomic_save(path, &bytes)?;
        Ok(())
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::cell::RefCell;
    use windows::{core::PCWSTR, Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::{self as win, DLGTEMPLATE},
    }};

    const ADAPTER: i32 = 100;
    const IFACE: i32 = 101;
    const SSID: i32 = 102;
    const MFI: i32 = 103;
    const STATE: i32 = 104;
    const PASSWORD: i32 = 105;
    const MIC: i32 = 106;
    const MULTI: i32 = 107;
    const CHOOSE: i32 = 108;
    const DETECT: i32 = 109;
    const ALL: i32 = 110;
    const PHONE_LIST: i32 = 111;
    const BROWSE_MFI: i32 = 112;
    const BROWSE_STATE: i32 = 113;
    const START: i32 = 1;
    const CANCEL: i32 = 2;
    const CHILD: u32 = 0x50000000; // WS_CHILD | WS_VISIBLE
    const TAB: u32 = 0x00010000;
    const EDIT: u32 = CHILD | TAB | 0x00800000 | 0x80; // border, auto horizontal scroll
    const CHECK: u32 = CHILD | TAB | 3; // BS_AUTOCHECKBOX
    const BUTTON: u32 = CHILD | TAB;
    const STATIC: u16 = 0x82;
    const EDIT_CLASS: u16 = 0x81;
    const BUTTON_CLASS: u16 = 0x80;

    struct Launch { args: Vec<String>, password: String }
    struct Dialog { config: Config, path: PathBuf, launch: Option<Launch> }
    thread_local! { static CURRENT: RefCell<Option<Dialog>> = const { RefCell::new(None) }; }

    fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }
    fn dword(v: &mut Vec<u16>, x: u32) { v.extend([x as u16, (x >> 16) as u16]); }
    fn control(v: &mut Vec<u16>, id: i32, class: u16, style: u32, rect: [u16;4], text: &str) {
        if v.len() % 2 != 0 { v.push(0); }
        dword(v, style); dword(v, 0); v.extend(rect); v.push(id as u16);
        v.extend([0xffff, class]); v.extend(wide(text)); v.push(0);
    }
    // Standard Win32 DLGTEMPLATE followed by DWORD-aligned DLGITEMTEMPLATE
    // records. Vec<u32> ensures the required base alignment.
    fn template() -> Vec<u32> {
        let mut v = Vec::new();
        dword(&mut v, 0x80c800c0 | 0x0800); // popup, caption, sysmenu, modal frame, set font, center
        dword(&mut v, 0);
        v.extend([0, 0, 0, 365, 265]); // item count filled below
        v.extend([0, 0]); v.extend(wide("CatPlay - Receiver setup"));
        v.push(9); v.extend(wide("Segoe UI"));
        let mut count = 0;
        let mut item = |id, class, style, rect, text| {
            control(&mut v, id, class, style, rect, text); count += 1;
        };
        item(-1, STATIC, CHILD, [10,8,345,16], "Connect your PC and paired iPhone to the same trusted Wi-Fi network.");
        for (i,(id,label)) in [(ADAPTER,"Bluetooth adapter"),(IFACE,"Network interface"),
            (SSID,"Wi-Fi network (SSID)"),(MFI,"MFi credential directory"),
            (STATE,"Receiver state directory"),(PASSWORD,"Wi-Fi password (optional)")].into_iter().enumerate() {
            let y = 30 + 23*i as u16;
            item(-1, STATIC, CHILD, [10,y+3,102,13], label);
            item(id, EDIT_CLASS, EDIT | if id==PASSWORD { 0x20 } else { 0 },
                [116,y,if [IFACE,MFI,STATE].contains(&id) {168} else {239},17], "");
        }
        item(DETECT,BUTTON_CLASS,BUTTON,[288,53,67,17],"Detect Wi-Fi");
        item(BROWSE_MFI,BUTTON_CLASS,BUTTON,[288,99,67,17],"Browse...");
        item(BROWSE_STATE,BUTTON_CLASS,BUTTON,[288,122,67,17],"Browse...");
        item(MIC,BUTTON_CLASS,CHECK | if cfg!(feature="desktop-mic") {0} else {0x08000000},[10,171,165,14],"Enable microphone (calls / Siri)");
        item(MULTI,BUTTON_CLASS,CHECK,[183,171,172,14],"Experimental multitouch");
        item(CHOOSE,BUTTON_CLASS,CHECK,[10,190,345,14],"Choose a different paired phone");
        item(ALL,BUTTON_CLASS,CHECK,[10,207,345,14],"Show all paired devices (if iPhone is not listed)");
        item(-1,STATIC,CHILD,[10,224,345,14],"Leave password blank to use the saved Windows WLAN passphrase.");
        item(START,BUTTON_CLASS,BUTTON|1,[215,246,87,15],"Save and start");
        item(CANCEL,BUTTON_CLASS,BUTTON,[307,246,48,15],"Cancel");
        drop(item);
        v[4] = count;
        if v.len()%2!=0 {v.push(0);}
        v.chunks_exact(2).map(|w| u32::from(w[0]) | (u32::from(w[1])<<16)).collect()
    }

    fn set(h: HWND, id: i32, value: &str) {
        let value = wide(value);
        unsafe { let _ = win::SetDlgItemTextW(h,id,PCWSTR(value.as_ptr())); }
    }
    fn get(h: HWND, id: i32) -> Result<String, Box<dyn Error>> {
        unsafe {
            let child = win::GetDlgItem(h,id)?;
            let len = win::GetWindowTextLengthW(child);
            if !(0..=32767).contains(&len) { return Err("Setup field too long".into()); }
            let mut buf = vec![0u16; len as usize+1];
            let n = win::GetDlgItemTextW(h,id,&mut buf) as usize;
            Ok(String::from_utf16(&buf[..n])?)
        }
    }
    fn checked(h: HWND, id: i32) -> bool {
        unsafe { win::GetDlgItem(h,id).ok().is_some_and(|c|
            win::SendMessageW(c,0x00f0,WPARAM(0),LPARAM(0)).0==1) }
    }
    fn check(h: HWND,id:i32,on:bool) {
        unsafe { if let Ok(c)=win::GetDlgItem(h,id) { win::SendMessageW(c,0x00f1,WPARAM(on as usize),LPARAM(0)); } }
    }
    fn alert(h: HWND, msg: &str) {
        let msg=wide(msg); let caption=wide("CatPlay setup");
        unsafe { win::MessageBoxW(h,PCWSTR(msg.as_ptr()),PCWSTR(caption.as_ptr()),win::MB_OK|win::MB_ICONWARNING); }
    }
    fn collect(h: HWND, path: &Path) -> Result<Launch, Box<dyn Error>> {
        let c=Config{adapter:get(h,ADAPTER)?,iface:get(h,IFACE)?,ssid:get(h,SSID)?,
            mfi:get(h,MFI)?,state:get(h,STATE)?,microphone:checked(h,MIC),
            multitouch:checked(h,MULTI),choose_phone:checked(h,CHOOSE),all_paired:checked(h,ALL)};
        let args=c.args()?;
        let password=super::super::wlan_profile::password(&c.iface,&c.ssid,get(h,PASSWORD)?)?;
        let signer=super::super::open_signer(&super::super::Signer::LocalDir(PathBuf::from(&c.mfi)))?;
        if signer.read_certificate()?.is_empty() { return Err("MFi backend returned empty certificate".into()); }
        super::super::lan::snapshot(&c.iface,&c.ssid)?;
        c.save(path)?;
        Ok(Launch{args,password})
    }
    fn detect(h: HWND) -> Result<(),Box<dyn Error>> {
        use windows::Networking::Connectivity::{NetworkInformation,NetworkConnectivityLevel};
        let mut connected=Vec::new();
        for p in NetworkInformation::GetConnectionProfiles()? {
            if !p.IsWlanConnectionProfile().unwrap_or(false) || p.GetNetworkConnectivityLevel()?==NetworkConnectivityLevel::None {continue;}
            let ssid=p.WlanConnectionProfileDetails()?.GetConnectedSsid()?.to_string();
            let id=format!("{:?}",p.NetworkAdapter()?.NetworkAdapterId()?);
            let plain=id.trim_matches(['{','}']);
            let mut candidates=vec![get(h,IFACE)?,id.clone(),format!("{{{}}}",plain.to_uppercase()),format!("{{{}}}",plain.to_lowercase()),plain.to_owned()];
            candidates.dedup();
            if let Some(iface)=candidates.into_iter().find(|i|super::super::lan::snapshot(i,&ssid).is_ok()) {
                connected.push((iface,ssid));
            }
        }
        if connected.len()!=1 {return Err("Could not identify exactly one usable connected WLAN. Enter its interface and SSID manually.".into());}
        if let Some((iface,ssid))=connected.pop() {set(h,IFACE,&iface);set(h,SSID,&ssid);}
        Ok(())
    }
    fn browse(h:HWND, field:i32)->Result<(),Box<dyn Error>> {
        use windows::Win32::{System::Com::{CoInitializeEx,CoUninitialize,CoCreateInstance,CoTaskMemFree,COINIT_APARTMENTTHREADED,CLSCTX_INPROC_SERVER},
            UI::Shell::{IFileOpenDialog,FileOpenDialog,FOS_PICKFOLDERS,FOS_FORCEFILESYSTEM,SIGDN_FILESYSPATH}};
        struct Apartment;
        impl Drop for Apartment {fn drop(&mut self){unsafe{CoUninitialize();}}}
        unsafe {
            CoInitializeEx(None,COINIT_APARTMENTTHREADED).ok()?;
            let _apartment=Apartment;
            let dialog:IFileOpenDialog=CoCreateInstance(&FileOpenDialog,None,CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()?|FOS_PICKFOLDERS|FOS_FORCEFILESYSTEM)?;
            if let Err(e)=dialog.Show(h) {
                if e.code().0==0x800704c7u32 as i32 {return Ok(());}
                return Err(e.into());
            }
            let path=dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let result=path.to_string();
            CoTaskMemFree(Some(path.0.cast()));
            set(h,field,&result?);
        }
        Ok(())
    }
    unsafe extern "system" fn proc(h: HWND,msg:u32,w:WPARAM,_l:LPARAM)->isize {
        match msg {
            win::WM_INITDIALOG => {
                CURRENT.with(|cell| if let Some(d)=cell.borrow().as_ref() {
                    let c=&d.config;
                    for (id,value) in [(ADAPTER,&c.adapter),(IFACE,&c.iface),(SSID,&c.ssid),(MFI,&c.mfi),(STATE,&c.state)] {set(h,id,value);}
                    check(h,MIC,c.microphone && cfg!(feature="desktop-mic"));
                    check(h,MULTI,c.multitouch);
                    if !cfg!(feature="desktop-mic") {set(h,MIC,"Microphone unavailable in this build");}
                });
                1
            }
            win::WM_COMMAND if w.0 >> 16 == 0 => match (w.0 & 0xffff) as i32 {
                START => {
                    let path=CURRENT.with(|cell| cell.borrow().as_ref().map(|d| d.path.clone()));
                    if let Some(path)=path {
                        match collect(h,&path) {
                            Ok(launch) => {
                                set(h,PASSWORD,"");
                                CURRENT.with(|cell| if let Some(d)=cell.borrow_mut().as_mut() {d.launch=Some(launch);});
                                unsafe {let _=win::EndDialog(h,1);}
                            },
                            Err(e)=>alert(h,&e.to_string()),
                        }
                    }
                    1
                }
                CANCEL => { unsafe {let _=win::EndDialog(h,0);} 1 }
                DETECT => {if let Err(e)=detect(h){alert(h,&e.to_string());} 1}
                BROWSE_MFI|BROWSE_STATE => {
                    let field=if (w.0&0xffff) as i32==BROWSE_MFI {MFI} else {STATE};
                    if let Err(e)=browse(h,field){alert(h,&e.to_string());}
                    1
                }
                _=>0,
            },
            win::WM_CLOSE => {unsafe {let _=win::EndDialog(h,0);} 1}
            _=>0,
        }
    }
    // The chooser only sees sanitized display names and returns an index.
    // The caller owns the enumerated identities and re-verifies the selected
    // peer before saving it. No device is preselected.
    thread_local! { static PHONE_NAMES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) }; }
    unsafe extern "system" fn phone_proc(h: HWND,msg:u32,w:WPARAM,_:LPARAM)->isize {
        match msg {
            win::WM_INITDIALOG => {
                let populated=if let Ok(list)=unsafe{win::GetDlgItem(h,PHONE_LIST)} {
                    PHONE_NAMES.with(|names| names.borrow().iter().enumerate().all(|(index,name)| {
                        let text=wide(&format!("{}. {}",index+1,name));
                        unsafe{win::SendMessageW(list,0x0180,WPARAM(0),LPARAM(text.as_ptr() as isize)).0==index as isize}
                    }))
                } else {false};
                if !populated {
                    alert(h,"Could not populate the phone list. No device was selected.");
                    unsafe{let _=win::EndDialog(h,0);}
                }
                1
            }
            win::WM_COMMAND if w.0 >> 16 == 0 => match (w.0 & 0xffff) as i32 {
                START => {
                    if let Ok(list)=unsafe{win::GetDlgItem(h,PHONE_LIST)} {
                        let index=unsafe{win::SendMessageW(list,0x0188,WPARAM(0),LPARAM(0)).0};
                        if index>=0 {unsafe{let _=win::EndDialog(h,index+1);}}
                        else {alert(h,"Select the iPhone explicitly before continuing.");}
                    }
                    1
                },
                CANCEL => {unsafe{let _=win::EndDialog(h,0);} 1},
                _=>0,
            },
            win::WM_CLOSE => {unsafe{let _=win::EndDialog(h,0);} 1}
            _=>0,
        }
    }
    pub(super) fn choose_phone(names:&[String])->Result<Option<usize>,Box<dyn Error>> {
        let mut v=Vec::new();
        dword(&mut v,0x80c808c0);dword(&mut v,0);
        v.extend([4,0,0,280,160,0,0]);v.extend(wide("CatPlay - Select paired iPhone"));
        v.push(9);v.extend(wide("Segoe UI"));
        control(&mut v,-1,STATIC,CHILD,[10,8,260,22],"Select the paired iPhone. Only this device receives the Wi-Fi configuration.");
        control(&mut v,PHONE_LIST,0x83,CHILD|TAB|0x00800000|0x00200000|1,[10,32,260,99],"");
        control(&mut v,START,BUTTON_CLASS,BUTTON|1,[155,139,62,15],"Connect");
        control(&mut v,CANCEL,BUTTON_CLASS,BUTTON,[222,139,48,15],"Cancel");
        if v.len()%2!=0{v.push(0);}
        let t:Vec<u32>=v.chunks_exact(2).map(|w|u32::from(w[0])|(u32::from(w[1])<<16)).collect();
        PHONE_NAMES.with(|n|*n.borrow_mut()=names.to_vec());
        let result=unsafe{win::DialogBoxIndirectParamW(windows::Win32::Foundation::HINSTANCE::default(),
            t.as_ptr().cast::<DLGTEMPLATE>(),HWND::default(),Some(phone_proc),LPARAM(0))};
        PHONE_NAMES.with(|n|n.borrow_mut().clear());
        if result<0{return Err(std::io::Error::last_os_error().into());}
        if result==0{return Ok(None);}
        let index=(result-1) as usize;
        if index>=names.len(){return Err("Invalid phone selection".into());}
        Ok(Some(index))
    }
    pub(super) fn run()->Result<(),Box<dyn Error>> {
        let path=catplay_desktop::settings::default_config_dir().ok_or("Cannot locate user config directory")?.join("windows-setup.json");
        let config=match Config::load(&path) {
            Ok(config)=>config,
            Err(e)=>{
                alert(HWND::default(),&format!("Could not load saved setup: {e}. The default values will be shown. Save and start replaces the saved setup."));
                Config::default()
            }
        };
        CURRENT.with(|cell| *cell.borrow_mut()=Some(Dialog{config,path,launch:None}));
        let t=template();
        let result=unsafe {win::DialogBoxIndirectParamW(
            windows::Win32::Foundation::HINSTANCE::default(),
            t.as_ptr().cast::<DLGTEMPLATE>(),HWND::default(),Some(proc),LPARAM(0))};
        let launch=CURRENT.with(|cell|cell.borrow_mut().take().and_then(|d|d.launch));
        if result == -1 { return Err(std::io::Error::last_os_error().into()); }
        if let Some(launch)=launch {
            // No password in argv or persisted JSON. The existing live log
            // supervisor inherits this exact environment and redacts it.
            let status=std::process::Command::new(std::env::current_exe()?)
                .args(launch.args).env("CATPLAY_LAN_WIFI_PASSWORD",launch.password).status()?;
            if !status.success() {alert(HWND::default(),&format!("Receiver exited with {status}. See the console or receiver diagnostic logs.")); return Err(format!("Receiver exited with {status}").into());}
        }
        Ok(())
    }
}

#[cfg(windows)]
pub fn run() -> Result<(), Box<dyn Error>> { native::run() }

#[cfg(windows)]
pub fn choose_phone(names:&[String])->Result<Option<usize>,Box<dyn Error>> {native::choose_phone(names)}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_roundtrip_excludes_one_shot_choices_and_secrets() {
        let dir=std::env::temp_dir().join(format!("catplay-setup-{}",std::process::id()));
        let path=dir.join("setup.json");
        let mut c=Config::default(); c.ssid="Fixture Wi-Fi".into(); c.choose_phone=true;
        c.save(&path).unwrap();
        let text=std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("password")); assert!(!text.contains("choose_phone")); assert!(!text.contains("all_paired"));
        c.choose_phone=false; assert_eq!(Config::load(&path).unwrap(),c);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn config_builds_existing_lan_args_without_secrets() {
        let mut c=Config::default();
        c.ssid="Test network".into();
        let root=std::env::temp_dir(); c.state=root.join("state").to_string_lossy().into_owned();
        c.mfi=root.join("mfi folder").to_string_lossy().into_owned();
        c.multitouch=true; c.choose_phone=true;
        let args=c.args().unwrap();
        assert!(args.iter().any(|a|a=="--existing-lan"));
        assert!(args.iter().any(|a|a=="--multitouch"));
        assert!(args.iter().any(|a|a=="--choose-phone"));
        assert!(args.iter().any(|a|a=="--gui-phone-picker"));
        c.ssid="".into(); assert!(c.args().is_err());
    }
}
