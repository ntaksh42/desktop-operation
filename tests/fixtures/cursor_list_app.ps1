# A window with a custom-drawn list that reads Cursor.Position instead of
# e.Location on mouse clicks and highlights the row it picked. Closes when
# stdin ends.
param([string]$Title)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Windows.Forms;

public sealed class CursorList : Control {
    public int SelectedRow = 1;
    public const int RowCount = 8;
    public const int RowHeight = 36;

    public CursorList() {
        this.DoubleBuffered = true;
        this.Size = new Size(320, RowCount * RowHeight);
    }

    protected override void OnMouseDown(MouseEventArgs e) {
        base.OnMouseDown(e);
        Point local = PointToClient(Cursor.Position);
        int row = Math.Max(0, Math.Min(RowCount - 1, local.Y / RowHeight));
        if (row != SelectedRow) {
            SelectedRow = row;
            Invalidate();
        }
        Console.Out.WriteLine("selected " + row);
        Console.Out.Flush();
    }

    protected override void OnPaint(PaintEventArgs e) {
        base.OnPaint(e);
        for (int i = 0; i < RowCount; i++) {
            Rectangle r = new Rectangle(0, i * RowHeight, Width, RowHeight);
            bool sel = i == SelectedRow;
            e.Graphics.FillRectangle(sel ? Brushes.DarkBlue : Brushes.White, r);
            e.Graphics.DrawRectangle(Pens.LightGray, r.X, r.Y, r.Width - 1, r.Height - 1);
            TextRenderer.DrawText(e.Graphics, "Row " + i, Font, r, sel ? Color.White : Color.Black,
                TextFormatFlags.Left | TextFormatFlags.VerticalCenter);
        }
    }
}
'@

$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$area = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
$formHeight = 360
$cursorY = [System.Windows.Forms.Cursor]::Position.Y
# Position the window so the real cursor is outside it vertically (without moving the cursor).
$formY = if ($cursorY -lt $area.Top + $formHeight + 40) {
    $area.Bottom - $formHeight - 20
} else {
    $area.Top + 40
}
$form.SetBounds($area.Left + 120, $formY, 380, $formHeight)
$list = New-Object CursorList
$list.Location = New-Object System.Drawing.Point(20, 20)
$form.Controls.Add($list)
$form.Add_Shown({
    $listTop = $list.PointToScreen([System.Drawing.Point]::Empty).Y
    $cursorAbove = [System.Windows.Forms.Cursor]::Position.Y -lt $listTop
    $list.SelectedRow = if ($cursorAbove) { 1 } else { 6 }
    $list.Invalidate()
    $targetRow = if ($cursorAbove) { 7 } else { 0 }
    $clickPt = $list.PointToScreen((New-Object System.Drawing.Point(160, ($targetRow * [CursorList]::RowHeight + 18))))
    [Console]::Out.WriteLine("shown $($clickPt.X) $($clickPt.Y) $targetRow")
    [Console]::Out.Flush()
})
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
