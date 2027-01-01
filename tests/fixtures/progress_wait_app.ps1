# A window that opens a modal progress dialog whose title has no standard
# progress suffix and whose only button is "Cancel", then finishes its work and
# updates a label. Closes when stdin ends.
param([string]$Title)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(220, 220, 380, 180)
$status = New-Object System.Windows.Forms.Label
$status.Text = 'Idle'
$status.SetBounds(20, 20, 300, 30)
$form.Controls.Add($status)

$asked = @{}
$asked['start'] = {
    $dialog = New-Object System.Windows.Forms.Form
    $dialog.Text = 'Data transfer [sending]'
    $dialog.StartPosition = 'Manual'
    $dialog.SetBounds(260, 260, 300, 140)
    $label = New-Object System.Windows.Forms.Label
    $label.Text = 'Sending data...'
    $label.SetBounds(20, 16, 240, 24)
    $cancel = New-Object System.Windows.Forms.Button
    $cancel.Text = 'Cancel'
    $cancel.SetBounds(100, 60, 90, 30)
    $cancel.Add_Click({ [Console]::Out.WriteLine('canceled'); [Console]::Out.Flush(); $dialog.Close() })
    $dialog.Controls.AddRange(@($label, $cancel))
    $timer = New-Object System.Windows.Forms.Timer
    $timer.Interval = 3500
    $timer.Add_Tick({
        $timer.Stop()
        $status.Text = 'Transfer complete'
        $dialog.Close()
    })
    $dialog.Add_Shown({ $timer.Start() })
    [void]$dialog.ShowDialog($form)
}

$form.Add_Shown({ [Console]::Out.WriteLine('shown'); [Console]::Out.Flush() })
$poll = New-Object System.Windows.Forms.Timer
$poll.Interval = 50
$reader = New-Object System.IO.StreamReader ([Console]::OpenStandardInput())
$script:read = $reader.ReadLineAsync()
$poll.Add_Tick({
    if (-not $script:read.IsCompleted) { return }
    $line = $script:read.Result
    if ($null -eq $line) { [Environment]::Exit(0) }
    $script:read = $reader.ReadLineAsync()
    if ($asked.ContainsKey($line)) { & $asked[$line] }
})
$poll.Start()
[System.Windows.Forms.Application]::Run($form)
