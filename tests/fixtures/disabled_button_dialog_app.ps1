# A window with a button that opens a modal dialog having one enabled Cancel
# button and one disabled OK button. Closes when stdin ends.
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
$open.Text = 'Open Form'
$open.SetBounds(40, 40, 160, 32)
$open.Add_Click({
    $dlg = New-Object System.Windows.Forms.Form
    $dlg.Text = 'Entry Check'
    $dlg.FormBorderStyle = 'FixedDialog'
    $dlg.StartPosition = 'Manual'
    $dlg.SetBounds(220, 220, 300, 150)
    $dlg.MinimizeBox = $false
    $dlg.MaximizeBox = $false

    $label = New-Object System.Windows.Forms.Label
    $label.Text = 'Fill in the field first'
    $label.SetBounds(20, 20, 240, 22)

    $ok = New-Object System.Windows.Forms.Button
    $ok.Text = 'OK'
    $ok.Enabled = $false
    $ok.SetBounds(60, 66, 80, 28)

    $cancel = New-Object System.Windows.Forms.Button
    $cancel.Text = 'Cancel'
    $cancel.DialogResult = 'Cancel'
    $cancel.SetBounds(154, 66, 80, 28)

    $dlg.Controls.AddRange(@($label, $ok, $cancel))
    $dlg.CancelButton = $cancel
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
