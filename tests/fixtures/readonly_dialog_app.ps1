# A window with a button that opens a modal dialog containing two labels paired
# with read-only text fields and an OK button. Closes when stdin ends.
param([string]$Title)
foreach ($level in '', '.2', '.3') {
    [AppContext]::SetSwitch("Switch.UseLegacyAccessibilityFeatures$level", $false)
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(180, 180, 320, 160)

$open = New-Object System.Windows.Forms.Button
$open.Text = 'Show Summary'
$open.SetBounds(40, 40, 160, 32)
$open.Add_Click({
    $dlg = New-Object System.Windows.Forms.Form
    $dlg.Text = 'Summary'
    $dlg.FormBorderStyle = 'FixedDialog'
    $dlg.StartPosition = 'Manual'
    $dlg.SetBounds(220, 220, 300, 170)
    $dlg.MinimizeBox = $false
    $dlg.MaximizeBox = $false

    $l1 = New-Object System.Windows.Forms.Label
    $l1.Text = 'Total Words'
    $l1.SetBounds(20, 20, 100, 22)
    $t1 = New-Object System.Windows.Forms.TextBox
    $t1.Text = '42'
    $t1.ReadOnly = $true
    $t1.SetBounds(130, 18, 120, 24)

    $l2 = New-Object System.Windows.Forms.Label
    $l2.Text = 'Total Steps'
    $l2.SetBounds(20, 52, 100, 22)
    $t2 = New-Object System.Windows.Forms.TextBox
    $t2.Text = '7'
    $t2.ReadOnly = $true
    $t2.SetBounds(130, 50, 120, 24)

    $ok = New-Object System.Windows.Forms.Button
    $ok.Text = 'OK'
    $ok.DialogResult = 'OK'
    $ok.SetBounds(100, 90, 90, 28)

    $dlg.Controls.AddRange(@($l1, $t1, $l2, $t2, $ok))
    $dlg.AcceptButton = $ok
    [void]$dlg.ShowDialog($form)
})
$form.Controls.Add($open)
$form.Add_Shown({ [Console]::Out.WriteLine('shown'); [Console]::Out.Flush() })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
