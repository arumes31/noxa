# Measurements for the iced spike. Run with Windows PowerShell 5.1:
#   powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1 -Mode mem   [-Messages 30|10000]
#   powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1 -Mode uia
#   powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1 -Mode anim    (CPU and GPU, idle and with the speaking animation; then the S key)
#   powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1 -Mode look -Shot <folder>   (pictures of scroll end, thumb drag, send, hover)
#   powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1 -Mode scroll [-Messages 10000] [-Extra --no-window]
#   powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1 -Mode frame   (moves the real mouse for a few seconds)
# It starts its own copy of the spike and stops exactly that process at the end.
param([string]$Mode = 'mem', [int]$Messages = 30, [string]$Shot = '', [string]$Extra = '')
$ErrorActionPreference = 'Stop'
$exe = Join-Path $PSScriptRoot 'target\release\ui-iced.exe'

Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class W {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string cls, string title);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern long GetWindowLongPtr(IntPtr h, int i);
  [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT p);
  [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr h, uint f);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int size);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out int v, int size);
}
'@

function Start-Spike([string[]]$more) {
  $p = Start-Process $exe -ArgumentList (@('--messages', $Messages) + $more) -PassThru
  # Process.MainWindowHandle can return winit's hidden helper window, so find the window by its title and check the owner
  $script:hwnd = [IntPtr]::Zero
  for ($i = 0; $i -lt 50 -and $script:hwnd -eq [IntPtr]::Zero; $i++) {
    Start-Sleep -Milliseconds 100
    $w = [W]::FindWindow([NullString]::Value, 'noXa iced spike'); $owner = 0
    if ($w -ne [IntPtr]::Zero) { [void][W]::GetWindowThreadProcessId($w, [ref]$owner); if ($owner -eq $p.Id) { $script:hwnd = $w } }
  }
  if ($script:hwnd -eq [IntPtr]::Zero) { Stop-Process -Id $p.Id; throw 'the spike window did not open' }
  $p
}
function Rect($h) { $r = New-Object W+RECT; [void][W]::GetWindowRect($h, [ref]$r); $r }
function Show($label, $h) { $r = Rect $h; $c = New-Object W+RECT; [void][W]::GetClientRect($h, [ref]$c); '{0,-34} zoomed={1} iconic={2} rect={3},{4} {5}x{6} client={7}x{8}' -f $label, [W]::IsZoomed($h), [W]::IsIconic($h), $r.L, $r.T, ($r.R - $r.L), ($r.B - $r.T), $c.R, $c.B }

if ($Mode -eq 'mem') {
  $p = Start-Spike @()
  try {
    Start-Sleep -Seconds 12   # about 2 s to settle, then 10 s idle
    $p.Refresh()
    '{0} messages: PrivateMemorySize64 = {1:N1} MB, WorkingSet64 = {2:N1} MB' -f $Messages, ($p.PrivateMemorySize64 / 1MB), ($p.WorkingSet64 / 1MB)
  } finally { Stop-Process -Id $p.Id }
}

if ($Mode -eq 'uia') {
  Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
  $p = Start-Spike @()
  try {
    Start-Sleep -Seconds 2
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
    'root: name="{0}" type={1} class={2}' -f $root.Current.Name, $root.Current.ControlType.ProgrammaticName, $root.Current.ClassName
    $all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    'descendants: {0}' -f $all.Count
    $all | Select-Object -First 25 | ForEach-Object { '  name="{0}" type={1}' -f $_.Current.Name, $_.Current.ControlType.ProgrammaticName }
  } finally { Stop-Process -Id $p.Id }
}

if ($Mode -eq 'frame') {
  $p = Start-Spike @()
  $h = $hwnd
  $saved = New-Object W+POINT; [void][W]::GetCursorPos([ref]$saved)
  # client coordinates to screen; refuses to act when another window is under that point
  function At([int]$x, [int]$y) {
    $pt = New-Object W+POINT; $pt.X = $x; $pt.Y = $y; [void][W]::ClientToScreen($h, [ref]$pt)
    if ([W]::GetAncestor([W]::WindowFromPoint($pt), 2) -ne $h) { throw "another window is at client $x,$y" }
    [void][W]::SetCursorPos($pt.X, $pt.Y); Start-Sleep -Milliseconds 120
  }
  function Down { [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60 }
  function Up { [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 250 }
  function Width { $c = New-Object W+RECT; [void][W]::GetClientRect($h, [ref]$c); $c.R }
  function Key([byte[]]$vks) {
    if ([W]::GetForegroundWindow() -ne $h) { 'keys {0} NOT sent: the spike is not the foreground window' -f ($vks -join '+'); return }
    foreach ($k in $vks) { [W]::keybd_event($k, 0, 0, [UIntPtr]::Zero) }
    [array]::Reverse($vks); foreach ($k in $vks) { [W]::keybd_event($k, 0, 2, [UIntPtr]::Zero) }
    Start-Sleep -Milliseconds 700
  }
  try {
    Start-Sleep -Seconds 2
    [void][W]::SetForegroundWindow($h); Start-Sleep -Milliseconds 300
    $style = [W]::GetWindowLongPtr($h, -16)
    'style: WS_CAPTION={0} WS_THICKFRAME={1} WS_MAXIMIZEBOX={2} WS_MINIMIZEBOX={3} WS_SYSMENU={4}' -f (($style -band 0xC00000) -eq 0xC00000), [bool]($style -band 0x40000), [bool]($style -band 0x10000), [bool]($style -band 0x20000), [bool]($style -band 0x80000)
    $c = New-Object W+RECT; [void][W]::GetClientRect($h, [ref]$c); $r = Rect $h
    'client area {0}x{1}, window {2}x{3}' -f $c.R, $c.B, ($r.R - $r.L), ($r.B - $r.T)
    $corner = 0; $hr = [W]::DwmGetWindowAttribute($h, 33, [ref]$corner, 4); 'DWMWA_WINDOW_CORNER_PREFERENCE hr=0x{0:X} value={1} (2 = round)' -f $hr, $corner
    # hit test over the maximize button: 9 (HTMAXBUTTON) would be needed for the Windows 11 snap-layout flyout
    $pt = New-Object W+POINT; $pt.X = (Width) - 60; $pt.Y = 21; [void][W]::ClientToScreen($h, [ref]$pt)
    $lp = [IntPtr](($pt.Y -shl 16) -bor ($pt.X -band 0xFFFF))
    'WM_NCHITTEST over the maximize button = {0} (1 = HTCLIENT, 9 = HTMAXBUTTON)' -f [W]::SendMessage($h, 0x84, [IntPtr]::Zero, $lp)
    if ($Shot) {  # the window with 24px of desktop around it, to look at shadow and corners
      $bmp = New-Object Drawing.Bitmap(($r.R - $r.L + 48), ($r.B - $r.T + 48))
      $g = [Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen($r.L - 24, $r.T - 24, 0, 0, $bmp.Size); $bmp.Save($Shot); $g.Dispose(); $bmp.Dispose()
    }
    Show 'start' $h
    At ((Width) - 60) 21; Down; Up; Show 'click maximize button' $h
    At ((Width) - 60) 21; Down; Up; Show 'click it again (restore)' $h
    At 800 21; Down; Up; Down; Up; Start-Sleep -Milliseconds 400; Show 'double-click the top bar' $h
    At 800 21; Down; Up; Down; Up; Start-Sleep -Milliseconds 400; Show 'double-click it again' $h
    if ([W]::IsZoomed($h)) { [void][W]::ShowWindow($h, 9); Start-Sleep -Milliseconds 400; Show '(restored by the script)' $h }
    At 800 21; Down; $q = New-Object W+POINT; [void][W]::GetCursorPos([ref]$q)
    1..10 | ForEach-Object { [void][W]::SetCursorPos($q.X + 8 * $_, $q.Y + 5 * $_); Start-Sleep -Milliseconds 30 }; Up; Show 'drag the top bar by +80,+50' $h
    At ((Width) - 2) 400; Down; [void][W]::GetCursorPos([ref]$q)
    1..10 | ForEach-Object { [void][W]::SetCursorPos($q.X + 6 * $_, $q.Y); Start-Sleep -Milliseconds 30 }; Up; Show 'drag the right edge by +60' $h
    $before = Rect $h
    At 800 21; Down; [void][W]::GetCursorPos([ref]$q)
    $top = [Windows.Forms.Screen]::FromHandle($h).Bounds.Top
    1..10 | ForEach-Object { [void][W]::SetCursorPos($q.X, [int]($q.Y + ($top - $q.Y) * $_ / 10)); Start-Sleep -Milliseconds 40 }; Start-Sleep -Milliseconds 500; Up; Show 'drag the top bar to the screen top' $h
    if ([W]::IsZoomed($h)) { [void][W]::ShowWindow($h, 9); Start-Sleep -Milliseconds 400 }
    At 800 21; Down; Up   # a real click makes the spike the foreground window
    Key @(0x5B, 0x25); Key @(0x1B); Show 'Win+Left' $h
    'work area: {0}' -f [Windows.Forms.Screen]::FromHandle($h).WorkingArea
    Key @(0x5B, 0x26); Key @(0x1B); Show 'Win+Up' $h
    [void][W]::ShowWindow($h, 9); Start-Sleep -Milliseconds 400
    At ((Width) - 100) 21; Down; Up; Start-Sleep -Milliseconds 400; Show 'click minimize button' $h
    [void][W]::ShowWindow($h, 9); Start-Sleep -Milliseconds 500; [void][W]::SetForegroundWindow($h); Start-Sleep -Milliseconds 300
    At ((Width) - 20) 21; Down; Up; Start-Sleep -Milliseconds 800; $p.Refresh()
    'click close button: process exited = {0}' -f $p.HasExited
  } finally {
    [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)   # never leave the button down
    [void][W]::SetCursorPos($saved.X, $saved.Y)
    $p.Refresh(); if (-not $p.HasExited) { Stop-Process -Id $p.Id }
  }
}

if ($Mode -eq 'scroll') {
  # Puts the real pointer over the chat log and turns the wheel 120 notches up, 16 ms apart, then puts the pointer back.
  # (Messages posted to the window do not work: winit sees that the real pointer is elsewhere and reports that the cursor left.)
  # The spike prints the time of every view() call with --timing.
  $log = Join-Path $env:TEMP 'ui-iced-timing.log'
  $more = @('--timing'); if ($Extra) { $more += $Extra }
  $p = Start-Process $exe -ArgumentList (@('--messages', $Messages) + $more) -PassThru -RedirectStandardError $log
  $h = [IntPtr]::Zero
  for ($i = 0; $i -lt 300 -and $h -eq [IntPtr]::Zero; $i++) { Start-Sleep -Milliseconds 100; $w = [W]::FindWindow([NullString]::Value, 'noXa iced spike'); $o = 0; if ($w -ne [IntPtr]::Zero) { [void][W]::GetWindowThreadProcessId($w, [ref]$o); if ($o -eq $p.Id) { $h = $w } } }
  try {
    if ($h -eq [IntPtr]::Zero) { throw 'the spike window did not open in 30 s' }
    Start-Sleep -Seconds 3
    $before = (Get-Content $log).Count
    $pt = New-Object W+POINT; $pt.X = 640; $pt.Y = 450; [void][W]::ClientToScreen($h, [ref]$pt)
    $saved = New-Object W+POINT; [void][W]::GetCursorPos([ref]$saved)
    if ([W]::GetAncestor([W]::WindowFromPoint($pt), 2) -ne $h) { throw 'another window covers the chat log' }
    [void][W]::SetCursorPos($pt.X, $pt.Y); Start-Sleep -Milliseconds 300
    $before = (Get-Content $log).Count
    $cpu = $p.TotalProcessorTime; $sw = [Diagnostics.Stopwatch]::StartNew()
    1..120 | ForEach-Object { [W]::mouse_event(0x0800, 0, 0, 120, [UIntPtr]::Zero); Start-Sleep -Milliseconds 16 }
    Start-Sleep -Milliseconds 500; $p.Refresh(); [void][W]::SetCursorPos($saved.X, $saved.Y)
    $times = Get-Content $log | Select-Object -Skip $before | Where-Object { $_ -match '^view_us (\d+)$' } | ForEach-Object { [double]$Matches[1] / 1000 }
    $m = $times | Measure-Object -Average -Maximum
    '{0} messages {1}: {2} view() calls during 120 wheel notches in {3:N1} s, average {4:N3} ms, longest {5:N3} ms, CPU time used {6:N2} s' -f $Messages, $Extra, $m.Count, $sw.Elapsed.TotalSeconds, $m.Average, $m.Maximum, ($p.TotalProcessorTime - $cpu).TotalSeconds
  } finally { Stop-Process -Id $p.Id }
}

if ($Mode -eq 'anim') {
  $log = Join-Path $env:TEMP 'ui-iced-anim.log'
  function Find-Spike($p) {
    for ($i = 0; $i -lt 100; $i++) { Start-Sleep -Milliseconds 100; $w = [W]::FindWindow([NullString]::Value, 'noXa iced spike'); $o = 0; if ($w -ne [IntPtr]::Zero) { [void][W]::GetWindowThreadProcessId($w, [ref]$o); if ($o -eq $p.Id) { return $w } } }
    throw 'the spike window did not open'
  }
  # 10 s of process CPU time (as a share of one core) and of the GPU engine counters of that process
  function Sample($p, $label) {
    $cpu = $p.TotalProcessorTime; $lines = (Get-Content $log).Count
    $gpu = (Get-Counter "\GPU Engine(pid_$($p.Id)_*)\Utilization Percentage" -SampleInterval 1 -MaxSamples 10 -ErrorAction SilentlyContinue).CounterSamples
    $p.Refresh()
    $views = ((Get-Content $log | Select-Object -Skip $lines) -match '^view_us').Count
    $byEngine = $gpu | Group-Object { ($_.InstanceName -replace '.*engtype_', '') } | ForEach-Object { '{0} {1:N2}%' -f $_.Name, (($_.Group | Measure-Object CookedValue -Sum).Sum / 10) }
    '{0,-22} CPU {1:N2}% of one core, {2:N1} view() calls per second, GPU engines: {3}' -f $label, (($p.TotalProcessorTime - $cpu).TotalSeconds * 10), ($views / 10), ($byEngine -join ', ')
  }
  foreach ($run in @(@('idle', @()), @('speaking, reduce motion', @('--speaking')), @('speaking animation', @('--speaking', '--force-motion')))) {
    $p = Start-Process $exe -ArgumentList (@('--timing') + $run[1]) -PassThru -RedirectStandardError $log
    try { $null = Find-Spike $p; Start-Sleep -Seconds 15; Sample $p $run[0] } finally { Stop-Process -Id $p.Id }
  }
  # the S key: click the top bar (this also takes the keyboard focus out of the composer), then press S twice
  $p = Start-Process $exe -ArgumentList '--timing' -PassThru -RedirectStandardError $log
  $saved = New-Object W+POINT; [void][W]::GetCursorPos([ref]$saved)
  try {
    $h = Find-Spike $p; Start-Sleep -Seconds 2
    $pt = New-Object W+POINT; $pt.X = 700; $pt.Y = 21; [void][W]::ClientToScreen($h, [ref]$pt)
    if ([W]::GetAncestor([W]::WindowFromPoint($pt), 2) -ne $h) { throw 'another window covers the top bar' }
    [void][W]::SetCursorPos($pt.X, $pt.Y); Start-Sleep -Milliseconds 150
    [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60; [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 600
    foreach ($n in 1, 2) {
      if ([W]::GetForegroundWindow() -ne $h) { 'S key NOT sent: the spike is not the foreground window'; break }
      [W]::keybd_event(0x53, 0, 0, [UIntPtr]::Zero); [W]::keybd_event(0x53, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 700
    }
    'S key log: ' + ((Get-Content $log | Where-Object { $_ -match '^speaking' }) -join ', ')
  } finally { [void][W]::SetCursorPos($saved.X, $saved.Y); Stop-Process -Id $p.Id }
}

if ($Mode -eq 'look') {
  # Each case starts the spike with a delayed screenshot, acts with the real mouse or keyboard during the delay,
  # and waits for the spike to write the picture and exit.
  $saved = New-Object W+POINT; [void][W]::GetCursorPos([ref]$saved)
  function Case($name, [string[]]$more, [scriptblock]$act) {
    $png = Join-Path $Shot "$name.png"
    $p = Start-Process $exe -ArgumentList ($more + @('--delay', '6000', '--screenshot', $png)) -PassThru
    try {
      $h = [IntPtr]::Zero
      for ($i = 0; $i -lt 100 -and $h -eq [IntPtr]::Zero; $i++) { Start-Sleep -Milliseconds 100; $w = [W]::FindWindow([NullString]::Value, 'noXa iced spike'); $o = 0; if ($w -ne [IntPtr]::Zero) { [void][W]::GetWindowThreadProcessId($w, [ref]$o); if ($o -eq $p.Id) { $h = $w } } }
      Start-Sleep -Milliseconds 2000
      & $act $h
      if (-not $p.WaitForExit(15000)) { throw "${name}: no screenshot" }
      "$name -> $png"
    } finally { [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); [void][W]::SetCursorPos($saved.X, $saved.Y); $p.Refresh(); if (-not $p.HasExited) { Stop-Process -Id $p.Id } }
  }
  function Go($h, [int]$x, [int]$y) {
    $pt = New-Object W+POINT; $pt.X = $x; $pt.Y = $y; [void][W]::ClientToScreen($h, [ref]$pt)
    if ([W]::GetAncestor([W]::WindowFromPoint($pt), 2) -ne $h) { throw "another window is at client $x,$y" }
    [void][W]::SetCursorPos($pt.X, $pt.Y); Start-Sleep -Milliseconds 100
    [W]::mouse_event(1, 1, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 50; [W]::mouse_event(1, [uint32]4294967295, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 100
  }
  Case 'end-10000' @('--messages', '10000') { param($h) }
  Case 'thumb-drag-10000' @('--messages', '10000') { param($h)
    Go $h 997 706; [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80
    $q = New-Object W+POINT; [void][W]::GetCursorPos([ref]$q)
    1..25 | ForEach-Object { [void][W]::SetCursorPos($q.X, $q.Y - 10 * $_); Start-Sleep -Milliseconds 30 }
    [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 200; Go $h 640 30 }
  Case 'send' @() { param($h)
    Go $h 600 754; [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60; [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 400
    if ([W]::GetForegroundWindow() -ne $h) { 'keys NOT sent: the spike is not the foreground window'; return }
    foreach ($k in 0x48, 0x49, 0x0D) { [W]::keybd_event($k, 0, 0, [UIntPtr]::Zero); [W]::keybd_event($k, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 150 }
    Go $h 640 30 }
  Case 'hover-row' @() { param($h) Go $h 640 560 }
  Case 'hover-close' @() { param($h) Go $h 1272 21 }
  Case 'hover-close-glyph' @() { param($h) Go $h 1259 21 }
}
