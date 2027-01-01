# Four one-column grids for tests/drawn_grid.rs, behind every other window.
# Each opens an edit over its current cell for the first character, as many
# grids do, and takes it back on Escape.
#   stuck:  drawn; a posted click leaves the current cell on the first row
#   drawn:  drawn; a click chooses the row, and Enter takes the entry
#   plain:  drawn; takes characters itself and opens no edit
#   labels: cells are labels; its edit is open over the second row from the
#           start, holding "typed", and Enter throws the entry away
# The drawn ones pass over a space and "-". "~" keeps them from answering for
# 3 s, and "?" brings up a dialog.
# Prints "grid,row=text" for every entry taken. Closes when stdin ends.
param([string]$Title)
Add-Type -WarningAction SilentlyContinue -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Windows.Forms;
public class DrawnGrid : Control {
    const int W = 180, H = 24, Rows = 5;
    readonly string kind;
    readonly string[] cells = { "one", "two", "three", "four", "five" };
    readonly TextBox editor = new TextBox();
    int row;
    public DrawnGrid(string kind) {
        this.kind = kind;
        SetStyle(ControlStyles.Selectable, true);
        editor.AutoSize = false;
        editor.Visible = false;
        editor.KeyDown += (s, e) => {
            if (e.KeyCode != Keys.Enter && e.KeyCode != Keys.Escape) return;
            e.SuppressKeyPress = true;
            string text = editor.Text;
            editor.Visible = false;
            Focus();
            if (e.KeyCode == Keys.Enter && kind != "labels") Take(text);
        };
        Controls.Add(editor);
        if (kind != "labels") return;
        for (int i = 0; i < Rows; i++)
            Controls.Add(new Label { Text = cells[i], Bounds = new Rectangle(0, i * H, W, H) });
        row = 1;
        Edit("typed");
    }
    void Take(string text) {
        cells[row] = text;
        Console.Out.WriteLine(kind + "," + row + "=" + text);
        Invalidate();
    }
    protected override void OnMouseDown(MouseEventArgs e) {
        if (kind != "stuck") row = Math.Min(e.Y / H, Rows - 1);
        Focus();
        Invalidate();
    }
    protected override void OnKeyPress(KeyPressEventArgs e) {
        if (e.KeyChar < ' ') return;
        e.Handled = true;
        if (e.KeyChar == ' ' || e.KeyChar == '-') return;
        if (e.KeyChar == '?') { MessageBox.Show(this, "Overwrite?", "Drawn Question", MessageBoxButtons.YesNo); Console.Out.WriteLine("answered"); return; }
        if (e.KeyChar == '~') System.Threading.Thread.Sleep(3000);
        if (kind == "plain") { Take(cells[row] + e.KeyChar); return; }
        Edit(e.KeyChar.ToString());
        editor.Focus();
        editor.SelectionStart = 1;
    }
    void Edit(string text) {
        editor.Bounds = new Rectangle(1, row * H + 1, W - 2, H - 2);
        editor.Text = text;
        editor.Visible = true;
        editor.BringToFront();
    }
    protected override void OnPaint(PaintEventArgs e) {
        for (int i = 0; i < Rows; i++) {
            e.Graphics.FillRectangle(i == row ? Brushes.LightBlue : Brushes.White, 0, i * H, W, H);
            e.Graphics.DrawRectangle(Pens.Gray, 0, i * H, W - 1, H);
            e.Graphics.DrawString(cells[i], Font, Brushes.Black, 2, i * H + 4);
        }
    }
}
public class DrawnGridForm : Form {
    [DllImport("user32.dll")]
    static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int cx, int cy, uint flags);
    protected override bool ShowWithoutActivation { get { return true; } }
    public DrawnGridForm(string title) {
        Text = title;
        StartPosition = FormStartPosition.Manual;
        Bounds = new Rectangle(80, 80, 460, 360);
        int at = 0;
        foreach (string kind in new[] { "stuck", "drawn", "plain", "labels" }) {
            Controls.Add(new DrawnGrid(kind) { Bounds = new Rectangle(10 + at % 2 * 200, 10 + at / 2 * 140, 182, 122) });
            at++;
        }
    }
    protected override void OnShown(EventArgs e) {
        base.OnShown(e);
        SetWindowPos(Handle, new IntPtr(1), 0, 0, 0, 0, 0x13);
        string line = "grids";
        foreach (Control grid in Controls) {
            Point at = grid.PointToScreen(Point.Empty);
            line += " " + at.X + " " + at.Y;
        }
        Console.Out.WriteLine(line);
    }
}
'@
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false
$form = New-Object DrawnGridForm $Title
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
