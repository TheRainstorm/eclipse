# Verify archive structure, manifest, and every file's SHA-256 before inspecting or installing.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = $env:ECLIPSE_UPDATE_ARCHIVE
$mode = if ([string]::IsNullOrWhiteSpace($env:ECLIPSE_UPDATE_MODE)) { 'install' } else { $env:ECLIPSE_UPDATE_MODE }
$expectedRevision = $env:ECLIPSE_UPDATE_REVISION
$expectedVersion = $env:ECLIPSE_UPDATE_VERSION
$stage = Join-Path ([IO.Path]::GetTempPath()) ('eclipse-update-unpack-' + [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($stage) | Out-Null
try {
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        if ($zip.Entries.Count -gt 256) { throw 'Too many Windows package entries' }
        $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
        $total = [int64]0
        foreach ($entry in $zip.Entries) {
            $name = $entry.FullName
            if ($name.EndsWith('/')) {
                $trimmed = $name.TrimEnd('/')
                if ([string]::IsNullOrEmpty($trimmed)) { throw 'Unsafe Windows package entry' }
                foreach ($part in $trimmed.Split('/')) {
                    if ($part -notmatch '^[A-Za-z0-9._+-]+$' -or $part -in @('.', '..') -or $part.EndsWith('.') -or
                        $part -match '^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])([.]|$)') { throw 'Unsafe Windows package entry' }
                }
                continue
            }
            $parts = $name.Split('/')
            foreach ($part in $parts) {
                if ($part -notmatch '^[A-Za-z0-9._+-]+$' -or $part -in @('.', '..') -or $part.EndsWith('.') -or
                    $part -match '^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])([.]|$)') { throw 'Unsafe Windows package entry' }
            }
            if (!$seen.Add($name)) { throw 'Duplicate Windows package entry' }
            $total += $entry.Length
            if ($total -gt 768MB) { throw 'Unpacked Windows package is too large' }
            $dest = Join-Path $stage ($parts -join [IO.Path]::DirectorySeparatorChar)
            [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dest)) | Out-Null
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dest, $false)
        }
    } finally { $zip.Dispose() }
    $manifest = Join-Path $stage 'version.json'
    if (!(Test-Path -LiteralPath $manifest -PathType Leaf)) { throw 'Missing Windows package manifest (version.json)' }
    if ((Get-Item -LiteralPath $manifest).Length -gt 64KB) { throw 'Oversized Windows package manifest' }
    $meta = Get-Content -LiteralPath $manifest -Encoding UTF8 -Raw | ConvertFrom-Json
    if ($meta.format_version -ne 5 -or $meta.target -cne 'x86_64-pc-windows-gnu' -or
        $meta.source_commit -cnotmatch '^[0-9a-f]{40}$') {
        throw 'Incompatible Windows package manifest'
    }
    if (![string]::IsNullOrWhiteSpace($expectedRevision) -and $meta.source_commit -cne $expectedRevision) {
        throw 'Windows package commit does not match the verified release'
    }
    if (![string]::IsNullOrWhiteSpace($expectedVersion) -and $meta.client_version -cne $expectedVersion) {
        throw 'Windows package version does not match the expected release'
    }
    if ($null -eq $meta.sha256 -or $meta.sha256 -isnot [pscustomobject]) {
        throw 'Missing Windows package file checksums'
    }
    $props = @($meta.sha256.PSObject.Properties)
    if ($props.Count -eq 0 -or ($props.Name -notcontains 'install.ps1') -or ($props.Name -notcontains 'eclipse.exe')) {
        throw 'Incomplete Windows package file checksums'
    }
    foreach ($entry in $props) {
        $rel = [string]$entry.Name
        $want = [string]$entry.Value
        if ($want -cnotmatch '^[0-9a-f]{64}$') { throw "Invalid checksum entry: $rel" }
        $relParts = $rel.Split('/')
        foreach ($part in $relParts) {
            if ($part -notmatch '^[A-Za-z0-9._+-]+$' -or $part -in @('.', '..')) { throw "Unsafe checksum path: $rel" }
        }
        $filePath = Join-Path $stage ($relParts -join [IO.Path]::DirectorySeparatorChar)
        if (!(Test-Path -LiteralPath $filePath -PathType Leaf)) { throw "Missing packaged file: $rel" }
        $actual = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -cne $want) { throw "Package file checksum mismatch: $rel" }
    }
    if ($mode -ceq 'inspect') {
        $summary = [ordered]@{
            client_version = if ($null -ne $meta.client_version) { [string]$meta.client_version } else { '' }
            service_version = if ($null -ne $meta.service_version) { [string]$meta.service_version } else { '' }
            source_commit = [string]$meta.source_commit
            built_at_utc = if ($null -ne $meta.built_at_utc) { [string]$meta.built_at_utc } else { '' }
            file_count = $props.Count
        }
        [Console]::Out.WriteLine(($summary | ConvertTo-Json -Compress))
    } elseif ($mode -ceq 'install') {
        & (Join-Path $stage 'install.ps1') -SourceDir $stage -InstallDir $env:ECLIPSE_UPDATE_DESTINATION -NoShortcut
    } else {
        throw "Unknown update mode: $mode"
    }
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
