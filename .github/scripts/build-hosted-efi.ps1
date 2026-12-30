$ErrorActionPreference = 'Stop'

foreach ($name in @('REIMS_STELA_INPUT_ROOT', 'REIMS_STELA_TOOLCHAIN', 'REIMS_STELA_KEXT')) {
    $value = [Environment]::GetEnvironmentVariable($name)
    if (!$value -or !(Test-Path -LiteralPath $value -PathType Container)) {
        throw "Runner input directory missing: $name"
    }
}

$workspace = (Get-Location).ProviderPath
$inputRoot = $env:REIMS_STELA_INPUT_ROOT
$toolchain = $env:REIMS_STELA_TOOLCHAIN
$output = Join-Path $workspace 'artifacts/hosted-efi'
$guest = Join-Path $workspace 'target/guest'
New-Item -Path $output, $guest -ItemType Directory -Force | Out-Null

# Work on copies of the lab's prepared source trees so the build cannot alter them.
foreach ($name in @('linux', 'xnu')) {
    $source = Join-Path $inputRoot "third_party/$name"
    $destination = Join-Path $workspace "third_party/$name"
    if (!(Test-Path -LiteralPath $source -PathType Container)) {
        throw "Source tree missing: $source"
    }
    & robocopy $source $destination /E /XD .git /R:2 /W:1 /NFL /NDL /NJH /NJS /NP | Out-Host
    if ($LASTEXITCODE -ge 8) {
        throw "Copying $name failed with robocopy exit $LASTEXITCODE"
    }
}

# The generated include references only the Reims kext objects provisioned on this runner.
$include = Join-Path $inputRoot 'target/guest/ReimsGraphics.kext.rs'
Copy-Item -LiteralPath $include -Destination $guest
$kext = (Resolve-Path -LiteralPath $env:REIMS_STELA_KEXT).Path.Replace('\', '/')
$entries = Select-String -LiteralPath $include -Pattern 'include_bytes!\("(.+)"\)' -AllMatches
if (!$entries) { throw 'The generated Reims kext include is empty' }
$kextHashes = foreach ($entry in $entries) {
    foreach ($match in $entry.Matches) {
        $path = $match.Groups[1].Value.Replace('\\', '/')
        if (!$path.StartsWith("$kext/", [StringComparison]::OrdinalIgnoreCase)) {
            throw "Kext input outside the configured bundle: $path"
        }
        $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $($path.Substring($kext.Length + 1))"
    }
}
$kextHashes | Set-Content -LiteralPath (Join-Path $output 'ReimsGraphics.SHA256SUMS.txt') -Encoding ascii

$rust = Join-Path $toolchain 'rustup/toolchains/1.99.1-x86_64-pc-windows-gnullvm/bin'
$clang = Join-Path $toolchain 'portable/msys64/clang64/bin'
$msys = Join-Path $toolchain 'portable/msys64/usr/bin'
$env:PATH = "$rust;$clang;$msys;$env:PATH"
$env:CARGO_HOME = Join-Path $toolchain 'cargo'
$env:RUSTUP_HOME = Join-Path $toolchain 'rustup'
$env:CARGO_TARGET_DIR = Join-Path $workspace 'target/hosted-efi-ci'
$env:CARGO_BUILD_JOBS = '4'
$env:CC = 'clang'
$env:CXX = 'clang++'
$env:AR = 'llvm-ar'
$env:CC_x86_64_pc_windows_gnullvm = 'clang'
$env:CXX_x86_64_pc_windows_gnullvm = 'clang++'
$env:AR_x86_64_pc_windows_gnullvm = 'llvm-ar'
$env:CC_x86_64_unknown_uefi = 'clang'
$env:AR_x86_64_unknown_uefi = 'llvm-ar'

& cargo.exe build --locked --release --manifest-path crates/stela-boot/Cargo.toml --target x86_64-unknown-uefi --features hosted-reims-graphics
if ($LASTEXITCODE -ne 0) { throw "Cargo exited with $LASTEXITCODE" }

$raw = Join-Path $env:CARGO_TARGET_DIR 'x86_64-unknown-uefi/release/stela.efi'
$efi = Join-Path $output 'stambha.efi'
& llvm-objcopy.exe --strip-debug $raw $efi
if ($LASTEXITCODE -ne 0) { throw "llvm-objcopy exited with $LASTEXITCODE" }

$headers = & llvm-readobj.exe --file-headers $efi
if ($LASTEXITCODE -ne 0 -or ($headers -join [Environment]::NewLine) -notmatch 'IMAGE_FILE_MACHINE_AMD64' -or ($headers -join [Environment]::NewLine) -notmatch 'IMAGE_SUBSYSTEM_EFI_APPLICATION') {
    throw 'Output is not an x86-64 EFI application'
}
$headers | Out-Host
$sha256 = (Get-FileHash -LiteralPath $efi -Algorithm SHA256).Hash.ToLowerInvariant()
"$sha256  stambha.efi" | Set-Content -LiteralPath (Join-Path $output 'SHA256SUMS.txt') -Encoding ascii
Copy-Item -LiteralPath LICENSE, NOTICE, LICENSES -Destination $output -Recurse

[ordered]@{
    source = (& git.exe rev-parse HEAD)
    target = 'x86_64-unknown-uefi'
    features = @('hosted-reims-graphics')
    rustc = (& rustc.exe --version)
    clang = (& clang.exe --version | Select-Object -First 1)
    linux_base = (& git.exe -C (Join-Path $inputRoot 'third_party/linux') rev-parse HEAD)
    xnu_base = (& git.exe -C (Join-Path $inputRoot 'third_party/xnu') rev-parse HEAD)
    kext_include_sha256 = (Get-FileHash -LiteralPath $include -Algorithm SHA256).Hash.ToLowerInvariant()
    efi_sha256 = $sha256
} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $output 'build.json') -Encoding ascii
Write-Output "stambha.efi SHA-256: $sha256"
