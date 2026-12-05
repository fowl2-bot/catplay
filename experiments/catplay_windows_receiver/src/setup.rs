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
    phone_profile: Option<String>,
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
            phone_profile: None,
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
        if let Some(ref profile) = self.phone_profile {
            let validated = crate::phone_profiles::validate_profile_name(profile)?;
            if !self.choose_phone && !self.all_paired {
                args.push("--phone".into());
                args.push(validated);
            }
        }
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
        let phone_profile = match v.get("phone_profile") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                let raw = value.as_str().ok_or("Invalid setup field: phone_profile")?;
                Some(crate::phone_profiles::validate_profile_name(raw)?)
            }
        };
        Ok(Self { adapter: string("adapter")?, iface: string("iface")?, ssid: string("ssid")?,
            mfi: string("mfi")?, state: string("state")?, phone_profile,
            microphone: boolean("microphone")?, multitouch: boolean("multitouch")?,
            choose_phone: false, all_paired: false })
    }

    fn save(&self, path: &Path) -> Result<(), Box<dyn Error>> {
        let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1, "adapter": self.adapter, "iface": self.iface, "ssid": self.ssid,
            "mfi": self.mfi, "state": self.state, "phone_profile": self.phone_profile,
            "microphone": self.microphone, "multitouch": self.multitouch,
        }))?;
        bytes.push(b'\n');
        catplay_desktop::settings::atomic_save(path, &bytes)?;
        Ok(())
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::{cell::{Cell, RefCell}, io::{Read, Write}, process::{Child, ChildStdin, Command, Stdio},
        sync::{Arc,Mutex,mpsc,atomic::{AtomicBool,Ordering}}, time::{Duration,Instant}};
    use crate::{control::{self,Phase}, tray};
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
    const STOP: i32 = 114;
    const RECONNECT: i32 = 115;
    const STATUS: i32 = 116;
    const LOGS: i32 = 117;
    const LOG_TEXT: i32 = 118;
    const LOG_LEVEL: i32 = 119;
    const LOG_REFRESH: i32 = 120;
    const LOG_FOLDER: i32 = 121;
    const LOG_EXPORT: i32 = 122;
    const HIDE: i32 = 123;
    const LOGIN: i32 = 124;
    const SHOW: i32 = 125;
    const READINESS: i32 = 126;
    const PHONE_PROFILE: i32 = 127;
    const PICK_PROFILE: i32 = 128;
    const FORGET_PHONE: i32 = 129;
    static TASKBAR_CREATED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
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

    enum Preflight {
        Check,
        Start(String),
    }

    enum Prepared {
        Checked(String),
        Launch(Config, Launch),
    }
    struct Running {
        child: Child, input: Option<ChildStdin>, phase: Arc<Mutex<Phase>>,
        stopping: Option<Instant>,
        show_control: Arc<AtomicBool>,
    }
    impl Running {
        fn spawn(launch: Launch)->Result<Self,Box<dyn Error>> {
            let mut child=Command::new(std::env::current_exe()?)
                .args(launch.args)
                .env("CATPLAY_LAN_WIFI_PASSWORD",launch.password)
                .env(control::ENABLED,"1")
                .env_remove("CATPLAY_NATIVE_LOG_CHILD")
                .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
            let input=child.stdin.take();
            let mut output=child.stdout.take().ok_or("Missing receiver output pipe")?;
            let phase=Arc::new(Mutex::new(Phase::Starting));
            let observed=phase.clone();
            let show_control=Arc::new(AtomicBool::new(false));
            let show=show_control.clone();
            // Drain the log supervisor's redacted output continuously.
            // Only fixed status tokens reach the control UI.
            std::thread::spawn(move|| {
                let mut buf=[0u8;4096];
                let mut line=Vec::with_capacity(128);
                let mut oversized=false;
                loop {
                    let n=match output.read(&mut buf){Ok(0)|Err(_)=>break,Ok(n)=>n};
                    for &b in &buf[..n] {
                        if b==b'\n' {
                            if !oversized {
                                if line.strip_suffix(b"\r").unwrap_or(&line)==b"RECEIVER_CONTROL=show" {
                                    show.store(true,Ordering::Release);
                                }
                                if let Ok(mut state)=observed.lock() {
                                    *state=control::phase(&line,*state);
                                }
                            }
                            line.clear();oversized=false;
                        } else if line.len()<128 && !oversized {line.push(b);}
                        else {oversized=true;}
                    }
                }
            });
            Ok(Self{child,input,phase,stopping:None,show_control})
        }
        fn stop(&mut self) {
            if self.stopping.is_none() {
                // EOF is the shutdown request; no blocking write on UI thread.
                self.input.take();
                self.stopping=Some(Instant::now());
            }
        }
        fn reconnect(&mut self)->std::io::Result<()> {
            let input=self.input.as_mut().ok_or_else(||std::io::Error::other("Receiver is stopping"))?;
            input.write_all(b"R")?;
            if let Ok(mut phase) = self.phase.lock() {
                if *phase != Phase::WaitingTrustedLan { *phase = Phase::Starting; }
            }
            Ok(())
        }
    }
    struct Dialog {
        config: Config, path: PathBuf, running: Option<Running>, closing: bool,
        preparing: Option<mpsc::Receiver<Result<Prepared,String>>>,
        cancel_prepare:bool,
        tray_status: Option<&'static str>,
    }
    thread_local! {
        static CURRENT: RefCell<Option<Dialog>> = const { RefCell::new(None) };
        static NESTED_MODAL: Cell<bool> = const { Cell::new(false) };
    }

    struct ModalGuard(bool);
    impl ModalGuard {
        fn enter(active: bool) -> Self {
            if active {
                NESTED_MODAL.with(|m| m.set(true));
            }
            Self(active)
        }
    }
    impl Drop for ModalGuard {
        fn drop(&mut self) {
            if self.0 {
                NESTED_MODAL.with(|m| m.set(false));
            }
        }
    }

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
        v.extend([0, 0, 0, 365, 358]); // item count filled below
        v.extend([0, 0]); v.extend(wide("CatPlay - Receiver control"));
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
        item(-1,STATIC,CHILD,[10,171,102,13],"Phone profile (optional)");
        item(PHONE_PROFILE,EDIT_CLASS,EDIT,[116,168,168,17],"");
        item(PICK_PROFILE,BUTTON_CLASS,BUTTON,[288,168,67,17],"Saved...");
        item(MIC,BUTTON_CLASS,CHECK | if cfg!(feature="desktop-mic") {0} else {0x08000000},[10,194,165,14],"Enable microphone (calls / Siri)");
        item(MULTI,BUTTON_CLASS,CHECK,[183,194,172,14],"Experimental multitouch");
        item(CHOOSE,BUTTON_CLASS,CHECK,[10,213,345,14],"Choose a different paired phone");
        item(ALL,BUTTON_CLASS,CHECK,[10,230,345,14],"Show all paired devices (if iPhone is not listed)");
        item(-1,STATIC,CHILD,[10,247,345,14],"Leave password blank to use the saved Windows WLAN passphrase.");
        item(STATUS,STATIC,CHILD,[10,265,345,17],"Stopped. Ready to configure.");
        item(START,BUTTON_CLASS,BUTTON|1,[10,292,85,15],"Save and start");
        item(STOP,BUTTON_CLASS,BUTTON|0x08000000,[100,292,65,15],"Stop");
        item(RECONNECT,BUTTON_CLASS,BUTTON|0x08000000,[170,292,80,15],"Reconnect");
        item(LOGS,BUTTON_CLASS,BUTTON,[254,292,49,15],"Logs");
        item(CANCEL,BUTTON_CLASS,BUTTON,[307,292,48,15],"Quit");
        item(HIDE,BUTTON_CLASS,BUTTON,[10,313,91,15],"Hide to tray");
        item(LOGIN,BUTTON_CLASS,CHECK,[110,313,245,15],"Open CatPlay at Windows login");
        item(READINESS,BUTTON_CLASS,BUTTON,[10,333,105,15],"Check readiness");
        item(FORGET_PHONE,BUTTON_CLASS,BUTTON,[121,333,95,15],"Forget phone");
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
    fn state_paths_from_field(
        h: HWND,
    ) -> Result<catplay_carplay_rx_gadget::WirelessIdentityPaths, Box<dyn Error>> {
        let state = get(h, STATE)?;
        let trimmed = state.trim();
        if trimmed.is_empty() || trimmed.starts_with("--") || trimmed.contains('\0') {
            return Err("Receiver state directory is required".into());
        }
        let path = PathBuf::from(trimmed);
        if !path.is_absolute() {
            return Err("Receiver state directory must be an absolute path".into());
        }
        Ok(catplay_carplay_rx_gadget::WirelessIdentityPaths::new(path))
    }

    fn collect(h: HWND) -> Result<Config, Box<dyn Error>> {
        let choose_phone = checked(h, CHOOSE);
        let all_paired = checked(h, ALL);
        let raw_profile = get(h, PHONE_PROFILE)?;
        let phone_profile = if choose_phone || all_paired || raw_profile.trim().is_empty() {
            None
        } else {
            Some(crate::phone_profiles::validate_profile_name(&raw_profile)?)
        };
        Ok(Config {
            adapter: get(h, ADAPTER)?,
            iface: get(h, IFACE)?,
            ssid: get(h, SSID)?,
            mfi: get(h, MFI)?,
            state: get(h, STATE)?,
            phone_profile,
            microphone: checked(h, MIC),
            multitouch: checked(h, MULTI),
            choose_phone,
            all_paired,
        })
    }

    fn readiness_report(c: &Config) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push("Readiness checks (non-invasive; no radio/network changes, no microphone capture, no port reservation):".into());

        // WLAN/signer/phone are validated by prepare() before this report is built.
        lines.push("WLAN: OK (selected interface/SSID snapshot read).".into());
        lines.push("Local signer: OK (MFi credentials readable).".into());

        // Audio output endpoint (enumeration only; no stream opened, no mic capture).
        #[cfg(windows)]
        {
            use windows::Win32::Media::Audio::{eConsole, eRender, DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator};
            use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
            let audio = (|| -> Result<String, String> {
                unsafe {
                    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| format!("unknown (audio endpoint enumeration unavailable: {e})"))?;
                    let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                        .map_err(|e| format!("unknown (audio output enumeration failed: {e})"))?;
                    let count = collection.GetCount()
                        .map_err(|e| format!("unknown (audio output count failed: {e})"))?;
                    let default = enumerator.GetDefaultAudioEndpoint(eRender, eConsole);
                    match (count, default) {
                        (0, _) => Err("unavailable (no active audio output endpoint)".into()),
                        (n, Ok(_)) => Ok(format!("OK ({n} active output endpoint(s); default endpoint present)")),
                        (n, Err(e)) => Ok(format!("warning ({n} active output endpoint(s); default endpoint unavailable: {e})")),
                    }
                }
            })();
            match audio {
                Ok(msg) => lines.push(format!("Audio output: {msg}")),
                Err(msg) if msg.starts_with("unavailable") => lines.push(format!("Audio output: FAIL - {msg}")),
                Err(msg) => lines.push(format!("Audio output: {msg}")),
            }
        }
        #[cfg(not(windows))]
        {
            lines.push("Audio output: unknown (non-Windows build)".into());
        }

        // Video backend: report compiled/runtime probe without creating a swapchain/window.
        #[cfg(windows)]
        {
            lines.push("Video backend: D3D11-capable Windows build expected; runtime adapter/D3D11 device not probed (non-invasive check does not create graphics device).".into());
        }
        #[cfg(not(windows))]
        {
            lines.push("Video backend: unknown (non-Windows build)".into());
        }

        // Listener/port requirements: cannot probe without reserving ports.
        lines.push("Listener ports: unknown (not probed; readiness avoids port reservation/listener startup).".into());
        lines.push(format!("State directory: {}", c.state));
        lines.push("No radio/network changes were made and no microphone was captured.".into());
        lines
    }

    fn prepare(c: Config, operation: Preflight) -> Result<Prepared, Box<dyn Error>> {
        use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,COINIT_MULTITHREADED};
        struct Apartment;
        impl Drop for Apartment{fn drop(&mut self){unsafe{CoUninitialize();}}}
        unsafe{CoInitializeEx(None,COINIT_MULTITHREADED).ok()?;}
        let _apartment=Apartment;
        let args = c.args()?;
        crate::lan::snapshot(&c.iface, &c.ssid)?;
        let signer = crate::open_signer(&crate::Signer::LocalDir(PathBuf::from(&c.mfi)))
            .map_err(|_| "Cannot open local MFi credentials. Check the selected directory and read permissions.")?;
        if signer.read_certificate().map_err(|_| "Cannot read the local MFi certificate. Check the credential files.")?.is_empty() {
            return Err("The local MFi certificate is empty. Select a valid credential directory.".into());
        }
        let Preflight::Start(manual) = operation else {
            let mut report = readiness_report(&c);
            if let Some(ref profile_name) = c.phone_profile {
                if !c.choose_phone && !c.all_paired {
                    let paths = catplay_carplay_rx_gadget::WirelessIdentityPaths::new(c.state.as_str());
                    crate::lan::check_profile_ready(&paths, profile_name)?;
                    report.insert(3, format!("Paired phone profile: OK ({profile_name})"));
                    return Ok(Prepared::Checked(report.join("\n")));
                }
            }
            if !crate::lan::has_paired_phone_candidate(c.all_paired)
                .map_err(|_| "Cannot query paired devices. Check Bluetooth availability and Windows permissions.")?
            {
                return Err("No paired phone candidate. Pair the iPhone in Windows, then retry readiness.".into());
            }
            report.insert(3, "Paired phone candidate: OK (at least one candidate available)".into());
            return Ok(Prepared::Checked(report.join("\n")));
        };
        let password = crate::wlan_profile::password(&c.iface, &c.ssid, manual)?;
        Ok(Prepared::Launch(c, Launch { args, password }))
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
    fn enable(h:HWND,id:i32,enabled:bool) {
        if let Ok(child)=unsafe{win::GetDlgItem(h,id)} {
            unsafe { let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(child, enabled); }
        }
    }
    fn controls(h:HWND,running:bool,stopping:bool) {
        for id in [ADAPTER,IFACE,SSID,MFI,STATE,PASSWORD,PHONE_PROFILE,PICK_PROFILE,FORGET_PHONE,MULTI,CHOOSE,ALL,DETECT,BROWSE_MFI,BROWSE_STATE,START,READINESS] {
            enable(h,id,!running);
        }
        enable(h,MIC,!running&&cfg!(feature="desktop-mic"));
        enable(h,STOP,running&&!stopping);
        enable(h,RECONNECT,running&&!stopping);
    }
    fn stop(h:HWND,close:bool) {
        let running=CURRENT.with(|cell| {
            let mut cell=cell.borrow_mut();
            if let Some(d)=cell.as_mut() {
                // Cancelling preparation discards its result before any save or spawn.
                if d.preparing.is_some(){
                    if close {d.preparing.take();return false;}
                    d.cancel_prepare=true;
                    return true;
                }
                d.closing|=close;
                if let Some(r)=d.running.as_mut(){r.stop();return true;}
            }
            false
        });
        if running {
            controls(h,true,true);
            let preparing=CURRENT.with(|cell|cell.borrow().as_ref().is_some_and(|d|d.preparing.is_some()));
            set(h,STATUS,if preparing {"Cancelling validation..."}else{"Stopping receiver..."});
        }
        else if close {unsafe{let _=win::EndDialog(h,0);}}
        else {controls(h,false,false);set(h,STATUS,"Start cancelled.");}
    }
    fn start(h: HWND) {
        match get(h, PASSWORD) {
            Ok(password) => begin_preflight(h, Preflight::Start(password)),
            Err(e) => alert(h, &e.to_string()),
        }
    }

    fn begin_preflight(h: HWND, operation: Preflight) {
        let available=CURRENT.with(|cell|cell.borrow().as_ref().is_some_and(|d|d.running.is_none()&&d.preparing.is_none()&&!d.closing));
        if !available{return;}
        let checking = matches!(operation, Preflight::Check);
        match collect(h) {
            Ok(config)=>{
                let (tx,rx)=mpsc::sync_channel(1);
                match std::thread::Builder::new().name("catplay-setup-validation".into()).spawn(move||{
                    let _=tx.send(prepare(config,operation).map_err(|e|e.to_string()));
                }) {
                    Ok(_)=>{
                        if !checking { set(h,PASSWORD,""); }
                        CURRENT.with(|cell|if let Some(d)=cell.borrow_mut().as_mut(){d.preparing=Some(rx);d.cancel_prepare=false;});
                        controls(h,true,true);
                        enable(h,STOP,true);
                        receiver_status(h, if checking { "Checking WLAN, signer and paired devices..." } else { "Validating network and credentials..." });
                    }
                    Err(e)=>alert(h,&format!("Cannot start validation: {e}")),
                }
            },
            Err(e)=>alert(h,&e.to_string()),
        }
    }
    fn tick(h:HWND) {
        enum Action {None,Status(&'static str),Exited(bool,bool),Failed(bool),Cancelled,Prepared(Result<Prepared,String>,PathBuf)}
        let action=CURRENT.with(|cell|{
            let mut cell=cell.borrow_mut();
            let Some(d)=cell.as_mut() else{return Action::None};
            if let Some(rx)=d.preparing.as_ref(){
                let result=match rx.try_recv(){
                    Ok(result)=>result,
                    Err(mpsc::TryRecvError::Empty)=>return Action::None,
                    Err(mpsc::TryRecvError::Disconnected)=>Err("Setup validation ended unexpectedly".into()),
                };
                d.preparing=None;
                if d.cancel_prepare {return Action::Cancelled;}
                return Action::Prepared(result,d.path.clone());
            }
            let Some(r)=d.running.as_mut() else{return Action::None};
            match r.child.try_wait() {
                Ok(Some(status))=>{d.running=None;Action::Exited(status.success(),d.closing)},
                Ok(None)=>{
                    if let Some(at)=r.stopping {
                        Action::Status(if at.elapsed()>Duration::from_secs(10) {
                            "Still stopping. Restart disabled until receiver exits."
                        }else{"Stopping receiver..."})
                    }else {
                        Action::Status(r.phase.lock().map(|p|p.label()).unwrap_or("Receiver running; status unavailable"))
                    }
                },
                Err(_)=>{r.stop();Action::Failed(d.closing)},
            }
        });
        let show=CURRENT.with(|cell|cell.borrow().as_ref().and_then(|d|d.running.as_ref()).is_some_and(|r|r.show_control.swap(false,Ordering::AcqRel)));
        if show {
            tray::show(h);
        }
        match action {
            Action::None=>{},
            Action::Cancelled=>{controls(h,false,false);receiver_status(h,"Setup check cancelled.");},
            Action::Status(msg)=>receiver_status(h, msg),
            Action::Prepared(Ok(Prepared::Checked(report)), _) => {
                controls(h, false, false);
                receiver_status(h, "Readiness checks completed (see details).");
                alert(h, &report);
            }
            Action::Prepared(result,path)=>{
                let result=result.map_err(|e|->Box<dyn Error>{e.into()}).and_then(|prepared| {
                    let Prepared::Launch(config, launch) = prepared else { unreachable!() };
                    // Save only on the UI's accepted completion, never on a cancelled preflight.
                    config.save(&path)?;
                    Ok((config, Running::spawn(launch)?))
                });
                match result {
                    Ok((config, running))=>{
                        check(h,CHOOSE,false);check(h,ALL,false);
                        if config.phone_profile.is_none() {
                            set(h, PHONE_PROFILE, "");
                        }
                        CURRENT.with(|cell|if let Some(d)=cell.borrow_mut().as_mut(){
                            d.config = config;
                            d.running=Some(running);
                        });
                        controls(h,true,false);receiver_status(h,"Starting receiver...");
                    },
                    Err(e)=>{controls(h,false,false);receiver_status(h,"Setup check failed. Correct the setup and retry.");alert(h,&e.to_string());},
                }
            }
            Action::Exited(success,close)=>{
                if close {unsafe{let _=win::EndDialog(h,0);}}
                else {
                    controls(h,false,false);
                    receiver_status(h, if success {"Stopped. Ready to start."}else{"Receiver exited with an error. Check diagnostic logs, then retry."});
                }
            },
            Action::Failed(close)=>{
                controls(h,true,true);
                set(h,STATUS,"Cannot query receiver; stop requested. Restart disabled.");
                if close {
                    alert(h,"Cannot confirm receiver exit. The stop pipe is closed; verify the old receiver has exited before launching again.");
                    unsafe{let _=win::EndDialog(h,0);}
                }
            },
        }
    }
    fn receiver_status(h: HWND, status: &'static str) {
        let changed = CURRENT.with(|cell| cell.borrow_mut().as_mut().is_some_and(|dialog| {
            dialog.tray_status.replace(status) != Some(status)
        }));
        set(h, STATUS, status);
        if changed {
            tray::status(h, status);
        }
    }

    fn tray_command(h: HWND, command: u32) {
        use windows::core::w;
        if LOG_VIEWER.with(|cell| cell.borrow().is_some()) || NESTED_MODAL.with(|m| m.get()) {
            return;
        }
        if command == win::WM_LBUTTONUP || command == win::WM_LBUTTONDBLCLK {
            tray::show(h);
        } else if command == win::WM_RBUTTONUP {
            let (can_start, can_stop) = CURRENT.with(|cell| {
                cell.borrow().as_ref().map_or((false, false), |d| (
                    d.running.is_none() && d.preparing.is_none() && !d.closing,
                    d.running.as_ref().is_some_and(|r| r.stopping.is_none())
                        || d.preparing.is_some() && !d.cancel_prepare,
                ))
            });
            match tray::menu(h, &[
                (SHOW, true, w!("Show receiver setup")),
                (START, can_start, w!("Start receiver")),
                (STOP, can_stop, w!("Stop receiver")),
                (CANCEL, true, w!("Quit CatPlay")),
            ]) {
                Ok(SHOW) => tray::show(h),
                Ok(START) => { tray::show(h); start(h); }
                Ok(STOP) => stop(h, false),
                Ok(CANCEL) => stop(h, true),
                _ => {}
            }
        }
    }

    fn install_tray(h: HWND) {
        let installed = tray::install(h);
        enable(h, HIDE, installed);
        if installed {
            let status = CURRENT.with(|cell| cell.borrow().as_ref().and_then(|d| d.tray_status));
            if let Some(status) = status { tray::status(h, status); }
        } else {
            tray::show(h);
        }
    }

    unsafe extern "system" fn proc(h: HWND,msg:u32,w:WPARAM,l:LPARAM)->isize {
        match msg {
            win::WM_INITDIALOG => {
                CURRENT.with(|cell| if let Some(d)=cell.borrow().as_ref() {
                    let c=&d.config;
                    for (id,value) in [(ADAPTER,&c.adapter),(IFACE,&c.iface),(SSID,&c.ssid),(MFI,&c.mfi),(STATE,&c.state)] {set(h,id,value);}
                    set(h, PHONE_PROFILE, c.phone_profile.as_deref().unwrap_or(""));
                    check(h,MIC,c.microphone && cfg!(feature="desktop-mic"));
                    check(h,MULTI,c.multitouch);
                    if !cfg!(feature="desktop-mic") {set(h,MIC,"Microphone unavailable in this build");}
                });
                install_tray(h);
                match tray::login_enabled() {
                    Ok(enabled) => check(h, LOGIN, enabled),
                    Err(_) => enable(h, LOGIN, false),
                }
                if unsafe{win::SetTimer(h,1,250,None)}==0 {
                    alert(h,"Could not create receiver status timer.");
                    unsafe{let _=win::EndDialog(h,0);}
                }
                1
            }
            msg if TASKBAR_CREATED.get().is_some_and(|&registered| registered != 0 && msg == registered) => {
                install_tray(h);
                1
            }
            tray::MESSAGE => { tray_command(h, l.0 as u32); 1 }
            win::WM_TIMER=>{tick(h);1}
            win::WM_COMMAND if w.0 >> 16 == 0 => match (w.0 & 0xffff) as i32 {
                START => {start(h);1}
                READINESS => {begin_preflight(h, Preflight::Check);1}
                HIDE => { unsafe { let _ = win::ShowWindow(h, win::SW_HIDE); } 1 }
                LOGIN => {
                    let enabled = checked(h, LOGIN);
                    if let Err(e) = tray::set_login_enabled(enabled) {
                        check(h, LOGIN, tray::login_enabled().unwrap_or(false));
                        alert(h, &format!("Could not update login startup: {e}"));
                    }
                    1
                }
                CANCEL => {stop(h,true);1}
                STOP => {stop(h,false);1}
                RECONNECT => {
                    let result=CURRENT.with(|cell|cell.borrow_mut().as_mut().and_then(|d|d.running.as_mut()).map(|r|r.reconnect()));
                    if let Some(Err(e))=result{alert(h,&format!("Reconnect request failed: {e}"));}
                    1
                }
                LOGS => {
                    if CURRENT.with(|cell| cell.borrow().as_ref().is_none_or(|d| d.closing)) {
                        return 1;
                    }
                    let state = CURRENT.with(|cell| {
                        let dialog = cell.borrow();
                        dialog.as_ref().filter(|d| d.running.is_some()).map(|d| d.config.state.clone())
                    });
                    let result = state.map_or_else(|| get(h, STATE), Ok).and_then(|state| {
                        let root = PathBuf::from(state);
                        if !root.is_absolute() {
                            return Err("Receiver state directory must be absolute".into());
                        }
                        show_logs(h, root.join("logs"))
                    });
                    if let Err(e) = result { alert(h, &e.to_string()); }
                    1
                }
                DETECT => {if let Err(e)=detect(h){alert(h,&e.to_string());} 1}
                BROWSE_MFI|BROWSE_STATE => {
                    let field=if (w.0&0xffff) as i32==BROWSE_MFI {MFI} else {STATE};
                    if let Err(e)=browse(h,field){alert(h,&e.to_string());}
                    1
                }
                PICK_PROFILE => {
                    let idle = CURRENT.with(|cell| {
                        cell.borrow().as_ref().is_some_and(|d| {
                            d.running.is_none() && d.preparing.is_none() && !d.closing
                        })
                    });
                    if !idle { return 1; }
                    let result = state_paths_from_field(h).and_then(|paths| {
                        let entries = crate::phone_profiles::list_profiles_readonly(&paths)?;
                        if entries.is_empty() {
                            return Ok(None);
                        }
                        let labels: Vec<String> = entries
                            .iter()
                            .map(|(name, active)| {
                                if *active {
                                    format!("{name} (active)")
                                } else {
                                    name.clone()
                                }
                            })
                            .collect();
                        let picked = pick_from_list(
                            h,
                            "CatPlay - Saved phone profiles",
                            "Select a saved phone profile to launch with its per-phone preferences.",
                            "Select",
                            "Select a saved phone profile before continuing.",
                            &labels,
                        )?;
                        Ok(Some(picked.map(|idx| entries[idx].0.clone())))
                    });
                    match result {
                        Ok(None) => alert(h, "No saved phone profiles found in this state directory."),
                        Ok(Some(None)) => {}
                        Ok(Some(Some(name))) => {
                            set(h, PHONE_PROFILE, &name);
                            check(h, CHOOSE, false);
                            check(h, ALL, false);
                        }
                        Err(e) => alert(h, &e.to_string()),
                    }
                    1
                }
                FORGET_PHONE => {
                    let idle = CURRENT.with(|cell| {
                        cell.borrow().as_ref().is_some_and(|d| {
                            d.running.is_none() && d.preparing.is_none() && !d.closing
                        })
                    });
                    if !idle { return 1; }
                    let result = (|| -> Result<String, Box<dyn Error>> {
                        let paths = state_paths_from_field(h)?;
                        let field_name = get(h, PHONE_PROFILE)?;
                        let trimmed = field_name.trim();
                        if !trimmed.is_empty() {
                            let removed = crate::phone_profiles::forget_profile_by_name(&paths, trimmed)?;
                            Ok(format!("Forgot phone profile '{removed}'; pairing identity unchanged."))
                        } else if let Some(removed) = crate::phone_profiles::forget_active_profile(&paths)? {
                            Ok(format!("Forgot active phone profile '{removed}'; pairing identity unchanged."))
                        } else {
                            Ok("Remembered phone cleared; pairing identity unchanged.".into())
                        }
                    })();
                    match result {
                        Ok(msg) => {
                            set(h, PHONE_PROFILE, "");
                            alert(h, &msg);
                        }
                        Err(e) => alert(h, &e.to_string()),
                    }
                    1
                }
                _=>0,
            },
            win::WM_CLOSE => {stop(h,true);1}
            win::WM_DESTROY => {tray::remove(h);unsafe{let _=win::KillTimer(h,1);}1}
            _=>0,
        }
    }
    struct LogViewer {
        dir: PathBuf,
        snapshot: String,
        level: catplay_desktop::diagnostics::Level,
    }

    thread_local! { static LOG_VIEWER: RefCell<Option<LogViewer>> = const { RefCell::new(None) }; }

    fn log_template() -> Vec<u32> {
        let mut words = Vec::new();
        dword(&mut words, 0x80c808c0);
        dword(&mut words, 0);
        words.extend([6, 0, 0, 470, 273, 0, 0]);
        words.extend(wide("CatPlay - Receiver logs"));
        words.push(9);
        words.extend(wide("Segoe UI"));
        // Multiline, vertical scroll, read-only, and keyboard focus.
        control(&mut words, LOG_TEXT, EDIT_CLASS, CHILD | TAB | 0x00a00844, [8, 8, 454, 234], "");
        control(&mut words, LOG_LEVEL, BUTTON_CLASS, BUTTON, [8, 250, 86, 15], "Level: Normal");
        control(&mut words, LOG_REFRESH, BUTTON_CLASS, BUTTON, [100, 250, 58, 15], "Refresh");
        control(&mut words, LOG_FOLDER, BUTTON_CLASS, BUTTON, [164, 250, 82, 15], "Open log folder");
        control(&mut words, LOG_EXPORT, BUTTON_CLASS, BUTTON, [252, 250, 112, 15], "Export safe summary");
        control(&mut words, CANCEL, BUTTON_CLASS, BUTTON, [405, 250, 57, 15], "Close");
        if words.len() % 2 != 0 { words.push(0); }
        words.chunks_exact(2).map(|w| u32::from(w[0]) | (u32::from(w[1]) << 16)).collect()
    }

    fn show_log_snapshot(h: HWND, viewer: &LogViewer) {
        let text = crate::diagnostic_log::filtered_text(&viewer.snapshot, viewer.level);
        set(h, LOG_TEXT, if text.is_empty() { "No recent entries at this level." } else { &text });
        set(h, LOG_LEVEL, &format!("Level: {}", viewer.level.label()));
    }

    fn read_log_snapshot(h: HWND, viewer: &mut LogViewer) {
        match crate::diagnostic_log::recent_text(&viewer.dir) {
            Ok(snapshot) => {
                viewer.snapshot = snapshot;
                show_log_snapshot(h, viewer);
            }
            Err(e) => {
                viewer.snapshot.clear();
                set(h, LOG_TEXT, &format!("Receiver logs unavailable: {e}"));
            }
        }
    }

    unsafe extern "system" fn log_proc(h: HWND, msg: u32, w: WPARAM, _: LPARAM) -> isize {
        let command = match msg {
            win::WM_INITDIALOG => LOG_REFRESH,
            win::WM_COMMAND if w.0 >> 16 == 0 => (w.0 & 0xffff) as i32,
            win::WM_CLOSE => CANCEL,
            _ => return 0,
        };
        if command == CANCEL {
            unsafe { let _ = win::EndDialog(h, 0); }
            return 1;
        }
        // Leave the thread-local borrow before displaying a modal message.
        let result = LOG_VIEWER.with(|cell| {
            let mut state = cell.borrow_mut();
            let viewer = state.as_mut()?;
            match command {
                LOG_REFRESH => read_log_snapshot(h, viewer),
                LOG_LEVEL => {
                    viewer.level = viewer.level.step(1);
                    show_log_snapshot(h, viewer);
                }
                LOG_FOLDER => {
                    if let Err(e) = crate::diagnostic_log::validate_log_directory(&viewer.dir) {
                        return Some(format!("Receiver log folder unavailable: {e}"));
                    }
                    let path: Vec<u16> = viewer.dir.as_os_str().encode_wide().chain(Some(0)).collect();
                    let verb = wide("open");
                    let result = unsafe { windows::Win32::UI::Shell::ShellExecuteW(
                        h, PCWSTR(verb.as_ptr()), PCWSTR(path.as_ptr()), PCWSTR::null(),
                        PCWSTR::null(), win::SW_SHOWNORMAL,
                    ) };
                    if result.0 as isize <= 32 {
                        return Some("Could not open the receiver log folder.".into());
                    }
                }
                LOG_EXPORT => {
                    if viewer.snapshot.is_empty() {
                        return Some("No receiver log entries are available to export.".into());
                    }
                    return Some(match crate::diagnostic_log::export_summary(&viewer.dir, &viewer.snapshot) {
                        Ok(path) => format!("Saved a summary of event counts to {}", path.display()),
                        Err(e) => format!("Could not save diagnostics summary: {e}"),
                    });
                }
                _ => return None,
            }
            None
        });
        if let Some(message) = result { alert(h, &message); }
        1
    }

    fn show_logs(parent: HWND, dir: PathBuf) -> Result<(), Box<dyn Error>> {
        let _modal = ModalGuard::enter(true);
        LOG_VIEWER.with(|cell| *cell.borrow_mut() = Some(LogViewer {
            dir,
            snapshot: String::new(),
            level: catplay_desktop::diagnostics::Level::Normal,
        }));
        let template = log_template();
        let result = unsafe { win::DialogBoxIndirectParamW(
            windows::Win32::Foundation::HINSTANCE::default(), template.as_ptr().cast(),
            parent, Some(log_proc), LPARAM(0),
        ) };
        LOG_VIEWER.with(|cell| { cell.borrow_mut().take(); });
        if result == -1 { return Err(std::io::Error::last_os_error().into()); }
        Ok(())
    }

    // The chooser only sees sanitized display names and returns an index.
    // The caller owns the enumerated identities and re-verifies the selected
    // peer before saving it. No device is preselected.
    struct ListPicker {
        names: Vec<String>,
        empty_hint: String,
    }
    thread_local! { static LIST_PICKER: RefCell<Option<ListPicker>> = const { RefCell::new(None) }; }
    unsafe extern "system" fn phone_proc(h: HWND,msg:u32,w:WPARAM,_:LPARAM)->isize {
        match msg {
            win::WM_INITDIALOG => {
                let populated=if let Ok(list)=unsafe{win::GetDlgItem(h,PHONE_LIST)} {
                    LIST_PICKER.with(|picker| picker.borrow().as_ref().is_some_and(|p| p.names.iter().enumerate().all(|(index,name)| {
                        let text=wide(&format!("{}. {}",index+1,name));
                        unsafe{win::SendMessageW(list,0x0180,WPARAM(0),LPARAM(text.as_ptr() as isize)).0==index as isize}
                    })))
                } else {false};
                if !populated || unsafe{win::SetTimer(h,2,250,None)}==0 {
                    alert(h,"Could not populate the selection list.");
                    unsafe{let _=win::EndDialog(h,0);}
                }
                1
            }
            win::WM_TIMER=>{if catplay_desktop::bootstrap::shutdown_requested(){unsafe{let _=win::EndDialog(h,0);}}1}
            win::WM_DESTROY=>{unsafe{let _=win::KillTimer(h,2);}1}
            win::WM_COMMAND if w.0 >> 16 == 0 => match (w.0 & 0xffff) as i32 {
                START => {
                    if let Ok(list)=unsafe{win::GetDlgItem(h,PHONE_LIST)} {
                        let index=unsafe{win::SendMessageW(list,0x0188,WPARAM(0),LPARAM(0)).0};
                        if index>=0 {unsafe{let _=win::EndDialog(h,index+1);}}
                        else {
                            let hint = LIST_PICKER.with(|picker| picker.borrow().as_ref().map(|p| p.empty_hint.clone()).unwrap_or_else(|| "Select an item before continuing.".into()));
                            alert(h, &hint);
                        }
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
    fn pick_from_list(
        parent: HWND,
        title: &str,
        prompt: &str,
        ok_label: &str,
        empty_hint: &str,
        names: &[String],
    ) -> Result<Option<usize>, Box<dyn Error>> {
        let _modal = ModalGuard::enter(parent != HWND::default());
        let mut v=Vec::new();
        dword(&mut v,0x80c808c0);dword(&mut v,0);
        v.extend([4,0,0,280,160,0,0]);v.extend(wide(title));
        v.push(9);v.extend(wide("Segoe UI"));
        control(&mut v,-1,STATIC,CHILD,[10,8,260,22],prompt);
        control(&mut v,PHONE_LIST,0x83,CHILD|TAB|0x00800000|0x00200000|1,[10,32,260,99],"");
        control(&mut v,START,BUTTON_CLASS,BUTTON|1,[155,139,62,15],ok_label);
        control(&mut v,CANCEL,BUTTON_CLASS,BUTTON,[222,139,48,15],"Cancel");
        if v.len()%2!=0{v.push(0);}
        let t:Vec<u32>=v.chunks_exact(2).map(|w|u32::from(w[0])|(u32::from(w[1])<<16)).collect();
        LIST_PICKER.with(|picker| *picker.borrow_mut() = Some(ListPicker {
            names: names.to_vec(),
            empty_hint: empty_hint.to_owned(),
        }));
        let result=unsafe{win::DialogBoxIndirectParamW(windows::Win32::Foundation::HINSTANCE::default(),
            t.as_ptr().cast::<DLGTEMPLATE>(),parent,Some(phone_proc),LPARAM(0))};
        LIST_PICKER.with(|picker| { picker.borrow_mut().take(); });
        if result<0{return Err(std::io::Error::last_os_error().into());}
        if result==0{return Ok(None);}
        let index=(result-1) as usize;
        if index>=names.len(){return Err("Invalid selection".into());}
        Ok(Some(index))
    }
    pub(super) fn choose_phone(names:&[String])->Result<Option<usize>,Box<dyn Error>> {
        pick_from_list(
            HWND::default(),
            "CatPlay - Select paired iPhone",
            "Select the paired iPhone. Only this device receives the Wi-Fi configuration.",
            "Connect",
            "Select the iPhone explicitly before continuing.",
            names,
        )
    }
    pub(super) fn run()->Result<(),Box<dyn Error>> {
        let Some(_instance) = tray::Instance::acquire()? else { return Ok(()); };
        TASKBAR_CREATED.get_or_init(|| unsafe { win::RegisterWindowMessageW(windows::core::w!("TaskbarCreated")) });
        let path=catplay_desktop::settings::default_config_dir().ok_or("Cannot locate user config directory")?.join("windows-setup.json");
        let config=match Config::load(&path) {
            Ok(config)=>config,
            Err(e)=>{
                alert(HWND::default(),&format!("Could not load saved setup: {e}. The default values will be shown. Save and start replaces the saved setup."));
                Config::default()
            }
        };
        CURRENT.with(|cell| *cell.borrow_mut()=Some(Dialog{config,path,running:None,closing:false,preparing:None,cancel_prepare:false,tray_status:None}));
        let t=template();
        let result=unsafe {win::DialogBoxIndirectParamW(
            windows::Win32::Foundation::HINSTANCE::default(),
            t.as_ptr().cast::<DLGTEMPLATE>(),HWND::default(),Some(proc),LPARAM(0))};
        // Drop the pipe even on an unexpected dialog exit; the live process
        // requests shutdown on EOF. Normal Close waits for child termination.
        CURRENT.with(|cell|{cell.borrow_mut().take();});
        if result == -1 { return Err(std::io::Error::last_os_error().into()); }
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
        assert!(!args.iter().any(|a|a=="--phone"));
        c.choose_phone=false;
        c.phone_profile=Some("Work iPhone".into());
        let profile_args=c.args().unwrap();
        assert!(profile_args.windows(2).any(|w|w==["--phone","Work iPhone"]));
        c.phone_profile=Some("--invalid".into());
        assert!(c.args().is_err());
        c.phone_profile=None;
        c.ssid="".into(); assert!(c.args().is_err());
    }
    #[test]
    fn config_loads_legacy_setup_without_phone_profile_and_roundtrips_profile() {
        let dir=std::env::temp_dir().join(format!("catplay-setup-profile-{}",std::process::id()));
        let legacy_path=dir.join("legacy-setup.json");
        let mut expected=Config::default();
        expected.ssid="Home WLAN".into();
        let legacy_json=serde_json::to_vec_pretty(&serde_json::json!({
            "version":1,"adapter":expected.adapter,"iface":expected.iface,"ssid":expected.ssid,
            "mfi":expected.mfi,"state":expected.state,"microphone":false,"multitouch":false
        })).unwrap();
        catplay_desktop::settings::atomic_save(&legacy_path,&legacy_json).unwrap();
        assert_eq!(Config::load(&legacy_path).unwrap(),expected);

        let profile_path=dir.join("profile-setup.json");
        expected.phone_profile=Some("Work iPhone".into());
        expected.save(&profile_path).unwrap();
        assert_eq!(Config::load(&profile_path).unwrap(),expected);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
