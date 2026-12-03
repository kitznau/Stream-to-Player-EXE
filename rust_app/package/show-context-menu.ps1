# Opens the File Explorer context menu for a file and reports what the menu
# contains. Two modes:
#   -MenuKey  : focus the window and press the Menu key (no mouse click, so
#               nothing can be invoked accidentally)
#   default   : plain right-click on the item, then move the cursor away
#
# Usage: pwsh -File .\show-context-menu.ps1 [-MenuKey] [-WaitSeconds 3]

param(
    [string]$WindowTitle = 'stp_ctx_test - File Explorer',
    [string]$FileName = 'sample.mp4',
    [string]$OutFile = (Join-Path $env:TEMP 'ctx_menu_modern.png'),
    [switch]$MenuKey,
    [int]$WaitSeconds = 3
)

Add-Type -AssemblyName System.Windows.Forms, System.Drawing, UIAutomationClient, UIAutomationTypes

Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public class CtxWin {
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, int dx, int dy, uint data, UIntPtr extra);
    public static void Focus(IntPtr h) { ShowWindow(h, 9); keybd_event(0x12, 0, 0, UIntPtr.Zero); keybd_event(0x12, 0, 2, UIntPtr.Zero); SetForegroundWindow(h); }
    public static void RightClick(int x, int y) {
        SetCursorPos(x, y);
        mouse_event(0x0008, 0, 0, 0, UIntPtr.Zero);
        mouse_event(0x0010, 0, 0, 0, UIntPtr.Zero);
    }
    public static void MenuKey() { keybd_event(0x5D, 0, 0, UIntPtr.Zero); keybd_event(0x5D, 0, 2, UIntPtr.Zero); }
    public static IntPtr Find(string title) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            if (!IsWindowVisible(h)) return true;
            var sb = new StringBuilder(512); GetWindowText(h, sb, 512);
            if (sb.ToString() == title) { found = h; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
"@

$hwnd = [CtxWin]::Find($WindowTitle)
if ($hwnd -eq [IntPtr]::Zero) { throw "window not found: $WindowTitle" }
[CtxWin]::Focus($hwnd)
Start-Sleep -Milliseconds 800

if ($MenuKey) {
    # Select the file first (arrow keys move the selection in the view).
    [System.Windows.Forms.SendKeys]::SendWait('{ESC}')
    Start-Sleep -Milliseconds 300
    [System.Windows.Forms.SendKeys]::SendWait($FileName.Substring(0, [Math]::Min(4, $FileName.Length)))
    Start-Sleep -Milliseconds 500
    "pressing the Menu key"
    [CtxWin]::MenuKey()
} else {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
    $cond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::NameProperty, $FileName)
    $item = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
    if (-not $item) { throw "file item not found: $FileName" }
    $r = $item.Current.BoundingRectangle
    $x = [int]($r.X + $r.Width / 2)
    $y = [int]($r.Y + $r.Height / 2)
    "right-clicking '$FileName' at ($x,$y)"
    [CtxWin]::RightClick($x, $y)
    Start-Sleep -Milliseconds 250
    [CtxWin]::SetCursorPos(30, 1100)
}

Start-Sleep -Seconds $WaitSeconds

$screen = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap -ArgumentList @($screen.Width, $screen.Height)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($screen.Left, $screen.Top, 0, 0, $bmp.Size)
$g.Dispose()
$bmp.Save($OutFile, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
"screenshot: $OutFile"

$desktop = [System.Windows.Automation.AutomationElement]::RootElement
$menuCond = New-Object System.Windows.Automation.PropertyCondition(
    [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
    [System.Windows.Automation.ControlType]::MenuItem)
$items = $desktop.FindAll([System.Windows.Automation.TreeScope]::Descendants, $menuCond)
"menu items: $($items.Count)"
foreach ($i in $items) { "  - $($i.Current.Name)" }
