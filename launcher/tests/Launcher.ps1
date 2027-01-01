#requires -Version 5.1
# Run against a staged copy. Never switches desktops or sends global input.
param(
    [string]$Directory = (Join-Path $PSScriptRoot '../../target/launcher'),
    [string]$Worker = ''
)
$ErrorActionPreference = 'Stop'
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
    [DllImport("user32")] static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int height, int flags);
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
    public static int Run(string name, string exe, string args) {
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
                if (WaitForSingleObject(child.process,180000) != 0 || !GetExitCodeProcess(child.process,out code))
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
    $code = [LauncherFixture]::Run($token,$shell,$cmd)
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
function Wait-UiState($description, [scriptblock]$condition) {
    $deadline = [DateTime]::UtcNow.AddSeconds(12)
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
function Select-UiPage($item) { $item.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select() }
function Get-UiValue($window, $id) {
    (Get-UiControl $window $id).GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
}
function Close-UiWindow($window) {
    if ($window.Current.ProcessId -ne $app.Id -or
        ![LauncherFixture]::PostMessage($window.Current.NativeWindowHandle,16,0,0)) { throw 'Window unavailable' }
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
function Start-UiFixture {
    $start = [Diagnostics.ProcessStartInfo]::new($exe)
    $start.UseShellExecute = $false
    $script:app = [Diagnostics.Process]::Start($start)
    [void]$app.Handle
    $script:main = Wait-UiState 'launcher' { Get-UiWindows | Select-Object -First 1 }
}
function Confirm-UiExit {
    if (!$app.WaitForExit(8000) -or $app.ExitCode) { throw 'Launcher failed to exit cleanly' }
}
function Open-UiEditor($name) {
    Invoke-UiButton $main 'Edit'
    Wait-UiState "editor $name" { Get-UiWindows | Where-Object { ([string]$_.Current.Name).Contains($name) } | Select-Object -First 1 }
}
function Select-UiSection($window, $tab, $field) {
    Select-UiPage (Get-UiControl $window $tab)
    [void](Wait-UiState $tab {
        foreach ($id in 'Name','Policy','Data') {
            $control = Find-UiControl $window $id
            if (($null -ne $control -and !$control.Current.IsOffscreen) -ne ($id -eq $field)) { return $false }
        }
        return $true
    })
}
function Open-UiCreation {
    $add = Get-UiControl $main 'Add'
    $invoke = $null
    if ($add.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern,[ref]$invoke)) {
        $invoke.Invoke()
    } else {
        Select-UiPage $add
    }
    Get-UiCreation
}
function Get-UiCreation {
    Wait-UiState 'independent creation window' {
        Get-UiWindows | Where-Object {
            $_.Current.NativeWindowHandle -ne $main.Current.NativeWindowHandle -and (Find-UiControl $_ 'Create')
        } | Select-Object -First 1
    }
}
function Select-UiSource($window, $key) {
    $combo = Get-UiControl $window 'Source'
    $popup = $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern)
    $label = $strings.SelectSingleNode("/root/data[@name='$key.Content']/value").InnerText
    $filter = [Windows.Automation.AndCondition]::new(
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty,$label),
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::IsSelectionItemPatternAvailableProperty,$true))
    $owner = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ProcessIdProperty,$app.Id)
    $popup.Expand()
    $item = Wait-UiState "source $key" {
        $match = $combo.FindFirst('Descendants',$filter)
        if ($match) { return $match }
        # WinUI can host the drop-down in a separate popup window.
        foreach ($root in [Windows.Automation.AutomationElement]::RootElement.FindAll('Children',$owner)) {
            $match = $root.FindFirst('Descendants',$filter)
            if ($match) { return $match }
        }
    }
    Select-UiPage $item
    if ($popup.Current.ExpandCollapseState -eq 'Expanded') { $popup.Collapse() }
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
    Start-UiFixture
    $heading = Get-UiControl $main 'WelcomeTitle'
    $title = $strings.SelectSingleNode("/root/data[@name='WelcomeTitle.Text']/value").InnerText
    if (!$title -or $heading.Current.Name -ne $title) { throw 'Incorrect home title' }
    foreach ($id in 'NewInstance','ImportInstance','ManageFirmware') {
        # All home actions should have an accessible name and support invocation.
        # Do not invoke ImportInstance here. It opens the native folder picker.
        $action = Get-UiControl $main $id
        if (!$action.Current.IsEnabled -or !$action.Current.Name) { throw "Unavailable home action $id" }
        [void]$action.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern)
    }
    $firmware = Get-UiControl $main 'Firmware'
    $settings = Get-UiControl $main 'Settings'
    [void](Wait-UiState 'Firmware above Settings' {
        $firmwareBounds = $firmware.Current.BoundingRectangle
        $settingsBounds = $settings.Current.BoundingRectangle
        !$firmwareBounds.IsEmpty -and !$settingsBounds.IsEmpty -and $firmwareBounds.Bottom -le $settingsBounds.Top
    })
    Invoke-UiButton $main 'ManageFirmware'
    [void](Get-UiControl $main 'FirmwareCatalog')
    [void](Wait-UiState 'firmware folder picker fully inside the page' {
        $browse = (Get-UiControl $main 'BrowseSource').Current.BoundingRectangle
        $bounds = $main.Current.BoundingRectangle
        !$browse.IsEmpty -and $browse.Width -ge 30 -and $browse.Right -lt $bounds.Right
    })
    Invoke-UiButton $main 'PART_BackButton'
    [void](Get-UiControl $main 'WelcomeTitle')
    Select-UiPage (Get-UiControl $main 'Firmware')
    [void](Get-UiControl $main 'FirmwareCatalog')
    Invoke-UiButton $main 'PART_BackButton'
    [void](Get-UiControl $main 'WelcomeTitle')
    Write-Result 'Home actions, firmware navigation and back navigation passed'

    [LauncherFixture]::Move($main.Current.NativeWindowHandle, 162, 96)
    Invoke-UiButton $main 'NewInstance'
    $create = Get-UiCreation
    Confirm-UiChild $create
    [LauncherFixture]::Move($create.Current.NativeWindowHandle, 45, 41)
    $moved = $create.Current.BoundingRectangle
    $runtimeLabel = $strings.SelectSingleNode("/root/data[@name='RuntimeFolder']/value").InnerText
    if ((Get-UiControl $create 'Path').Current.Name -ne $runtimeLabel) { throw 'Unexpected initial system source' }
    (Get-UiValue $create 'Name').SetValue('Unsaved draft')
    Select-UiSource $create 'Online'
    [void](Get-UiControl $create 'Estimate')
    Select-UiSource $create 'Local'
    [void](Wait-UiState 'IPSW source' {
        (Find-UiControl $create 'Path').Current.Name -eq $strings.SelectSingleNode("/root/data[@name='FilePath']/value").InnerText
    })
    Select-UiSource $create 'Prepared'
    [void](Wait-UiState 'prepared source' {
        (Find-UiControl $create 'Path').Current.Name -eq $runtimeLabel
    })
    if ((Get-UiValue $create 'Name').Current.Value -ne 'Unsaved draft') { throw 'Changing source reset the name' }
    (Get-UiValue $create 'Name').SetValue('')
    Confirm-UiValidation $create 'Create' 'invalid_name'
    (Get-UiValue $create 'Name').SetValue('Unsaved draft')
    Confirm-UiValidation $create 'Create' 'invalid_runtime'
    $missing = Join-Path $env:LOCALAPPDATA 'missing'
    (Get-UiValue $create 'Path').SetValue($missing)
    Select-UiPage (Get-UiControl $main 'Settings')
    [void](Get-UiControl $main 'Save')
    Invoke-UiButton $main 'PART_BackButton'
    [void](Get-UiControl $main 'NewInstance')
    $again = Open-UiCreation
    [void](Wait-UiState 'reactivated creation window' { [LauncherFixture]::Focused($create.Current.NativeWindowHandle) })
    if ($again.Current.BoundingRectangle -ne $moved) { throw 'Reopening moved the existing creation window' }
    if (@(Get-UiWindows).Count -ne 2 -or $again.Current.NativeWindowHandle -ne $create.Current.NativeWindowHandle -or
        (Get-UiValue $create 'Name').Current.Value -ne 'Unsaved draft' -or
        (Get-UiValue $create 'Path').Current.Value -ne $missing) { throw 'Duplicate creation window or lost draft' }
    Invoke-UiButton $create 'Cancel'
    [void](Wait-UiState 'cancel creation' { @(Get-UiWindows).Count -eq 1 })
    [LauncherFixture]::Resize($main.Current.NativeWindowHandle, 570, 540)
    [void](Wait-UiState 'collapsed sidebar' {
        $add = Find-UiControl $main 'Add'
        !$add -or $add.Current.IsOffscreen
    })
    Invoke-UiButton $main 'PART_PaneToggleButton'
    $create = Open-UiCreation
    Confirm-UiChild $create
    Close-UiWindow $main
    [void](Wait-UiState 'only creation remains' { @(Get-UiWindows).Count -eq 1 })
    Invoke-UiButton $create 'Cancel'
    Confirm-UiExit
    Write-Result 'Creation window reuse, source selection, validation, draft and independent lifetime passed'

    $a = New-InstanceFixture 'Studio A'
    $b = New-InstanceFixture 'Studio B'
    Write-Fixture $library @{ schemaVersion=1; storage=$storage; selected=$a.id; instances=@($a,$b) }
    Start-UiFixture
    [LauncherFixture]::Move($main.Current.NativeWindowHandle, 87, 65)
    $editor = Open-UiEditor $a.name
    Confirm-UiChild $editor
    (Get-UiValue $editor 'Name').SetValue('Discarded')
    Select-UiSection $editor 'DisplayTab' 'Policy'
    Select-UiSection $editor 'DataTab' 'Data'
    if ((Get-UiControl $editor 'Data').Current.Name -ne $a.data) { throw 'Wrong instance data' }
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
    Close-UiWindow $main
    [void](Wait-UiState 'only B remains' { @(Get-UiWindows).Count -eq 1 })
    (Get-UiValue $other 'Name').SetValue('Saved B')
    Select-UiSection $other 'DisplayTab' 'Policy'
    Invoke-UiButton $other 'Save'
    Confirm-UiExit
    $state = Get-Content -Raw -LiteralPath $library -Encoding UTF8 | ConvertFrom-Json
    if ($state.selected -ne $b.id -or $state.instances[0].name -ne 'Saved A {0}' -or
        $state.instances[1].name -ne 'Saved B') { throw 'Unexpected library after independent saves' }
    Write-Result 'Selection isolation and saving after closing the main window passed'
} catch {
    Write-Result "$_ $($_.ScriptStackTrace)"
    exit 1
} finally {
    if ($app -and !$app.HasExited) { $app.Kill() }
}
