#Requires -Version 7.2
# Run from a dedicated, signed-in Windows desktop. See docs/firmware-runner.md.
[CmdletBinding()]
param(
    [ValidateSet('Check', 'Install', 'Start')]
    [string]$Mode = 'Check',
    [string]$RunnerDir,
    [string]$RuntimeDir = $env:WSM_RUNTIME_DIR,
    [string]$ReimsDll = $env:WSM_REIMS_DLL
)
$ErrorActionPreference = 'Stop'
$organization = 'https://github.com/teamCreating'
$group = 'wsm-firmware'
$label = 'wsm-interactive'

if (!$IsWindows -or [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture -ne 'X64' -or
    [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
    throw 'Use x64 PowerShell on Windows x64.'
}

function Test-UnderDirectory([string]$Parent, [string]$Child) {
    $relative = [IO.Path]::GetRelativePath($Parent, $Child)
    return ![IO.Path]::IsPathRooted($relative) -and $relative -ne '..' -and !$relative.StartsWith('..\')
}

if ($Mode -ne 'Check') {
    if (!$RunnerDir -or ![IO.Path]::IsPathFullyQualified($RunnerDir)) {
        throw 'Specify an absolute -RunnerDir outside the checkout.'
    }
    $RunnerDir = [IO.Path]::GetFullPath($RunnerDir)
    if (Test-UnderDirectory (Split-Path $PSScriptRoot) $RunnerDir) {
        throw 'Keep the Actions runner outside the WSM checkout.'
    }
}

if ($Mode -eq 'Install') {
    # Pin the upstream Windows x64 archive and verify it before extracting anything.
    $version = '2.339.1'
    $sha256 = 'f9db00513c1fd98332b2a58c3a4ddc9598074e90f729f465c71a3057048ec54d'
    $uri = "https://github.com/actions/runner/releases/download/v$version/actions-runner-win-x64-$version.zip"
    if (Test-Path -LiteralPath $RunnerDir) { throw 'Use a new directory for a fresh runner.' }
    $archive = [IO.Path]::GetTempFileName()
    try {
        Invoke-WebRequest -Uri $uri -OutFile $archive
        if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha256) {
            throw 'The GitHub Actions runner archive failed SHA-256 verification.'
        }
        [void](New-Item -ItemType Directory -Path $RunnerDir)
        [IO.Compression.ZipFile]::ExtractToDirectory($archive, $RunnerDir)
    } finally {
        Remove-Item -LiteralPath $archive
    }
    Write-Host "Installed GitHub Actions runner $version. No runner has been registered."
    return
}

if (![Environment]::UserInteractive -or (Get-Process -Id $PID).SessionId -eq 0) {
    throw 'Start the runner in a signed-in desktop session, outside Windows services.'
}
if (!('WsmInputDesktop' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class WsmInputDesktop {
    [DllImport("user32.dll", SetLastError = true)]
    public static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
    [DllImport("user32.dll")]
    public static extern bool CloseDesktop(IntPtr desktop);
}
'@
}
$desktop = [WsmInputDesktop]::OpenInputDesktop(0, $false, 1) # DESKTOP_READOBJECTS
if ($desktop -eq [IntPtr]::Zero) { throw 'Unlock the Windows desktop before starting the job.' }
[void][WsmInputDesktop]::CloseDesktop($desktop)
foreach ($tool in 'git.exe', 'rustup.exe', 'cmake.exe', 'pwsh.exe') {
    [void](Get-Command $tool -CommandType Application -ErrorAction Stop)
}
if (!$RuntimeDir -or ![IO.Path]::IsPathFullyQualified($RuntimeDir) -or
    !(Test-Path -LiteralPath (Join-Path $RuntimeDir 'manifest.json') -PathType Leaf) -or
    !(Test-Path -LiteralPath (Join-Path $RuntimeDir 'rootfs/sbin/launchd') -PathType Leaf) -or
    !(Test-Path -LiteralPath (Join-Path $RuntimeDir 'cache/dyld_shared_cache_arm64e') -PathType Leaf)) {
    throw 'Set WSM_RUNTIME_DIR to an absolute path to the prepared Apple runtime.'
}
if (!$ReimsDll -or ![IO.Path]::IsPathFullyQualified($ReimsDll) -or
    !(Test-Path -LiteralPath $ReimsDll -PathType Leaf) -or
    !(Test-Path -LiteralPath (Join-Path (Split-Path $ReimsDll) 'GPUBundles/reims-graphics.bundle/Contents/MacOS/reims-graphics') -PathType Leaf)) {
    throw 'Set WSM_REIMS_DLL to the absolute DLL path with its adjacent GPUBundles directory.'
}
if ($Mode -eq 'Check') {
    Write-Host 'Interactive desktop, build tools and local firmware paths are ready.'
    return
}

if (Test-Path Env:ACTIONS_RUNNER_INPUT_TOKEN) {
    throw 'Remove ACTIONS_RUNNER_INPUT_TOKEN before starting the interactive runner.'
}
if ((Test-UnderDirectory $RunnerDir $RuntimeDir) -or (Test-UnderDirectory $RunnerDir $ReimsDll)) {
    throw 'Store the firmware and graphics backend outside the disposable runner directory.'
}
foreach ($file in 'config.cmd', 'run.cmd') {
    if (!(Test-Path -LiteralPath (Join-Path $RunnerDir $file) -PathType Leaf)) {
        throw 'Install the official Windows x64 runner first.'
    }
}
$oldRuntime = $env:WSM_RUNTIME_DIR
$oldDll = $env:WSM_REIMS_DLL
Push-Location -LiteralPath $RunnerDir
try {
    if (Test-Path -LiteralPath '.service') { throw 'A Windows service cannot host this job.' }
    if (!(Test-Path -LiteralPath '.runner')) {
        # Keep the temporary organization registration token out of argv and job environments.
        $token = Read-Host 'GitHub organization runner registration token' -AsSecureString
        try {
            if (!$token.Length) { throw 'Missing registration token.' }
            $env:ACTIONS_RUNNER_INPUT_TOKEN = [Net.NetworkCredential]::new('', $token).Password
            $config = @('--unattended', '--ephemeral', '--url', $organization, '--runnergroup', $group,
                        '--labels', $label, '--work', '_work', '--name', "wsm-$([guid]::NewGuid().ToString('N'))")
            & .\config.cmd @config
            if ($LASTEXITCODE) { throw "Runner registration failed ($LASTEXITCODE)." }
        } finally {
            Remove-Item Env:ACTIONS_RUNNER_INPUT_TOKEN -ErrorAction SilentlyContinue
            $token.Dispose()
        }
    }
    $settings = Get-Content -LiteralPath '.runner' -Raw | ConvertFrom-Json
    if ($settings.gitHubUrl -ne $organization -or $settings.poolName -ne $group -or $settings.ephemeral -ne $true) {
        throw 'Expected an ephemeral teamCreating runner in the wsm-firmware group.'
    }
    $env:WSM_RUNTIME_DIR = $RuntimeDir
    $env:WSM_REIMS_DLL = $ReimsDll
    & .\run.cmd
    if ($LASTEXITCODE) { throw "Runner exited with code $LASTEXITCODE." }
} finally {
    $env:WSM_RUNTIME_DIR = $oldRuntime
    $env:WSM_REIMS_DLL = $oldDll
    Pop-Location
}
