# SPDX-License-Identifier: GPL-3.0-or-later
# NTFS reference volumes, formatted and filled by Windows through VeraCrypt:
# the black-box oracle for coffer-ntfs. Output: corpus/out/ntfs/*.hc and
# <name>.content.json (path, size, SHA-256 as Windows reads them).
# Formatting NTFS needs administrator rights (one UAC prompt).
param([switch]$Elevated)
$ErrorActionPreference = 'Stop'
$dir = Join-Path $PSScriptRoot 'out\ntfs'
$report = Join-Path $dir 'reference-report.txt'
New-Item -ItemType Directory -Force $dir | Out-Null
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
  $p = Start-Process powershell -Verb RunAs -Wait -PassThru -WindowStyle Minimized -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File',"`"$PSCommandPath`"",'-Elevated'
  if (Test-Path $report) { Get-Content $report -Encoding UTF8 }
  exit $p.ExitCode
}
$fmt = 'C:\Program Files\VeraCrypt\VeraCrypt Format.exe'
$vc = 'C:\Program Files\VeraCrypt\VeraCrypt.exe'
$drive = 'Q'; $root = "${drive}:\"; $pw = 'coffer-test'
$lines = New-Object System.Collections.ArrayList
function Log($s) { [void]$lines.Add($s); [IO.File]::WriteAllLines($report, [string[]]$lines, (New-Object Text.UTF8Encoding $false)) }
function Dismount { Start-Process -FilePath $vc -ArgumentList '/q','/s','/u',$drive -Wait | Out-Null }
$rng = New-Object System.Random 1234
function Put([string]$rel, [int]$size) {
  $path = Join-Path $root $rel
  $d = Split-Path -Parent $path
  if (-not (Test-Path -LiteralPath $d)) { New-Item -ItemType Directory -Force -Path $d | Out-Null }
  $b = New-Object byte[] $size; $rng.NextBytes($b); [IO.File]::WriteAllBytes($path, $b)
}
$failed = 0
if (Test-Path $root) { Log "drive ${drive}: is in use"; exit 1 }
try {
  foreach ($v in @(@{n='blank-16m'; s='16M'}, @{n='blank-3g'; s='3000M'}, @{n='basic-64m'; s='64M'}, @{n='hard-128m'; s='128M'})) {
    $hc = Join-Path $dir "$($v.n).hc"
    if (Test-Path $hc) { Remove-Item $hc -Force }
    $p = Start-Process -FilePath $fmt -Wait -PassThru -ArgumentList '/create',"`"$hc`"",'/size',$v.s,'/password',$pw,'/hash','sha512','/encryption','AES','/filesystem','NTFS','/quick','/force','/silent'
    if ($p.ExitCode -ne 0 -or -not (Test-Path $hc)) { Log "FAIL $($v.n): create exit $($p.ExitCode)"; $failed++; continue }
    Start-Process -FilePath $vc -Wait -ArgumentList '/q','/s','/v',"`"$hc`"",'/l',$drive,'/p',$pw,'/hash','sha512','/m','ts','/nowaitdlg' | Out-Null
    if (-not (Test-Path $root)) { Log "FAIL $($v.n): mount"; $failed++; continue }
    try {
      if ($v.n -like 'basic*' -or $v.n -like 'hard*') {
        Put 'empty.txt' 0; Put 'one.bin' 1; Put 'sector.bin' 512; Put 'sector-plus.bin' 513; Put 'resident-600.bin' 600
        Put 'odd.bin' 4097; Put 'big.bin' 3MB; Put 'UPPER.TXT' 100; Put 'lower.txt' 100
        Put ([string][char]0xE0 + [char]0xE8 + ' ' + [char]0x20AC + '.txt') 333
        Put (('n' * 116) + '.txt') 50
        Put 'Cartella Con Spazi\sotto cartella\deep.txt' 777
        New-Item -ItemType Directory -Force -Path (Join-Path $root 'vuota') | Out-Null
        for ($i = 0; $i -lt 300; $i++) { Put ('many\f{0:000}.txt' -f $i) 10 }
      }
      if ($v.n -like 'hard*') {
        # Directory index with several levels, then holes in it.
        for ($i = 0; $i -lt 4000; $i++) { [IO.File]::WriteAllText((Join-Path $root ('t{0:0000}.tmp' -f $i)), '') }
        New-Item -ItemType Directory -Force -Path (Join-Path $root 'huge') | Out-Null
        for ($i = 0; $i -lt 4000; $i++) { [IO.File]::Move((Join-Path $root ('t{0:0000}.tmp' -f $i)), (Join-Path $root ('huge\entry number {0:0000} with a long name.dat' -f $i))) }
        for ($i = 0; $i -lt 4000; $i += 3) { [IO.File]::Delete((Join-Path $root ('huge\entry number {0:0000} with a long name.dat' -f $i))) }
        # Very fragmented file: its runs need an attribute list.
        New-Item -ItemType Directory -Force -Path (Join-Path $root 'fill') | Out-Null
        $b = New-Object byte[] 4096
        for ($i = 0; $i -lt 6000; $i++) { $rng.NextBytes($b); [IO.File]::WriteAllBytes((Join-Path $root "fill\$i"), $b) }
        $free = (New-Object System.IO.DriveInfo $drive).AvailableFreeSpace
        fsutil file createnew "${root}ballast.bin" ($free - 200KB) | Out-Null
        for ($i = 0; $i -lt 6000; $i += 2) { [IO.File]::Delete((Join-Path $root "fill\$i")) }
        Put 'fragmented.bin' 9MB
        Remove-Item "${root}ballast.bin"
        # Compressed, sparse, WOF-compressed, hard link, stream, junction, symlink.
        $text = ('Coffer compressed line ' * 50 + "`r`n") * 400
        [IO.File]::WriteAllText("${root}compressed.txt", $text); compact /c "${root}compressed.txt" | Out-Null
        Put 'compressed-random.bin' 200000; compact /c "${root}compressed-random.bin" | Out-Null
        [IO.File]::WriteAllText("${root}wof.txt", $text); compact /c /exe:xpress4k "${root}wof.txt" | Out-Null
        fsutil file createnew "${root}sparse.bin" 0 | Out-Null; fsutil sparse setflag "${root}sparse.bin" | Out-Null
        $f = [IO.File]::Open("${root}sparse.bin", 'Open', 'ReadWrite'); $f.SetLength(5MB); $f.Position = 2MB; $f.Write($b, 0, 4096); $f.Close()
        fsutil hardlink create "${root}hardlink.bin" "${root}big.bin" | Out-Null
        Set-Content -LiteralPath "${root}lower.txt" -Stream note -Value 'a stream'
        cmd /c mklink /J "${root}junction" "${root}many" | Out-Null
        cmd /c mklink "${root}symlink.bin" "big.bin" | Out-Null
        # Valid data length shorter than the file: the tail reads as zero.
        $f = [IO.File]::Open("${root}valid-short.bin", 'Create'); $f.Write($b, 0, 4096); $f.SetLength(1MB); $f.Close()
        Put 'readonly.bin' 5000; attrib +r +h "${root}readonly.bin"
      }
      $entries = New-Object System.Collections.ArrayList
      $stack = New-Object System.Collections.Stack; $stack.Push((Get-Item $root))
      while ($stack.Count) {
        foreach ($it in Get-ChildItem -LiteralPath $stack.Pop().FullName -Force | Where-Object { $_.Name -ne 'System Volume Information' -and $_.Name -ne '$RECYCLE.BIN' }) {
          $rel = '/' + $it.FullName.Substring($root.Length).Replace('\', '/')
          $rp = [bool]($it.Attributes -band [IO.FileAttributes]::ReparsePoint)
          if ($it.PSIsContainer) {
            [void]$entries.Add([pscustomobject]@{ path=$rel; dir=$true; size=0; sha256=''; reparse=$rp })
            if (-not $rp) { $stack.Push($it) }
          } else {
            $h = (Get-FileHash -LiteralPath $it.FullName -Algorithm SHA256).Hash.ToLower()
            [void]$entries.Add([pscustomobject]@{ path=$rel; dir=$false; size=$it.Length; sha256=$h; reparse=$rp })
          }
        }
      }
      [IO.File]::WriteAllText((Join-Path $dir "$($v.n).content.json"), (ConvertTo-Json -InputObject @($entries | Sort-Object path) -Depth 3), (New-Object Text.UTF8Encoding $false))
      $info = (cmd /c "fsutil fsinfo ntfsinfo ${drive}: 2>&1") -join "`n"
      [IO.File]::WriteAllText((Join-Path $dir "$($v.n).ntfsinfo.txt"), $info)
      $chk = (cmd /c "echo N| chkdsk ${drive}: 2>&1") -join "`n"; $x = $LASTEXITCODE
      [IO.File]::WriteAllText((Join-Path $dir "$($v.n).chkdsk.txt"), $chk)
      Log "OK   $($v.n): $($entries.Count) entries, chkdsk exit $x"
    } finally { Dismount }
  }
} catch { Log "FAIL script error: $_ $($_.InvocationInfo.ScriptLineNumber)"; $failed++; Dismount }
Log "done, $failed failure(s)"
exit $failed
