param(
    [Parameter(Mandatory)][string]$Archive,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ArchiveSha256,
    [Parameter(Mandatory)][ValidateSet('0.4.0-rc.3','0.4.0','0.4.1')][string]$CandidateVersion,
    [ValidateSet('clean','alpha4','alpha6','alpha9','rc1','rc2','alpha9-updater','v040','v040-updater','v040-live-update')][string]$Scenario = 'clean',
    [Parameter(Mandatory)][string]$Output,
    [switch]$IntegrityOnly,
    [switch]$AllowUnsigned040,
    [switch]$AllowUnsigned041
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot '../release-authenticode.ps1')
if ($AllowUnsigned040 -and $CandidateVersion -cne '0.4.0') {
    throw 'The unsigned exception applies only to the approved 0.4.0 release.'
}
if ($AllowUnsigned041 -and $CandidateVersion -cne '0.4.1') {
    throw 'The unsigned exception applies only to the approved 0.4.1 release.'
}
# Stable candidates come with latest.json and Tauri-signed, unpinned installer bytes.
$stable = $CandidateVersion -in '0.4.0','0.4.1'
$fromV040 = $Scenario -like 'v040*'
if ($fromV040 -and $CandidateVersion -ne '0.4.1') { throw 'The 0.4.0 upgrade scenarios qualify 0.4.1.' }
# v040-live-update installs nothing from the archive: the installed 0.4.0
# finds, downloads, verifies and installs the published release on its own.
$liveUpdate = $Scenario -eq 'v040-live-update'
if (!$IntegrityOnly) {
    if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$env:RUNNER_TEMP) {
        throw 'Installation requires a disposable GitHub-hosted runner. Use -IntegrityOnly locally.'
    }
    $os = Get-CimInstance Win32_OperatingSystem
    $prefix = [IO.Path]::GetFullPath($env:RUNNER_TEMP).TrimEnd('\') + '\'
    if ($os.ProductType -eq 1 -or $os.Caption -notmatch 'Windows Server' -or
        ![IO.Path]::GetFullPath($Output).StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Expected Windows Server and a work directory under RUNNER_TEMP.'
    }
}
if (Test-Path -LiteralPath $Output) { throw 'Choose a fresh output directory.' }
$work = (New-Item -ItemType Directory -Path $Output).FullName
$logs = (New-Item -ItemType Directory -Path (Join-Path $work 'logs')).FullName
$checks = [ordered]@{}
$evidence = [ordered]@{ scenario = $Scenario; candidate = $CandidateVersion; archive_sha256 = $ArchiveSha256; integrity_only = [bool]$IntegrityOnly; steps = $checks }
$pins = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'rc3-pins.json') -Raw | ConvertFrom-Json
# The stable archive also carries the Alpha.6 baseline; the rc.3 archive does not.
$pinMembers = @($pins.members) + @(if ($stable) { $pins.stable_members }) + @(if ($CandidateVersion -eq '0.4.1') { $pins.stable_041_members })
if ($Scenario -eq 'alpha6' -and !$stable) { throw 'The Alpha.6 baseline is only in the stable archive.' }
$phase = 'archive integrity'
$expectInstallerRestart = $Scenario -in 'alpha9-updater','v040-updater'
if ($expectInstallerRestart -and !$stable) {
    throw 'The updater-mode scenario requires the Tauri-signed stable installer.'
}

function Assert-Hash([string]$Path, [string]$Expected) {
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    if ($actual -ne $Expected) { throw "SHA-256 mismatch for $Path (got $actual)." }
}

function Get-Payload {
    $file = (Resolve-Path -LiteralPath $Archive).Path
    Assert-Hash $file $ArchiveSha256
    $expected = @($pinMembers.name)
    if ($stable) { $expected += 'latest.json' }
    $destination = (New-Item -ItemType Directory -Path (Join-Path $work 'input')).FullName
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($file)
    try {
        if ($zip.Entries.Count -ne $expected.Count) { throw 'Unexpected archive member count.' }
        foreach ($name in $expected) {
            $members = @($zip.Entries | Where-Object { $_.FullName -ceq $name })
            if ($members.Count -ne 1) { throw "Expected exactly one flat archive member named $name." }
            $member = $members[0]
            $pin = $pinMembers | Where-Object name -CEQ $name
            $stableCandidate = $name -eq 'Candidate-setup.exe' -and $stable
            $size = if ($name -eq 'latest.json') { 1048576 } elseif ($stableCandidate) { 536870912 } else { $pin.bytes }
            if ($member.Length -le 0 -or $member.Length -gt $size -or (!$stableCandidate -and $name -ne 'latest.json' -and $member.Length -ne $size)) {
                throw "Unexpected archive size for $name."
            }
            $path = Join-Path $destination $name
            [IO.Compression.ZipFileExtensions]::ExtractToFile($member, $path, $false)
            if ($member.Length -ne (Get-Item -LiteralPath $path).Length) { throw "Extraction size changed for $name." }
            if (!$stableCandidate -and $name -ne 'latest.json') { Assert-Hash $path $pin.sha256 }
            if ($name.EndsWith('.exe')) {
                $wanted = if ($stableCandidate) { $CandidateVersion } else { $pin.version }
                $info = (Get-Item -LiteralPath $path).VersionInfo
                if ($info.ProductName -ne 'REPLAYX' -or $info.ProductVersion -ne $wanted) {
                    throw "Unexpected product or version for $name. Expected REPLAYX $wanted."
                }
            }
        }
    } finally { $zip.Dispose() }
    return $destination
}

function Invoke-CheckedExe([string]$Path, [string[]]$Arguments, [string]$Name, [int]$TimeoutSeconds) {
    $process = Start-Process -FilePath $Path -ArgumentList $Arguments -PassThru -WindowStyle Hidden -RedirectStandardOutput (Join-Path $logs "$Name.stdout.txt") -RedirectStandardError (Join-Path $logs "$Name.stderr.txt")
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $exitCode = $null
    try {
        if (!$process.WaitForExit($TimeoutSeconds * 1000)) {
            $process.Kill()
            throw "$Name exceeded the $TimeoutSeconds-second timeout."
        }
        $exitCode = $process.ExitCode
        if ($exitCode -ne 0) { throw "$Name exited with code $exitCode." }
    } finally {
        [ordered]@{ file = $Path; elapsed_ms = $clock.ElapsedMilliseconds; exit_code = $exitCode } |
            ConvertTo-Json | Set-Content -LiteralPath (Join-Path $logs "$Name.process.json")
        $process.Dispose()
    }
}

function Get-Registration {
    foreach ($hive in @('HKEY_CURRENT_USER','HKEY_LOCAL_MACHINE')) {
        foreach ($software in @('Software','Software\WOW6432Node')) {
            $key = "Registry::$hive\$software\Microsoft\Windows\CurrentVersion\Uninstall"
            if (!(Test-Path -LiteralPath $key)) { continue }
            foreach ($item in (Get-ItemProperty "$key\*")) {
                if ($item.PSObject.Properties['DisplayName'] -and $item.DisplayName -eq 'REPLAYX') {
                    [pscustomobject]@{ hive = $hive; key = $item.PSPath; version = $item.DisplayVersion;
                        location = $item.InstallLocation; uninstall = $item.UninstallString }
                }
            }
        }
    }
}

function Assert-Installed([string]$Version) {
    $entries = @(Get-Registration)
    ConvertTo-Json -InputObject $entries -Depth 4 | Set-Content -LiteralPath (Join-Path $logs "registration-$Version.json")
    if ($entries.Count -ne 1 -or $entries[0].hive -ne 'HKEY_CURRENT_USER' -or $entries[0].version -ne $Version) {
        throw "Expected one per-user REPLAYX registration at $Version."
    }
    if ($entries[0].location.Trim('"') -ne $installDir -or $entries[0].uninstall.Trim('"') -ne $uninstaller) {
        throw 'Unexpected install location or uninstaller path.'
    }
    if (!(Test-Path -LiteralPath $app -PathType Leaf) -or !(Test-Path -LiteralPath $uninstaller -PathType Leaf)) {
        throw 'Installed executable or uninstaller is missing.'
    }
    if ((Get-Item -LiteralPath $app).VersionInfo.ProductVersion -ne $Version) { throw 'Installed executable version mismatch.' }
}

function Test-Number($Value) {
    $Value -is [int] -or $Value -is [long] -or $Value -is [double] -or $Value -is [decimal] -or $Value -is [single]
}

function Assert-Subset($Expected, $Observed, [string]$Path) {
    if ($Expected -is [System.Management.Automation.PSCustomObject]) {
        if ($Observed -isnot [System.Management.Automation.PSCustomObject]) { throw "Setting $Path changed type." }
        foreach ($property in $Expected.PSObject.Properties) {
            if (!$Observed.PSObject.Properties[$property.Name]) { throw "Setting $Path.$($property.Name) was removed." }
            Assert-Subset $property.Value $Observed.($property.Name) "$Path.$($property.Name)"
        }
    } elseif ($Expected -is [array]) {
        if (@($Observed).Count -ne $Expected.Count) { throw "Setting $Path changed length." }
        for ($i = 0; $i -lt $Expected.Count; $i++) { Assert-Subset $Expected[$i] @($Observed)[$i] "$Path[$i]" }
    } elseif ((Test-Number $Expected) -and (Test-Number $Observed)) {
        if ([math]::Abs([double]$Expected - [double]$Observed) -gt 0.0001) { throw "Setting $Path changed: $Expected -> $Observed." }
    } elseif ("$Expected" -cne "$Observed") {
        throw "Setting $Path changed: $Expected -> $Observed."
    }
}

function Assert-Fixture([switch]$Candidate) {
    $observed = Get-Content -LiteralPath $settingsPath -Raw -Encoding utf8 | ConvertFrom-Json
    if ($fromV040) {
        # Every value the 0.4.0 user chose survives; 0.4.1 adds only its two options.
        Assert-Subset ($settings | ConvertTo-Json -Depth 8 | ConvertFrom-Json) $observed 'settings'
        # 0.4.1 writes its two new options when settings are next saved; until
        # then it uses their defaults. Present means present at the default.
        if ($Candidate) {
            $show = $observed.crosshair.PSObject.Properties['show_in_capture']
            $hide = $observed.overlay.PSObject.Properties['hide_from_capture']
            if (($show -and $show.Value -ne $true) -or ($hide -and $hide.Value -ne $false)) {
                throw 'The 0.4.1 capture options are not at their defaults.'
            }
        }
    }
    foreach ($key in @('output_dir','replay_seconds','replay_hotkey')) {
        if ($observed.$key -ne $settings[$key]) { throw "Setting $key changed." }
    }
    if ($Scenario -in 'rc1','rc2') {
        if ($observed.recording_engine -ne $settings.recording_engine -or $observed.crosshair.color -ne $settings.crosshair.color) {
            throw 'The engine preference or Crosshair color changed.'
        }
    }
    Assert-Hash $savedClip $fixturePin.sha256
}

function Test-Startup([string]$Name, [switch]$InstallerRestart) {
    if (![Environment]::UserInteractive -or (Get-Process -Id $PID).SessionId -eq 0) {
        if ($InstallerRestart) { throw 'The updater restart check needs an interactive Windows session.' }
        $checks[$Name] = 'BLOCKED - runner lacks an interactive Windows session'
        return
    }
    if ($InstallerRestart) {
        $restartClock = [Diagnostics.Stopwatch]::StartNew()
        $process = $null
        do {
            $process = Get-Process -Name replayx -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -eq $app } | Select-Object -First 1
            if ($process) { break }
            Start-Sleep -Milliseconds 500
        } while ($restartClock.Elapsed.TotalSeconds -lt 20)
        if (!$process) { throw 'The updater-mode installer did not restart the installed application.' }
        $evidence.installer_restart_detected_ms = $restartClock.ElapsedMilliseconds
    } else {
        $process = Start-Process -FilePath $app -WorkingDirectory $installDir -PassThru -RedirectStandardOutput (Join-Path $logs "$Name.stdout.txt") -RedirectStandardError (Join-Path $logs "$Name.stderr.txt")
    }
    try {
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $handle = 0
        $webviews = @()
        while ($clock.Elapsed.TotalSeconds -lt 20) {
            $process.Refresh()
            if ($process.HasExited) { throw "$Name exited early with code $($process.ExitCode)." }
            $handle = $process.MainWindowHandle.ToInt64()
            $webviews = @(Get-CimInstance Win32_Process -Filter "Name='msedgewebview2.exe' AND ParentProcessId=$($process.Id)" |
                Select-Object Name, ProcessId, ParentProcessId)
            if ($handle -ne 0 -and $webviews.Count -gt 0 -and $clock.Elapsed.TotalSeconds -ge 5) { break }
            Start-Sleep -Milliseconds 700
        }
        [ordered]@{ pid = $process.Id; elapsed_ms = $clock.ElapsedMilliseconds; main_window = $handle; webview_children = $webviews } |
            ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $logs "$Name.json")
        if ($handle -eq 0 -or $webviews.Count -eq 0) { throw "$Name did not produce a main window and WebView2 child." }
        $checks[$Name] = 'PASS - process, window and WebView2 child'
    } finally {
        if (!$process.HasExited) {
            [void]$process.CloseMainWindow()
            if (!$process.WaitForExit(3000)) {
                $checks["$Name exit"] = 'Owned test process stopped after window close did not exit'
                $process.Kill()
                [void]$process.WaitForExit(3000)
            }
        }
        $process.Dispose()
    }
}

try {
    $payload = Get-Payload
    $candidate = Join-Path $payload 'Candidate-setup.exe'
    $checks[$phase] = 'PASS'
    if ($stable) {
        $phase = 'stable signatures'
        Assert-ReleaseAuthenticode -Path $candidate -Version $CandidateVersion -Role Installer -AllowUnsigned040:$AllowUnsigned040 -AllowUnsigned041:$AllowUnsigned041
        $feed = Get-Content -LiteralPath (Join-Path $payload 'latest.json') -Raw | ConvertFrom-Json
        $platform = $feed.platforms.'windows-x86_64'
        if ($feed.version -ne $CandidateVersion -or $platform.url -cne "https://github.com/PrithviGhale/REPLAYX/releases/download/v$CandidateVersion/REPLAYX.exe") {
            throw 'The signed update manifest has the wrong release version or installer URL.'
        }
        $sig = Join-Path $logs 'verified-updater.sig'
        Set-Content -LiteralPath $sig -Value $platform.signature -Encoding ascii
        & node (Join-Path $PSScriptRoot '../verify-update-signature.mjs') $candidate $sig --version $CandidateVersion
        if ($LASTEXITCODE -ne 0) { throw 'Stable updater signature verification failed.' }
        $checks[$phase] = 'PASS - final installer and version-bound manifest'
        $evidence.windows_authenticode = if ($AllowUnsigned040 -or $AllowUnsigned041) { "$CandidateVersion unsigned exception; pinned installer bytes" } else { 'valid timestamped Windows signature' }
    }
    if ($IntegrityOnly) { return }

    $phase = 'runner isolation'
    $webviewKey = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
    $webview = @(foreach ($root in @('HKLM:\SOFTWARE\WOW6432Node','HKLM:\SOFTWARE','HKCU:\SOFTWARE')) {
        $key = Join-Path $root $webviewKey
        if (Test-Path -LiteralPath $key) {
            $item = Get-ItemProperty -LiteralPath $key
            if ($item.PSObject.Properties['pv']) { $item.pv }
        }
    })
    $evidence.host = [ordered]@{
        os = $os.Caption; build = $os.BuildNumber; interactive = [Environment]::UserInteractive
        image = $env:ImageVersion; preinstalled_webview2 = $webview
    }
    $installDir = Join-Path $env:LOCALAPPDATA 'REPLAYX'
    $data = Join-Path $env:LOCALAPPDATA 'io.replayx.desktop'
    $settingsPath = Join-Path $data 'settings.json'
    $app = Join-Path $installDir 'replayx.exe'
    $uninstaller = Join-Path $installDir 'uninstall.exe'
    if ($env:REPLAYX_DATA_DIR -or $env:REPLAYX_NATIVE_ALPHA -or @(Get-Registration).Count -or
        (Test-Path -LiteralPath $installDir) -or (Test-Path -LiteralPath $data) -or
        (Test-Path -LiteralPath (Join-Path $env:APPDATA 'io.replayx.desktop')) -or
        (Get-Process -Name replayx -ErrorAction SilentlyContinue)) {
        throw 'Test requires a clean runner profile without installed REPLAYX or an app-data override.'
    }
    $checks[$phase] = 'PASS'

    $legacyPrograms = @('replayx-cli.exe','replayx-gameproxy.exe','replayx-dda-profile.exe','replayx-wgc-profile.exe')
    $expectedLegacyPrograms = if ($Scenario -eq 'alpha4') { $legacyPrograms[0..1] } elseif ($Scenario -in 'alpha9','alpha9-updater') { $legacyPrograms }
    $baselines = @{ alpha4 = 'Alpha4-setup.exe'; alpha6 = 'Alpha6-setup.exe'; alpha9 = 'Alpha9-setup.exe'; 'alpha9-updater' = 'Alpha9-setup.exe'; rc1 = 'RC1-setup.exe'; rc2 = 'RC2-setup.exe'
        v040 = 'V040-setup.exe'; 'v040-updater' = 'V040-setup.exe'; 'v040-live-update' = 'V040-setup.exe' }
    if ($Scenario -ne 'clean') {
        $phase = 'baseline install'
        $baseline = $baselines[$Scenario]
        Invoke-CheckedExe (Join-Path $payload $baseline) @('/S') $phase 120
        Assert-Installed ($pinMembers | Where-Object name -EQ $baseline).version
        if ($Scenario -eq 'alpha6') {
            # Not catalogued before this run: record what Alpha.6 installed; the upgrade must remove all of it.
            $expectedLegacyPrograms = @($legacyPrograms | Where-Object { Test-Path -LiteralPath (Join-Path $installDir $_) -PathType Leaf })
        }
        foreach ($legacy in $expectedLegacyPrograms) {
            if (!(Test-Path -LiteralPath (Join-Path $installDir $legacy) -PathType Leaf)) {
                throw "Expected the archived baseline to install $legacy."
            }
        }
        $checks[$phase] = 'PASS'
    }

    $phase = 'guest fixture'
    $clips = (New-Item -ItemType Directory -Path (Join-Path $work 'clips')).FullName
    $savedClip = Join-Path $clips 'Generated-sample.mkv'
    $fixturePin = $pinMembers | Where-Object name -EQ 'Generated-sample.mkv'
    Copy-Item -LiteralPath (Join-Path $payload $fixturePin.name) -Destination $savedClip
    $settings = [ordered]@{
        output_dir = $clips; replay_hotkey = 'Control+Alt+F10'
        replay_seconds = if ($Scenario -in 'alpha4','alpha6') { 180 } else { 75 }
        close_to_tray = $false; check_updates = $false; tour_done = $true; launch_at_startup = $false
        updates = @{ auto_check = $false; auto_download = $false; auto_install = $false }
    }
    if ($Scenario -eq 'clean') { $settings.settings_version = 6 }
    if ($Scenario -in 'rc1','rc2') {
        $settings.recording_engine = 'native'
        $settings.crosshair = @{ enabled = $false; color = '#22AAEE' }
    }
    if ($fromV040) {
        # A customized 0.4.0 file: shortcuts, crosshair and overlay choices.
        $settings.settings_version = 6
        $settings.recording_hotkey = 'Control+Alt+F9'
        $settings.mute_hotkey = 'Control+Alt+F8'
        $settings.window_hotkey = 'Control+Shift+F11'
        $settings.crosshair = [ordered]@{
            enabled = $false; preset = 'custom'; shape = 'cross'; color = '#22AAEE'; opacity = 0.75; length = 9.0
            thickness = 3.0; gap = 4.0; dot = $true; outline = $true; outline_color = '#101010'
            offset_x = 2; offset_y = -1; hotkey = 'Control+Shift+F5'
        }
        $settings.overlay = [ordered]@{ enabled = $true; position = 'top-left'; opacity = 80; show_replay = $true; show_mic = $false; show_recording = $true; show_timer = $true }
        if ($liveUpdate) {
            # The user's "Update automatically" choice: check, download and install when idle.
            $settings.check_updates = $true
            $settings.updates = [ordered]@{ auto_check = $true; interval_hours = 6; auto_download = $true; auto_install = $true; notify = $true; idle_minutes = 1 }
        }
    }

    if ($Scenario -ne 'clean') {
        New-Item -ItemType Directory -Path $data -Force | Out-Null
        $settings | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $settingsPath -Encoding utf8
        if (!$liveUpdate) {
            $phase = 'baseline startup'
            Test-Startup $phase
            Assert-Fixture
        }
    }
    $phase = if ($Scenario -eq 'clean') { 'clean install' } elseif ($liveUpdate) { 'in-app update from GitHub' } else { 'upgrade install' }
    if ($liveUpdate) {
        # Start the installed 0.4.0 as a user would and wait. Its updater must
        # find the published release on GitHub, download and verify it, and
        # install it when idle; setup then restarts REPLAYX as the candidate.
        $old = Start-Process -FilePath $app -WorkingDirectory $installDir -PassThru
        $evidence.live_update = [ordered]@{ started_pid = $old.Id }
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $updated = $false
        do {
            Start-Sleep -Seconds 2
            $registered = @(Get-Registration | Where-Object version -EQ $CandidateVersion).Count -eq 1
            $fileVersion = if (Test-Path -LiteralPath $app) { (Get-Item -LiteralPath $app).VersionInfo.ProductVersion }
            $running = @(Get-Process -Name replayx -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $app -and $_.Id -ne $old.Id })
            if ($old.HasExited -and !$evidence.live_update.Contains('old_exit_ms')) { $evidence.live_update.old_exit_ms = $clock.ElapsedMilliseconds }
            $updated = $registered -and $fileVersion -eq $CandidateVersion -and $running.Count -gt 0
        } while (!$updated -and $clock.Elapsed.TotalMinutes -lt 12)
        $memoryFile = Join-Path $data 'updates.json'
        if (Test-Path -LiteralPath $memoryFile) { Copy-Item -LiteralPath $memoryFile -Destination (Join-Path $logs 'updates-memory.json') }
        if (!$updated) {
            if (!$old.HasExited) { $old.Kill() }
            throw "The installed 0.4.0 did not update itself to $CandidateVersion within 12 minutes (old process exited: $($old.HasExited); installed $fileVersion)."
        }
        $evidence.live_update.updated_ms = $clock.ElapsedMilliseconds
        $evidence.live_update.restarted_pid = $running[0].Id
    } else {
        $arguments = if ($expectInstallerRestart) { @('/P','/UPDATE','/R','/ARGS') } else { @('/S') }
        Invoke-CheckedExe $candidate $arguments $phase 120
    }
    Assert-Installed $CandidateVersion
    $evidence.legacy_programs_before_upgrade = @($expectedLegacyPrograms | Where-Object { $_ })
    $evidence.legacy_programs_after_upgrade = @($legacyPrograms | Where-Object {
        Test-Path -LiteralPath (Join-Path $installDir $_) -PathType Leaf
    })
    if ($evidence.legacy_programs_after_upgrade.Count) { throw 'The installer left obsolete REPLAYX diagnostic executables.' }
    if ($Scenario -eq 'clean') {
        New-Item -ItemType Directory -Path $data -Force | Out-Null
        $settings | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $settingsPath -Encoding utf8
    }
    Assert-Fixture
    $checks[$phase] = 'PASS'

    $phase = 'installed payload'
    $worker = Join-Path $installDir 'replayx-native-proto.exe'
    if ($CandidateVersion -eq '0.4.0-rc.3') {
        Assert-Hash $app $pins.rc3_app_sha256
        Assert-Hash $worker $pins.rc3_worker_sha256
    } else {
        $evidence.installed_sha256 = [ordered]@{
            app = (Get-FileHash -LiteralPath $app -Algorithm SHA256).Hash
            worker = (Get-FileHash -LiteralPath $worker -Algorithm SHA256).Hash
        }
        Assert-ReleaseAuthenticode -Path $app -Version $CandidateVersion -Role App -AllowUnsigned040:$AllowUnsigned040 -AllowUnsigned041:$AllowUnsigned041
        Assert-ReleaseAuthenticode -Path $worker -Version $CandidateVersion -Role Worker -AllowUnsigned040:$AllowUnsigned040 -AllowUnsigned041:$AllowUnsigned041
    }
    foreach ($media in $pins.runtime) { Assert-Hash (Join-Path $installDir $media.name) $media.sha256 }
    if ($stable) {
        $license = Join-Path $PSScriptRoot '../../tools/ffmpeg-lgpl-v3.txt'
        Assert-Hash (Join-Path $installDir 'media/LICENSE.txt') (Get-FileHash -LiteralPath $license -Algorithm SHA256).Hash
    }
    Invoke-CheckedExe (Join-Path $installDir 'media/ffmpeg.exe') @('-v','error','-xerror','-nostdin','-progress','pipe:1','-i',('"' + $savedClip + '"'),'-map','0','-f','null','NUL') 'installed FFmpeg full decode' 45
    $checks[$phase] = 'PASS'

    $phase = 'candidate startup'
    Test-Startup $phase -InstallerRestart:($expectInstallerRestart -or $liveUpdate)
    Assert-Fixture -Candidate
    $phase = 'uninstall and data retention'
    Invoke-CheckedExe $uninstaller @('/S') 'silent uninstall' 120
    # NSIS launches a temporary uninstaller. Its file deletion precedes registry
    # and shortcut removal, so wait for all three outcomes on the runner.
    $uninstallClock = [Diagnostics.Stopwatch]::StartNew()
    do {
        $registration = @(Get-Registration)
        $installationPresent = Test-Path -LiteralPath $installDir
        $shortcuts = @(foreach ($folder in @([Environment]::GetFolderPath('Programs'), [Environment]::GetFolderPath('DesktopDirectory'))) {
            if ($folder -and (Test-Path -LiteralPath $folder)) {
                Get-ChildItem -LiteralPath $folder -Recurse -File -Filter 'REPLAYX.lnk' | Select-Object -ExpandProperty FullName
            }
        })
        if (!$registration.Count -and !$installationPresent -and !$shortcuts.Count) { break }
        Start-Sleep -Milliseconds 500
    } while ($uninstallClock.Elapsed.TotalSeconds -lt 45)
    $evidence.uninstall_cleanup_ms = $uninstallClock.ElapsedMilliseconds
    $evidence.registration_remaining = $registration
    $evidence.shortcuts_remaining = $shortcuts
    $evidence.install_files_remaining = @(if ($installationPresent) {
        Get-ChildItem -LiteralPath $installDir -Recurse -Force | Select-Object -ExpandProperty FullName
    })
    Assert-Fixture
    $checks['settings and recording after uninstall'] = 'PASS'
    if ($registration.Count -or $installationPresent -or $shortcuts.Count) {
        throw 'Uninstall left application registration, files, or shortcuts after the cleanup timeout.'
    }
    $checks[$phase] = 'PASS'
} catch {
    $checks[$phase] = "FAIL - $($_.Exception.Message)"
    $_ | Out-String | Set-Content -LiteralPath (Join-Path $logs 'failure.txt')
    throw
} finally {
    $evidence | ConvertTo-Json -Depth 9 | Set-Content -LiteralPath (Join-Path $logs 'result.json') -Encoding utf8
    if ($env:GITHUB_STEP_SUMMARY) {
        $summary = @("### REPLAYX installer QA - $Scenario", '', '| Check | Result |', '|---|---|')
        foreach ($entry in $checks.GetEnumerator()) { $summary += "| $($entry.Key) | $($entry.Value -replace '[\r\n|]', ' ') |" }
        $summary += '', 'Scope: Windows Server x64, silent installer lifecycle, and startup signals where available. Windows 11 Home, WebView2 interaction, capture, and production updater installation require separate evidence.'
        $summary | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Encoding utf8
    }
}
