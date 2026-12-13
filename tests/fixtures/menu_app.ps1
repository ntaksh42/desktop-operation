# A window with a menu bar whose items UI Automation can expand, with the same
# command name on two levels and many controls beside it. Prints the command
# that was chosen. Closes when stdin ends.
param([string]$Title)
foreach ($level in '', '.2', '.3') {
    [AppContext]::SetSwitch("Switch.UseLegacyAccessibilityFeatures$level", $false)
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(200, 200, 700, 500)
$say = { param($text) [Console]::Out.WriteLine($text) }
$file = New-Object System.Windows.Forms.ToolStripMenuItem 'File'
[void]$file.DropDownItems.Add('Open thing', $null, { & $say 'first level' })
$more = New-Object System.Windows.Forms.ToolStripMenuItem 'More'
[void]$more.DropDownItems.Add('Open thing', $null, { & $say 'second level' })
[void]$file.DropDownItems.Add($more)
$menu = New-Object System.Windows.Forms.MenuStrip
[void]$menu.Items.Add($file)
$tree = New-Object System.Windows.Forms.TreeView
$tree.Dock = 'Fill'
1..150 | ForEach-Object { [void]$tree.Nodes.Add("Node $_") }
$button = New-Object System.Windows.Forms.Button
$button.Text = 'Press'
$button.Dock = 'Bottom'
$button.Add_Click({ & $say 'pressed' })
$form.Controls.AddRange(@($tree, $button, $menu))
$form.Add_Shown({ & $say 'shown' })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
