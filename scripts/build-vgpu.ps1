# Build reims-vgpu's Vulkan platform and stage its guest Metal bundle.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$reims = '85d71eb0220e3e71d7670c792057a36fe324b54c'
$metal = '1d75f200c12d139ebdf0ed71e0e1db5debbe4f61'

function Get-PinnedSource([string]$Name, [string]$Revision) {
    $dir = "target/$Name"
    if (!(Test-Path -LiteralPath $dir)) {
        git init --quiet $dir
        if ($LASTEXITCODE) { throw "git init failed for $dir" }
    }
    if (!(Test-Path -LiteralPath "$dir/.git")) { throw "Unexpected directory at $dir" }
    $head = git -C $dir rev-parse -q --verify HEAD
    if (!$head) {
        git -C $dir fetch --depth 1 "https://github.com/steelbrain/$Name.git" $Revision
        if ($LASTEXITCODE) { throw "Cannot fetch $Name $Revision" }
        git -C $dir checkout --detach FETCH_HEAD
        if ($LASTEXITCODE) { throw "Cannot check out $Name" }
        $head = git -C $dir rev-parse HEAD
    }
    if ($head -ne $Revision) { throw "$dir must be at $Revision" }
    $changes = git -C $dir status --porcelain -uall
    if ($LASTEXITCODE -or ($changes -and !($Name -eq 'reims-vgpu' -and ($changes -join '') -eq ' M Cargo.toml'))) {
        throw "Unexpected changes in $dir"
    }
}

function Export-GraphicsLicenses {
    $dir = 'target/wsm-vgpu/release/licenses'
    [void][IO.Directory]::CreateDirectory((Join-Path $PWD $dir))
    Copy-Item -LiteralPath 'LICENSE' -Destination "$dir/WSM-MIT.txt"
    Copy-Item -LiteralPath 'target/reims-vgpu/LICENSE' -Destination "$dir/reims-vgpu.txt"
    Copy-Item -LiteralPath 'target/metal2vulkan/LICENSE' -Destination "$dir/metal2vulkan.txt"
    # Both upstreams supply the same GPLv3 and LGPLv3 texts.
    Copy-Item -LiteralPath 'target/reims-vgpu/LICENSES/GPL-3.0-or-later.txt',
        'target/reims-vgpu/LICENSES/LGPL-3.0-or-later.txt' -Destination $dir
    @"
wsm_reims.dll uses reims-vgpu and metal2vulkan under LGPL-3.0-or-later.
reims-graphics.bundle comes from reims-vgpu under the same license.
The MIT license applies to WSM's own bridge source.

https://github.com/steelbrain/reims-vgpu/tree/$reims
https://github.com/steelbrain/metal2vulkan/tree/$metal
"@ | Set-Content -LiteralPath "$dir/NOTICE.txt" -Encoding ascii
}

function Export-ReimsGuestBundle {
    # Upstream's prebuilt arm64e payload embeds the universal Mach-O and
    # associated resources as immutable arrays. Never run or load the kext.
    # These byte ranges belong only to this exact pinned image.
    $image = (Resolve-Path 'target/reims-vgpu/guest/prebuilt-arm64e/RgfxGate.kext/Contents/MacOS/RgfxGate').Path
    $expected = 'd0eeddc789d2235d3b5aa2771acf7678ec3a12a1b7e1b746a556226905795339'
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $image).Hash -ne $expected) {
        throw 'Unexpected reims-graphics payload'
    }
    $bytes = [IO.File]::ReadAllBytes($image)
    $root = Join-Path $PWD 'target/wsm-vgpu/release/GPUBundles/reims-graphics.bundle/Contents'
    $files = [ordered]@{
        'Info.plist' = @(5747, 886)
        'MacOS/reims-graphics' = @(6663, 4795104)
        'Resources/wire-version-3' = @(0, 0)
        '_CodeSignature/CodeResources' = @(4801802, 2450)
    }
    foreach ($entry in $files.GetEnumerator()) {
        $path = Join-Path $root $entry.Key
        [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($path))
        $offset, $size = $entry.Value
        $part = [byte[]]::new($size)
        [Array]::Copy($bytes, $offset, $part, 0, $size)
        [IO.File]::WriteAllBytes($path, $part)
    }
}

Push-Location (Join-Path $PSScriptRoot '..')
$priorHome = $env:CARGO_HOME
$priorGenerator = $env:CMAKE_GENERATOR
$priorPath = $env:PATH
try {
    Get-PinnedSource 'metal2vulkan' $metal
    Get-PinnedSource 'reims-vgpu' $reims
    # Resolve the two git references against the same shallow checkout.
    # Verify the manifest both before and after the change, including reruns.
    $manifest = (Resolve-Path 'target/reims-vgpu/Cargo.toml').Path
    $patched = 'a829f7afe32f56e49f48f9af9bf33a3577c8d32e'
    $actual = git -C target/reims-vgpu hash-object Cargo.toml
    if ($actual -eq '9d5c63eb330b1509c0022ad7a9a6ce6fe3a1028b') {
        $contents = [IO.File]::ReadAllText($manifest)
        foreach ($crate in @('metal2vulkan','metal2vulkan-runtime')) {
            $gitDep = '{0} = {{ git = "https://github.com/steelbrain/metal2vulkan", rev = "{1}" }}' -f $crate,$metal
            $pathDep = '{0} = {{ path = "../metal2vulkan/crates/{0}" }}' -f $crate
            $contents = $contents.Replace($gitDep, $pathDep)
        }
        [IO.File]::WriteAllText($manifest, $contents, [Text.UTF8Encoding]::new($false))
        $actual = git -C target/reims-vgpu hash-object Cargo.toml
    }
    if ($actual -ne $patched) { throw 'Unexpected reims-vgpu Cargo.toml' }
    $env:CARGO_HOME = Join-Path $PWD 'target/vgpu-cargo'
    # SDL's native build needs Ninja when CMake cannot discover VS 2026.
    if (!(Get-Command ninja.exe -ErrorAction SilentlyContinue)) {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
        $studio = & $vswhere -products '*' -latest -requires Microsoft.VisualStudio.Component.VC.CMake.Project -property installationPath
        if (!$studio) { throw 'Install Ninja or Visual Studio C++ CMake tools.' }
        $ninja = Join-Path $studio 'Common7/IDE/CommonExtensions/Microsoft/CMake/Ninja'
        $env:PATH += ";$ninja"
    }
    $env:CMAKE_GENERATOR = 'Ninja'
    cargo +1.98.1-x86_64-pc-windows-msvc build --locked --manifest-path crates/wsm-vgpu/bridge/Cargo.toml --target-dir target/wsm-vgpu --release -j 4
    if ($LASTEXITCODE) { throw 'Failed to build the WSM reims-vgpu bridge' }
    Export-ReimsGuestBundle
    Export-GraphicsLicenses
    (Resolve-Path 'target/wsm-vgpu/release/wsm_reims.dll').Path
} finally {
    $env:PATH = $priorPath
    $env:CMAKE_GENERATOR = $priorGenerator
    $env:CARGO_HOME = $priorHome
    Pop-Location
}
