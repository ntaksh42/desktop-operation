# A two-column grid that opens an edit over the cell for the first character
# and, like many grids, takes the entry a moment after Enter rather than at
# once. The entry "bad" is rejected with a dialog. Prints every cell taken as
# "row,column=text". Closes when stdin ends.
Add-Type -WarningAction SilentlyContinue -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Windows.Forms;
public class SlowGrid : Control {
    const int W = 150, H = 24;
    int row, column;
    readonly TextBox editor = new TextBox();
    readonly Timer taking = new Timer();
    public SlowGrid() {
        SetStyle(ControlStyles.Selectable, true);
        editor.Visible = false;
        editor.KeyDown += (s, e) => {
            if (e.KeyCode != Keys.Enter) return;
            e.SuppressKeyPress = true;
            taking.Start();
        };
        Controls.Add(editor);
        taking.Interval = 80;
        taking.Tick += (s, e) => {
            taking.Stop();
            string text = editor.Text;
            if (text == "bad") { MessageBox.Show(this, "rejected", "Slow Grid Error"); return; }
            editor.Visible = false;
            Console.Out.WriteLine(row + "," + column + "=" + text);
            if (++column == 2) { column = 0; row++; }
            Focus();
        };
    }
    protected override void OnMouseDown(MouseEventArgs e) {
        row = e.Y / H; column = Math.Min(e.X / W, 1);
        Focus();
    }
    protected override void OnKeyPress(KeyPressEventArgs e) {
        if (e.KeyChar < ' ') return;
        editor.Bounds = new Rectangle(column * W, row * H, W, H);
        editor.Text = e.KeyChar.ToString();
        editor.Visible = true;
        editor.Focus();
        editor.SelectionStart = 1;
        e.Handled = true;
    }
}
'@
$form = New-Object System.Windows.Forms.Form
$form.Text = 'Slow Grid'
$form.StartPosition = 'Manual'
$form.SetBounds(200, 200, 400, 300)
$form.TopMost = $true
$grid = New-Object SlowGrid
$grid.SetBounds(20, 20, 300, 200)
$form.Controls.Add($grid)
$form.Add_Shown({
    $at = $grid.PointToScreen([System.Drawing.Point]::Empty)
    [Console]::Out.WriteLine("grid $($at.X) $($at.Y)")
})
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
