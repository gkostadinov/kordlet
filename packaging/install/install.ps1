# Installs kordlet.exe on Windows from a release (P11-03).
#
#   powershell -File install.ps1 -From <dir or https URL> -Signers <allowed_signers file> [-Prefix <dir>]
#                                [-DryRun] [-Purge]
#
# The same steps as install.sh: fetch SHA256SUMS, SHA256SUMS.sig and the artifact; verify the signature of
# SHA256SUMS with the release signers file (ssh-keygen -Y verify, namespace kordlet-release; Windows ships the
# OpenSSH client) and then the artifact's SHA-256; install only when both hold. Configuration and data are never
# written, overwritten or removed; -Purge removes only what the install manifest lists.

[CmdletBinding()]
param(
    [string]$From = $env:KORDLET_RELEASE_URL,
    [string]$Prefix = (Join-Path $env:LOCALAPPDATA 'Programs\kordlet'),
    [string]$Signers = $env:KORDLET_RELEASE_SIGNERS,
    [switch]$DryRun,
    [switch]$Purge
)

$ErrorActionPreference = 'Stop'
$Namespace = 'kordlet-release'
$Identity = 'kordlet-release'
$Manifest = Join-Path $Prefix 'install-manifest.txt'

function Say([string]$Text) { Write-Host "kordlet install: $Text" }
function Fail([string]$Text) { Write-Error "kordlet install: $Text"; exit 1 }

if ($Purge) {
    if (-not (Test-Path $Manifest)) { Say "nothing to purge: no install manifest at $Manifest"; exit 0 }
    foreach ($installed in Get-Content $Manifest) {
        if ($installed.StartsWith($Prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
            if ($DryRun) { Say "would remove $installed" } else { Remove-Item -Force -ErrorAction SilentlyContinue $installed }
        } else {
            Say "skipping ${installed}: not under $Prefix"
        }
    }
    if (-not $DryRun) { Remove-Item -Force $Manifest }
    Say 'purged the files this installer installed; configuration and data are untouched'
    exit 0
}

if (-not $From) { Fail '-From is required (a release URL or a local dist directory)' }

$arch = $env:PROCESSOR_ARCHITECTURE
switch ($arch) {
    'AMD64' { $triple = 'x86_64-pc-windows-gnu' }
    default { Fail "no release artifact for Windows on $arch" }
}
$artifact = "kordlet-$triple.exe"
Say "this machine is Windows/${arch}: artifact $artifact"

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("kordlet-install-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    function Fetch([string]$Name) {
        $dest = Join-Path $work $Name
        if ($From -like 'https://*') {
            if ($DryRun) { Say "would download $From/$Name"; return $false }
            Invoke-WebRequest -UseBasicParsing -Uri "$From/$Name" -OutFile $dest
        } elseif ($From -like 'http://*') {
            Fail 'a release is fetched over https only'
        } else {
            $src = Join-Path $From $Name
            if (Test-Path $src) { Copy-Item $src $dest }
            elseif ($DryRun) { Say "would read $src (not there yet)"; return $false }
            else { Fail "$src is missing" }
        }
        return $true
    }

    $haveSums = Fetch 'SHA256SUMS'
    $haveSig = Fetch 'SHA256SUMS.sig'
    $haveBin = Fetch $artifact

    if ($haveSums -and $haveSig) {
        if (-not $Signers) { Fail '-Signers names the release signers file (allowed_signers format)' }
        if (-not (Test-Path $Signers)) { Fail "the signers file $Signers does not exist" }
        $sshKeygen = Get-Command ssh-keygen -ErrorAction SilentlyContinue
        if (-not $sshKeygen) { Fail 'ssh-keygen (the Windows OpenSSH client) is needed to verify the release' }
        $sums = Join-Path $work 'SHA256SUMS'
        $sig = Join-Path $work 'SHA256SUMS.sig'
        $verify = Start-Process -FilePath $sshKeygen.Source -NoNewWindow -Wait -PassThru `
            -ArgumentList @('-Y', 'verify', '-f', $Signers, '-I', $Identity, '-n', $Namespace, '-s', $sig) `
            -RedirectStandardInput $sums -RedirectStandardOutput (Join-Path $work 'verify.out') `
            -RedirectStandardError (Join-Path $work 'verify.err')
        if ($verify.ExitCode -ne 0) { Fail 'the signature of SHA256SUMS does not verify; nothing installed' }
        Say 'the signature of SHA256SUMS verifies'
    } elseif ($DryRun) {
        Say "would verify SHA256SUMS.sig with $Signers"
    } else {
        Fail 'SHA256SUMS and SHA256SUMS.sig are both required'
    }

    if ($haveSums -and $haveBin) {
        $line = Get-Content (Join-Path $work 'SHA256SUMS') | Where-Object { ($_ -split '\s+')[1] -in @($artifact, "*$artifact") }
        if (-not $line) { Fail "$artifact is not listed in SHA256SUMS" }
        $want = ($line -split '\s+')[0].ToLowerInvariant()
        $got = (Get-FileHash -Algorithm SHA256 (Join-Path $work $artifact)).Hash.ToLowerInvariant()
        if ($want -ne $got) { Fail "$artifact does not match SHA256SUMS; nothing installed" }
        Say "$artifact matches SHA256SUMS"
    } elseif ($DryRun) {
        Say "would check $artifact against SHA256SUMS"
    }

    $target = Join-Path $Prefix 'kordlet.exe'
    if ($DryRun) {
        Say "would install $artifact as $target and record it in $Manifest"
        Say 'dry run: nothing was changed'
        exit 0
    }
    New-Item -ItemType Directory -Force -Path $Prefix | Out-Null
    Copy-Item (Join-Path $work $artifact) "$target.new" -Force
    Move-Item -Force "$target.new" $target
    Set-Content -Path $Manifest -Value $target
    Say "installed $target; run 'kordlet setup' to configure (existing configuration is kept as it is)"
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $work
}
