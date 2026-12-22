#Requires -Version 5.1
<#
.SYNOPSIS
    Изолированная проверка сверки SHA-256 в install.ps1 (#139).

.DESCRIPTION
    Без сети и без установки: функции сверки извлекаются из install.ps1 разбором
    текста, весь установщик запускается с подменёнными Invoke-RestMethod и
    Invoke-WebRequest на фиктивном архиве во временной папке. В фиктивном архиве
    нет программы, поэтому даже при поломке сверки установщик останавливается
    до записи переменных окружения и автозапуска.

    Windows PowerShell 5.1:
        powershell -NoProfile -ExecutionPolicy Bypass -File tests\install_ps1_checksum.ps1
    PowerShell 7:
        pwsh -NoProfile -File tests/install_ps1_checksum.ps1

    Код выхода 0 — все проверки прошли.
#>
$ErrorActionPreference = 'Stop'

# install.ps1 сохранён без BOM: читаем явно как UTF-8, иначе PowerShell 5.1
# исказит кириллицу.
$installPath = (Resolve-Path (Join-Path $PSScriptRoot '..\install.ps1')).Path
$installText = [IO.File]::ReadAllText($installPath, [Text.Encoding]::UTF8)
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseInput($installText, [ref] $tokens, [ref] $parseErrors)
if ($parseErrors.Count -gt 0) { throw "install.ps1 не разобран: $($parseErrors[0].Message)" }
foreach ($name in 'Get-ReleaseAssetSha256', 'Expand-VerifiedArchive') {
    $fn = $ast.Find({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name
    }, $true)
    if (-not $fn) { throw "В install.ps1 нет функции $name" }
    . ([scriptblock]::Create($fn.Extent.Text))
}

$failures = 0
function Test-Case([string] $Name, [scriptblock] $Body) {
    try {
        & $Body
        Write-Host "ok   $Name"
    } catch {
        $script:failures++
        Write-Host "FAIL $($Name): $($_.Exception.Message)" -ForegroundColor Red
    }
}
function Assert-Throws([scriptblock] $Body) {
    $threw = $false
    try { & $Body } catch { $threw = $true }
    if (-not $threw) { throw 'ожидался отказ, а его не было' }
}

# Подмены сетевых команд для запуска установщика целиком: функция с именем
# командлета перекрывает его.
$state = @{ release = $null; downloads = 0; archive = $null }
function Invoke-RestMethod { param($Uri, $Headers) $state.release }
function Invoke-WebRequest {
    param($Uri, $OutFile, [switch] $UseBasicParsing)
    $state.downloads++
    Copy-Item -LiteralPath $state.archive -Destination $OutFile
}
function New-FakeRelease($Digest) {
    $assetInfo = [pscustomobject]@{
        name                 = 'bsl-indexer-windows-x64.zip'
        browser_download_url = 'https://example.invalid/bsl-indexer-windows-x64.zip'
    }
    if ($null -ne $Digest) { $assetInfo | Add-Member -NotePropertyName digest -NotePropertyValue $Digest }
    [pscustomobject]@{ tag_name = 'v0.0.0-test'; assets = @($assetInfo) }
}
function Invoke-Install($Release, [string] $InstallDir) {
    $state.release = $Release
    $state.downloads = 0
    $failed = $false
    try {
        & ([scriptblock]::Create($installText)) -InstallDir $InstallDir -Flavor bsl -Version 0.0.0 -NoPathUpdate *> $null
    } catch {
        $failed = $true
    }
    $failed
}

$work = Join-Path ([IO.Path]::GetTempPath()) "code-index-install-test-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $work | Out-Null
try {
    $payload = Join-Path $work 'payload'
    New-Item -ItemType Directory -Path $payload | Out-Null
    Set-Content -LiteralPath (Join-Path $payload 'readme.txt') -Value 'fake archive'
    $zip = Join-Path $work 'fake.zip'
    Compress-Archive -Path (Join-Path $payload '*') -DestinationPath $zip
    $state.archive = $zip
    $sum = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    $wrong = if ($sum[0] -eq '0') { '1' * 64 } else { '0' * 64 }

    Test-Case 'digest: верная сумма извлекается в нижнем регистре' {
        $got = Get-ReleaseAssetSha256 ([pscustomobject]@{ name = 'a.zip'; digest = "sha256:$($sum.ToUpperInvariant())" })
        if ($got -cne $sum) { throw "получено $got" }
    }
    Test-Case 'digest: нет поля, пусто или не SHA-256 — отказ' {
        Assert-Throws { Get-ReleaseAssetSha256 ([pscustomobject]@{ name = 'a.zip' }) }
        foreach ($bad in @($null, '', $sum, "sha512:$sum$sum", 'sha256:abc', "sha256:$sum ")) {
            Assert-Throws { Get-ReleaseAssetSha256 ([pscustomobject]@{ name = 'a.zip'; digest = $bad }) }
        }
    }
    Test-Case 'распаковка: верная сумма — файлы на месте' {
        $dest = Join-Path $work 'expand-ok'
        Expand-VerifiedArchive -Archive $zip -ExpectedSha256 $sum.ToUpperInvariant() -Destination $dest
        if (-not (Test-Path -LiteralPath (Join-Path $dest 'readme.txt'))) { throw 'файл не распакован' }
    }
    Test-Case 'распаковка: несовпадение — отказ, папка не создана' {
        $dest = Join-Path $work 'expand-mismatch'
        Assert-Throws { Expand-VerifiedArchive -Archive $zip -ExpectedSha256 $wrong -Destination $dest }
        if (Test-Path -LiteralPath $dest) { throw 'папка назначения создана' }
    }
    Test-Case 'распаковка: суммы нет — отказ, папка не создана' {
        foreach ($bad in @($null, '', 'abc')) {
            $dest = Join-Path $work 'expand-missing'
            Assert-Throws { Expand-VerifiedArchive -Archive $zip -ExpectedSha256 $bad -Destination $dest }
            if (Test-Path -LiteralPath $dest) { throw 'папка назначения создана' }
        }
    }

    Test-Case 'установщик: digest нет — отказ до скачивания' {
        $dir = Join-Path $work 'install-missing'
        if (-not (Invoke-Install (New-FakeRelease $null) $dir)) { throw 'установщик не отказал' }
        if ($state.downloads -ne 0) { throw "скачиваний: $($state.downloads)" }
        if (Test-Path -LiteralPath $dir) { throw 'папка установки создана' }
    }
    Test-Case 'установщик: несовпадение — отказ до распаковки' {
        $dir = Join-Path $work 'install-mismatch'
        if (-not (Invoke-Install (New-FakeRelease "sha256:$wrong") $dir)) { throw 'установщик не отказал' }
        if ($state.downloads -ne 1) { throw "скачиваний: $($state.downloads)" }
        if (Test-Path -LiteralPath $dir) { throw 'папка установки создана' }
    }
    Test-Case 'установщик: верная сумма — архив распакован' {
        # Программы в фиктивном архиве нет, поэтому установщик после распаковки
        # останавливается на её поиске — это ожидаемо.
        $dir = Join-Path $work 'install-ok'
        $null = Invoke-Install (New-FakeRelease "sha256:$sum") $dir
        if ($state.downloads -ne 1) { throw "скачиваний: $($state.downloads)" }
        if (-not (Test-Path -LiteralPath (Join-Path $dir 'readme.txt'))) { throw 'архив не распакован' }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

if ($failures -gt 0) {
    Write-Host "Провалено проверок: $failures" -ForegroundColor Red
    exit 1
}
Write-Host 'Все проверки прошли.'
exit 0
