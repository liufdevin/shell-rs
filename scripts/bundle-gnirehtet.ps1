param([string] $Destination = './dist/gnirehtet')

$ErrorActionPreference = 'Stop'
$version = '2.5.1'
$expectedHash = '7f5b1063e7895182aa60def1437e50363c3758144088dcd079037bb7c3c46a1c'
$name = "gnirehtet-rust-win64-v$version.zip"
$cache = Join-Path (Split-Path $PSScriptRoot -Parent) 'target/gnirehtet'
$archive = Join-Path $cache $name
if (Test-Path -LiteralPath $Destination) {
    throw "Destination already exists: $Destination"
}
$null = New-Item -ItemType Directory -Path $cache -Force
if (!(Test-Path -LiteralPath $archive) -or (Get-FileHash -LiteralPath $archive).Hash -ne $expectedHash) {
    Invoke-WebRequest -Uri "https://github.com/Genymobile/gnirehtet/releases/download/v$version/$name" -OutFile $archive
}
if ((Get-FileHash -LiteralPath $archive).Hash -ne $expectedHash) {
    throw "SHA-256 mismatch for $name"
}
$bundle = [IO.Compression.ZipFile]::OpenRead($archive)
try {
    $folder = New-Item -ItemType Directory -Path $Destination
    foreach ($file in 'gnirehtet.exe', 'gnirehtet.apk') {
        $entry = @($bundle.Entries | Where-Object { $_.Name -eq $file })
        if ($entry.Count -ne 1) { throw "Missing $file in $name" }
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry[0], (Join-Path $folder.FullName $file))
    }
} finally {
    $bundle.Dispose()
}
Write-Output "Bundled gnirehtet $version at $Destination (SHA-256 verified)."
