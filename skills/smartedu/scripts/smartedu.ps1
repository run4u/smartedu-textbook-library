[CmdletBinding()]
param(
    [ValidateSet('search', 'session', 'download', 'task', 'version')]
    [string]$Command,
    [string]$Query,
    [string]$ContentId,
    [string]$TaskId,
    [string]$LitePath,
    [switch]$DownloadLite,
    [switch]$Help
)

$ErrorActionPreference = 'Stop'

function Open-SmartEduPipe([string]$PipeName, [int]$TimeoutMs) {
    $pipe = [IO.Pipes.NamedPipeClientStream]::new('.', $PipeName, [IO.Pipes.PipeDirection]::InOut,
        [IO.Pipes.PipeOptions]::Asynchronous, [Security.Principal.TokenImpersonationLevel]::Identification)
    try {
        $pipe.Connect($TimeoutMs)
        return $pipe
    } catch {
        $pipe.Dispose()
        throw
    }
}

function Get-SmartEduLite {
    $executableName = 'smartedu-library-lite.exe'
    if ($LitePath) { return (Get-Item -LiteralPath $LitePath -ErrorAction Stop).FullName }
    $bundled = Join-Path $PSScriptRoot $executableName
    if (Test-Path -LiteralPath $bundled -PathType Leaf) { return $bundled }

    $tag = 'lite-v0.1.3-alpha.1-cli.2'
    $assetName = 'SmartEdu-Textbook-Library-Lite-Windows-x64-portable.zip'
    $expectedHash = '1c404969dffe0d48ec9d9554f470c7ba8d5d0ce76240b0a6e007a78ce7ba59af'
    $install = Join-Path $env:LOCALAPPDATA "SmartEduLiteSkill/$tag"
    $executable = Join-Path $install $executableName
    if (Test-Path -LiteralPath $executable -PathType Leaf) { return $executable }
    if (!$DownloadLite) { throw 'A CLI-enabled Lite build is required. Pass -LitePath or use -DownloadLite to fetch the Lite release.' }

    $assetUrls = @()
    try {
        $releaseInfo = Invoke-RestMethod -Uri "https://gitee.com/api/v5/repos/leeyee_pl/smartedu-textbook-library/releases/tags/$tag" -TimeoutSec 30
        $giteeAsset = @($releaseInfo.assets | Where-Object { $_.name -eq $assetName }) | Select-Object -First 1
        $giteeAssetUrl = $giteeAsset.browser_download_url
        if (!$giteeAssetUrl) { $giteeAssetUrl = $giteeAsset.browserDownloadUrl }
        if (!$giteeAssetUrl) { throw "Gitee release does not contain $assetName." }
        $assetUrls += $giteeAssetUrl
    } catch {
        $lookupError = "Gitee release lookup failed: $($_.Exception.Message)"
    }
    $assetUrls += "https://github.com/run4u/smartedu-textbook-library/releases/download/$tag/$assetName"
    [IO.Directory]::CreateDirectory($install) | Out-Null
    $archive = Join-Path $install "$([guid]::NewGuid()).zip"
    $staged = "$archive.exe"
    try {
        $downloaded = $false
        $downloadErrors = @()
        if ($lookupError) { $downloadErrors += $lookupError }
        foreach ($assetUrl in $assetUrls) {
            try {
                Invoke-WebRequest -UseBasicParsing -Uri $assetUrl -OutFile $archive -TimeoutSec 120
                if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine $expectedHash) {
                    throw 'Lite portable ZIP SHA-256 mismatch.'
                }
                $downloaded = $true
                break
            } catch {
                $downloadErrors += "$assetUrl : $($_.Exception.Message)"
                [IO.File]::Delete($archive)
            }
        }
        if (!$downloaded) { throw "Could not download a verified Lite ZIP from Gitee or GitHub. $($downloadErrors -join ' | ')" }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            $entry = $zip.GetEntry($executableName)
            if (!$entry -or $entry.Length -lt 1 -or $entry.Length -gt 100MB) { throw 'Unexpected Lite executable in ZIP.' }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $staged)
        } finally { $zip.Dispose() }
        try { [IO.File]::Move($staged, $executable) } catch [IO.IOException] {
            if (!(Test-Path -LiteralPath $executable -PathType Leaf)) { throw }
        }
    } finally {
        [IO.File]::Delete($archive)
        [IO.File]::Delete($staged)
    }
    return $executable
}

if ($Help -or !$Command) {
    Write-Output @'
smartedu.ps1 search -Query 'term1 term2'
smartedu.ps1 session
smartedu.ps1 download -ContentId 'full-id[,full-id]'
smartedu.ps1 task -TaskId 'lite-task-...'
smartedu.ps1 version

Pass -LitePath to launch a specific CLI-enabled Lite executable, or -DownloadLite to fetch the pinned portable release.
All commands return JSON. Sign in through the Lite window before submitting downloads.
'@
    return
}

$pipe = $null
try {
    if ($env:OS -ne 'Windows_NT') { throw 'SmartEdu Lite CLI requires a local Windows desktop.' }
    $request = @{ command = $Command.ToLowerInvariant() }
    switch ($Command) {
        'search' {
            if ([string]::IsNullOrWhiteSpace($Query)) { throw 'Pass a search query with -Query.' }
            $request.terms = @($Query.Trim() -split '\s+')
        }
        'download' {
            $ids = @($ContentId -split ',' | ForEach-Object { $_.Trim() })
            if (!$ContentId -or $ids.Count -gt 20 -or @($ids | Where-Object { $_ -notmatch '^[a-zA-Z0-9_-]{1,64}$' }).Count) {
                throw 'Pass 1 to 20 full content IDs with -ContentId, separated by commas.'
            }
            $request.command = 'queue_add'
            $request.ids = $ids
        }
        'task' {
            if ($TaskId -notmatch '^lite-task-[0-9-]+$') { throw 'Pass a task ID returned by download with -TaskId.' }
            $request.id = $TaskId
        }
    }

    $utf8 = [Text.UTF8Encoding]::new($false, $true)
    $payload = ($request | ConvertTo-Json -Compress) + "`n"
    if ($utf8.GetByteCount($payload) -gt 4096) { throw 'CLI request is too long.' }
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $pipeName = "smartedu-library-lite-v1-$sid"
    try { $pipe = Open-SmartEduPipe $pipeName 300 } catch [TimeoutException] {
        if (!(Get-Process -Name 'smartedu-library-lite' -ErrorAction SilentlyContinue)) {
            $executable = Get-SmartEduLite
            Start-Process -FilePath $executable -WorkingDirectory ([IO.Path]::GetDirectoryName($executable)) -WindowStyle Normal
        }
        try { $pipe = Open-SmartEduPipe $pipeName 15000 } catch [TimeoutException] {
            throw 'Could not connect to Lite. Close any older Lite window and open a CLI-enabled build.'
        }
    }

    $bytes = $utf8.GetBytes($payload)
    $pipe.Write($bytes, 0, $bytes.Length)
    $reader = [IO.StreamReader]::new($pipe, $utf8, $false, 4096, $true)
    try {
        $read = $reader.ReadLineAsync()
        if (!$read.Wait(120000)) { throw 'Lite response timed out. Check the Lite queue before submitting again.' }
        $response = $read.GetAwaiter().GetResult()
        if (!$response) { throw 'Lite disconnected before returning a result.' }
        try { $pipe.WriteByte(1) } catch [IO.IOException] { }
    } finally { $reader.Dispose() }
    $result = ConvertFrom-Json -InputObject $response
    if ($result.ok -isnot [bool]) { throw 'Unrecognized Lite response.' }
    Write-Output $response
    if (!$result.ok) { exit 1 }
} catch {
    Write-Output (@{ ok = $false; error = $_.Exception.Message } | ConvertTo-Json -Compress)
    exit 1
} finally {
    if ($pipe) { $pipe.Dispose() }
}
