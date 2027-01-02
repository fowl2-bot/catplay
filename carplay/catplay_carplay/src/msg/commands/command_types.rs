use std::str::FromStr;

#[derive(Debug, Clone, Copy)]
pub enum CommandDirection {
    FromAccessory,
    FromDevice,
    Bidirectional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandType {
    DuckAudio,
    UnduckAudio,
    DisableBluetooth,
    ChangeModes,
    ModesChanged,
    ForceKeyFrame,
    HidSendReport,
    HidSetInputMode,
    RequestSiri,
    RequestUI,
    SetNightMode,
    SetLimitedUI,
    IApSendMessage,
    ChangeMapZoomLevel,
    ShowUI,
    SuggestUI,
    UpdateViewArea,
    // updateVehicleInformation
    // flushAudio
    // performHapticFeedback
    // hidSetReport
    // updateDisplayPanels
    // updateVocoderInfo
    RequestViewArea,
    // changeUIContext
    // uiAppearanceUpdate
    // mapAppearanceUpdate

    // Playback / AirPlay video v2 (stream 130 control messages)
    InsertPlayQueueItem,
    RemovePlayQueueItem,
    SetRate,
    Seek,
    Stop,
    PlaybackInfo,
    SetProperty,
    Property,
    UnhandledURL,
    StreamingKey,
    AuthorizeItem,
    PlaybackState,
    PlaybackError,
    SetVideoPlaybackAllowed,
    ChangeVideoPlaybackToAudioOnly,
    VideoPlayerBackButtonEvent,
}

impl std::fmt::Display for CommandType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

impl CommandType {
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    /// Whether this is a playback-v2 / stream-130 control or event command.
    pub const fn is_playback(self) -> bool {
        matches!(
            self,
            CommandType::InsertPlayQueueItem
                | CommandType::RemovePlayQueueItem
                | CommandType::SetRate
                | CommandType::Seek
                | CommandType::Stop
                | CommandType::PlaybackInfo
                | CommandType::SetProperty
                | CommandType::Property
                | CommandType::UnhandledURL
                | CommandType::StreamingKey
                | CommandType::AuthorizeItem
                | CommandType::PlaybackState
                | CommandType::PlaybackError
                | CommandType::SetVideoPlaybackAllowed
                | CommandType::ChangeVideoPlaybackToAudioOnly
                | CommandType::VideoPlayerBackButtonEvent
        )
    }
}

impl FromStr for CommandType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let ret: CommandType = match s {
            "duckAudio" => CommandType::DuckAudio,
            "unduckAudio" => CommandType::UnduckAudio,
            "disableBluetooth" => CommandType::DisableBluetooth,
            "changeModes" => CommandType::ChangeModes,
            "modesChanged" => CommandType::ModesChanged,
            "forceKeyFrame" => CommandType::ForceKeyFrame,
            "hidSendReport" => CommandType::HidSendReport,
            "hidSetInputMode" => CommandType::HidSetInputMode,
            "requestSiri" => CommandType::RequestSiri,
            "requestUI" => CommandType::RequestUI,
            "setNightMode" => CommandType::SetNightMode,
            "setLimitedUI" => CommandType::SetLimitedUI,
            "iAPSendMessage" => CommandType::IApSendMessage,
            "changeMapZoomLevel" => CommandType::ChangeMapZoomLevel,
            "showUI" => CommandType::ShowUI,
            "suggestUI" => CommandType::SuggestUI,
            "updateViewArea" => CommandType::UpdateViewArea,
            "requestViewArea" => CommandType::RequestViewArea,
            "insertPlayQueueItem" => CommandType::InsertPlayQueueItem,
            "removePlayQueueItem" => CommandType::RemovePlayQueueItem,
            "setRate" => CommandType::SetRate,
            "seek" => CommandType::Seek,
            "stop" => CommandType::Stop,
            "playbackInfo" => CommandType::PlaybackInfo,
            "setProperty" => CommandType::SetProperty,
            "property" => CommandType::Property,
            "unhandledURL" => CommandType::UnhandledURL,
            "streamingKey" => CommandType::StreamingKey,
            "authorizeItem" => CommandType::AuthorizeItem,
            "playbackState" => CommandType::PlaybackState,
            "error" => CommandType::PlaybackError,
            "setVideoPlaybackAllowed" => CommandType::SetVideoPlaybackAllowed,
            "changeVideoPlaybackToAudioOnly" => CommandType::ChangeVideoPlaybackToAudioOnly,
            "videoPlayerBackButtonEvent" => CommandType::VideoPlayerBackButtonEvent,
            _ => return Err(()),
        };
        Ok(ret)
    }
}

impl AsRef<str> for CommandType {
    fn as_ref(&self) -> &'static str {
        match self {
            CommandType::DuckAudio => "duckAudio",
            CommandType::UnduckAudio => "unduckAudio",
            CommandType::DisableBluetooth => "disableBluetooth",
            CommandType::ChangeModes => "changeModes",
            CommandType::ModesChanged => "modesChanged",
            CommandType::ForceKeyFrame => "forceKeyFrame",
            CommandType::HidSendReport => "hidSendReport",
            CommandType::HidSetInputMode => "hidSetInputMode",
            CommandType::RequestSiri => "requestSiri",
            CommandType::RequestUI => "requestUI",
            CommandType::SetNightMode => "setNightMode",
            CommandType::SetLimitedUI => "setLimitedUI",
            CommandType::IApSendMessage => "iAPSendMessage",
            CommandType::ChangeMapZoomLevel => "changeMapZoomLevel",
            CommandType::ShowUI => "showUI",
            CommandType::SuggestUI => "suggestUI",
            CommandType::UpdateViewArea => "updateViewArea",
            CommandType::RequestViewArea => "requestViewArea",
            CommandType::InsertPlayQueueItem => "insertPlayQueueItem",
            CommandType::RemovePlayQueueItem => "removePlayQueueItem",
            CommandType::SetRate => "setRate",
            CommandType::Seek => "seek",
            CommandType::Stop => "stop",
            CommandType::PlaybackInfo => "playbackInfo",
            CommandType::SetProperty => "setProperty",
            CommandType::Property => "property",
            CommandType::UnhandledURL => "unhandledURL",
            CommandType::StreamingKey => "streamingKey",
            CommandType::AuthorizeItem => "authorizeItem",
            CommandType::PlaybackState => "playbackState",
            CommandType::PlaybackError => "error",
            CommandType::SetVideoPlaybackAllowed => "setVideoPlaybackAllowed",
            CommandType::ChangeVideoPlaybackToAudioOnly => "changeVideoPlaybackToAudioOnly",
            CommandType::VideoPlayerBackButtonEvent => "videoPlayerBackButtonEvent",
        }
    }
}

impl CommandType {
    pub fn direction(&self) -> CommandDirection {
        match self {
            CommandType::SuggestUI
            | CommandType::DuckAudio
            | CommandType::UnduckAudio
            | CommandType::DisableBluetooth
            | CommandType::ModesChanged
            | CommandType::RequestViewArea
            | CommandType::HidSetInputMode => CommandDirection::FromDevice,

            CommandType::UpdateViewArea
            | CommandType::ShowUI
            | CommandType::ChangeModes
            | CommandType::ForceKeyFrame
            | CommandType::HidSendReport
            | CommandType::RequestSiri
            | CommandType::RequestUI
            | CommandType::SetNightMode
            | CommandType::SetLimitedUI
            | CommandType::ChangeMapZoomLevel
            | CommandType::PlaybackState
            | CommandType::PlaybackError
            | CommandType::SetVideoPlaybackAllowed
            | CommandType::ChangeVideoPlaybackToAudioOnly
            | CommandType::VideoPlayerBackButtonEvent => CommandDirection::FromAccessory,

            CommandType::InsertPlayQueueItem
            | CommandType::RemovePlayQueueItem
            | CommandType::SetRate
            | CommandType::Seek
            | CommandType::Stop
            | CommandType::SetProperty
            | CommandType::UnhandledURL
            | CommandType::StreamingKey
            | CommandType::AuthorizeItem => CommandDirection::FromDevice,

            CommandType::IApSendMessage | CommandType::PlaybackInfo | CommandType::Property => CommandDirection::Bidirectional,
        }
    }
}
