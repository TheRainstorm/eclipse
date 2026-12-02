# Run only after the application's GitHub/tag and archive SHA-256 checks.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = $env:ECLIPSE_UPDATE_ARCHIVE
$stage = Join-Path ([IO.Path]::GetDirectoryName($archive)) 'unpacked'
[IO.Directory]::CreateDirectory($stage) | Out-Null
$zip = [IO.Compression.ZipFile]::OpenRead($archive)
try {
    if ($zip.Entries.Count -gt 256) { throw 'Too many Windows package entries' }
    $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $total = [int64]0
    foreach ($entry in $zip.Entries) {
        $parts = $entry.FullName.Split('/')
        foreach ($part in $parts) {
            if ($part -notmatch '^[A-Za-z0-9._+-]+$' -or $part -in @('.', '..') -or $part.EndsWith('.') -or
                $part -match '^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])([.]|$)') { throw 'Unsafe Windows package entry' }
        }
        if (!$seen.Add($entry.FullName)) { throw 'Duplicate Windows package entry' }
        $total += $entry.Length
        if ($total -gt 768MB) { throw 'Unpacked Windows package is too large' }
        $dest = Join-Path $stage ($parts -join [IO.Path]::DirectorySeparatorChar)
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dest)) | Out-Null
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dest, $false)
    }
} finally { $zip.Dispose() }
$manifest = Join-Path $stage 'version.json'
if ((Get-Item -LiteralPath $manifest).Length -gt 64KB) { throw 'Oversized Windows package manifest' }
$meta = Get-Content -LiteralPath $manifest -Encoding UTF8 -Raw | ConvertFrom-Json
if ($meta.source_commit -cne $env:ECLIPSE_UPDATE_REVISION -or $meta.format_version -ne 5 -or
    $meta.target -cne 'x86_64-pc-windows-gnu') { throw 'Windows package does not match the verified release tag' }
& (Join-Path $stage 'install.ps1') -SourceDir $stage -InstallDir $env:ECLIPSE_UPDATE_DESTINATION -NoShortcut
