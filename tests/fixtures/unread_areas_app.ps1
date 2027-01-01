# A window with 5 custom-drawn panels (no UIA text inside) and 1 large uniform
# blank panel. Closes when stdin ends.
param([string]$Title)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Windows.Forms;

public sealed class DrawnBox : Control {
    public string Label;
    public Color Stripe;
    public DrawnBox(string label, Color stripe) {
        Label = label;
        Stripe = stripe;
        DoubleBuffered = true;
    }
    protected override void OnPaint(PaintEventArgs e) {
        base.OnPaint(e);
        e.Graphics.Clear(Color.White);
        using (var brush = new SolidBrush(Stripe)) {
            e.Graphics.FillRectangle(brush, 10, 10, Width - 20, 22);
        }
        e.Graphics.DrawRectangle(Pens.DarkSlateGray, 10, 38, Width - 20, Height - 48);
        TextRenderer.DrawText(e.Graphics, Label, Font, new Point(16, 46), Color.Black);
    }
}

public sealed class BlankBox : Control {
    public BlankBox() {
        BackColor = Color.White;
    }
}
'@

$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.BackColor = [System.Drawing.Color]::White
$form.SetBounds(120, 120, 780, 480)

$colors = @(
    [System.Drawing.Color]::SteelBlue,
    [System.Drawing.Color]::SeaGreen,
    [System.Drawing.Color]::IndianRed,
    [System.Drawing.Color]::Goldenrod,
    [System.Drawing.Color]::MediumPurple
)
for ($i = 0; $i -lt 5; $i++) {
    $col = $i % 3
    $row = [math]::Floor($i / 3)
    $box = New-Object DrawnBox("Chart $($i + 1)", $colors[$i])
    $box.SetBounds(16 + $col * 244, 16 + $row * 204, 224, 184)
    $form.Controls.Add($box)
}
# A large uniform blank panel with no drawn content (larger than any single drawn panel).
$blank = New-Object BlankBox
$blank.SetBounds(504, 220, 224, 184)
$form.Controls.Add($blank)

$form.Add_Shown({ [Console]::Out.WriteLine('shown'); [Console]::Out.Flush() })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
