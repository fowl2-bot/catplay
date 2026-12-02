# Load the current Windows WLAN profile locally. Do not export or log its XML.
param(
    [Parameter(Mandatory=$true)][string]$Receiver,
    [Parameter(Mandatory=$true)][string]$Interface,
    [Parameter(Mandatory=$true)][string]$Ssid,
    [Parameter(Mandatory=$true)][string]$MfiDirectory,
    [Parameter(Mandatory=$true)][string]$StateDirectory,
    [switch]$ChoosePhone,
    [switch]$ForgetPhone,
    [switch]$AllPairedPeers,
    [switch]$Multitouch,
    [switch]$NoFileLog,
    [switch]$CheckOnly
)
$ErrorActionPreference = 'Stop'

if (-not ('CatPlay.LocalWlanProfile' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace CatPlay {
    public static class LocalWlanProfile {
        [DllImport("wlanapi.dll")]
        private static extern uint WlanOpenHandle(uint clientVersion, IntPtr reserved, out uint version, out IntPtr handle);
        [DllImport("wlanapi.dll", CharSet=CharSet.Unicode, ExactSpelling=true)]
        private static extern uint WlanGetProfile(IntPtr handle, ref Guid adapter, string profile, IntPtr reserved, out IntPtr xml, ref uint flags, out uint access);
        [DllImport("wlanapi.dll")]
        private static extern uint WlanCloseHandle(IntPtr handle, IntPtr reserved);
        [DllImport("wlanapi.dll")]
        private static extern void WlanFreeMemory(IntPtr memory);
        public static string Read(Guid adapter, string profile, bool plaintext) {
            IntPtr handle = IntPtr.Zero, xml = IntPtr.Zero;
            uint version, access, flags = plaintext ? 4u : 0u; // WLAN_PROFILE_GET_PLAINTEXT_KEY
            uint result = WlanOpenHandle(2, IntPtr.Zero, out version, out handle);
            if (result != 0) throw new InvalidOperationException("Cannot open WLAN API");
            try {
                result = WlanGetProfile(handle, ref adapter, profile, IntPtr.Zero, out xml, ref flags, out access);
                if (result != 0 || xml == IntPtr.Zero)
                    throw new InvalidOperationException("Cannot access saved WLAN profile");
                return Marshal.PtrToStringUni(xml);
            } finally {
                if (xml != IntPtr.Zero) WlanFreeMemory(xml);
                WlanCloseHandle(handle, IntPtr.Zero);
            }
        }
    }
}
'@
}

& $Receiver --check-existing-lan $Interface $Ssid
if ($LASTEXITCODE -ne 0) { throw 'LAN preflight failed' }

# Bind to the exact active WLAN adapter and SSID, not a same-named stale profile.
$adapters = @(Get-NetAdapter | Where-Object { $_.Name -ceq $Interface })
if ($adapters.Count -ne 1) { throw 'Cannot resolve exact WLAN interface' }
$guid = [guid]$adapters[0].InterfaceGuid
$null = [Windows.Networking.Connectivity.NetworkInformation,Windows.Networking.Connectivity,ContentType=WindowsRuntime]
$profiles = @([Windows.Networking.Connectivity.NetworkInformation]::GetConnectionProfiles() | Where-Object {
    $_.IsWlanConnectionProfile -and
    $_.GetNetworkConnectivityLevel().ToString() -ne 'None' -and
    $_.NetworkAdapter.NetworkAdapterId -eq $guid -and
    $_.WlanConnectionProfileDetails.GetConnectedSsid() -ceq $Ssid
})
if ($profiles.Count -ne 1) { throw 'Cannot resolve exact connected WLAN profile' }

$secret = $null
$password = $null
$xml = $null
$personal = $false
try {
    try {
        # Never print, serialize or write the returned XML.
        try {
            $xml = [xml][CatPlay.LocalWlanProfile]::Read($guid, $profiles[0].ProfileName, $true)
        } catch {
            $xml = [xml][CatPlay.LocalWlanProfile]::Read($guid, $profiles[0].ProfileName, $false)
        }
        $ns = New-Object System.Xml.XmlNamespaceManager($xml.NameTable)
        $ns.AddNamespace('w', 'http://www.microsoft.com/networking/WLAN/profile/v1')
        $auth = $xml.SelectSingleNode('/w:WLANProfile/w:MSM/w:security/w:authEncryption/w:authentication', $ns)
        $ssidNode = $xml.SelectSingleNode('/w:WLANProfile/w:SSIDConfig/w:SSID/w:name', $ns)
        $key = $xml.SelectSingleNode('/w:WLANProfile/w:MSM/w:security/w:sharedKey', $ns)
        if ($null -eq $ssidNode -or $ssidNode.InnerText -cne $Ssid) { throw 'SSID mismatch' }
        if ($null -eq $auth -or $auth.InnerText -notin @('WPA2PSK','WPA3SAE')) { throw 'Unsupported WLAN security' }
        $personal = $true
        if ($null -eq $key -or $key.SelectSingleNode('w:protected', $ns).InnerText -ne 'false' -or $key.SelectSingleNode('w:keyType', $ns).InnerText -ne 'passPhrase') { throw 'Saved passphrase not accessible' }
        $password = $key.SelectSingleNode('w:keyMaterial', $ns).InnerText
        $n = [Text.Encoding]::UTF8.GetByteCount($password)
        if ($n -lt 8 -or $n -gt 63) { throw 'Unsupported passphrase length' }
        Write-Host ('Saved WLAN passphrase available; profile authentication: ' + $auth.InnerText)
    } catch {
        # XML parser exceptions may contain key material: never print exception text.
        $password = $null
        Write-Host 'Saved WLAN passphrase unavailable or unsupported profile.'
    } finally {
        $xml = $null
        $key = $null
        $ns = $null
        $auth = $null
        $ssidNode = $null
    }
    if (-not $personal) { throw 'Cannot verify a WPA2/WPA3 personal profile' }
    if ($CheckOnly) {
        if ($null -eq $password) { exit 1 }
        exit 0
    }
    if ($null -eq $password) {
        $secret = Read-Host 'Current WLAN WPA passphrase' -AsSecureString
        $password = [System.Net.NetworkCredential]::new('', $secret).Password
    }
    $env:CATPLAY_BT_DIAGNOSTICS = "1"
    $env:CATPLAY_LAN_WIFI_PASSWORD = $password
    $password = $null
    $peerOptions = @()
    if ($ChoosePhone) { $peerOptions += '--choose-phone' }
    if ($ForgetPhone) { $peerOptions += '--forget-phone' }
    if ($AllPairedPeers) { $peerOptions += '--all-paired-peers' }
    if ($Multitouch) { $peerOptions += '--multitouch' }
    $receiverArgs = @('--live', 'default', $Interface, $Ssid, '--local-mfi-dir',
        $MfiDirectory, '--state-dir', $StateDirectory, '--existing-lan') + $peerOptions
    if ($NoFileLog) {
        & $Receiver @receiverArgs
        $receiverExit = $LASTEXITCODE
        Write-Host "Receiver exit: $receiverExit"
    } else {
        if (-not ('ReceiverConsoleLog' -as [type])) {
            Add-Type -Path (Join-Path $PSScriptRoot 'ReceiverConsoleLog.cs')
        }
        $logDirectory = Join-Path $StateDirectory 'logs'
        Write-Host "Receiver diagnostic logs: $logDirectory"
        $receiverExit = [ReceiverConsoleLog]::Run(
            (Resolve-Path -LiteralPath $Receiver).Path, [string[]]$receiverArgs,
            [IO.Path]::GetFullPath($logDirectory), $env:CATPLAY_LAN_WIFI_PASSWORD,
            16MB, 8)
    }
    $global:LASTEXITCODE = $receiverExit
} finally {
    Remove-Item Env:CATPLAY_BT_DIAGNOSTICS -ErrorAction SilentlyContinue
    Remove-Item Env:CATPLAY_LAN_WIFI_PASSWORD -ErrorAction SilentlyContinue
    $password = $null
    if ($null -ne $secret) { $secret.Dispose() }
}
