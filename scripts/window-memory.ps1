# Memory of LiveCraft with its window shown, which --soak cannot see as it
# runs without one. Starts the given build with a project (one looping video
# is enough), keeps the window in front, samples private memory every
# -Interval seconds and fails if it climbs faster than -LimitMbMin.
#
#   powershell -File scripts\window-memory.ps1 -Exe target\release\livecraft.exe -Project show.json
#
# Drawn with OpenGL the window kept ~50 MB/min on Windows (NVIDIA); with wgpu
# it is flat. Minimised, either is flat, so the window must stay in front.
param(
    [Parameter(Mandatory)] [string]$Exe,
    [Parameter(Mandatory)] [string]$Project,
    [int]$Seconds = 180,
    [int]$Interval = 10,
    [int]$WarmupSeconds = 30,
    [double]$LimitMbMin = 5
)
$ErrorActionPreference = 'Stop'
Add-Type @"
using System; using System.Runtime.InteropServices;
public class LcWindow {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern void keybd_event(byte a, byte b, int c, int d);
}
"@
if (Get-Process livecraft -ErrorAction SilentlyContinue) { Write-Error 'LiveCraft is already running' }
$p = Start-Process -FilePath $Exe -ArgumentList @('--project', $Project) -PassThru
try {
    Start-Sleep -Seconds 8
    $p.Refresh()
    $h = $p.MainWindowHandle
    # Windows lets a program take the front only just after a key press.
    [LcWindow]::keybd_event(0x12, 0, 0, 0)
    [LcWindow]::ShowWindow($h, 9) | Out-Null
    [LcWindow]::SetForegroundWindow($h) | Out-Null
    [LcWindow]::keybd_event(0x12, 0, 2, 0)
    $rows = @()
    $behind = 0
    for ($t = 0; $t -le $Seconds; $t += $Interval) {
        $p.Refresh()
        if ($p.HasExited) { Write-Error "LiveCraft ended after $t s" }
        $mb = [math]::Round($p.PrivateMemorySize64 / 1MB, 1)
        $front = [LcWindow]::GetForegroundWindow() -eq $h
        if (-not $front) { $behind++ }
        '{0,4} s  {1,8} MB  in front: {2}' -f $t, $mb, $front
        if ($t -ge $WarmupSeconds) { $rows += [pscustomobject]@{ t = $t; mb = $mb } }
        Start-Sleep -Seconds $Interval
    }
} finally {
    if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }
}
$n = $rows.Count
$sx = ($rows | Measure-Object t -Sum).Sum
$sy = ($rows | Measure-Object mb -Sum).Sum
$sxy = 0; $sxx = 0
foreach ($r in $rows) { $sxy += $r.t * $r.mb; $sxx += $r.t * $r.t }
$slope = 60 * ($n * $sxy - $sx * $sy) / ($n * $sxx - $sx * $sx)
'{0} samples after {1} s: {2:N1} MB/min (limit {3})' -f $n, $WarmupSeconds, $slope, $LimitMbMin
if ($behind -gt 0) { "the window was behind another for $behind samples: not a fair measure" }
if ($slope -gt $LimitMbMin) { exit 1 }
exit 0
