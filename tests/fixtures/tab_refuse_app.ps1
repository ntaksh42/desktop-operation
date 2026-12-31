# A window with a custom tab control whose UI Automation Select() throws an
# error while clicking a tab switches the selection. Prints each UIA Select()
# attempt and each click that changes the tab. Closes when stdin ends.
param([string]$Title)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing, UIAutomationProvider, UIAutomationTypes, WindowsBase
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing, UIAutomationProvider, UIAutomationTypes, WindowsBase -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Windows.Automation;
using System.Windows.Automation.Provider;
using System.Windows.Forms;

public sealed class RefusingTabControl : Control {
    public readonly string[] Tabs = new[] { "First", "Second", "Third" };
    public int SelectedIndex = 0;
    public int SelectCalls = 0;
    private readonly Action<string> say;
    private readonly TabRootProvider root;

    public RefusingTabControl(Action<string> say) {
        this.say = say;
        this.Size = new Size(360, 48);
        this.root = new TabRootProvider(this);
    }

    public Rectangle TabRect(int index) {
        int w = Math.Max(80, Width / Tabs.Length);
        return new Rectangle(index * w, 0, w, Height);
    }

    protected override void OnMouseDown(MouseEventArgs e) {
        base.OnMouseDown(e);
        for (int i = 0; i < Tabs.Length; i++) {
            if (TabRect(i).Contains(e.Location)) {
                SelectedIndex = i;
                Invalidate();
                say("clicked " + Tabs[i]);
                return;
            }
        }
    }

    protected override void OnPaint(PaintEventArgs e) {
        base.OnPaint(e);
        for (int i = 0; i < Tabs.Length; i++) {
            Rectangle r = TabRect(i);
            e.Graphics.FillRectangle(i == SelectedIndex ? Brushes.LightSteelBlue : Brushes.Gainsboro, r);
            e.Graphics.DrawRectangle(Pens.Gray, r.X, r.Y, r.Width - 1, r.Height - 1);
            TextRenderer.DrawText(e.Graphics, Tabs[i], Font, r, Color.Black, TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter);
        }
    }

    protected override void WndProc(ref Message m) {
        const int WM_GETOBJECT = 0x003D;
        if (m.Msg == WM_GETOBJECT && m.LParam.ToInt64() == AutomationInteropProvider.RootObjectId) {
            m.Result = AutomationInteropProvider.ReturnRawElementProvider(Handle, m.WParam, m.LParam, root);
            return;
        }
        base.WndProc(ref m);
    }

    internal void RefuseSelect(int index) {
        SelectCalls++;
        Console.Out.WriteLine("uia_select " + Tabs[index]);
        Console.Out.Flush();
        throw new ArgumentException("UI Automation Select is refused by this tab control.");
    }

    private sealed class TabRootProvider : IRawElementProviderFragmentRoot {
        internal readonly RefusingTabControl Owner;
        private readonly TabItemProvider[] items;

        public TabRootProvider(RefusingTabControl owner) {
            Owner = owner;
            items = new TabItemProvider[owner.Tabs.Length];
            for (int i = 0; i < items.Length; i++) items[i] = new TabItemProvider(this, i);
        }

        public ProviderOptions ProviderOptions { get { return ProviderOptions.ServerSideProvider; } }
        public IRawElementProviderSimple HostRawElementProvider { get { return AutomationInteropProvider.HostProviderFromHandle(Owner.Handle); } }
        public IRawElementProviderFragmentRoot FragmentRoot { get { return this; } }
        public System.Windows.Rect BoundingRectangle {
            get {
                Point p = Owner.PointToScreen(Point.Empty);
                return new System.Windows.Rect(p.X, p.Y, Owner.Width, Owner.Height);
            }
        }
        public object GetPatternProvider(int patternId) { return null; }
        public object GetPropertyValue(int propertyId) {
            if (propertyId == AutomationElementIdentifiers.ControlTypeProperty.Id) return ControlType.Tab.Id;
            if (propertyId == AutomationElementIdentifiers.NameProperty.Id) return "Options";
            if (propertyId == AutomationElementIdentifiers.AutomationIdProperty.Id) return "refusingTabs";
            if (propertyId == AutomationElementIdentifiers.IsEnabledProperty.Id) return true;
            return null;
        }
        public int[] GetRuntimeId() { return new[] { 42, Owner.Handle.ToInt32() }; }
        public IRawElementProviderFragment Navigate(NavigateDirection direction) {
            if (direction == NavigateDirection.FirstChild) return items[0];
            if (direction == NavigateDirection.LastChild) return items[items.Length - 1];
            return null;
        }
        public IRawElementProviderSimple[] GetEmbeddedFragmentRoots() { return null; }
        public void SetFocus() { }
        public IRawElementProviderFragment ElementProviderFromPoint(double x, double y) {
            Point p = Owner.PointToClient(new Point((int)x, (int)y));
            for (int i = 0; i < items.Length; i++) if (Owner.TabRect(i).Contains(p)) return items[i];
            return this;
        }
        public IRawElementProviderFragment GetFocus() { return items[Owner.SelectedIndex]; }
        internal TabItemProvider ItemAt(int index) {
            return (index >= 0 && index < items.Length) ? items[index] : null;
        }
    }

    private sealed class TabItemProvider : IRawElementProviderFragment, ISelectionItemProvider {
        private readonly TabRootProvider root;
        private readonly int index;

        public TabItemProvider(TabRootProvider root, int index) {
            this.root = root;
            this.index = index;
        }

        public ProviderOptions ProviderOptions { get { return ProviderOptions.ServerSideProvider; } }
        public IRawElementProviderSimple HostRawElementProvider { get { return null; } }
        public IRawElementProviderFragmentRoot FragmentRoot { get { return root; } }
        public System.Windows.Rect BoundingRectangle {
            get {
                Rectangle r = root.Owner.TabRect(index);
                Point p = root.Owner.PointToScreen(r.Location);
                return new System.Windows.Rect(p.X, p.Y, r.Width, r.Height);
            }
        }
        public object GetPatternProvider(int patternId) {
            if (patternId == SelectionItemPatternIdentifiers.Pattern.Id) return this;
            return null;
        }
        public object GetPropertyValue(int propertyId) {
            if (propertyId == AutomationElementIdentifiers.ControlTypeProperty.Id) return ControlType.TabItem.Id;
            if (propertyId == AutomationElementIdentifiers.NameProperty.Id) return root.Owner.Tabs[index];
            if (propertyId == AutomationElementIdentifiers.IsEnabledProperty.Id) return true;
            return null;
        }
        public int[] GetRuntimeId() { return new[] { 42, root.Owner.Handle.ToInt32(), 100 + index }; }
        public IRawElementProviderFragment Navigate(NavigateDirection direction) {
            if (direction == NavigateDirection.Parent) return root;
            if (direction == NavigateDirection.NextSibling) return root.ItemAt(index + 1);
            if (direction == NavigateDirection.PreviousSibling) return root.ItemAt(index - 1);
            return null;
        }
        public IRawElementProviderSimple[] GetEmbeddedFragmentRoots() { return null; }
        public void SetFocus() { }
        public bool IsSelected { get { return root.Owner.SelectedIndex == index; } }
        public IRawElementProviderSimple SelectionContainer { get { return root; } }
        public void Select() { root.Owner.RefuseSelect(index); }
        public void AddToSelection() { root.Owner.RefuseSelect(index); }
        public void RemoveFromSelection() { throw new InvalidOperationException(); }
    }
}
'@

$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.SetBounds(220, 220, 420, 140)
$say = { param($text) [Console]::Out.WriteLine($text); [Console]::Out.Flush() }
$tabs = New-Object RefusingTabControl($say)
$tabs.Location = New-Object System.Drawing.Point(20, 20)
$form.Controls.Add($tabs)
$form.Add_Shown({ & $say 'shown' })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
