$ErrorActionPreference = 'Stop'
$app = Get-AuthenticodeSignature -LiteralPath $env:K1MO_APP_EXE
$setup = Get-AuthenticodeSignature -LiteralPath $env:K1MO_UPDATE_EXE
if ($app.Status -ne 'Valid' -or $setup.Status -ne 'Valid') { exit 1 }
if (!$app.SignerCertificate -or !$setup.SignerCertificate) { exit 1 }
if ([Convert]::ToBase64String($app.SignerCertificate.RawData) -cne [Convert]::ToBase64String($setup.SignerCertificate.RawData)) { exit 1 }
$info = [Diagnostics.FileVersionInfo]::GetVersionInfo($env:K1MO_UPDATE_EXE)
if ($info.ProductName.Trim() -cne 'K1mo STT' -or $info.FileDescription.Trim() -cne 'K1mo STT Setup' -or $info.ProductVersion.Trim() -cne $env:K1MO_UPDATE_VERSION) { exit 1 }
exit 0
