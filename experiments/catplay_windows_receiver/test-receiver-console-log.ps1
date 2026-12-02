# Offline synthetic receiver; no Bluetooth, credentials, or real logs.
$ErrorActionPreference = 'Stop'
Add-Type -Path (Join-Path $PSScriptRoot 'ReceiverConsoleLog.cs')
$testDir = Join-Path ([IO.Path]::GetTempPath()) ('catplay-log-test-' + [guid]::NewGuid().ToString('N'))
try {
    $null = New-Item -ItemType Directory -Path $testDir
    $child = Join-Path $testDir 'synthetic receiver.ps1'
    @'
param([string]$Value, [switch]$Flood)
[Console]::WriteLine("stdout: $Value")
[Console]::Error.WriteLine("stderr: fake-test-secret")
if ($Flood) {
    for ($i = 0; $i -lt 20; $i++) { [Console]::WriteLine("line $i " + ('x' * 100)) }
}
exit 17
'@ | Set-Content -LiteralPath $child -Encoding UTF8
    $exe = Join-Path $PSHOME 'powershell.exe'
    $childArgs = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass',
        '-File', $child, '-Value', 'path with spaces\')
    $logDir = Join-Path $testDir 'logs'
    $code = [ReceiverConsoleLog]::Run($exe, [string[]]$childArgs, $logDir, 'fake-test-secret', 4096, 3)
    if ($code -ne 17) { throw 'Exit code not preserved' }
    $logs = @(Get-ChildItem $logDir -Filter 'catplay-receiver-*.log')
    if ($logs.Count -ne 1) { throw 'Expected a single initial log' }
    $contents = Get-Content -Raw -LiteralPath $logs[0].FullName
    if (!$contents.Contains('[stdout] stdout: path with spaces\') -or
        !$contents.Contains('[stderr] stderr: [REDACTED]') -or
        !$contents.Contains('[launcher] Receiver exit: 17') -or
        $contents.Contains('fake-test-secret')) {
        throw 'Logging, quoting, redaction or exit marker failed'
    }
    $code = [ReceiverConsoleLog]::Run($exe, [string[]]($childArgs + '-Flood'), $logDir, 'fake-test-secret', 512, 3)
    if ($code -ne 17) { throw 'Rotating run exit code not preserved' }
    $logs = @(Get-ChildItem $logDir -Filter 'catplay-receiver-*.log')
    if ($logs.Count -ne 3 -or @($logs | Where-Object { $_.Length -gt 512 }).Count -ne 0) {
        throw 'Log rotation/retention failed'
    }
    Write-Host 'PASS: stdout, stderr, argv, redaction, exit status and rotation'
} finally {
    if (Test-Path -LiteralPath $testDir) { Remove-Item -LiteralPath $testDir -Recurse -Force }
}
