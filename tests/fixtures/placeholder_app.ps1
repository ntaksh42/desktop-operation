# A window with an empty TextBox that carries a standard Win32 cue banner
# (EM_SETCUEBANNER). Closes when stdin ends.
param([string]$Title)
foreach ($level in '', '.2', '.3') {
    [AppContext]::SetSwitch("Switch.UseLegacyAccessibilityFeatures$level", $false)
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Windows.Forms;

public static class CueBanner {
    const int EM_SETCUEBANNER = 0x1501;
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr SendMessage(IntPtr hWnd, int msg, IntPtr wParam, string lParam);

    public static void Set(TextBox box, string text) {
        SendMessage(box.Handle, EM_SETCUEBANNER, (IntPtr)1, text);
    }
}
'@

$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(180, 180, 380, 140)

$box = New-Object System.Windows.Forms.TextBox
$box.SetBounds(20, 30, 320, 26)
$form.Controls.Add($box)

$form.Add_Shown({
    [CueBanner]::Set($box, 'Type search keywords here')
    [Console]::Out.WriteLine('shown')
    [Console]::Out.Flush()
})
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
