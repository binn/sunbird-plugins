# Builds every plugin into publish/ and rewrites publish/plugins.json, which publish/index.html lists.
# Needs plugin-pack and wasm-opt on PATH (see README).
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$dirs = @(Get-ChildItem -Directory |
   Where-Object { Test-Path (Join-Path $_.FullName "Cargo.toml") } |
   ForEach-Object Name)
$lines = plugin-pack @dirs --out publish
if ($LASTEXITCODE) { exit $LASTEXITCODE }

$plugins = $lines | Where-Object { $_ -like "{*" } | ConvertFrom-Json | Sort-Object name | ForEach-Object {
   [ordered]@{
      name        = $_.name
      description = $_.manifest.description
      version     = $_.manifest.version
   }
}
ConvertTo-Json @($plugins) | Set-Content publish/plugins.json
Write-Host "Published $(@($plugins).Count) plugin(s) to publish/. Commit and push to update the links."
