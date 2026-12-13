# A window of another process for tests/focus_free.rs. It opens behind every
# other window without activating, and its "Status" label says what happened.
param([string]$Title)

Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing, PresentationFramework, PresentationCore, WindowsBase, System.Xaml, WindowsFormsIntegration -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Windows.Forms;

public class FocusFreeForm : Form {
    [DllImport("user32.dll")]
    static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int cx, int cy, uint flags);

    readonly Label status = new Label { Text = "ready", AutoSize = true };
    readonly FlowLayoutPanel panel = new FlowLayoutPanel { Dock = DockStyle.Fill, AutoScroll = false };
    Button rebuilt;
    int presses;

    protected override bool ShowWithoutActivation { get { return true; } }

    public FocusFreeForm(string title) {
        Text = title;
        StartPosition = FormStartPosition.Manual;
        Bounds = new Rectangle(60, 60, 900, 620);
        Controls.Add(panel);
        panel.Controls.Add(status);
        Press("Press", delegate { status.Text = "pressed " + (++presses); });
        Press("Ask", delegate { Ask(); });
        Press("Ask later", delegate { After(400, Ask); });
        Press("Open box", delegate { OpenBox(); });
        Press("Message", delegate { status.Text = "message " + MessageBox.Show(this, "Go on?", "Question", MessageBoxButtons.OKCancel); });
        Press("Slow", delegate { After(700, delegate { status.Text = "slow done"; }); });
        Button late = Press("Late target", delegate { status.Text = "late pressed"; });
        late.Enabled = false;
        Press("Enable late", delegate { After(400, delegate { late.Enabled = true; }); });
        Press("Rebuild", delegate { Rebuild(); status.Text = "rebuilt"; });
        Press("Twin", delegate { status.Text = "twin 1"; });
        Press("Twin", delegate { status.Text = "twin 2"; });

        CheckBox check = new CheckBox { Text = "Check", AutoSize = true };
        check.CheckedChanged += delegate { status.Text = "check " + check.Checked; };
        panel.Controls.Add(check);
        CheckBox three = new CheckBox { Text = "Three", AutoSize = true, ThreeState = true };
        panel.Controls.Add(three);

        TextBox one = Field("One", false);
        one.TextChanged += delegate { status.Text = "one modified=" + one.Modified; };
        Field("Many", true);
        TextBox secret = Field("Secret", false);
        secret.UseSystemPasswordChar = true;
        TextBox limited = Field("Limited", false);
        limited.MaxLength = 3;
        TextBox fixedText = Field("Fixed", false);
        fixedText.Text = "fixed";
        fixedText.ReadOnly = true;

        ListBox list = new ListBox {
            AccessibleName = "Items", SelectionMode = SelectionMode.MultiExtended, Size = new Size(140, 90)
        };
        for (int i = 1; i <= 60; i++) list.Items.Add("item " + i);
        list.SelectedIndexChanged += delegate { status.Text = "items " + list.SelectedItems.Count; };
        panel.Controls.Add(list);

        ComboBox combo = new ComboBox { AccessibleName = "Combo", DropDownStyle = ComboBoxStyle.DropDownList };
        combo.Items.AddRange(new object[] { "red", "green", "blue" });
        combo.SelectedIndexChanged += delegate { status.Text = "combo " + combo.SelectedItem; };
        panel.Controls.Add(combo);

        // A combo box with a text field, like a file dialog's name: TextUpdate
        // comes only from the field's own messages, which is what such a
        // dialog reads the name from.
        ComboBox path = new ComboBox { AccessibleName = "Path", DropDownStyle = ComboBoxStyle.DropDown, Width = 140 };
        path.Items.AddRange(new object[] { "recent.txt" });
        path.Text = "default.txt";
        path.TextUpdate += delegate { status.Text = "path edited " + path.Text; };
        panel.Controls.Add(path);

        // A combo box that shows its hint as ordinary text while it is empty and
        // without the focus, and takes what it holds then for the hint.
        ComboBox hinted = new ComboBox { AccessibleName = "Hinted", DropDownStyle = ComboBoxStyle.DropDown, Width = 140 };
        bool hint = true;
        hinted.Text = "Search";
        hinted.GotFocus += delegate { if (hint) { hint = false; hinted.Text = ""; } };
        hinted.LostFocus += delegate { if (hinted.Text == "") { hint = true; hinted.Text = "Search"; } };
        panel.Controls.Add(hinted);
        Press("Read hinted", delegate { status.Text = "hinted [" + (hint ? "" : hinted.Text) + "]"; });

        TreeView tree = new TreeView { Size = new Size(140, 90) };
        tree.Nodes.Add("parent").Nodes.Add("child");
        tree.AfterSelect += delegate(object sender, TreeViewEventArgs e) { status.Text = "tree " + e.Node.Text; };
        panel.Controls.Add(tree);

        TabControl tabs = new TabControl { Size = new Size(180, 90) };
        tabs.TabPages.Add("Tab one");
        tabs.TabPages.Add("Tab two");
        tabs.SelectedIndexChanged += delegate { status.Text = "tab " + tabs.SelectedIndex; };
        panel.Controls.Add(tabs);

        ListView rows = new ListView { View = View.Details, Size = new Size(160, 90) };
        rows.Columns.Add("Name");
        rows.Items.Add("row one");
        rows.Items.Add("row two");
        rows.SelectedIndexChanged += delegate { status.Text = "rows " + rows.SelectedItems.Count; };
        // Raised by the list itself on a double-click. DoubleClick is not: it
        // asks where the real cursor is.
        rows.ItemActivate += delegate {
            status.Text = "double " + (rows.SelectedItems.Count == 1 ? rows.SelectedItems[0].Text : "none");
        };
        panel.Controls.Add(rows);

        // Rows a double-click does nothing to. Selecting one still repaints
        // its highlight, which is not the double-click taking effect.
        ListView inert = new ListView { View = View.Details, Size = new Size(320, 60), FullRowSelect = true, HideSelection = false };
        inert.Columns.Add("Inert", 300);
        inert.Items.Add("inert one");
        inert.Items.Add("inert two");
        panel.Controls.Add(inert);

        // A WPF slider: WinForms' TrackBar only offers a value its accessibility
        // object cannot set, where WPF offers RangeValuePattern.
        System.Windows.Controls.Slider volume = new System.Windows.Controls.Slider { Minimum = 0, Maximum = 10 };
        System.Windows.Automation.AutomationProperties.SetName(volume, "Volume");
        volume.ValueChanged += delegate { status.Text = "volume " + volume.Value; };
        panel.Controls.Add(new System.Windows.Forms.Integration.ElementHost { Child = volume, Size = new Size(160, 30) });

        RadioButton left = new RadioButton { Text = "Left", AutoSize = true, Checked = true };
        RadioButton right = new RadioButton { Text = "Right", AutoSize = true };
        right.CheckedChanged += delegate { status.Text = "right " + right.Checked; };
        panel.Controls.Add(left);
        panel.Controls.Add(right);

        MenuStrip menu = new MenuStrip();
        ToolStripMenuItem file = new ToolStripMenuItem("File");
        file.DropDownItems.Add("Open thing", null, delegate { status.Text = "menu open"; });
        menu.Items.Add(file);
        Controls.Add(menu);
        Rebuild();
    }

    protected override void OnShown(EventArgs e) {
        base.OnShown(e);
        SetWindowPos(Handle, new IntPtr(1), 0, 0, 0, 0, 0x13);
    }

    Button Press(string name, EventHandler pressed) {
        Button button = new Button { Text = name, AutoSize = true };
        button.Click += pressed;
        panel.Controls.Add(button);
        return button;
    }

    TextBox Field(string name, bool multiline) {
        TextBox box = new TextBox { AccessibleName = name, Multiline = multiline, Width = 140 };
        if (multiline) box.Height = 60;
        panel.Controls.Add(box);
        return box;
    }

    void Rebuild() {
        if (rebuilt != null) { panel.Controls.Remove(rebuilt); rebuilt.Dispose(); }
        rebuilt = Press("Rebuilt", delegate { status.Text = "rebuilt pressed"; });
    }

    void After(int milliseconds, Action action) {
        Timer timer = new Timer { Interval = milliseconds };
        timer.Tick += delegate { timer.Stop(); timer.Dispose(); action(); };
        timer.Start();
    }

    // A box without a title, whose controls come after it is shown. Its button
    // has the name of one in the window that opens it.
    void OpenBox() {
        Form box = new Form { FormBorderStyle = FormBorderStyle.None, ShowInTaskbar = false, Size = new Size(260, 120), StartPosition = FormStartPosition.CenterParent };
        box.Shown += delegate {
            After(1800, delegate {
                TextBox name = new TextBox { AccessibleName = "Box name", Width = 140 };
                Button press = new Button { Text = "Press", Top = 40 };
                press.Click += delegate { status.Text = "box " + name.Text; box.Close(); };
                Button ask = new Button { Text = "Ask box", Top = 70 };
                ask.Click += delegate { status.Text = "asked " + MessageBox.Show(box, "Sure?", "Box question", MessageBoxButtons.OKCancel); };
                box.Controls.Add(ask);
                box.Controls.Add(name);
                box.Controls.Add(press);
            });
        };
        box.Show();
    }

    void Ask() {
        using (Form dialog = new Form { Text = Text + " Dialog", Size = new Size(260, 140), StartPosition = FormStartPosition.CenterParent }) {
            Button ok = new Button { Text = "Accept", DialogResult = DialogResult.OK };
            dialog.Controls.Add(ok);
            dialog.Shown += delegate { dialog.Activate(); };
            status.Text = "asking";
            status.Text = "answered " + dialog.ShowDialog(this);
        }
    }
}
'@

[System.Windows.Forms.Application]::EnableVisualStyles()
[System.Windows.Forms.Application]::Run((New-Object FocusFreeForm $Title))
