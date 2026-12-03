[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidatePattern('^https://[A-Za-z0-9.-]+/[A-Za-z0-9-]+/[A-Za-z0-9_.-]+$')]
    [string]$RepositoryUrl,
    [string]$Tag,
    [string]$BinaryPath = "$PSScriptRoot/../target/x86_64-pc-windows-msvc/release/locus.exe",
    [string]$IsccPath = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$metadata = cargo metadata --locked --format-version 1 --no-deps --manifest-path "$root/Cargo.toml"
if ($LASTEXITCODE -ne 0) { throw 'Unable to read the Cargo package version.' }
$version = ($metadata | ConvertFrom-Json).packages[0].version
if ($version -notmatch '^\d+\.\d+\.\d+$' -or ($Tag -and $Tag -cne "v$version")) {
    throw "Expected a stable release tagged v$version. Received '$Tag'."
}
$manifest = [xml](Get-Content -LiteralPath "$root/app.manifest" -Raw)
if ($manifest.assembly.assemblyIdentity.version -ne "$version.0") {
    throw "app.manifest must have version $version.0."
}

$sysroot = rustc --print sysroot
if ($LASTEXITCODE -ne 0) { throw 'Unable to locate the Rust toolchain.' }
$files = [ordered]@{
    'Locus.exe' = (Get-Item -LiteralPath $BinaryPath).FullName
    'LICENSE' = (Get-Item -LiteralPath "$root/LICENSE").FullName
    'THIRD-PARTY-NOTICES.txt' = (Get-Item -LiteralPath "$root/THIRD-PARTY-NOTICES.txt").FullName
    'COPYRIGHT-library.html' = (Get-Item -LiteralPath "$sysroot/share/doc/rust/COPYRIGHT-library.html").FullName
}

$dist = [IO.Directory]::CreateDirectory("$root/dist").FullName
& $IsccPath "/O$dist" "/DAppVersion=$version" "/DRepositoryUrl=$RepositoryUrl" `
    "/DLocusBinary=$($files['Locus.exe'])" "/DRustCopyright=$($files['COPYRIGHT-library.html'])" `
    "$PSScriptRoot/locus.iss"
if ($LASTEXITCODE -ne 0) { throw 'Inno Setup could not compile the installer.' }

Add-Type -AssemblyName System.IO.Compression.FileSystem
$zipPath = Join-Path $dist 'Locus-Portable-x64.zip'
$stream = [IO.File]::Create($zipPath)
try {
    $zip = [IO.Compression.ZipArchive]::new($stream, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in $files.GetEnumerator()) {
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $file.Value, $file.Key)
        }
    } finally {
        $zip.Dispose()
    }
} finally {
    $stream.Dispose()
}
Get-Item -LiteralPath "$dist/Locus-Setup-x64.exe", $zipPath
