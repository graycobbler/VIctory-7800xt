# Names the code that holds our own blocks of 1 MB and more: the last report of
# "memory, our blocks of 1 MB and more by where they were made" in a log of a
# diagnostics build (`copystat.rs`), its frames looked up in that build's symbols.
#
# Usage: scripts\alloc-sites.ps1 -Log <log file> [-Build diag]
# The build must be the one that wrote the log (offsets change with every build).
param(
    [Parameter(Mandatory)][string]$Log,
    [ValidateSet('diag', 'release')][string]$Build = 'diag'
)

$victory = (Resolve-Path (Join-Path $PSScriptRoot "..\target\$Build\victory.exe")).Path

Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class AllocSites {
  [DllImport("dbghelp.dll", CharSet=CharSet.Unicode)] static extern bool SymInitializeW(IntPtr h, string path, bool invade);
  [DllImport("dbghelp.dll")] static extern uint SymSetOptions(uint o);
  [DllImport("dbghelp.dll", CharSet=CharSet.Unicode)] static extern ulong SymLoadModuleExW(IntPtr h, IntPtr f, string img, string mod, ulong b, uint sz, IntPtr d, uint fl);
  [DllImport("dbghelp.dll", CharSet=CharSet.Unicode)] static extern bool SymFromAddrW(IntPtr h, ulong a, out ulong disp, IntPtr info);
  const ulong Base = 0x140000000;
  public static void Load(string exe) {
    SymSetOptions(0x2);
    SymInitializeW((IntPtr)1, null, false);
    SymLoadModuleExW((IntPtr)1, IntPtr.Zero, exe, null, Base, 0, IntPtr.Zero, 0);
  }
  public static string Name(ulong offset) {
    IntPtr buf = Marshal.AllocHGlobal(88 + 2 * 1024);
    try {
      for (int i = 0; i < 88; i++) Marshal.WriteByte(buf, i, 0);
      Marshal.WriteInt32(buf, 0, 88); Marshal.WriteInt32(buf, 80, 1000);
      ulong d;
      if (!SymFromAddrW((IntPtr)1, Base + offset, out d, buf)) return null;
      return Marshal.PtrToStringUni(buf + 84, Marshal.ReadInt32(buf, 76));
    } finally { Marshal.FreeHGlobal(buf); }
  }
}
'@
[AllocSites]::Load($victory)

# Frames of the allocator, collections and the standard library say nothing
# about who asked.
$plumbing = '^(alloc::|core::|std::|hashbrown::|victory_gpu::copystat|__rust|<alloc::|<core::|<std::)'
$marker = 'memory, our blocks of 1 MB and more by where they were made: '
$lines = Get-Content $Log | Where-Object { $_.Contains($marker) } |
    ForEach-Object { (($_ -replace '\x1b\[[0-9;]*m', '') -split [regex]::Escape($marker), 2)[1] }
if (-not $lines) { "No allocation report in $Log (a diagnostics build writes one with each memory report)."; return }

# The last report: lines from the last one of its biggest entry on.
$reports = @(); $current = @(); $last = [double]::MaxValue
foreach ($l in $lines) {
    $mb = [double]($l -split ' ')[0]
    if ($mb -gt $last -and $current) { $reports += , $current; $current = @() }
    $current += $l; $last = $mb
}
$reports += , $current

$sites = @{}
foreach ($line in $reports[-1]) {
    if ($line -notmatch '^([\d.]+) MB in (\d+) blocks: (.*)$') { continue }
    $mb = [double]$Matches[1]; $blocks = [int]$Matches[2]
    $named = foreach ($frame in $Matches[3] -split ' < ') {
        if ($frame -match '^victory\.exe\+0x([0-9a-f]+)$') {
            $n = [AllocSites]::Name([Convert]::ToUInt64($Matches[1], 16))
            if ($n -and $n -notmatch $plumbing) { $n -replace '<.*', '' }
        } elseif ($frame -like 'victory-image*') { '[title]' }
    }
    $key = (@($named) | Select-Object -First 3) -join ' < '
    if (-not $sites[$key]) { $sites[$key] = [pscustomobject]@{ MB = 0.0; Blocks = 0; Site = $key } }
    $sites[$key].MB += $mb; $sites[$key].Blocks += $blocks
}
$sites.Values | Sort-Object MB -Descending | Format-Table -AutoSize -Wrap
