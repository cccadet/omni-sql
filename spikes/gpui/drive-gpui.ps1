param([string]$Exe, [string]$Dump)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class In {
  [StructLayout(LayoutKind.Sequential)] public struct KEYBDINPUT { public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  [StructLayout(LayoutKind.Explicit)] public struct U { [FieldOffset(0)] public KEYBDINPUT k; [FieldOffset(0)] public MOUSEINPUT m; }
  [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public U u; }
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern uint SendInput(uint n, INPUT[] i, int size);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern short VkKeyScanW(char c);
  [DllImport("user32.dll")] public static extern uint MapVirtualKeyW(uint code, uint type);
  public static void Key(ushort vk, bool up) {
    var i = new INPUT { type = 1 }; i.u.k.wVk = vk; i.u.k.wScan = (ushort)MapVirtualKeyW(vk, 0); i.u.k.dwFlags = up ? 2u : 0u;
    SendInput(1, new[] { i }, Marshal.SizeOf(typeof(INPUT)));
  }
  public static void Tap(ushort vk, bool shift) {
    if (shift) Key(0x10, false); Key(vk, false); Key(vk, true); if (shift) Key(0x10, true);
    System.Threading.Thread.Sleep(40);
  }
  public static void Click(int x, int y) {
    SetCursorPos(x, y);
    var d = new INPUT { type = 0 }; d.u.m.dwFlags = 2; var u = new INPUT { type = 0 }; u.u.m.dwFlags = 4;
    SendInput(2, new[] { d, u }, Marshal.SizeOf(typeof(INPUT)));
    System.Threading.Thread.Sleep(150);
  }
  public static void Wheel(int x, int y, int ticks) {
    SetCursorPos(x, y);
    for (int k = 0; k < ticks; k++) { var w = new INPUT { type = 0 }; w.u.m.dwFlags = 0x800; w.u.m.mouseData = unchecked((uint)-120); SendInput(1, new[] { w }, Marshal.SizeOf(typeof(INPUT))); System.Threading.Thread.Sleep(8); }
  }
}
"@
function Type-Char([char]$c) {
  $r = [In]::VkKeyScanW($c); if ($r -eq -1) { throw "char $c not on layout" }
  [In]::Tap([uint16]($r -band 0xFF), (($r -shr 8) -band 1) -eq 1)
}
function Type-Dead([char]$dead, [char]$letter) { Type-Char $dead; Type-Char $letter }

Remove-Item $Dump -ErrorAction SilentlyContinue
$env:SPIKE_DUMP = $Dump
$p = Start-Process $Exe -PassThru
for ($k = 0; $k -lt 100 -and $p.MainWindowHandle -eq 0; $k++) { Start-Sleep -Milliseconds 200; $p.Refresh() }
Start-Sleep -Seconds 2; $p.Refresh()
"startup: window after $([math]::Round(($k*0.2),1))s; working set $([math]::Round($p.WorkingSet64/1MB)) MB, private $([math]::Round($p.PrivateMemorySize64/1MB)) MB"
$h = $p.MainWindowHandle; [In]::SetForegroundWindow($h) | Out-Null; Start-Sleep -Milliseconds 300
$rc = New-Object In+RECT; [In]::GetWindowRect($h, [ref]$rc) | Out-Null
"window rect: $($rc.L),$($rc.T) - $($rc.R),$($rc.B)"
# focus editor, go to end
[In]::Click($rc.L + 400, $rc.T + 150)
[In]::Key(0x11, $false); [In]::Tap(0x23, $false); [In]::Key(0x11, $true)
[In]::Tap(0x0D, $false)
# dead keys via the active layout (ABNT2): ´a `a ~a ^e ¨u, plus ç and plain text
Type-Dead '´' 'a'; Type-Char ' '
Type-Dead '`' 'a'; Type-Char ' '
Type-Dead '~' 'a'; Type-Char ' '
Type-Dead '^' 'e'; Type-Char ' '
Type-Dead '¨' 'u'; Type-Char ' '
Type-Char 'ç'; Type-Char ' '
Type-Dead '´' 'E'; Type-Char ' '
Type-Dead '~' 'O'
Start-Sleep -Milliseconds 800
$text = Get-Content $Dump -Raw -Encoding utf8
$last = ($text -split "`n")[-1]
"editor last line: [$last]"
"expected:         [á à ã ê ü ç É Õ]"
"dead keys OK: $($last -ceq 'á à ã ê ü ç É Õ')"
# scroll the 1M-row grid hard, then jump to the end
$p.Refresh(); $before = $p.WorkingSet64
$sw = [Diagnostics.Stopwatch]::StartNew()
[In]::Wheel($rc.L + 600, $rc.T + 600, 400)
$sw.Stop()
[In]::Click($rc.L + 200, $rc.T + 500)
[In]::Key(0x11, $false); [In]::Tap(0x23, $false); [In]::Key(0x11, $true)
Start-Sleep -Seconds 1; $p.Refresh()
"after 400 wheel ticks in $($sw.ElapsedMilliseconds) ms + Ctrl+End: working set $([math]::Round($p.WorkingSet64/1MB)) MB (was $([math]::Round($before/1MB)) MB), private $([math]::Round($p.PrivateMemorySize64/1MB)) MB, responding=$($p.Responding)"
$p.Id | Set-Content "$Dump.pid"
