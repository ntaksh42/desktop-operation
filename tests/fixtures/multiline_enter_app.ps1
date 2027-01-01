# A window with:
#   - a multi-line TextBox (verifies newline enters a line break)
#   - a custom panel that simulates cell entry: KeyDown Enter commits current
#     cell and advances to the next cell; Tab also advances.
# Closes when stdin ends.
param([string]$Title)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Windows.Forms;

public sealed class EnterGrid : Control {
    public List<string> Cells = new List<string> { "", "", "" };
    public int Index = 0;

    public EnterGrid() {
        SetStyle(ControlStyles.Selectable, true);
        TabStop = true;
    }

    protected override bool IsInputKey(Keys keyData) {
        return keyData == Keys.Enter || keyData == Keys.Tab || base.IsInputKey(keyData);
    }

    protected override void OnMouseDown(MouseEventArgs e) {
        base.OnMouseDown(e);
        Focus();
        Invalidate();
    }

    protected override void OnKeyDown(KeyEventArgs e) {
        base.OnKeyDown(e);
        if (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Tab) {
            Console.Out.WriteLine("commit " + Index + " " + Cells[Index]);
            Console.Out.Flush();
            if (Index + 1 < Cells.Count) Index++;
            Invalidate();
            e.Handled = true;
        }
    }

    protected override void OnKeyPress(KeyPressEventArgs e) {
        base.OnKeyPress(e);
        if (!char.IsControl(e.KeyChar)) {
            Cells[Index] += e.KeyChar;
            Invalidate();
        }
    }

    protected override void OnPaint(PaintEventArgs e) {
        base.OnPaint(e);
        for (int i = 0; i < Cells.Count; i++) {
            Rectangle r = new Rectangle(0, i * 32, Width - 1, 30);
            e.Graphics.FillRectangle(i == Index ? Brushes.LightYellow : Brushes.White, r);
            e.Graphics.DrawRectangle(Pens.Gray, r);
            TextRenderer.DrawText(e.Graphics, Cells[i], Font, r, Color.Black,
                TextFormatFlags.Left | TextFormatFlags.VerticalCenter);
        }
    }
}
'@

$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(180, 180, 360, 280)

$grid = New-Object EnterGrid
$grid.SetBounds(20, 20, 300, 100)

$multi = New-Object System.Windows.Forms.TextBox
$multi.Multiline = $true
$multi.AcceptsReturn = $true
$multi.SetBounds(20, 136, 300, 84)

$form.Controls.AddRange(@($grid, $multi))
$form.Add_Shown({
    $gp = $grid.PointToScreen((New-Object System.Drawing.Point(40, 15)))
    $mp = $multi.PointToScreen((New-Object System.Drawing.Point(40, 20)))
    [Console]::Out.WriteLine("shown $($gp.X) $($gp.Y) $($mp.X) $($mp.Y)")
    [Console]::Out.Flush()
})
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
