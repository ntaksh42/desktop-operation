# A window with a custom-drawn list (CS_DBLCLKS enabled by default on Control)
# that opens a modal dialog showing the row when a row is double-clicked.
# Closes when stdin ends.
param([string]$Title)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Windows.Forms;

public sealed class DblClickList : Control {
    public const int RowCount = 5;
    public const int RowHeight = 36;
    public int LastRow = -1;

    public DblClickList() {
        this.DoubleBuffered = true;
        this.SetStyle(ControlStyles.StandardDoubleClick, true);
        this.Size = new Size(300, RowCount * RowHeight);
    }

    protected override void OnDoubleClick(EventArgs e) {
        base.OnDoubleClick(e);
        // OnDoubleClick doesn't pass coords; OnMouseDoubleClick does.
    }

    protected override void OnMouseDoubleClick(MouseEventArgs e) {
        base.OnMouseDoubleClick(e);
        int row = Math.Max(0, Math.Min(RowCount - 1, e.Y / RowHeight));
        LastRow = row;
        Invalidate();
        Console.Out.WriteLine("dblclick " + row);
        Console.Out.Flush();
        if (row == 2) {
            MessageBox.Show(FindForm(), "Opened item " + row, "Item Details", MessageBoxButtons.OK);
        }
    }

    protected override void OnPaint(PaintEventArgs e) {
        base.OnPaint(e);
        for (int i = 0; i < RowCount; i++) {
            Rectangle r = new Rectangle(0, i * RowHeight, Width, RowHeight);
            bool sel = i == LastRow;
            e.Graphics.FillRectangle(sel ? Brushes.LightBlue : Brushes.White, r);
            e.Graphics.DrawRectangle(Pens.LightGray, r.X, r.Y, r.Width - 1, r.Height - 1);
            TextRenderer.DrawText(e.Graphics, "Entry " + i, Font, r, Color.Black,
                TextFormatFlags.Left | TextFormatFlags.VerticalCenter);
        }
    }
}
'@

$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(200, 200, 360, 260)
$list = New-Object DblClickList
$list.Location = New-Object System.Drawing.Point(20, 20)
$form.Controls.Add($list)
$form.Add_Shown({
    $p1 = $list.PointToScreen((New-Object System.Drawing.Point(120, (1 * [DblClickList]::RowHeight + 18))))
    $p2 = $list.PointToScreen((New-Object System.Drawing.Point(120, (2 * [DblClickList]::RowHeight + 18))))
    [Console]::Out.WriteLine("shown $($p1.X) $($p1.Y) $($p2.X) $($p2.Y)")
    [Console]::Out.Flush()
})
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
