<#
.SYNOPSIS
  Materialise the local upstream forks that Fabro's Windows port builds against.

.DESCRIPTION
  Clones each patched upstream at the exact revision Cargo.lock pins, creates the
  `winport` branch, and applies the tracked patch series from upstream-patches/<repo>/.

  These forks are NOT published. The patches live in this repository as .patch
  files; the working clones go under upstream-forks/, which is gitignored. Run this
  before building, because Cargo.toml's [patch] sections resolve those paths.

.EXAMPLE
  pwsh -NoProfile -File bin/dev/winport-bootstrap-upstreams.ps1
#>
$ErrorActionPreference = "stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$forks = Join-Path $root "upstream-forks"

$upstreams = @(
  @{ name = "lithos-llm";     url = "https://github.com/lithoscomputer/lithos-llm";     rev = "ade83a2ca266cf540b3d331a374f2a6a8a03da4b" },
  @{ name = "pebble";         url = "https://github.com/lithoscomputer/pebble";         rev = "5dadb09069ad391cd75c654384c4c24d0af8bf5e" },
  @{ name = "petri";          url = "https://github.com/lithoscomputer/petri";          rev = "6953f64718626bade77fe01238e3af5fce58494e" },
  @{ name = "sandbox-driver"; url = "https://github.com/lithoscomputer/sandbox-driver"; rev = "2eb27bb8fd9bfbfb5f49bce8be419fe0eb1aa2c7" },
  @{ name = "graphviz-sys";   url = "https://github.com/fabro-sh/graphviz-sys";         rev = "2b8248bab1c822715a0805385208e1d0d98d23d9" }
)

foreach ($u in $upstreams) {
  $dest = Join-Path $forks $u.name
  $patchDir = Join-Path $root (Join-Path "upstream-patches" $u.name)

  if (-not (Test-Path (Join-Path $dest ".git"))) {
    New-Item -ItemType Directory -Force $dest | Out-Null
    git clone --quiet $u.url $dest
    if ($LASTEXITCODE -ne 0) { throw "clone failed: $($u.name)" }
  }

  git -C $dest checkout -q -B winport $u.rev
  if ($LASTEXITCODE -ne 0) { throw "checkout of $($u.rev) failed for $($u.name) - is the pinned rev still reachable upstream?" }

  if (Test-Path $patchDir) {
    $series = Get-ChildItem $patchDir -Filter *.patch | Sort-Object Name
    if ($series.Count -gt 0) {
      git -C $dest am -3 ($series | ForEach-Object { $_.FullName })
      if ($LASTEXITCODE -ne 0) {
        throw "git am failed for $($u.name); resolve or run: git -C $dest am --abort"
      }
    }
  }

  "ok  $($u.name)  winport at $((git -C $dest rev-parse --short HEAD))  ($(( (Get-ChildItem $patchDir -Filter *.patch -ErrorAction SilentlyContinue | Measure-Object).Count )) patches applied)"
}

"`nupstream forks ready under: $forks"
"Next: cargo build --workspace --target x86_64-pc-windows-msvc"
