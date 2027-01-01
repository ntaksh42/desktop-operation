# A parent window with a results list and a non-modal child search dialog
# whose Search button updates the parent window's list without changing the
# dialog itself. Closes when stdin ends.
param([string]$Title)
foreach ($level in '', '.2', '.3') {
    [AppContext]::SetSwitch("Switch.UseLegacyAccessibilityFeatures$level", $false)
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing

$parent = New-Object System.Windows.Forms.Form
$parent.Text = $Title
$parent.StartPosition = 'Manual'
$parent.SetBounds(120, 120, 380, 300)

$list = New-Object System.Windows.Forms.ListBox
$list.SetBounds(16, 16, 330, 220)
[void]$list.Items.Add('Initial row')
$parent.Controls.Add($list)

$dialog = New-Object System.Windows.Forms.Form
$dialog.Text = "$Title Search"
$dialog.StartPosition = 'Manual'
$dialog.SetBounds(540, 140, 240, 140)
$dialog.Owner = $parent

$search = New-Object System.Windows.Forms.Button
$search.Text = 'Run Search'
$search.SetBounds(40, 34, 140, 34)
$search.Add_Click({
    $list.Items.Clear()
    [void]$list.Items.Add('Found: Alpha')
    [void]$list.Items.Add('Found: Beta')
    [void]$list.Items.Add('Found: Gamma')
    [Console]::Out.WriteLine('searched')
    [Console]::Out.Flush()
})
$dialog.Controls.Add($search)

$parent.Add_Shown({
    $dialog.Show($parent)
    [Console]::Out.WriteLine('shown')
    [Console]::Out.Flush()
})
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($parent)
