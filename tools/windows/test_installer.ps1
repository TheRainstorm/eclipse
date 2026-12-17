# Exercise only generated package files in a newly owned temporary directory.
param([string]$Installer = (Join-Path $PSScriptRoot 'install.ps1'))
$ErrorActionPreference = 'Stop'
$Installer = (Get-Item -LiteralPath $Installer).FullName
$root = Join-Path $env:TEMP ('uu-installer-test-' + [Guid]::NewGuid().ToString('N'))
$baseFiles = @('uu-gui.exe','uu.exe','libgcc_s_seh-1.dll','libstdc++-6.dll','README.txt','install.ps1',
               'LICENSE','LICENSE-MIT','LICENSE-APACHE','THIRD-PARTY-NOTICES.txt')
$target = Join-Path $root 'installed'
$archive = Join-Path $root 'archive'
$utf8 = New-Object System.Text.UTF8Encoding($false)
function New-TestPackage([string]$Name, [int]$Format = 5) {
    $dir = Join-Path $root $Name
    New-Item -ItemType Directory -Path $dir | Out-Null
    $files = @($baseFiles)
    if ($Format -eq 5) { $files[0]='eclipse.exe'; $files[1]='eclipse-cli.exe' }
    if ($Format -ge 2) { $files += 'libvpl.dll' }
    if ($Format -ge 3) { $files += 'libpyrowave-shared-1.dll' }
    if ($Format -ge 4) { $files += @('uu_plugin_sdk.dll','std-0123456789abcdef.dll') }
    $hashes = @{}
    foreach ($file in $files) {
        if ($file -eq 'install.ps1') { Copy-Item -LiteralPath $Installer -Destination (Join-Path $dir $file) }
        else { [IO.File]::WriteAllText((Join-Path $dir $file), "$Name/$file", $utf8) }
        $hashes[$file] = (Get-FileHash -LiteralPath (Join-Path $dir $file)).Hash.ToLowerInvariant()
    }
    $manifest = @{source_commit=('a' * 40);sha256=$hashes}
    if ($Format -ne 1) { $manifest.format_version = $Format }
    if ($Format -ge 4) { $manifest.plugin_runtime = @('uu_plugin_sdk.dll','std-0123456789abcdef.dll'); $manifest.plugin_sdk_id = 'f' * 64 }
    [IO.File]::WriteAllText((Join-Path $dir 'version.json'), ($manifest | ConvertTo-Json -Depth 4), $utf8)
    return $dir
}
function Assert-Test([bool]$Condition, [string]$Message) {
    if (!$Condition) { throw $Message }
}
function Add-TestPlugin([string]$Directory, [string]$Content, [string]$Identifier = 'wallpaper-collects') {
    $prefix = 'plugins/' + $Identifier + '/'
    $library = 'collects.dll'
    if ($Identifier -eq 'uu') { $library = 'uu_compat.dll' }
    $folder = Join-Path $Directory $prefix
    New-Item -ItemType Directory -Force $folder | Out-Null
    $manifest = Get-Content -LiteralPath (Join-Path $Directory 'version.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    $manifest | Add-Member NoteProperty target 'x86_64-pc-windows-gnu' -Force
    if ($null -eq $manifest.bundled_plugins) { $manifest | Add-Member NoteProperty bundled_plugins ([pscustomobject]@{}) }
    $manifest.bundled_plugins | Add-Member NoteProperty $Identifier $library -Force
    $notices = @('README.md','LICENSE-MIT','LICENSE-APACHE','THIRD-PARTY-NOTICES.txt')
    if ($Identifier -eq 'uu') { $notices += @('LICENSE','ENGINE-THIRD-PARTY-NOTICES.txt') }
    foreach ($name in @($library) + $notices) {
        [IO.File]::WriteAllText((Join-Path $folder $name), "$Content/$name", $utf8)
    }
    $plugin = @{id=$Identifier;name=$Identifier;api_version=1;sdk_id=$manifest.plugin_sdk_id;library=$library;library_sha256=(Get-FileHash -LiteralPath (Join-Path $folder $library)).Hash.ToLowerInvariant()}
    $build = @{target=$manifest.target;sdk_id=$manifest.plugin_sdk_id;source_commit=$manifest.source_commit;application_source_commit=$manifest.source_commit}
    if ($Identifier -eq 'uu') {
        $manifest | Add-Member NoteProperty bundled_plugin_sources ([pscustomobject]@{uu=@{repository='https://github.com/TheRainstorm/uu-client-plugins.git';revision=('b'*40)}}) -Force
        $manifest | Add-Member NoteProperty bundled_plugin_notices ([pscustomobject]@{uu=@('LICENSE','ENGINE-THIRD-PARTY-NOTICES.txt')}) -Force
        $build.source_commit = 'b'*40
        $build.source_repository = 'https://github.com/TheRainstorm/uu-client-plugins.git'
    }
    [IO.File]::WriteAllText((Join-Path $folder 'plugin.json'), ($plugin | ConvertTo-Json), $utf8)
    [IO.File]::WriteAllText((Join-Path $folder 'build.json'), ($build | ConvertTo-Json), $utf8)
    foreach ($file in Get-ChildItem -LiteralPath $folder -File) {
        $manifest.sha256 | Add-Member NoteProperty ($prefix+$file.Name) (Get-FileHash -LiteralPath $file.FullName).Hash.ToLowerInvariant()
    }
    [IO.File]::WriteAllText((Join-Path $Directory 'version.json'), ($manifest | ConvertTo-Json -Depth 8), $utf8)
}
function Get-TestHashes {
    $hashes = @{}
    foreach ($file in Get-ChildItem -LiteralPath $target -File) { $hashes[$file.Name] = (Get-FileHash -LiteralPath $file.FullName).Hash }
    return $hashes
}
function Assert-TestHashes($Expected) {
    $actual = Get-TestHashes
    Assert-Test ($actual.Count -eq $Expected.Count) 'Installed file count changed'
    foreach ($name in $Expected.Keys) { Assert-Test ($actual[$name] -eq $Expected[$name]) "Installed file changed: $name" }
}
try {
    New-Item -ItemType Directory -Path $root | Out-Null
    # Resolve existing temporary-directory aliases before COM normalizes link
    # targets (hosted Windows runners may expose TEMP through an 8.3 path).
    Push-Location -LiteralPath $root
    try { $root = (Get-Location).ProviderPath } finally { Pop-Location }
    $target = Join-Path $root 'installed'
    $archive = Join-Path $root 'archive'
    $old = New-TestPackage 'old'
    $new = New-TestPackage 'new'
    & $Installer -SourceDir $old -InstallDir $target -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null
    [IO.File]::WriteAllText((Join-Path $target 'user-config.json'), 'preserved user settings', $utf8)
    $profile = Join-Path $target 'eclipse-data\data'
    New-Item -ItemType Directory -Path $profile -Force | Out-Null
    [IO.File]::WriteAllText((Join-Path $profile 'gui-settings.json'), 'preserved portable settings', $utf8)
    $before = Get-TestHashes
    # Denying delete on the last DLL forces a failure after earlier EXE/DLL replacements.
    $locked = [IO.File]::Open((Join-Path $target 'libpyrowave-shared-1.dll'), [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $failed = $false
        try { & $Installer -SourceDir $new -InstallDir $target -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null }
        catch { $failed = $true; Assert-Test ($_.Exception.Message -like '*package files were restored*') 'Installer did not report rollback' }
        Assert-Test $failed 'A sharing violation should fail installation'
        Assert-TestHashes $before
    } finally { $locked.Dispose() }
    & $Installer -SourceDir $new -InstallDir $target -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null
    foreach ($file in @('eclipse.exe','eclipse-cli.exe') + @($baseFiles[2..($baseFiles.Count-1)]) + @('libvpl.dll','libpyrowave-shared-1.dll', 'version.json')) {
        Assert-Test ((Get-FileHash -LiteralPath (Join-Path $target $file)).Hash -eq (Get-FileHash -LiteralPath (Join-Path $new $file)).Hash) "New payload mismatch: $file"
    }
    Assert-Test ([IO.File]::ReadAllText((Join-Path $target 'user-config.json')) -eq 'preserved user settings') 'User settings changed'
    Assert-Test ([IO.File]::ReadAllText((Join-Path $profile 'gui-settings.json')) -eq 'preserved portable settings') 'Portable settings changed'
    # This path must not invoke UAC or touch a real service, even if one exists.
    $desktopOnly = (& $Installer -SourceDir $new -InstallDir (Join-Path $root 'desktop-only') -ArchiveRoot $archive -NoShortcut) | ConvertFrom-Json
    Assert-Test ($desktopOnly.ServiceUpdate -eq 'kept-current-service') 'Desktop install attempted to replace the service'
    $portableUpgrade = (& $Installer -SourceDir $new -InstallDir $target -ArchiveRoot $archive -NoShortcut) | ConvertFrom-Json
    Assert-Test ($portableUpgrade.ServiceUpdate -eq 'manual-update-for-profile') 'Portable upgrade attempted a machine-wide service update'
    Assert-Test ([IO.File]::ReadAllText((Join-Path $profile 'gui-settings.json')) -eq 'preserved portable settings') 'Portable upgrade changed settings'
    # Exercise a legal non-canonical input; the installer returns full paths.
    $defaultTarget = Join-Path $root 'installed/../default-archive-installed'
    & $Installer -SourceDir $old -InstallDir $defaultTarget -NoShortcut -SkipServiceUpdate | Out-Null
    $installed = (& $Installer -SourceDir $new -InstallDir $defaultTarget -NoShortcut -SkipServiceUpdate) | ConvertFrom-Json
    $expectedArchiveRoot = [IO.Path]::GetFullPath((Join-Path $defaultTarget '.upgrade-archive'))
    $actualArchiveRoot = [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($installed.Archive))
    Assert-Test ([string]::Equals($actualArchiveRoot, $expectedArchiveRoot, [StringComparison]::OrdinalIgnoreCase)) `
        "Default archive parent mismatch: expected '$expectedArchiveRoot', got '$actualArchiveRoot'"
    Assert-Test (Test-Path -LiteralPath (Join-Path $installed.Archive 'previous/eclipse.exe')) 'Default archive did not preserve old executable'
    # Set-Location does not necessarily update Environment.CurrentDirectory.
    # Source, destination and explicit archive paths must follow the shell.
    $savedLocation = Get-Location
    $savedProcessDirectory = [Environment]::CurrentDirectory
    $otherWorkingDirectory = Join-Path $root 'process-working-directory'
    New-Item -ItemType Directory -Path $otherWorkingDirectory | Out-Null
    try {
        Set-Location -LiteralPath $root
        # Set-Location may expand an NTFS short name such as a temporary profile.
        $shellDirectory = (Get-Location).ProviderPath
        [Environment]::CurrentDirectory = $otherWorkingDirectory
        $relative = (& $Installer -SourceDir 'old' -InstallDir 'relative-installed' -ArchiveRoot 'relative-archive' -NoShortcut -SkipServiceUpdate) | ConvertFrom-Json
        Assert-Test ([string]::Equals($relative.InstallDir, (Join-Path $shellDirectory 'relative-installed'), [StringComparison]::OrdinalIgnoreCase)) "Relative installation mismatch: expected '$(Join-Path $shellDirectory 'relative-installed')', got '$($relative.InstallDir)', shell '$((Get-Location).Path)', process '$([Environment]::CurrentDirectory)'"
        Assert-Test (Test-Path -LiteralPath (Join-Path $root 'relative-installed/eclipse.exe')) 'Relative payload was not installed in the shell location'
        Assert-Test ([string]::Equals([IO.Path]::GetDirectoryName($relative.Archive), (Join-Path $shellDirectory 'relative-archive'), [StringComparison]::OrdinalIgnoreCase)) "Relative archive mismatch: expected '$(Join-Path $shellDirectory 'relative-archive')', got '$([IO.Path]::GetDirectoryName($relative.Archive))'"
        Assert-Test (!(Test-Path -LiteralPath (Join-Path $otherWorkingDirectory 'relative-installed'))) 'Installation leaked into the process working directory'
    } finally {
        Set-Location -LiteralPath $savedLocation.Path
        [Environment]::CurrentDirectory = $savedProcessDirectory
    }
    $failed = $false
    try { & $Installer -SourceDir $old -InstallDir ([IO.Path]::GetPathRoot($root)) -NoShortcut -SkipServiceUpdate | Out-Null }
    catch { $failed = $true; Assert-Test ($_.Exception.Message -like '*drive root*') 'Drive root rejection was not explicit' }
    Assert-Test $failed 'Drive root installation should be rejected before mutation'
    # Validation failures must occur before touching any installed payload.
    $before = Get-TestHashes
    [IO.File]::WriteAllText((Join-Path $old 'eclipse-cli.exe'), 'corrupt payload', $utf8)
    $failed = $false
    try { & $Installer -SourceDir $old -InstallDir $target -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null }
    catch { $failed = $true }
    Assert-Test $failed 'Corrupt payload was accepted'
    Assert-TestHashes $before
    $legacy = New-TestPackage 'legacy' 1
    & $Installer -SourceDir $legacy -InstallDir $target -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null
    Assert-Test ((Get-FileHash -LiteralPath (Join-Path $target 'uu.exe')).Hash -eq (Get-FileHash -LiteralPath (Join-Path $legacy 'uu.exe')).Hash) 'Legacy bundle did not install'
    # Renaming the product archives old binaries and preserves user files.
    $previousSdk = New-TestPackage 'previous-sdk' 4
    $renamedTarget = Join-Path $root 'renamed-installed'
    & $Installer -SourceDir $previousSdk -InstallDir $renamedTarget -NoShortcut -SkipServiceUpdate | Out-Null
    [IO.File]::WriteAllText((Join-Path $renamedTarget 'user-config.json'), 'keep configuration', $utf8)
    $renamed = (& $Installer -SourceDir $new -InstallDir $renamedTarget -NoShortcut -SkipServiceUpdate) | ConvertFrom-Json
    Assert-Test (Test-Path -LiteralPath (Join-Path $renamedTarget 'eclipse.exe')) 'Renamed GUI missing'
    Assert-Test (!(Test-Path -LiteralPath (Join-Path $renamedTarget 'uu-gui.exe'))) 'Legacy GUI left in active installation'
    Assert-Test (!(Test-Path -LiteralPath (Join-Path $renamedTarget 'uu.exe'))) 'Legacy CLI left in active installation'
    Assert-Test (Test-Path -LiteralPath (Join-Path $renamed.Archive 'previous/uu-gui.exe')) 'Legacy GUI was not archived'
    Assert-Test ([IO.File]::ReadAllText((Join-Path $renamedTarget 'user-config.json')) -eq 'keep configuration') 'Renaming changed user configuration'
    $pluginOld = New-TestPackage 'plugin-old'; Add-TestPlugin $pluginOld 'old plugin'; Add-TestPlugin $pluginOld 'old UU' 'uu'
    $pluginNew = New-TestPackage 'plugin-new'; Add-TestPlugin $pluginNew 'new plugin'; Add-TestPlugin $pluginNew 'new UU' 'uu'
    $pluginTarget = Join-Path $root 'plugin-installed'
    & $Installer -SourceDir $pluginOld -InstallDir $pluginTarget -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null
    $pluginFile = Join-Path $pluginTarget 'plugins/wallpaper-collects/collects.dll'
    $oldPluginHash = (Get-FileHash -LiteralPath $pluginFile).Hash
    $lockedPlugin = [IO.File]::Open($pluginFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $failed = $false
        try { & $Installer -SourceDir $pluginNew -InstallDir $pluginTarget -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null }
        catch { $failed = $true }
        Assert-Test $failed 'A locked bundled plugin must prevent an incomplete upgrade'
        Assert-Test ((Get-FileHash -LiteralPath $pluginFile).Hash -eq $oldPluginHash) 'Failed upgrade changed the previous plugin'
    } finally { $lockedPlugin.Dispose() }
    & $Installer -SourceDir $pluginNew -InstallDir $pluginTarget -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null
    Assert-Test ((Get-FileHash -LiteralPath $pluginFile).Hash -eq (Get-FileHash -LiteralPath (Join-Path $pluginNew 'plugins/wallpaper-collects/collects.dll')).Hash) 'Bundled plugin was omitted during upgrade'
    Assert-Test (Test-Path -LiteralPath (Join-Path $pluginTarget 'plugins/uu/ENGINE-THIRD-PARTY-NOTICES.txt')) 'UU engine notice was omitted during upgrade'
    Assert-Test (!(Test-Path -LiteralPath (Join-Path $pluginTarget 'eclipse-data/data/plugins/settings.json'))) 'Bundled plugin was enabled implicitly'
    $before = Get-TestHashes
    $unknown = New-TestPackage 'unsupported' 6
    $failed = $false
    try { & $Installer -SourceDir $unknown -InstallDir $target -ArchiveRoot $archive -NoShortcut -SkipServiceUpdate | Out-Null }
    catch { $failed = $true }
    Assert-Test $failed 'Unknown package format was accepted'
    Assert-TestHashes $before
    # Load only function declarations, then exercise real COM shortcuts entirely
    # inside this test directory. Never scan the user's desktop or Start menu.
    $tokens = $null; $parseErrors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile($Installer, [ref]$tokens, [ref]$parseErrors)
    Assert-Test ($parseErrors.Count -eq 0) 'Installer has PowerShell parser errors'
    $ast.FindAll({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] }, $false) |
        ForEach-Object { Invoke-Expression $_.Extent.Text }
    $links = Join-Path $root 'shortcuts'
    New-Item -ItemType Directory -Path $links | Out-Null
    $shell = New-Object -ComObject WScript.Shell
    $oldExe = [IO.Path]::GetFullPath((Join-Path $root 'previous/uu-gui.exe'))
    $newExe = Join-Path $renamedTarget 'eclipse.exe'
    $ownedTargets = @($oldExe, $newExe)
    $unrelated = Join-Path $links 'Eclipse.lnk'
    $link = $shell.CreateShortcut($unrelated)
    $link.TargetPath = Join-Path $root 'another-program/eclipse.exe'; $link.Save()
    $unrelatedHash = (Get-FileHash -LiteralPath $unrelated).Hash
    $legacyLink = Join-Path $links 'uu-client.lnk'
    $link = $shell.CreateShortcut($legacyLink); $link.TargetPath = $oldExe; $link.Save()
    Update-EclipseShortcut $shell $unrelated $ownedTargets $renamedTarget 'eclipse.exe'
    Update-EclipseShortcut $shell $legacyLink $ownedTargets $renamedTarget 'eclipse.exe'
    Assert-Test ((Get-FileHash -LiteralPath $unrelated).Hash -eq $unrelatedHash) 'Unrelated shortcut changed'
    Assert-Test (!(Test-Path -LiteralPath $legacyLink)) 'Legacy shortcut name remains'
    $migrated = Join-Path $links 'Eclipse (1).lnk'
    $actualTarget = $shell.CreateShortcut($migrated).TargetPath
    Assert-Test ($actualTarget -eq $newExe) "Owned shortcut was not migrated: expected '$newExe', got '$actualTarget'"
    Assert-Test ((Resolve-EclipseShortcut $shell $links $ownedTargets) -eq $migrated) 'Repeated installation duplicated its shortcut'
    Assert-Test ($shell.CreateShortcut($migrated).WorkingDirectory -eq $renamedTarget) 'Shortcut working directory mismatch'
    [pscustomobject]@{passed=$true;rollback=$true;legacy=$true;shortcuts=$true;user_configuration_preserved=$true;user_processes_stopped=$false} | ConvertTo-Json -Compress
} finally {
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
}
