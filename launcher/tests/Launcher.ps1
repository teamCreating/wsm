#requires -Version 5.1
# Run against a staged copy. Never switches desktops or sends global input.
param(
    [string]$Directory = (Join-Path $PSScriptRoot '../../target/launcher'),
    [string]$RuntimeDirectory = '',
    [switch]$Background,
    [string]$Worker = ''
)
$ErrorActionPreference = 'Stop'
# Checking a prepared system reads every shared cache in full.
$verifySeconds = if ($RuntimeDirectory) { 300 } else { 0 }
$exe = (Resolve-Path -LiteralPath (Join-Path $Directory 'Wsm.Launcher.exe')).Path
if (Get-Process -Name Wsm.Launcher -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) {
    Write-Output 'Skipped because this copy of Wsm.Launcher is already running.'
    return
}

# UI Automation needs its own process on the test desktop. The inner process
# alone changes LOCALAPPDATA and starts the launcher on the inherited desktop.
if (!('LauncherFixture' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
public static class LauncherFixture {
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    struct Startup { public int cb; public string reserved, desktop, title;
        public int x,y,w,h,cx,cy,fill,flags; public short show,pad; public IntPtr extra,input,output,error; }
    struct Child { public IntPtr process, thread; public int pid, tid; }
    [DllImport("user32", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, int flags, int access, IntPtr security);
    [DllImport("user32")] static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32")] static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int height, int flags);
    [DllImport("user32")] public static extern uint GetDpiForWindow(IntPtr h);
    [DllImport("user32")] public static extern bool GetWindowRect(IntPtr h, [Out] int[] coords);
    [DllImport("user32")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
    [DllImport("user32")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32")] static extern int GetWindowThreadProcessId(IntPtr h, IntPtr process);
    [DllImport("user32")] static extern bool GetGUIThreadInfo(int thread, ref GuiInfo info);
    [DllImport("user32")] static extern IntPtr GetAncestor(IntPtr h, int flags);
    [StructLayout(LayoutKind.Sequential)]
    struct GuiInfo {
        public int size, flags;
        public IntPtr active, focus, capture, owner, move, caret;
        public int left, top, right, bottom;
    }
    public static void Move(IntPtr h, int x, int y) {
        if (!SetWindowPos(h, IntPtr.Zero, x, y, 0, 0, 0x15)) throw new Exception("Window move failed");
    }
    public static void Resize(IntPtr h, int width, int height) {
        if (!SetWindowPos(h, IntPtr.Zero, 0, 0, width, height, 0x16)) throw new Exception("Window resize failed");
    }
    // GetForegroundWindow belongs to the input desktop. Inspect this test's UI thread instead.
    public static bool Focused(IntPtr h) {
        var info = new GuiInfo { size = Marshal.SizeOf(typeof(GuiInfo)) };
        int tid = GetWindowThreadProcessId(h, IntPtr.Zero);
        return tid != 0 && GetGUIThreadInfo(tid, ref info) && info.active == h && GetAncestor(info.focus, 2) == h;
    }
    public static void OpenContextMenu(IntPtr window) {
        var info = new GuiInfo { size = Marshal.SizeOf(typeof(GuiInfo)) };
        int tid = GetWindowThreadProcessId(window, IntPtr.Zero);
        if (tid == 0 || !GetGUIThreadInfo(tid, ref info) ||
            GetAncestor(info.active, 2) != window || GetAncestor(info.focus, 2) != window)
            throw new Exception("Test window does not have focus");
        // VK_APPS on this desktop's focused XAML input window only.
        var key = new IntPtr(0x5d);
        if (!PostMessage(info.focus, 0x100, key, new IntPtr(0x015d0001)) ||
            !PostMessage(info.focus, 0x101, key, new IntPtr(unchecked((int)0xc15d0001))))
            throw new Exception("Context menu key failed");
    }
    public static void SendTrayKey(IntPtr window, int key, int scan) {
        // The flyout has its own input site. Only target this fixture's UI thread.
        var info = new GuiInfo { size = Marshal.SizeOf(typeof(GuiInfo)) };
        int tid = GetWindowThreadProcessId(window, IntPtr.Zero);
        int flags = (scan << 16) | 1;
        if (tid == 0 || !GetGUIThreadInfo(tid, ref info) ||
            GetWindowThreadProcessId(info.focus, IntPtr.Zero) != tid ||
            !PostMessage(info.focus, 0x100, new IntPtr(key), new IntPtr(flags)) ||
            !PostMessage(info.focus, 0x101, new IntPtr(key), new IntPtr(flags | unchecked((int)0xc0000000))))
            throw new Exception("Tray menu key failed");
    }
    public static void ToggleInput(IntPtr window) {
        var info = new GuiInfo { size = Marshal.SizeOf(typeof(GuiInfo)) };
        int tid = GetWindowThreadProcessId(window, IntPtr.Zero);
        if (tid == 0 || !GetGUIThreadInfo(tid, ref info) || GetAncestor(info.focus, 2) != window ||
            !PostMessage(info.focus, 0x100, (IntPtr)0x11, (IntPtr)0x1d0001) ||
            !PostMessage(info.focus, 0x100, (IntPtr)0x12, (IntPtr)0x380001) ||
            !PostMessage(info.focus, 0x101, (IntPtr)0x12, (IntPtr)unchecked((int)0xc0380001)) ||
            !PostMessage(info.focus, 0x101, (IntPtr)0x11, (IntPtr)unchecked((int)0xc01d0001)))
            throw new Exception("Failed to send Ctrl+Alt to the test view");
    }
    [DllImport("kernel32", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateProcess(string exe, StringBuilder args, IntPtr p, IntPtr t, bool inherit,
        int flags, IntPtr env, string cwd, ref Startup startup, out Child child);
    [DllImport("kernel32")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32")] static extern uint WaitForSingleObject(IntPtr h, uint timeout);
    [DllImport("kernel32")] static extern bool GetExitCodeProcess(IntPtr h, out int code);
    [DllImport("kernel32", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFile(string path, int access, int share, IntPtr security,
        int create, int flags, IntPtr template);
    [DllImport("kernel32", SetLastError=true)]
    static extern bool GetFileInformationByHandle(SafeFileHandle f, [Out] uint[] info);
    public static string DataKey(string path) {
        using (var f = CreateFile(path, 0x81, 3, IntPtr.Zero, 3, 0x2200000, IntPtr.Zero)) {
            var info = new uint[13];
            if (f.IsInvalid || !GetFileInformationByHandle(f,info)) throw new Win32Exception();
            return String.Format("{0:x8}{1:x8}{2:x8}", info[7],info[11],info[12]);
        }
    }
    public static int Run(string name, string exe, string args, uint timeoutMs) {
        var z = IntPtr.Zero;
        var desktop = CreateDesktop(name,z,z,0,0x1ff,z);
        if (desktop == z) throw new Win32Exception();
        try {
            var start = new Startup { cb=Marshal.SizeOf(typeof(Startup)), desktop=name };
            Child child;
            if (!CreateProcess(exe,new StringBuilder(args),z,z,false,0x08000000,z,null,ref start,out child))
                throw new Win32Exception();
            CloseHandle(child.thread);
            try {
                int code;
                if (WaitForSingleObject(child.process,timeoutMs) != 0 || !GetExitCodeProcess(child.process,out code))
                    throw new Exception("UI test timed out");
                return code;
            } finally { CloseHandle(child.process); }
        } finally { CloseDesktop(desktop); }
    }
}
'@
}
if (!$Worker) {
    $token = 'WsmUi' + [guid]::NewGuid().ToString('N')
    $scratch = Join-Path ([IO.Path]::GetTempPath()) $token
    [void][IO.Directory]::CreateDirectory($scratch)
    $shell = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
    $cmd = '"{0}" -NoProfile -NonInteractive -File "{1}" -Directory "{2}" -Worker {3}' -f $shell,$PSCommandPath,(Split-Path $exe),$token
    if ($RuntimeDirectory) {
        $cmd += ' -RuntimeDirectory "{0}"' -f (Resolve-Path -LiteralPath $RuntimeDirectory).Path
    }
    if ($Background) { $cmd += ' -Background' }
    $code = [LauncherFixture]::Run($token,$shell,$cmd,((240 + $verifySeconds) * 1000))
    Write-Output "Fixture $scratch"
    Get-Content -LiteralPath (Join-Path $scratch 'result.log') -Encoding UTF8
    if ($code) { throw "Launcher UI test failed ($code)" }
    return
}
if ($Worker -notmatch '^WsmUi[a-f0-9]{32}$') { throw 'Invalid fixture' }
$env:LOCALAPPDATA = Join-Path ([IO.Path]::GetTempPath()) $Worker
$library = Join-Path $env:LOCALAPPDATA 'WSM/library.json'
$storage = Join-Path $env:LOCALAPPDATA 'WSM/Instances'
function Write-Result($line) {
    [IO.File]::AppendAllText((Join-Path $env:LOCALAPPDATA 'result.log'), $line + [Environment]::NewLine)
}
function Write-Fixture($path, $value) {
    [IO.File]::WriteAllText($path, ($value | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))
}
function New-InstanceFixture($name) {
    $id = [guid]::NewGuid().ToString('N')
    $dir = Join-Path $storage $id
    $data = [IO.Directory]::CreateDirectory((Join-Path $dir 'Data')).FullName
    $obj = @{
        id=$id; name=$name; revision=1; version='27.3'; build='26C62'; runtimeId=('a' * 64)
        runtime=(Join-Path $env:LOCALAPPDATA 'absent'); data=$data; dataKey=[LauncherFixture]::DataKey($data)
        displayPolicy='follow'; guestScale='auto'; view='fit'; width=1920; height=1080
    }
    Write-Fixture (Join-Path $dir 'instance.json') $obj
    return $obj
}
function Wait-UiState($description, [scriptblock]$condition, [int]$seconds = 12) {
    $deadline = [DateTime]::UtcNow.AddSeconds($seconds)
    do {
        if ($app.HasExited) { throw "Exited with $($app.ExitCode) while waiting for $description" }
        try {
            $value = & $condition
            if ($value) { return $value }
        } catch [Windows.Automation.ElementNotAvailableException] {}
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "Timed out waiting for $description"
}
function Get-UiWindows {
    [Windows.Automation.AutomationElement]::RootElement.FindAll('Children', [Windows.Automation.Condition]::TrueCondition) |
        Where-Object { $_.Current.ProcessId -eq $app.Id -and $_.Current.ClassName -eq 'WinUIDesktopWin32WindowClass' }
}
function Find-UiControl($window, $id) {
    $filter = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::AutomationIdProperty,$id)
    $window.FindFirst('Descendants',$filter)
}
function Get-UiControl($window, $id) { Wait-UiState $id { Find-UiControl $window $id } }
function Invoke-UiButton($window, $id) {
    (Get-UiControl $window $id).GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
}
function Find-UiPopupItem($id) {
    $owner = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ProcessIdProperty,$app.Id)
    foreach ($root in [Windows.Automation.AutomationElement]::RootElement.FindAll('Children',$owner)) {
        $item = Find-UiControl $root $id
        if ($item -and !$item.Current.IsOffscreen) { return $item }
    }
}
function Invoke-InstanceMenu($name, $action, $button) {
    $list = Get-UiControl $main 'MenuItemsHost'
    $filter = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty,$name)
    $row = Wait-UiState $name { $list.FindFirst('Descendants',$filter) }
    $row.SetFocus()
    [void](Wait-UiState 'focused instance' { $row.Current.HasKeyboardFocus })
    [LauncherFixture]::OpenContextMenu($main.Current.NativeWindowHandle)
    $previousTop = -1
    foreach ($id in 'OpenInstanceFolder','RemoveInstance','DeleteInstance','EditInstance') {
        $item = Wait-UiState $id { Find-UiPopupItem $id }
        $top = $item.Current.BoundingRectangle.Top
        if ($top -le $previousTop) { throw "Unexpected menu order at $id" }
        $previousTop = $top
        if ($item.Current.Name -ne $strings.SelectSingleNode("/root/data[@name='$id']/value").InnerText) {
            throw "Unexpected instance action $id"
        }
        if ($action -eq $id) { $choice = $item }
    }
    $choice.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    if ($action -in 'OpenInstanceFolder','EditInstance') { return }
    $label = $action.Replace('Instance','Button')
    if ((Get-UiControl $main 'PrimaryButton').Current.Name -ne $strings.SelectSingleNode("/root/data[@name='$label']/value").InnerText) {
        throw "Unexpected confirmation for $action"
    }
    Invoke-UiButton $main $button
    [void](Wait-UiState 'dismiss instance dialog' { !(Find-UiControl $main 'PrimaryButton') })
}
function Invoke-FirmwareMenu($id, $expectedPath = $RuntimeDirectory) {
    $row = Get-UiControl $main 'RuntimeItem'
    if ((Get-UiControl $row 'SystemPath').Current.Name -ne $expectedPath) { throw 'Unexpected firmware path' }
    $actions = 'UseFirmware','CheckFirmware','RemoveFirmware','DeleteFirmware'
    foreach ($action in $actions) {
        if (Find-UiControl $row $action) { throw "Inline firmware action $action" }
    }
    $row.SetFocus()
    [void](Wait-UiState 'focused firmware item' { $row.Current.HasKeyboardFocus })
    [LauncherFixture]::OpenContextMenu($main.Current.NativeWindowHandle)
    foreach ($action in $actions) {
        $item = Wait-UiState "firmware context menu $action" { Find-UiPopupItem $action }
        if ($item.Current.ControlType -ne [Windows.Automation.ControlType]::MenuItem -or
            $item.Current.Name -ne $strings.SelectSingleNode("/root/data[@name='$action.Text']/value").InnerText) {
            throw "Unexpected menu item $action"
        }
        if ($action -eq $id) { $selected = $item }
    }
    $selected.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
}
function Test-FirmwareRemoval {
    # Exercise destructive actions only on a synthetic, unverified catalog entry
    # under the temporary library. Never confirm deletion of -RuntimeDirectory.
    $path = Join-Path $env:LOCALAPPDATA 'TestFirmware'
    foreach ($folder in 'rootfs','cache','Data') {
        [void][IO.Directory]::CreateDirectory((Join-Path $path $folder))
    }
    $manifest = Join-Path $path 'manifest.json'
    Write-Fixture $manifest @{
        schema_version=1; product_version='27.3'; product_build_version='26C62'
        device_class='j313ap'; data_initialized=$true
    }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $hash = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($manifest))).Replace('-','').ToLowerInvariant() }
    finally { $sha.Dispose() }
    $index = Join-Path $env:LOCALAPPDATA 'WSM/runtimes.json'
    foreach ($action in 'RemoveFirmware','DeleteFirmware') {
        Write-Fixture $index @{ $path=$hash }
        Start-UiFixture
        Invoke-UiButton $main 'ManageFirmware'
        foreach ($button in 'CloseButton','PrimaryButton') {
            Invoke-FirmwareMenu $action $path
            $key = $action.Replace('Firmware','Button')
            if ((Get-UiControl $main 'PrimaryButton').Current.Name -ne $strings.SelectSingleNode("/root/data[@name='$key']/value").InnerText) {
                throw "Unexpected confirmation for $action"
            }
            [void](Wait-UiState 'firmware path in confirmation' {
                $main.FindAll('Descendants',[Windows.Automation.Condition]::TrueCondition) |
                    Where-Object { ([string]$_.Current.Name).Contains($path) -and $_.Current.Name -ne $path -and
                        $_.Current.ControlType -eq [Windows.Automation.ControlType]::Text } |
                    Select-Object -First 1
            })
            Invoke-UiButton $main $button
            [void](Wait-UiState 'dismiss firmware dialog' { !(Find-UiControl $main 'PrimaryButton') })
            if ($button -eq 'CloseButton' -and !(Test-Path -LiteralPath $manifest)) { throw 'Cancel deleted firmware' }
        }
        [void](Get-UiControl $main 'EmptyLabel')
        if ((Test-Path -LiteralPath $manifest) -ne ($action -eq 'RemoveFirmware') -or
            (Test-Path -LiteralPath $path) -ne ($action -eq 'RemoveFirmware')) { throw "Wrong disk state after $action" }
        Exit-UiLauncher
    }
    Write-Result 'Firmware menu, cancellation, unlisting and isolated disk deletion passed'
}
function Confirm-UiFirmwareProgress([scriptblock]$start, [switch]$cancelCheck, $draft) {
    # Hold the store request before verification so even an invalid or tiny
    # directory must have its own visible, non-usable row immediately.
    $lock = [IO.File]::Open((Join-Path $env:LOCALAPPDATA 'WSM/library.lock'),'Open','ReadWrite','ReadWrite')
    try {
        $lock.Lock(0,1)
        & $start
        $row = Wait-UiState 'firmware progress inside the pending row' {
            if ((Find-UiControl $main 'BrowseSource') -or (Find-UiControl $main 'EmptyLabel')) { return }
            $item = Find-UiControl $main 'RuntimeItem'
            if (!$item) { return }
            $bar = Find-UiControl $item 'Bar'
            if ($bar -and !$bar.Current.IsOffscreen -and $bar.Current.BoundingRectangle.Width -gt 0 -and
                (Find-UiControl $item 'Stage').Current.Name) { $item }
        }
        if (Find-UiControl $row 'Pause') { throw 'Verification exposed a download pause control' }
        if ((Find-UiControl $row 'StageValue').Current.Name) { throw 'Verification showed an elapsed time' }
        $blocked = if ($draft) { $draft } else { Open-UiCreation }
        if ((Get-UiControl $blocked 'Create').Current.IsEnabled) { throw 'Pending firmware was usable' }
        if (!$draft) {
            Invoke-UiButton $blocked 'Cancel'
            [void](Wait-UiState 'cancel creation while verifying' { @(Get-UiWindows).Count -eq 1 })
        }
        if ($cancelCheck) {
            $row = Get-UiControl $main 'RuntimeItem'
            $cancel = Get-UiControl $row 'CancelVerify'
            $text = $strings.SelectSingleNode("/root/data[@name='CancelVerify.Content']/value").InnerText
            if (!$text -or $cancel.Current.Name -ne $text -or !$cancel.Current.IsEnabled -or $cancel.Current.IsOffscreen) {
                throw 'Missing labeled verification cancel button on the row'
            }
            $cancel.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
            [void](Wait-UiState 'verification responded to cancellation before unlocking' {
                $item = Find-UiControl $main 'RuntimeItem'
                $item -and !(Find-UiControl $item 'CancelVerify').Current.IsEnabled
            })
        }
    } finally { $lock.Dispose() }
}
function Wait-UiFirmwareReady([int]$seconds = 12) {
    [void](Wait-UiState 'firmware available' {
        $row = Find-UiControl $main 'RuntimeItem'
        if (!$row -or (Find-UiControl $row 'Bar')) { return }
        if (Find-UiControl $row 'RetryFirmware') { throw 'Firmware verification failed' }
        $row.Current.IsEnabled -and (Find-UiControl $row 'SystemPath').Current.Name -eq $RuntimeDirectory
    } $seconds)
}
function Select-UiPage($item) { $item.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select() }
function Get-UiValue($window, $id) {
    (Get-UiControl $window $id).GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
}
function Close-UiWindow($window) {
    if ($window.Current.ProcessId -ne $app.Id -or
        ![LauncherFixture]::PostMessage($window.Current.NativeWindowHandle,16,0,0)) { throw 'Window unavailable' }
}
function Hide-UiLauncher {
    Close-UiWindow $main
    [void](Wait-UiState 'launcher hidden in tray' { ![LauncherFixture]::IsWindowVisible($trayOwner) })
}
function Show-UiLauncher {
    [void][LauncherFixture]::PostMessage($trayOwner,0x802a,0,0x10400) # NIN_SELECT
    [void](Wait-UiState 'restore launcher from tray' { [LauncherFixture]::IsWindowVisible($trayOwner) })
}
function Open-TrayMenu($point = 0x800080) {
    # No Explorer on the private desktop. Deliver the shell callback to this fixture alone.
    $visible = [LauncherFixture]::IsWindowVisible($trayOwner)
    [void][LauncherFixture]::PostMessage($trayOwner,0x802a,$point,0x1007b)
    $show = Wait-UiState 'WinUI tray menu' { Find-UiPopupItem 'TrayShow' }
    $exitItem = Wait-UiState 'tray exit action' { Find-UiPopupItem 'TrayExit' }
    if ($visible -ne [LauncherFixture]::IsWindowVisible($trayOwner)) { throw 'Tray menu changed launcher visibility' }
    if ($show.Current.Name -ne $strings.SelectSingleNode("/root/data[@name='AppName']/value").InnerText -or
        $exitItem.Current.Name -ne $strings.SelectSingleNode("/root/data[@name='TrayExit']/value").InnerText) {
        throw 'Unexpected launcher or exit label in tray menu'
    }
    $menu = [Windows.Automation.TreeWalker]::ControlViewWalker.GetParent($show)
    $filter = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,[Windows.Automation.ControlType]::MenuItem)
    $items = @($menu.FindAll('Descendants',$filter))
    if ($items[0].Current.AutomationId -ne 'TrayShow' -or $items[-1].Current.AutomationId -ne 'TrayExit') {
        throw 'Expected launcher first and exit last in tray menu'
    }
    foreach ($item in $items) {
        if ($item.Current.ClassName -ne 'MenuFlyoutItem') { throw 'Expected a WinUI tray action' }
    }
}
function Test-TrayDismissal {
    $work = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
    Open-TrayMenu ((($work.Bottom - 2) -shl 16) -bor ($work.Right - 2))
    $hostWindow = Get-UiWindows | Where-Object { $_.Current.NativeWindowHandle -ne $trayOwner } | Select-Object -First 1
    $anchor = $hostWindow.Current.NativeWindowHandle
    if (!$anchor) { throw 'Missing tray menu host' }
    [void](Wait-UiState 'tray menu within the work area' {
        $exitBounds = (Find-UiPopupItem 'TrayExit').Current.BoundingRectangle
        $exitBounds.Width -gt 0 -and $exitBounds.Right -le $work.Right -and $exitBounds.Bottom -le $work.Bottom
    })
    [LauncherFixture]::SendTrayKey($trayOwner,0x1b,1) # Escape
    [void](Wait-UiState 'tray host hidden after Escape' { ![LauncherFixture]::IsWindowVisible($anchor) })
    Open-TrayMenu
    Show-UiLauncher
    [void](Wait-UiState 'tray host hidden on deactivation' { ![LauncherFixture]::IsWindowVisible($anchor) })
    Write-Result 'WinUI tray placement, Escape, reopening and deactivation passed'
}
function Invoke-TrayItem($id, $expectedName) {
    Open-TrayMenu
    $item = Wait-UiState $id { Find-UiPopupItem $id }
    if ($expectedName -and $item.Current.Name -ne $expectedName) { throw "Unexpected tray label for $id" }
    $item.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    if ($id -ne 'TrayExit') {
        [void](Wait-UiState 'tray menu dismissed' { !(Find-UiPopupItem 'TrayShow') })
    }
}
function Confirm-UiChild($window) {
    $parent = $main.Current.BoundingRectangle
    $work = [System.Windows.Forms.Screen]::FromHandle($main.Current.NativeWindowHandle).WorkingArea
    $bounds = $window.Current.BoundingRectangle
    $x = [Math]::Max([double]$work.Left, [Math]::Min($work.Right - $bounds.Width, $parent.Left + ($parent.Width - $bounds.Width) / 2))
    $y = [Math]::Max([double]$work.Top, [Math]::Min($work.Bottom - $bounds.Height, $parent.Top + ($parent.Height - $bounds.Height) / 2))
    if ([Math]::Abs($x - $bounds.Left) -gt 1 -or [Math]::Abs($y - $bounds.Top) -gt 1) {
        throw "Expected child at $x,$y relative to $parent, got $bounds"
    }
    [void](Wait-UiState 'child keyboard focus' { [LauncherFixture]::Focused($window.Current.NativeWindowHandle) })
}
function Invoke-GuestMenuItem($window, $group, $action) {
    $menu = Get-UiControl $window $group
    $menu.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
    $item = Wait-UiState $action { Find-UiPopupItem $action }
    $label = $strings.SelectSingleNode("/root/data[@name='$action']/value").InnerText
    if (!$item.Current.IsEnabled -or $item.Current.Name -ne $label) { throw "Unexpected action $action" }
    $item.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    return $label
}
function Confirm-GuestDialogTitle($window, $key) {
    $expected = $strings.SelectSingleNode("/root/data[@name='$key']/value").InnerText -f $window.Current.Name
    $content = Get-UiControl $window 'ContentScrollViewer'
    $heading = [Windows.Automation.TreeWalker]::ControlViewWalker.GetFirstChild($content)
    if (!$expected -or $heading.Current.Name -ne $expected) {
        throw "Expected dialog title '$expected', got '$($heading.Current.Name)'"
    }
}
function Test-GuestMessage($window, $group, $action, $title = $action) {
    [void](Invoke-GuestMenuItem $window $group $action)
    Confirm-GuestDialogTitle $window $title
    if ($action -eq 'GuestMapping') {
        $previousBottom = [double]::NegativeInfinity
        foreach ($row in @('KeyAlt','KeyOption'), @('KeyCtrl','KeyControl'), @('KeyWindows','KeyCommand'),
                         @('KeyF10','KeyMenu'), @('KeyF11','KeyFullscreen')) {
            $key = (Get-UiControl $window $row[0]).Current
            $target = (Get-UiControl $window $row[1]).Current
            $a = $key.BoundingRectangle
            $b = $target.BoundingRectangle
            if (!$key.Name -or !$target.Name -or $a.IsEmpty -or $b.IsEmpty -or
                $a.Right -ge $b.Left -or $a.Bottom -le $b.Top -or $b.Bottom -le $a.Top -or
                [Math]::Min($a.Top,$b.Top) -le $previousBottom) {
                throw "Missing key label or misaligned mapping for $($row[0])"
            }
            $previousBottom = [Math]::Max($a.Bottom,$b.Bottom)
        }
    }
    Invoke-UiButton $window 'PrimaryButton'
    [void](Wait-UiState 'dismiss guest message' { !(Find-UiControl $window 'PrimaryButton') })
    # The button disappears before ShowAsync resumes and releases the dialog guard.
    Start-Sleep -Milliseconds 400
}
function Invoke-GuestAction($window, $action, $button) {
    $label = Invoke-GuestMenuItem $window 'GuestInstance' $action
    if (!$button) { return }
    Confirm-GuestDialogTitle $window "${action}Title"
    $skip = Get-UiControl $window 'SkipConfirmation'
    $toggle = $skip.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
    if ($toggle.Current.ToggleState -ne 'Off' -or
        $skip.Current.Name -ne $strings.SelectSingleNode("/root/data[@name='SkipConfirmation.Content']/value").InnerText -or
        (Get-UiControl $window 'PrimaryButton').Current.Name -ne $label) {
        throw "Unexpected confirmation for $action"
    }
    $toggle.Toggle()
    [void](Wait-UiState 'remember action checked' { $toggle.Current.ToggleState -eq 'On' })
    Invoke-UiButton $window $button
    if ($button -eq 'CloseButton') {
        [void](Wait-UiState 'cancel guest action' { !(Find-UiControl $window 'PrimaryButton') })
    }
}
function Set-GuestDisplay($window, $id) {
    $menu = Get-UiControl $window 'GuestDisplay'
    $menu.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
    $item = Wait-UiState $id { Find-UiPopupItem $id }
    $item.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern).Toggle()
    [void](Wait-UiState 'display menu closed' { !(Find-UiPopupItem $id) })
}
function Test-GuestColors($handle, $panel, [switch]$half) {
    $r = [int[]]::new(4)
    if (![LauncherFixture]::GetWindowRect($handle,$r)) { return $false }
    $b = $panel.Current.BoundingRectangle
    if ($b.IsEmpty -or $b.Width -lt 4 -or $b.Height -lt 4) { return $false }
    $bmp = [Drawing.Bitmap]::new($r[2]-$r[0],$r[3]-$r[1])
    try {
        $g = [Drawing.Graphics]::FromImage($bmp)
        $dc = $g.GetHdc()
        try { if (![LauncherFixture]::PrintWindow($handle,$dc,2)) { return $false } }
        finally { $g.ReleaseHdc($dc); $g.Dispose() }
        $x = $b.Left - $r[0]
        $y = $b.Top - $r[1]
        $colors = @(0xff0000,0x00ff00,0x0000ff,0xffff00)
        for ($i=0; $i -lt 4; $i++) {
            $px = $x + $b.Width * (0.25 + 0.5 * ($i % 2))
            $py = $y + $b.Height * (0.25 + 0.5 * [Math]::Floor($i / 2))
            if (($bmp.GetPixel($px,$py).ToArgb() -band 0xffffff) -ne $colors[$i]) { return $false }
        }
        if ($half) {
            # In the mock frame, the four colors of a 2x2 cell average to gray.
            $gray = $bmp.GetPixel($x+160,$y+90)
            foreach ($channel in $gray.R,$gray.G,$gray.B) {
                if ([Math]::Abs([int]$channel - 128) -gt 2) { return $false }
            }
        }
        return $true
    } finally { $bmp.Dispose() }
}
function Send-GuestWheel($handle, $control) {
    $r = $control.Current.BoundingRectangle
    $x = [int]($r.Left + $r.Width/2)
    $y = [int]($r.Top + $r.Height/2)
    $point = ($y -shl 16) -bor ($x -band 0xffff)
    if (![LauncherFixture]::PostMessage($handle,0x20a,(-120 -shl 16),$point)) { throw 'Wheel failed' }
}
function Test-GuestDisplay($window) {
    $handle = $window.Current.NativeWindowHandle
    $panel = Get-UiControl $window 'Panel'
    [void](Wait-UiState 'guest keyboard focus' { [LauncherFixture]::Focused($handle) })
    $status = Get-UiControl $window 'InputStatus'
    $initial = $strings.SelectSingleNode("/root/data[@name='GuestDirectToInstance']/value").InnerText
    if ($status.Current.Name -ne $initial) { throw 'Wrong initial input status' }
    foreach ($key in 'GuestDirectToHost','GuestDirectToInstance') {
        [LauncherFixture]::ToggleInput($handle)
        $expected = $strings.SelectSingleNode("/root/data[@name='$key']/value").InnerText
        [void](Wait-UiState $key { $status.Current.Name -eq $expected })
    }
    $rect = [int[]]::new(4)
    [void][LauncherFixture]::GetWindowRect($handle,$rect)
    $border = $rect[2] - $rect[0] - (Get-UiControl $window 'Menu').Current.BoundingRectangle.Width
    [LauncherFixture]::Resize($handle,(1280 + $border),1000)
    [void](Wait-UiState 'proportional fit and bilinear swap-chain filtering' {
        $b = $panel.Current.BoundingRectangle
        if ([Math]::Abs($b.Width - 1280) -lt 1 -and [Math]::Abs($b.Height - 720) -lt 1) {
            Test-GuestColors $handle $panel -half
        } elseif ($b.Height -lt 720) { Test-GuestColors $handle $panel }
    })
    [LauncherFixture]::Resize($handle,912,741)
    Set-GuestDisplay $window 'PixelsLabel'
    $h = Get-UiControl $window 'HorizontalBar'
    $v = Get-UiControl $window 'VerticalBar'
    $hr = $h.GetCurrentPattern([Windows.Automation.RangeValuePattern]::Pattern)
    $vr = $v.GetCurrentPattern([Windows.Automation.RangeValuePattern]::Pattern)
    [void](Wait-UiState 'one physical pixel per guest pixel' {
        $b = $panel.Current.BoundingRectangle
        [Math]::Abs($b.Width + $hr.Current.Maximum - 2560) -lt 1 -and
        [Math]::Abs($b.Height + $vr.Current.Maximum - 1440) -lt 1
    })
    Send-GuestWheel $handle $h
    [void](Wait-UiState 'wheel over bottom bar' { $hr.Current.Value -gt 0 -and !$vr.Current.Value })
    $left = $hr.Current.Value
    Send-GuestWheel $handle $panel
    Send-GuestWheel $handle $v
    [void](Wait-UiState 'wheel over right bar' { $vr.Current.Value -gt 0 })
    if ($hr.Current.Value -ne $left -or $vr.Current.Value -ne $left) { throw 'Wheel scrolled the wrong view' }
    $hr.SetValue($hr.Current.Maximum)
    $vr.SetValue($vr.Current.Maximum)
    Set-GuestDisplay $window 'FitLabel'
    [void](Wait-UiState 'fit after scrolling' {
        !(Find-UiControl $window 'VerticalBar') -and !(Find-UiControl $window 'HorizontalBar') -and
            (Test-GuestColors $handle $panel)
    })
    $original = $window.Current.BoundingRectangle
    $screen = [Windows.Forms.Screen]::FromHandle($handle).Bounds
    Set-GuestDisplay $window 'GuestFull'
    [void](Wait-UiState 'borderless full-screen view' {
        $bounds = $window.Current.BoundingRectangle
        $bounds.Left -eq $screen.Left -and $bounds.Top -eq $screen.Top -and
        $bounds.Width -eq $screen.Width -and $bounds.Height -eq $screen.Height -and
        !(Find-UiControl $window 'Menu') -and !(Find-UiControl $window 'InputStatus') -and
        !(Find-UiControl $window 'Caption') -and (Test-GuestColors $handle $panel)
    })
    [LauncherFixture]::SendTrayKey($handle,0x7a,0x57) # F11
    [void](Wait-UiState 'restored guest window and status bar' {
        $window.Current.BoundingRectangle -eq $original -and (Find-UiControl $window 'InputStatus')
    })
    Write-Result 'Guest input status, native scroll bars, bilinear fit and full screen passed'
}
function Test-GuestActions($guest, $instance, [switch]$remembered) {
    $script:app = $guest
    $window = Wait-UiState 'guest window' { Get-UiWindows | Select-Object -First 1 }
    $handle = $window.Current.NativeWindowHandle
    $logs = Join-Path (Split-Path $instance.data) 'Logs'
    $started = [Math]::Floor($guest.StartTime.ToFileTimeUtc() / 10000)
    $readBoot = {
        $latest = Get-Content -Raw -LiteralPath "$logs/latest.json" -ErrorAction SilentlyContinue | ConvertFrom-Json
        if ($latest.boot -ge $started -and $latest.firstFrameMs -and $latest.width -eq 2560) { $latest.boot }
    }
    $before = Wait-UiState 'guest first frame' $readBoot
    $button = $null
    if (!$remembered) {
        Invoke-GuestAction $window 'GuestReset' 'CloseButton'
        $button = 'PrimaryButton'
    }
    Invoke-GuestAction $window 'GuestReset' $button
    [void](Wait-UiState 'new boot in the original window' {
        (& $readBoot) -gt $before -and [LauncherFixture]::IsWindowVisible($handle)
    })
    if ((Get-Content -Raw -LiteralPath "$logs/previous.json" | ConvertFrom-Json).boot -ne $before) {
        throw 'Reset lost the previous boot or restarted twice'
    }
    if (!$remembered) { Invoke-GuestAction $window 'GuestEnd' 'CloseButton' }
    Invoke-GuestAction $window 'GuestEnd' $button
    if (!$guest.WaitForExit(8000) -or $guest.ExitCode -ne 2) { throw 'Expected confirmed end' }
}
function Test-BackgroundSessions {
    Add-Type -AssemblyName System.Drawing
    [void][LauncherFixture]::SetThreadDpiAwarenessContext([IntPtr](-4))
    $dir = Split-Path $exe
    if ((Test-Path "$dir/wsm.exe") -or !(Test-Path "$dir/GuestHost.obj")) {
        throw 'Background test requires a private copy with only the mock GuestHost DLL'
    }
    $guests = @()
    $events = @()
    try {
        $instances = @((New-InstanceFixture 'Studio A'),(New-InstanceFixture 'Studio B & C'))
        # A private desktop cannot acquire the physical foreground keyboard.
        $instances[0].exclusiveKeyboard = $false
        foreach ($instance in $instances) {
            $instance.displayPolicy = 'manual'
            $instance.width = 1280
            $instance.height = 720
            $instance.guestScale = '2'
            Write-Fixture (Join-Path (Split-Path $instance.data) 'instance.json') $instance
        }
        Write-Fixture $library @{ schemaVersion=1; storage=$storage; selected=$instances[0].id; instances=$instances }
        foreach ($instance in $instances) {
            $events += [Threading.EventWaitHandle]::new($false,'ManualReset',"Local\GuestFixture.$($instance.id)")
            $start = [Diagnostics.ProcessStartInfo]::new("$dir/Wsm.Guest.exe")
            $start.UseShellExecute = $false
            $start.EnvironmentVariables['WSM_INSTANCE_ID'] = $instance.id
            $start.EnvironmentVariables['WSM_DATA_DIR'] = $instance.data
            $start.EnvironmentVariables['WSM_DESKTOP_TITLE'] = $instance.name
            $guests += [Diagnostics.Process]::Start($start)
            if ($guests.Count -eq 1) {
                $script:app = $guests[0]
                $window = Wait-UiState 'first guest' { Get-UiWindows | Select-Object -First 1 }
                $log = Join-Path (Split-Path $instance.data) 'Logs/latest.json'
                [void](Wait-UiState 'first guest frame' { Test-Path -LiteralPath $log })
                Test-GuestDisplay $window
                Test-GuestMessage $window 'GuestHelp' 'GuestAbout'
                Test-GuestMessage $window 'GuestHelp' 'GuestInstructions'
                Test-GuestMessage $window 'GuestInput' 'GuestMapping' 'GuestMappingTitle'
                Write-Result 'Guest dialog titles and five key mapping rows passed'
            }
        }
        foreach ($guest in $guests) {
            $script:app = $guest
            $window = Wait-UiState 'mock guest' { Get-UiWindows | Select-Object -First 1 }
            $handle = $window.Current.NativeWindowHandle
            foreach ($button in 'CloseButton','PrimaryButton') {
                Close-UiWindow $window
                Confirm-GuestDialogTitle $window 'GuestClose'
                if ((Get-UiControl $window 'PrimaryButton').Current.Name -ne $strings.SelectSingleNode("/root/data[@name='GuestCloseButton']/value").InnerText -or
                    (Get-UiControl $window 'CloseButton').Current.Name -ne $strings.SelectSingleNode("/root/data[@name='CancelButton']/value").InnerText -or
                    (Find-UiControl $window 'SecondaryButton')) { throw 'Unexpected guest close actions' }
                Invoke-UiButton $window $button
                [void](Wait-UiState 'dialog dismissed' { !(Find-UiControl $window 'PrimaryButton') })
                Start-Sleep -Milliseconds 400
            }
            [void](Wait-UiState 'hidden guest' { ![LauncherFixture]::IsWindowVisible($handle) })
            if ([LauncherFixture]::IsIconic($handle)) { throw 'Guest minimized instead of hidden' }
            $guest | Add-Member -NotePropertyName GuestWindow -NotePropertyValue $handle
        }
        Write-Result 'Both guest windows cancelled and then closed to background'
        Start-UiFixture
        Invoke-UiButton $main 'Primary'
        [void](Wait-UiState 'restore A' { [LauncherFixture]::IsWindowVisible($guests[0].GuestWindow) })
        Hide-UiLauncher
        Invoke-TrayItem "TrayGuest_$($instances[1].id)" $instances[1].name
        [void](Wait-UiState 'restore B from tray' { [LauncherFixture]::IsWindowVisible($guests[1].GuestWindow) })
        Show-UiLauncher
        Write-Result 'Launcher and tray restored original guest windows and launcher'
        Hide-UiLauncher
        Exit-UiLauncher
        if ($guests[0].HasExited -or $guests[1].HasExited) { throw 'Exiting launcher stopped a guest' }
        Test-GuestActions $guests[0] $instances[0]
        Write-Result 'Cancel, reset in place and end passed with launcher closed'
        $guests[0] = [Diagnostics.Process]::Start($guests[0].StartInfo)
        $script:app = $guests[0]
        [void](Wait-UiState 'new guest process' { Get-UiWindows | Select-Object -First 1 })
        Start-UiFixture
        [void](Wait-UiState 'reconnected guest' {
            (Find-UiControl $main 'Status').Current.Name -eq $strings.SelectSingleNode("/root/data[@name='Running']/value").InnerText
        })
        Hide-UiLauncher
        Write-Result 'Tray exit left both guests running and launcher reconnected'
        $launcher = $app
        try { Test-GuestActions $guests[0] $instances[0] -remembered }
        finally { $script:app = $launcher }
        if ($app.HasExited -or $guests[1].HasExited) { throw 'Ending one guest stopped another process' }
        Write-Result 'Both actions skipped confirmation after guest and launcher relaunch'
        [void]$events[1].Set()
        if (!$guests[1].WaitForExit(8000) -or $guests[1].ExitCode) { throw 'Second mock guest failed' }
        Start-Sleep -Milliseconds 500
        Show-UiLauncher
        Hide-UiLauncher
        Open-TrayMenu
        [LauncherFixture]::SendTrayKey($trayOwner,0x28,0x150) # Down
        [void](Wait-UiState 'focus exit after the last guest' { (Find-UiPopupItem 'TrayExit').Current.HasKeyboardFocus })
        [LauncherFixture]::SendTrayKey($trayOwner,0x0d,0x1c) # Enter
        Confirm-UiExit
        Write-Result 'Tray stayed available after last guest stopped until explicit exit'
    } finally {
        foreach ($event in $events) { [void]$event.Set(); $event.Dispose() }
        foreach ($guest in $guests) { if (!$guest.WaitForExit(5000)) { $guest.Kill() } }
    }
}
function Start-UiFixture {
    $start = [Diagnostics.ProcessStartInfo]::new($exe)
    $start.UseShellExecute = $false
    $script:app = [Diagnostics.Process]::Start($start)
    [void]$app.Handle
    $script:main = Wait-UiState 'launcher' { Get-UiWindows | Select-Object -First 1 }
    $script:trayOwner = $main.Current.NativeWindowHandle
}
function Exit-UiLauncher {
    Invoke-TrayItem 'TrayExit'
    Confirm-UiExit
}
function Confirm-UiExit {
    if (!$app.WaitForExit(8000)) { throw 'Timed out waiting for launcher exit' }
    if ($app.ExitCode) { throw "Launcher exited with code $($app.ExitCode)" }
}
function Confirm-UiCornerResize {
    $handle = $main.Current.NativeWindowHandle
    $original = $main.Current.BoundingRectangle
    $scale = [LauncherFixture]::GetDpiForWindow($handle) / 96.0
    # A single jump to the smallest size misses the WinUI layout failure
    # near 381 x 205. Shrink both axes in steps, as in a bottom-right drag.
    for ($height = 321; $height -ge 197; $height -= 4) {
        [LauncherFixture]::Resize($handle, ($height + 176) * $scale, $height * $scale)
        if ($app.WaitForExit(20)) { throw "Launcher exited while resizing at height $height" }
    }
    [LauncherFixture]::Resize($handle, 1, 1)
    [void](Wait-UiState 'DPI-scaled minimum window size' {
        $bounds = $main.Current.BoundingRectangle
        [Math]::Abs($bounds.Width - 360 * $scale) -le 1 -and [Math]::Abs($bounds.Height - 280 * $scale) -le 1
    })
    [LauncherFixture]::Resize($handle, $original.Width, $original.Height)
    [void](Wait-UiState 'restored main window' {
        $bounds = $main.Current.BoundingRectangle
        $bounds.Width -eq $original.Width -and $bounds.Height -eq $original.Height
    })
    Write-Result 'Corner resize to minimum and restore passed'
}
function Open-UiEditor($name) {
    Invoke-UiButton $main 'Edit'
    Wait-UiState "editor $name" { Get-UiWindows | Where-Object { ([string]$_.Current.Name).Contains($name) } | Select-Object -First 1 }
}
function Confirm-UiEditorWidth($editor) {
    $handle = $editor.Current.NativeWindowHandle
    $original = $editor.Current.BoundingRectangle
    $scale = [LauncherFixture]::GetDpiForWindow($handle) / 96.0
    $name = Get-UiControl $editor 'Name'
    # Cross the 760-DIP content limit with the 200-DIP navigation pane expanded.
    foreach ($width in 950,986,1100) {
        [LauncherFixture]::Resize($handle, ($width * $scale), $original.Height)
        [void](Wait-UiState "centered detail content at $width" {
            $window = $editor.Current.BoundingRectangle
            $box = $name.Current.BoundingRectangle
            $left = $box.Left - $window.Left - 200 * $scale
            $right = $window.Right - $box.Right
            [Math]::Abs($window.Width - $width * $scale) -le 1 -and
                $right -ge 28 * $scale -and [Math]::Abs($left - $right) -le 4 * $scale
        })
    }
    [LauncherFixture]::Resize($handle, $original.Width, $original.Height)
}
function Select-UiSection($window, $tab, $field) {
    Select-UiPage (Get-UiControl $window $tab)
    [void](Wait-UiState $tab {
        foreach ($id in 'Name','Policy','ExclusiveKeyboard','Data') {
            $control = Find-UiControl $window $id
            if (($null -ne $control -and !$control.Current.IsOffscreen) -ne ($id -eq $field)) { return $false }
        }
        return $true
    })
}
function Invoke-UiCreation {
    $add = Get-UiControl $main 'Add'
    $invoke = $null
    if ($add.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern,[ref]$invoke)) {
        $invoke.Invoke()
    } else {
        Select-UiPage $add
    }
}
function Open-UiCreation { Invoke-UiCreation; Get-UiCreation }
function Get-UiCreation {
    Wait-UiState 'independent creation window' {
        Get-UiWindows | Where-Object {
            $_.Current.NativeWindowHandle -ne $main.Current.NativeWindowHandle -and (Find-UiControl $_ 'Create')
        } | Select-Object -First 1
    }
}
function Select-UiSource($window, $key) {
    $choice = Get-UiControl $window $key
    $pattern = $choice.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern)
    $pattern.Select()
    [void](Wait-UiState "active source $key" { $pattern.Current.IsSelected })
    Confirm-UiAddButton $window
}
function Confirm-UiAddButton($window) {
    $text = $strings.SelectSingleNode("/root/data[@name='AddButton']/value").InnerText
    if (!$text -or (Get-UiControl $window 'PrimaryButton').Current.Name -ne $text) {
        throw 'Expected the same Add button for every firmware source'
    }
}
function Confirm-UiFirmwareChoice($window, [bool]$ready) {
    foreach ($id in 'Source','Online','Local','Prepared','Device','Version','Path','BrowseSource','OpenFirmware') {
        if (Find-UiControl $window $id) { throw "Unexpected firmware source control $id in creation" }
    }
    $submit = Get-UiControl $window 'Create'
    $choice = Get-UiControl $window 'FirmwareChoice'
    if ($choice.Current.ControlType -ne [Windows.Automation.ControlType]::ComboBox) { throw 'Missing firmware selector' }
    $name = Get-UiControl $window 'Name'
    [void](Wait-UiState 'full-width firmware selector' {
        $name.Current.BoundingRectangle.Width -gt 0 -and
            $choice.Current.BoundingRectangle.Width -ge $name.Current.BoundingRectangle.Width - 4
    })
    if ($ready) {
        [void](Wait-UiState 'selected available firmware' {
            $submit.Current.IsEnabled -and $choice.Current.IsEnabled -and
                (Find-UiControl $window 'FirmwarePath').Current.Name -eq $RuntimeDirectory -and
                !(Find-UiTeachingTip 'NoFirmware')
        })
    } else {
        if ($submit.Current.IsEnabled -or $choice.Current.IsEnabled) { throw 'Creation was enabled without ready firmware' }
        if ((Find-UiControl $window 'NoFirmware') -or (Find-UiControl $window 'FirmwarePath')) {
            throw 'Unexpected text below the empty firmware selector'
        }
    }
}
function Confirm-UiOnlineSource($window) {
    $online = Get-UiControl $window 'Online'
    if (!$online.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Current.IsSelected) {
        throw 'Expected online download by default'
    }
    $device = Get-UiControl $window 'Device'
    $version = Get-UiControl $window 'Version'
    $browse = Get-UiControl $window 'BrowseStorage'
    $storageBox = Get-UiControl $window 'Storage'
    $local = Get-UiControl $window 'Local'
    $prepared = Get-UiControl $window 'Prepared'
    foreach ($combo in $device,$version) {
        if ($combo.Current.ControlType -ne [Windows.Automation.ControlType]::ComboBox) { throw 'Expected a combo box' }
    }
    [void](Wait-UiState 'device left of version in the same row' {
        $left = $device.Current.BoundingRectangle
        $right = $version.Current.BoundingRectangle
        # ComboBox includes the focus outline on both sides in its UIA bounds.
        $outline = $storageBox.Current.BoundingRectangle.Left - $left.Left
        $left.Width -gt 0 -and $right.Width -gt 0 -and $left.Right -le $right.Left -and
            [Math]::Abs($right.Right - $browse.Current.BoundingRectangle.Right - $outline) -le 2 -and
            [Math]::Abs($left.Top - $right.Top) -le 1
    })
    [void](Wait-UiState 'source choices in reading order' {
        $a = $online.Current.BoundingRectangle
        $b = $local.Current.BoundingRectangle
        $c = $prepared.Current.BoundingRectangle
        ($a.Right -le $b.Left -and $b.Right -le $c.Left) -or
            ($a.Bottom -le $b.Top -and $b.Bottom -le $c.Top)
    })
    if ($version.Current.IsEnabled) { throw 'Version enabled before a device was selected' }
    foreach ($id in 'ReloadOnline','ChangeDevice','ChoiceTitle','Search','Choices','CachedNotice','Network') {
        if (Find-UiControl $window $id) { throw "Unexpected online control $id" }
    }
}
function Find-UiTeachingTip($resource) {
    # WinUI can host a TeachingTip in a separate popup.
    $title = $strings.SelectSingleNode("/root/data[@name='$resource']/value").InnerText
    $owner = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ProcessIdProperty,$app.Id)
    $label = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty,$title)
    foreach ($root in [Windows.Automation.AutomationElement]::RootElement.FindAll('Children',$owner)) {
        $tip = $root.FindFirst('Descendants',$label)
        if ($tip -and !$tip.Current.IsOffscreen) { return $tip }
    }
}
function Confirm-UiValidation($window, $button, $key) {
    $text = $strings.SelectSingleNode("/root/data[@name='Error_$key']/value").InnerText
    Invoke-UiButton $window $button
    [void](Wait-UiState $key {
        $window.FindAll('Descendants',[Windows.Automation.Condition]::TrueCondition) |
            Where-Object { ([string]$_.Current.Name).Contains($text) } | Select-Object -First 1
    })
}

try {
    Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes,System.Windows.Forms
    $strings = [xml](Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $PSScriptRoot '../Strings/zh-Hans/Resources.resw'))
    if ($Background) { Test-BackgroundSessions; return }
    Start-UiFixture
    $heading = Get-UiControl $main 'WelcomeTitle'
    $title = $strings.SelectSingleNode("/root/data[@name='WelcomeTitle.Text']/value").InnerText
    if (!$title -or $heading.Current.Name -ne $title) { throw 'Incorrect home title' }
    [void](Wait-UiState 'single-line home title in the upper third of the default window' {
        $window = $main.Current.BoundingRectangle
        $lines = $heading.GetCurrentPattern([Windows.Automation.TextPattern]::Pattern).DocumentRange.GetBoundingRectangles()
        $lines.Count -eq 1 -and $lines[0].Top -ge $window.Top -and $lines[0].Bottom -le $window.Top + $window.Height / 3
    })
    Confirm-UiCornerResize
    foreach ($id in 'NewInstance','ImportInstance','ManageFirmware') {
        # All home actions should have an accessible name and support invocation.
        # Do not invoke ImportInstance here. It opens the native folder picker.
        $action = Get-UiControl $main $id
        if (!$action.Current.IsEnabled -or !$action.Current.Name) { throw "Unavailable home action $id" }
        [void]$action.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern)
    }
    $homeItem = Get-UiControl $main 'HomeItem'
    $firmware = Get-UiControl $main 'Firmware'
    $newInstance = Get-UiControl $main 'Add'
    $settings = Get-UiControl $main 'Settings'
    [void](Wait-UiState 'Home and Firmware above the instance group' {
        $homeBounds = $homeItem.Current.BoundingRectangle
        $firmwareBounds = $firmware.Current.BoundingRectangle
        $newBounds = $newInstance.Current.BoundingRectangle
        $settingsBounds = $settings.Current.BoundingRectangle
        $homeBounds.Height -gt 0 -and $firmwareBounds.Height -gt 0 -and $newBounds.Height -gt 0 -and $settingsBounds.Height -gt 0 -and
            $homeBounds.Bottom -le $firmwareBounds.Top -and $newBounds.Bottom -le $settingsBounds.Top -and
            ($newBounds.Top - $firmwareBounds.Bottom) -gt ($firmwareBounds.Top - $homeBounds.Bottom)
    })
    Invoke-UiButton $main 'ManageFirmware'
    [void](Get-UiControl $main 'FirmwareCatalog')
    Hide-UiLauncher
    Test-TrayDismissal
    Hide-UiLauncher
    Invoke-TrayItem 'TrayShow'
    [void](Wait-UiState 'empty launcher restored from menu' { [LauncherFixture]::IsWindowVisible($trayOwner) })
    Write-Result 'Empty launcher hidden and restored from WinUI tray menu'
    $empty = Get-UiControl $main 'EmptyLabel'
    $add = Get-UiControl $main 'AddFirmware'
    if ($empty.Current.Name -ne $strings.SelectSingleNode("/root/data[@name='FirmwareEmpty.Text']/value").InnerText) {
        throw 'Incorrect firmware empty state'
    }
    [void](Wait-UiState 'add action centered below the empty state' {
        $label = $empty.Current.BoundingRectangle
        $button = $add.Current.BoundingRectangle
        $add.Current.IsEnabled -and $label.Width -gt 0 -and $button.Width -gt 0 -and $label.Bottom -le $button.Top -and
            [Math]::Abs(($label.Left + $label.Right) - ($button.Left + $button.Right)) -le 2
    })
    if (Find-UiControl $main 'BrowseSource') { throw 'Add form is visible before invocation' }
    Invoke-UiButton $main 'AddFirmware'
    [void](Get-UiControl $main 'PrimaryButton')
    if (@(Get-UiWindows).Count -ne 1) { throw 'Adding firmware opened a separate window' }
    Confirm-UiAddButton $main
    if ((Get-UiControl $main 'PrimaryButton').Current.IsEnabled) { throw 'Add enabled before version selection' }
    Confirm-UiOnlineSource $main
    $bounds = $main.Current.BoundingRectangle
    [LauncherFixture]::Resize($main.Current.NativeWindowHandle, 385, 580)
    [void](Wait-UiState 'compact firmware form' { (Find-UiControl $main 'Storage').Current.BoundingRectangle.Width -lt 260 })
    Confirm-UiOnlineSource $main
    [LauncherFixture]::Resize($main.Current.NativeWindowHandle, $bounds.Width, $bounds.Height)
    Select-UiSource $main 'Local'
    [void](Wait-UiState 'IPSW source' {
        (Find-UiControl $main 'Path').Current.Name -eq $strings.SelectSingleNode("/root/data[@name='FilePath']/value").InnerText
    })
    if (Find-UiControl $main 'Network') { throw 'Unexpected network option for local IPSW' }
    if ((Get-UiControl $main 'PrimaryButton').Current.IsEnabled) { throw 'Add enabled before IPSW inspection' }
    Select-UiSource $main 'Online'
    if ((Get-UiControl $main 'PrimaryButton').Current.IsEnabled) { throw 'Add enabled when returning to Online' }
    Select-UiSource $main 'Prepared'
    [void](Wait-UiState 'firmware folder picker fully inside the dialog' {
        $browse = (Get-UiControl $main 'BrowseSource').Current.BoundingRectangle
        $bounds = $main.Current.BoundingRectangle
        !$browse.IsEmpty -and $browse.Width -ge 30 -and $browse.Right -lt $bounds.Right -and
            (Find-UiControl $main 'Path').Current.Name -eq $strings.SelectSingleNode("/root/data[@name='RuntimeFolder']/value").InnerText
    })
    Confirm-UiValidation $main 'PrimaryButton' 'invalid_runtime'
    Invoke-UiButton $main 'CloseButton'
    [void](Wait-UiState 'cancel firmware' { !(Find-UiControl $main 'BrowseSource') })
    Invoke-UiButton $main 'PART_BackButton'
    [void](Get-UiControl $main 'WelcomeTitle')
    Invoke-UiButton $main 'NewInstance'
    $emptyCreation = Get-UiCreation
    [void](Wait-UiState 'empty firmware teaching tip' { Find-UiTeachingTip 'NoFirmware' })
    Confirm-UiFirmwareChoice $emptyCreation $false
    [void](Wait-UiState 'initial instance name focus with empty firmware library' {
        (Find-UiControl $emptyCreation 'Name').Current.HasKeyboardFocus
    })
    (Get-UiValue $emptyCreation 'Name').SetValue('Pending draft')
    Select-UiPage (Get-UiControl $main 'Firmware')
    [void](Get-UiControl $main 'FirmwareCatalog')
    Invoke-UiButton $main 'AddFirmware'
    Select-UiSource $main 'Prepared'
    # Only the temporary library records this reference. Never create an
    # instance or modify files in the supplied runtime directory.
    $sourcePath = if ($RuntimeDirectory) { $RuntimeDirectory } else {
        [IO.Directory]::CreateDirectory((Join-Path $env:LOCALAPPDATA 'IncompleteRuntime')).FullName
    }
    (Get-UiValue $main 'Path').SetValue($sourcePath)
    Confirm-UiFirmwareProgress { Invoke-UiButton $main 'PrimaryButton' } -draft $emptyCreation -cancelCheck:([bool]$RuntimeDirectory)
    if ($RuntimeDirectory) {
        Wait-UiFirmwareReady
        Confirm-UiFirmwareChoice $emptyCreation $true
    } else {
        Confirm-UiFirmwareChoice $emptyCreation $false
    }
    if ((Get-UiValue $emptyCreation 'Name').Current.Value -ne 'Pending draft') { throw 'Firmware refresh lost the draft' }
    Invoke-UiButton $emptyCreation 'Cancel'
    [void](Wait-UiState 'only the firmware library remains' { @(Get-UiWindows).Count -eq 1 })
    if ($RuntimeDirectory) {
        # A cancelled first check must not prevent an explicit full check later.
        Confirm-UiFirmwareProgress { Invoke-FirmwareMenu 'CheckFirmware' }
        Wait-UiFirmwareReady $verifySeconds
        $model = Get-UiControl $main 'SystemName'
        $version = Get-UiControl $main 'SystemVersion'
        [void](Wait-UiState 'separate model and version columns' {
            $model.Current.Name -and $version.Current.Name -and !(Find-UiControl $main 'EmptyLabel') -and
                $model.Current.BoundingRectangle.Right -lt $version.Current.BoundingRectangle.Left
        })
        # Cancelling a repeat check should restore the same selection.
        Confirm-UiFirmwareProgress { Invoke-FirmwareMenu 'CheckFirmware' } -cancelCheck
        Wait-UiFirmwareReady
        if (@(Get-UiWindows).Count -ne 1) { throw 'Verification opened a window' }
        if (Test-Path -LiteralPath $library) {
            $state = Get-Content -Raw -Encoding UTF8 -LiteralPath $library | ConvertFrom-Json
            if ($state.instances.Count) { throw 'Verification registered an instance' }
        }
        if (Get-ChildItem -LiteralPath $storage -Directory | Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'Data') }) {
            throw 'Verification created an instance data volume'
        }
        Invoke-FirmwareMenu 'UseFirmware'
        $linked = Get-UiCreation
        Confirm-UiFirmwareChoice $linked $true
        Invoke-UiButton $linked 'Cancel'
        [void](Wait-UiState 'cancel linked creation' { @(Get-UiWindows).Count -eq 1 })
        Write-Result 'Firmware addition, inline verification, check cancellation and reuse passed'
    } else {
        [void](Wait-UiState 'failed firmware row with a retry action' {
            $row = Find-UiControl $main 'RuntimeItem'
            $row -and (Find-UiControl $row 'RowError') -and (Find-UiControl $row 'RetryFirmware').Current.IsEnabled
        })
        Write-Result 'Immediate firmware row, inline verification and failure handling passed'
    }
    Invoke-UiButton $main 'PART_BackButton'
    [void](Get-UiControl $main 'WelcomeTitle')
    Write-Result 'Home actions, firmware navigation and back navigation passed'

    [LauncherFixture]::Move($main.Current.NativeWindowHandle, 162, 96)
    $create = Open-UiCreation
    Confirm-UiChild $create
    [void](Wait-UiState 'initial instance name focus from sidebar' {
        (Find-UiControl $create 'Name').Current.HasKeyboardFocus
    })
    [LauncherFixture]::Move($create.Current.NativeWindowHandle, 45, 41)
    $moved = $create.Current.BoundingRectangle
    Confirm-UiFirmwareChoice $create ([bool]$RuntimeDirectory)
    (Get-UiValue $create 'Name').SetValue('Unsaved draft')
    if ($RuntimeDirectory) {
        $before = (Get-UiControl $create 'Create').Current.BoundingRectangle
        foreach ($blank in '', [string][char]0x3000) {
            (Get-UiValue $create 'Name').SetValue($blank)
            Invoke-UiButton $create 'Create'
            [void](Wait-UiState 'name tip and keyboard focus' {
                (Find-UiControl $create 'Name').Current.HasKeyboardFocus -and (Find-UiTeachingTip 'NameRequired')
            })
            if ((Get-UiControl $create 'Create').Current.BoundingRectangle -ne $before) { throw 'Name validation shifted layout' }
            (Get-UiValue $create 'Name').SetValue('Unsaved draft')
            [void](Wait-UiState 'name tip dismissed after typing' { !(Find-UiTeachingTip 'NameRequired') })
        }
    }
    $missing = Join-Path $env:LOCALAPPDATA 'missing'
    (Get-UiValue $create 'Storage').SetValue($missing)
    Select-UiPage (Get-UiControl $main 'Settings')
    $threads = (Get-UiControl $main 'DownloadThreads').GetCurrentPattern([Windows.Automation.RangeValuePattern]::Pattern)
    if (Find-UiControl $main 'Save') { throw 'Unexpected manual settings save button' }
    if ($threads.Current.Value -ne 6) { throw 'Unexpected download thread default' }
    $threads.SetValue(7)
    $threads.SetValue(8)
    [void](Wait-UiState 'automatically saved download thread setting' {
        (Test-Path -LiteralPath $library) -and
            (Get-Content -Raw -Encoding UTF8 -LiteralPath $library | ConvertFrom-Json).downloadThreads -eq 8
    })
    $folder = Get-UiValue $main 'Storage'
    $folder.SetValue($missing)
    $warning = $strings.SelectSingleNode("/root/data[@name='Error_invalid_storage']/value").InnerText
    [void](Wait-UiState 'invalid storage warning' {
        $main.FindFirst('Descendants',[Windows.Automation.PropertyCondition]::new(
            [Windows.Automation.AutomationElement]::NameProperty,$warning))
    })
    if ((Get-Content -Raw -Encoding UTF8 -LiteralPath $library | ConvertFrom-Json).storage -ne $storage) {
        throw 'Invalid storage replaced the previous setting'
    }
    $newStorage = [IO.Directory]::CreateDirectory((Join-Path $env:LOCALAPPDATA 'NewStorage')).FullName
    $folder.SetValue($newStorage)
    Invoke-UiButton $main 'PART_BackButton'
    [void](Get-UiControl $main 'NewInstance')
    [void](Wait-UiState 'auto-save on navigation' {
        (Get-Content -Raw -Encoding UTF8 -LiteralPath $library | ConvertFrom-Json).storage -eq $newStorage
    })
    $again = Open-UiCreation
    [void](Wait-UiState 'reactivated creation window' { [LauncherFixture]::Focused($create.Current.NativeWindowHandle) })
    if ($again.Current.BoundingRectangle -ne $moved) { throw 'Reopening moved the existing creation window' }
    if (@(Get-UiWindows).Count -ne 2 -or $again.Current.NativeWindowHandle -ne $create.Current.NativeWindowHandle -or
        (Get-UiValue $create 'Name').Current.Value -ne 'Unsaved draft' -or
        (Get-UiValue $create 'Storage').Current.Value -ne $missing) { throw 'Duplicate creation window or lost draft' }
    Invoke-UiButton $create 'Cancel'
    [void](Wait-UiState 'cancel creation' { @(Get-UiWindows).Count -eq 1 })
    Select-UiPage (Get-UiControl $main 'Settings')
    if ((Get-UiValue $main 'Storage').Current.Value -ne $newStorage) { throw 'Lost storage on navigation' }
    [LauncherFixture]::Resize($main.Current.NativeWindowHandle, 570, 540)
    [void](Wait-UiState 'collapsed sidebar' {
        $add = Find-UiControl $main 'Add'
        !$add -or $add.Current.IsOffscreen
    })
    # Keep the settings write in flight while opening a new form.
    $lock = [IO.File]::Open((Join-Path $env:LOCALAPPDATA 'WSM/library.lock'),'Open','ReadWrite','ReadWrite')
    try {
        $lock.Lock(0,1)
        (Get-UiValue $main 'Storage').SetValue($storage)
        Invoke-UiButton $main 'PART_PaneToggleButton'
        Invoke-UiCreation
    } finally { $lock.Dispose() }
    $create = Get-UiCreation
    Confirm-UiChild $create
    if ((Get-UiValue $create 'Storage').Current.Value -ne $storage) { throw 'Stale default storage' }
    (Get-UiControl $main 'DownloadThreads').GetCurrentPattern([Windows.Automation.RangeValuePattern]::Pattern).SetValue(10)
    Hide-UiLauncher
    [void](Wait-UiState 'only creation remains' { @(Get-UiWindows).Count -eq 1 })
    if ((Get-Content -Raw -Encoding UTF8 -LiteralPath $library | ConvertFrom-Json).downloadThreads -ne 10) {
        throw 'Closing the window lost the latest settings'
    }
    Write-Result 'Automatic settings saves, validation, navigation and close passed'
    Invoke-UiButton $create 'Cancel'
    [void](Wait-UiState 'creation closed' { @(Get-UiWindows).Count -eq 0 })
    Exit-UiLauncher
    Write-Result 'Creation window reuse, firmware selection, draft and independent lifetime passed'

    Test-FirmwareRemoval
    $a = New-InstanceFixture 'Studio A'
    $b = New-InstanceFixture 'Studio B'
    Write-Fixture $library @{ schemaVersion=1; storage=$storage; selected=$a.id; instances=@($a,$b) }
    Start-UiFixture
    [LauncherFixture]::Move($main.Current.NativeWindowHandle, 87, 65)
    $editor = Open-UiEditor $a.name
    Confirm-UiChild $editor
    Confirm-UiEditorWidth $editor
    (Get-UiValue $editor 'Name').SetValue('Discarded')
    Select-UiSection $editor 'DisplayTab' 'Policy'
    Select-UiSection $editor 'InputTab' 'ExclusiveKeyboard'
    $exclusive = (Get-UiControl $editor 'ExclusiveKeyboard').GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
    if ($exclusive.Current.ToggleState -ne 'On') { throw 'Missing keyboard default for old instances' }
    $exclusive.Toggle()
    Select-UiSection $editor 'DataTab' 'Data'
    Select-UiSection $editor 'InputTab' 'ExclusiveKeyboard'
    if ($exclusive.Current.ToggleState -ne 'Off') { throw 'Lost keyboard preference draft' }
    Select-UiSection $editor 'DataTab' 'Data'
    if ((Get-UiControl $editor 'Data').Current.Name -ne $a.data) { throw 'Wrong instance data' }
    if (Find-UiControl $editor 'LastSession') { throw 'Unexpected session details on the data page' }
    Select-UiSection $editor 'GeneralTab' 'Name'
    if ((Get-UiValue $editor 'Name').Current.Value -ne 'Discarded') { throw 'Sidebar navigation lost the draft' }
    (Get-UiValue $editor 'Name').SetValue('')
    Select-UiSection $editor 'DisplayTab' 'Policy'
    Confirm-UiValidation $editor 'Save' 'invalid_name'
    [void](Wait-UiState 'invalid name focus on General' { (Find-UiControl $editor 'Name').Current.HasKeyboardFocus })
    (Get-UiValue $editor 'Name').SetValue('Discarded')
    Write-Result 'Detail sidebar navigation, draft and validation across pages passed'
    # Hold a second launcher's list request open until the user has returned to
    # the editor. The main window may activate on the request, never on reply.
    $lock = [IO.File]::Open((Join-Path $env:LOCALAPPDATA 'WSM/library.lock'),'Open','ReadWrite','ReadWrite')
    try {
        $lock.Lock(0,1)
        $request = [Diagnostics.ProcessStartInfo]::new($exe, "--show $($b.id)")
        $request.UseShellExecute = $false
        $second = [Diagnostics.Process]::Start($request)
        if (!$second.WaitForExit(8000) -or $second.ExitCode) { throw 'Second launch failed' }
        [void](Wait-UiState 'launcher activation before refresh' { [LauncherFixture]::Focused($main.Current.NativeWindowHandle) })
        Invoke-UiButton $main 'Edit'
        [void](Wait-UiState 'reactivated editor' { [LauncherFixture]::Focused($editor.Current.NativeWindowHandle) })
    } finally { $lock.Dispose() }
    [void](Wait-UiState 'refresh finished on B' { (Find-UiControl $main 'Heading').Current.Name -eq $b.name })
    if (![LauncherFixture]::Focused($editor.Current.NativeWindowHandle)) { throw 'Refresh took focus from the editor' }
    Write-Result 'Child window centering, reactivation and focus during delayed refresh passed'
    if (@(Get-UiWindows).Count -ne 2) { throw 'Duplicate editor' }
    Invoke-UiButton $editor 'Cancel'
    [void](Wait-UiState 'cancel' { @(Get-UiWindows).Count -eq 1 })
    Invoke-UiButton $main 'PART_BackButton'
    [void](Wait-UiState 'return to A' { (Find-UiControl $main 'Heading').Current.Name -eq $a.name })
    $editor = Open-UiEditor $a.name
    if ((Get-UiValue $editor 'Name').Current.Value -ne $a.name) { throw 'Cancel saved the draft' }
    (Get-UiValue $editor 'Name').SetValue('Keep my draft')
    Close-UiWindow $editor
    Invoke-UiButton $editor 'CloseButton'
    [void](Wait-UiState 'dismiss confirmation' { !(Find-UiControl $editor 'PrimaryButton') })
    # The flyout leaves the automation tree before ShowAsync resumes.
    Start-Sleep -Milliseconds 450
    if ((Get-UiValue $editor 'Name').Current.Value -ne 'Keep my draft') { throw 'Lost editor draft' }
    Close-UiWindow $editor
    Invoke-UiButton $editor 'SecondaryButton'
    [void](Wait-UiState 'discard' { @(Get-UiWindows).Count -eq 1 })
    Write-Result 'Editor reuse, cancellation and close confirmation passed'

    $editor = Open-UiEditor $a.name
    Select-UiSection $editor 'InputTab' 'ExclusiveKeyboard'
    $exclusive = (Get-UiControl $editor 'ExclusiveKeyboard').GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
    if ($exclusive.Current.ToggleState -ne 'On') { throw 'Cancel saved keyboard changes' }
    $exclusive.Toggle()
    Select-UiSection $editor 'GeneralTab' 'Name'
    (Get-UiValue $editor 'Name').SetValue('Saved A {0}')
    $list = Get-UiControl $main 'MenuItemsHost'
    Select-UiPage ($list.FindAll('Descendants',[Windows.Automation.Condition]::TrueCondition) |
        Where-Object { $_.Current.Name -eq $b.name } | Select-Object -First 1)
    [void](Wait-UiState 'select B' { (Find-UiControl $main 'Heading').Current.Name -eq $b.name })
    $other = Open-UiEditor $b.name
    Close-UiWindow $editor
    Invoke-UiButton $editor 'PrimaryButton'
    [void](Wait-UiState 'save A' { @(Get-UiWindows).Count -eq 2 })
    if ((Get-UiControl $main 'Heading').Current.Name -ne $b.name) { throw 'Saving A selected A' }
    Select-UiPage (Get-UiControl $main 'Firmware')
    [void](Get-UiControl $main 'FirmwareCatalog')
    Invoke-UiButton $main 'PART_BackButton'
    if ((Get-UiControl $main 'Heading').Current.Name -ne $b.name) { throw 'Firmware navigation changed the selection' }
    $create = Open-UiCreation
    if ((Get-UiControl $main 'Heading').Current.Name -ne $b.name) { throw 'Creation changed the selection' }
    Close-UiWindow $create
    [void](Wait-UiState 'close creation only' { @(Get-UiWindows).Count -eq 2 })
    Hide-UiLauncher
    [void](Wait-UiState 'only B remains' { @(Get-UiWindows).Count -eq 1 })
    (Get-UiValue $other 'Name').SetValue('Saved B')
    Select-UiSection $other 'DisplayTab' 'Policy'
    Invoke-UiButton $other 'Save'
    [void](Wait-UiState 'editor saved and closed' { @(Get-UiWindows).Count -eq 0 })
    Exit-UiLauncher
    $state = Get-Content -Raw -LiteralPath $library -Encoding UTF8 | ConvertFrom-Json
    if ($state.selected -ne $b.id -or $state.instances[0].name -ne 'Saved A {0}' -or
        $state.instances[1].name -ne 'Saved B') { throw 'Unexpected library after independent saves' }
    if ($state.instances[0].exclusiveKeyboard -ne $false -or $state.instances[1].exclusiveKeyboard -ne $true) {
        throw 'Keyboard exclusivity was not saved per instance'
    }
    Write-Result 'Selection isolation and saving after closing the main window passed'
    # An old session log must not affect the instance page.
    $logs = [IO.Directory]::CreateDirectory((Join-Path (Split-Path $b.data) 'Logs')).FullName
    Write-Fixture (Join-Path $logs 'latest.json') @{
        schema=1; boot=1; elapsedMs=5000; firstFrameMs=1000; width=1920; height=1080; scale=1; setup=1; exit=2
    }
    Start-UiFixture
    [void](Get-UiControl $main 'Heading')
    if (Find-UiControl $main 'Diagnostics') { throw 'Unexpected session diagnostics on the instance page' }
    if ((Get-UiControl $main 'Status').Current.Name -ne $strings.SelectSingleNode("/root/data[@name='Off']/value").InnerText) {
        throw 'Prior forced exit or setup progress changed the power status'
    }
    Write-Result 'Stopped instance ignores legacy session logs'
    Invoke-InstanceMenu 'Saved A {0}' 'EditInstance'
    $editor = Wait-UiState 'context editor for A' {
        Get-UiWindows | Where-Object { ([string]$_.Current.Name).Contains('Saved A {0}') } | Select-Object -First 1
    }
    if ((Get-UiValue $editor 'Name').Current.Value -ne 'Saved A {0}' -or
        (Get-UiControl $main 'Heading').Current.Name -ne 'Saved B') { throw 'Context edit changed target or selection' }
    Invoke-UiButton $editor 'Cancel'
    [void](Wait-UiState 'close context editor' { @(Get-UiWindows).Count -eq 1 })
    # Exercise the folder command without opening Explorer on the user's desktop.
    $dir = Split-Path $a.data
    [IO.Directory]::Move($dir,"$dir.offline")
    try {
        Invoke-InstanceMenu 'Saved A {0}' 'OpenInstanceFolder'
        [void](Get-UiControl $main 'Reload')
    } finally { [IO.Directory]::Move("$dir.offline",$dir) }
    Invoke-InstanceMenu 'Saved A {0}' 'DeleteInstance' 'CloseButton'
    if (!(Test-Path -LiteralPath $a.data)) { throw 'Cancel deleted data' }
    Invoke-InstanceMenu 'Saved A {0}' 'RemoveInstance' 'PrimaryButton'
    [void](Wait-UiState 'unlist A' {
        (Get-Content -Raw -Encoding UTF8 -LiteralPath $library | ConvertFrom-Json).instances.Count -eq 1
    })
    if (!(Test-Path -LiteralPath $a.data) -or (Get-UiControl $main 'Heading').Current.Name -ne 'Saved B') {
        throw 'Removing A lost data or changed B selection'
    }
    Invoke-InstanceMenu 'Saved B' 'DeleteInstance' 'PrimaryButton'
    [void](Get-UiControl $main 'NewInstance')
    if ((Test-Path -LiteralPath (Split-Path $b.data)) -or !(Test-Path -LiteralPath $a.data)) {
        throw 'Deletion did not isolate B'
    }
    Hide-UiLauncher
    Exit-UiLauncher
    Write-Result 'Instance menu, cancellation, removal and permanent deletion passed'
} catch {
    Write-Result "$_ $($_.ScriptStackTrace)"
    exit 1
} finally {
    if ($app -and !$app.HasExited) { $app.Kill() }
}
