# A window with disabled checked/unchecked checkboxes, a disabled selected
# radio button, and a disabled combobox with a selected value. Closes when stdin ends.
param([string]$Title)
foreach ($level in '', '.2', '.3') {
    [AppContext]::SetSwitch("Switch.UseLegacyAccessibilityFeatures$level", $false)
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(200, 200, 380, 260)

$chkOn = New-Object System.Windows.Forms.CheckBox
$chkOn.Text = 'Option On'
$chkOn.Checked = $true
$chkOn.Enabled = $false
$chkOn.SetBounds(20, 20, 200, 24)

$chkOff = New-Object System.Windows.Forms.CheckBox
$chkOff.Text = 'Option Off'
$chkOff.Checked = $false
$chkOff.Enabled = $false
$chkOff.SetBounds(20, 50, 200, 24)

$radio = New-Object System.Windows.Forms.RadioButton
$radio.Text = 'Choice A'
$radio.Checked = $true
$radio.Enabled = $false
$radio.SetBounds(20, 80, 200, 24)

$comboLabel = New-Object System.Windows.Forms.Label
$comboLabel.Text = 'Mode'
$comboLabel.SetBounds(20, 120, 60, 24)

$combo = New-Object System.Windows.Forms.ComboBox
$combo.DropDownStyle = 'DropDownList'
[void]$combo.Items.AddRange(@('First', 'Second', 'Third'))
$combo.SelectedIndex = 1
$combo.Enabled = $false
$combo.AccessibleName = 'Mode'
$combo.SetBounds(90, 118, 200, 24)

$form.Controls.AddRange(@($chkOn, $chkOff, $radio, $comboLabel, $combo))
$form.Add_Shown({ [Console]::Out.WriteLine('shown'); [Console]::Out.Flush() })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
