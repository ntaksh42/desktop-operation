# Windows with controls that agents meet in business applications. -Scene picks
# which. Prints what happens in them; a line on stdin asks for something, and
# the window closes when stdin ends.
param([string]$Title, [string]$Scene)
foreach ($level in '', '.2', '.3') {
    [AppContext]::SetSwitch("Switch.UseLegacyAccessibilityFeatures$level", $false)
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false
$say = { param($text) [Console]::Out.WriteLine($text) }
$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(200, 200, 700, 500)
$asked = @{}

function Add-Control($type, $name, $bounds) {
    $control = New-Object "System.Windows.Forms.$type"
    $control.Name = $name
    $control.SetBounds($bounds[0], $bounds[1], $bounds[2], $bounds[3])
    $form.Controls.Add($control)
    $control
}

if ($Scene -eq 'fields') {
    # A number field, a field that takes no text, one without a name, and two
    # check boxes of which one turns the other off.
    $label = Add-Control Label 'periodLabel' (20, 20, 100, 20)
    $label.Text = 'Period'
    $number = Add-Control NumericUpDown 'period' (130, 18, 120, 24)
    $number.Maximum = 500
    $number.Value = 10
    $number.Add_ValueChanged({ & $say "number $($number.Value)" })
    $locked = Add-Control TextBox 'locked' (130, 60, 200, 24)
    $locked.AccessibleName = 'Locked'
    $locked.ReadOnly = $true
    $locked.Text = 'fixed'
    $first = Add-Control TextBox 'first' (130, 100, 200, 24)
    $first.AccessibleName = 'First'
    $first.Add_TextChanged({ & $say "first $($first.Text)" })
    $first.Add_KeyDown({ if ($_.KeyCode -eq 'Return') { & $say 'enter' } })
    $auto = Add-Control CheckBox 'auto' (20, 140, 200, 24)
    $auto.Text = 'Automatic'
    $manual = Add-Control CheckBox 'manual' (20, 170, 200, 24)
    $manual.Text = 'Manual'
    $manual.Checked = $true
    $auto.Add_CheckedChanged({ $manual.Checked = -not $auto.Checked; $manual.Enabled = -not $auto.Checked })
    $bare = Add-Control Button 'noName' (20, 210, 100, 24)
    $bare.Add_Click({ & $say 'bare' })
    $tree = Add-Control TreeView 'tree' (360, 20, 300, 400)
    foreach ($unit in 'Unit 1', 'Unit 2') {
        $node = $tree.Nodes.Add($unit)
        [void]$node.Nodes.Add('Settings')
    }
    $tree.ExpandAll()
    $tree.Add_AfterSelect({ & $say "tree $($tree.SelectedNode.FullPath)" })
    $drawn = Add-Control Label 'drawnLabel' (20, 260, 100, 20)
    $drawn.Text = 'Axis name'
}
elseif ($Scene -eq 'documents') {
    $form.IsMdiContainer = $true
    foreach ($name in 'Main', 'Sub', 'Interrupt') {
        $document = New-Object System.Windows.Forms.Form
        $document.Text = $name
        $document.MdiParent = $form
        $document.WindowState = 'Maximized'
        $box = New-Object System.Windows.Forms.TextBox
        $box.AccessibleName = "Text of $name"
        $document.Controls.Add($box)
        $document.Show()
    }
    $form.Add_MdiChildActivate({ if ($form.ActiveMdiChild) { & $say "document $($form.ActiveMdiChild.Text)" } })
}
elseif ($Scene -eq 'helper') {
    # Puts up an empty window beside its own field while the field is typed
    # into, and takes no input itself as far as Windows can tell.
    $box = Add-Control TextBox 'entry' (20, 20, 300, 24)
    $box.AccessibleName = 'Entry'
    $press = Add-Control Button 'press' (20, 60, 100, 30)
    $press.Text = 'Begin'
    $press.Add_Click({
            $helper = New-Object System.Windows.Forms.Form
            $helper.Text = 'HelperForm'
            $helper.FormBorderStyle = 'None'
            $helper.StartPosition = 'Manual'
            $helper.SetBounds(260, 420, 136, 39)
            [void]$box.Focus()
            [void]$helper.ShowDialog($form)
        })
}
elseif ($Scene -eq 'late') {
    # A press whose result is drawn a moment later, and only a small part.
    $panel = Add-Control Panel 'canvas' (20, 20, 400, 300)
    $script:mark = $false
    $panel.Add_Paint({ if ($script:mark) { $_.Graphics.FillRectangle([System.Drawing.Brushes]::Red, 10, 10, 16, 16) } })
    $later = New-Object System.Windows.Forms.Timer
    $later.Interval = 120
    $later.Add_Tick({ $later.Stop(); $script:mark = $true; $panel.Invalidate() })
    $press = Add-Control Button 'press' (20, 340, 100, 30)
    $press.Text = 'Draw'
    $press.Add_Click({ $later.Start() })
}
elseif ($Scene -eq 'export') {
    # Asks for options in a dialog named like the progress window after it.
    $press = Add-Control Button 'press' (20, 20, 100, 30)
    $press.Text = 'Start'
    $press.Add_Click({
            $options = New-Object System.Windows.Forms.Form
            $options.Text = 'Export - Options'
            $options.SetBounds(0, 0, 300, 150)
            $ok = New-Object System.Windows.Forms.Button
            $ok.Text = 'OK'
            $ok.DialogResult = 'OK'
            $options.Controls.Add($ok)
            [void]$options.ShowDialog($form)
            & $say 'options closed'
        })
}

elseif ($Scene -eq 'closing') {
    # Asks whether to save when there is something to lose.
    $box = Add-Control TextBox 'text' (20, 20, 300, 24)
    $box.AccessibleName = 'Text'
    $form.Add_FormClosing({
            if ($box.Text -and -not $script:ended) {
                $answer = [System.Windows.Forms.MessageBox]::Show($form, 'Save the changes?', 'Unsaved', 'YesNoCancel')
                & $say "answer $answer"
                $_.Cancel = $answer -eq 'Cancel'
            }
        })
    $form.Add_FormClosed({ & $say 'closed' })
}

elseif ($Scene -in 'settings', 'modal') {
    # Choices of many kinds: in the window itself, or in a dialog it opens.
    Add-Type -ReferencedAssemblies Accessibility, System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Windows.Forms;
// A button an assistive program presses itself: the press returns, and its
// window answers UI Automation again, only when what it opened is closed.
public class HeldButton : Control {
    public event EventHandler Pressed;
    class Spoken : ControlAccessibleObject {
        HeldButton owner;
        public Spoken(HeldButton owner) : base(owner) { this.owner = owner; }
        public override AccessibleRole Role { get { return AccessibleRole.PushButton; } }
        public override string DefaultAction { get { return "Press"; } }
        public override void DoDefaultAction() { owner.Pressed(owner, EventArgs.Empty); }
    }
    protected override AccessibleObject CreateAccessibilityInstance() { return new Spoken(this); }
}
public static class Native {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateWindowExW(int ex, string cls, string name, int style, int x, int y, int w, int h, IntPtr parent, IntPtr id, IntPtr instance, IntPtr data);
    [DllImport("user32.dll")]
    static extern IntPtr SendMessageW(IntPtr window, int message, IntPtr wparam, IntPtr lparam);
    // Up and down buttons attached to a field, from 0 to 30.
    public static void Attach(IntPtr parent, IntPtr field) {
        IntPtr buttons = CreateWindowExW(0, "msctls_updown32", "", 0x50000000 | 0x4, 0, 0, 16, 24, parent, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        SendMessageW(buttons, 0x469, field, IntPtr.Zero);
        SendMessageW(buttons, 0x46F, IntPtr.Zero, (IntPtr)30);
    }
}
'@
    function Add-Settings($target) {
        $add = {
            param($type, $text, $bounds)
            $control = New-Object "System.Windows.Forms.$type"
            $control.Text = $text
            $control.SetBounds($bounds[0], $bounds[1], $bounds[2], $bounds[3])
            $target.Controls.Add($control)
            $control
        }
        [void](& $add Label 'Share' (20, 24, 90, 20))
        $share = & $add TrackBar '' (120, 20, 200, 40)
        $share.Maximum = 200
        $share.Value = 40
        [void](& $add Label 'Kind' (20, 74, 90, 20))
        $kind = & $add ComboBox '' (120, 70, 200, 24)
        $kind.DropDownStyle = 'DropDownList'
        [void]$kind.Items.AddRange(@('Every scan', 'Startup module', 'Fixed cycle', 'Standby'))
        $kind.SelectedIndex = 0
        $kind.Add_SelectedIndexChanged({ & $say "kind $($this.SelectedItem)" })
        [void](& $add Label 'File name' (20, 114, 90, 20))
        $file = & $add ComboBox '' (120, 110, 200, 24)
        $file.Text = ('long' * 24) + '.ext'
        [void](& $add Label 'Margin' (20, 154, 90, 20))
        $margin = & $add TextBox '16' (120, 150, 80, 24)
        [Native]::Attach($target.Handle, $margin.Handle)
        $reset = & $add CheckBox 'Reset all' (20, 190, 150, 24)
        $reset.Checked = $true
        $rows = & $add ListView '' (350, 20, 250, 120)
        $rows.View = 'Details'
        $rows.CheckBoxes = $true
        [void]$rows.Columns.Add('Name', 120)
        [void]$rows.Columns.Add('Use', 100)
        foreach ($row in @('Main', 'output'), @('Main', 'input'), @('Sub', 'output')) {
            [void]$rows.Items.Add((New-Object System.Windows.Forms.ListViewItem (, [string[]]$row)))
        }
        $rows.Items[1].Checked = $true
        $bars = & $add CheckedListBox '' (350, 160, 250, 100)
        [void]$bars.Items.Add('Print bar', $true)
        [void]$bars.Items.Add('Draw bar', $false)
        $bars
        $done = & $add Button 'OK' (20, 300, 100, 30)
        $done.DialogResult = 'OK'
    }
    if ($Scene -eq 'settings') {
        [void](Add-Settings $form)
        $menu = New-Object System.Windows.Forms.MenuStrip
        $tools = $menu.Items.Add('Tools')
        $customize = $tools.DropDownItems.Add('Customize')
        foreach ($name in 'Keys', 'Toolbars') {
            $item = $customize.DropDownItems.Add($name)
            $item.Add_Click({ & $say "chose $($this.Text)" })
        }
        $menu.Dock = 'Bottom'
        $form.Controls.Add($menu)
    }
    else {
        $press = New-Object HeldButton
        $press.Name = 'press'
        $press.Text = 'Open'
        $press.SetBounds(20, 20, 100, 30)
        $form.Controls.Add($press)
        $cancel = Add-Control Button 'cancel' (140, 20, 100, 30)
        $cancel.Text = 'OK'
        $press.Add_Pressed({
                $dialog = New-Object System.Windows.Forms.Form
                $dialog.Text = 'Settings dialog'
                $dialog.StartPosition = 'Manual'
                $dialog.SetBounds(260, 260, 640, 400)
                [void](Add-Settings $dialog)
                [void]$dialog.ShowDialog($form)
                & $say 'dialog closed'
            })
    }
}
elseif ($Scene -eq 'progress') {
    # Shows how far it is in a window of another thread while its own window
    # works and answers nothing.
    Add-Type -ReferencedAssemblies Accessibility, System.Windows.Forms, System.Drawing -TypeDefinition @'
using System.Threading;
using System.Windows.Forms;
public class ProgressForm : Form {
    // Of another window class than the form it belongs to, as the progress
    // window of an application usually is.
    protected override CreateParams CreateParams {
        get { CreateParams asked = base.CreateParams; asked.ClassStyle |= 0x20000; return asked; }
    }
}
public static class Progress {
    public static void Show(string title) {
        ManualResetEvent shown = new ManualResetEvent(false);
        Thread thread = new Thread(delegate() {
            Form form = new ProgressForm();
            form.Text = title;
            form.StartPosition = FormStartPosition.Manual;
            form.SetBounds(950, 200, 300, 120);
            Button cancel = new Button();
            cancel.Text = "Cancel";
            form.Controls.Add(cancel);
            form.Shown += delegate { shown.Set(); };
            Application.Run(form);
        });
        thread.SetApartmentState(ApartmentState.STA);
        thread.IsBackground = true;
        thread.Start();
        shown.WaitOne();
    }
}
'@
    $press = Add-Control Button 'press' (20, 20, 100, 30)
    $press.Text = 'Done'
    $form.Add_Shown({ [Progress]::Show("Working $PID") })
}

$asked['number'] = { & $say "is $($number.Value)" }
$asked['hang'] = { & $say 'hanging'; [System.Threading.Thread]::Sleep(8000); & $say 'awake' }
$form.Add_Shown({ & $say 'shown' })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 50
$reader = New-Object System.IO.StreamReader ([Console]::OpenStandardInput())
$script:read = $reader.ReadLineAsync()
$timer.Add_Tick({
        if (-not $script:read.IsCompleted) { return }
        $line = $script:read.Result
        if ($null -eq $line) { $script:ended = $true; [Environment]::Exit(0) }
        $script:read = $reader.ReadLineAsync()
        if ($asked.ContainsKey($line)) { & $asked[$line] }
    })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
