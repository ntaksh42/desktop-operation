# A window with a Win32 SysTreeView32 that opens a Win32 popup menu (#32768)
# according to -Mode:
#   nm_rclick      - opens only on WM_NOTIFY NM_RCLICK (ignores WM_CONTEXTMENU)
#   wm_contextmenu - opens only on WM_CONTEXTMENU (ignores NM_RCLICK)
#   none           - never opens a menu
# Closes when stdin ends.
param(
    [string]$Title,
    [ValidateSet('nm_rclick', 'wm_contextmenu', 'none')]
    [string]$Mode = 'nm_rclick'
)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Windows.Forms;

public sealed class ContextTreeForm : Form {
    const int WM_NOTIFY = 0x004E;
    const int WM_CONTEXTMENU = 0x007B;
    const int NM_RCLICK = -5;
    const int TVM_HITTEST = 0x1111;
    const int TVM_GETNEXTITEM = 0x110A;
    const int TVM_SELECTITEM = 0x110B;
    const int TVGN_DROPHILITE = 0x8;
    const int TVGN_CARET = 0x9;
    const uint TPM_RETURNCMD = 0x0100;
    const uint TPM_NONOTIFY = 0x0080;

    [StructLayout(LayoutKind.Sequential)]
    struct NMHDR {
        public IntPtr hwndFrom;
        public IntPtr idFrom;
        public int code;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct POINT {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct TVHITTESTINFO {
        public POINT pt;
        public uint flags;
        public IntPtr hItem;
    }

    [DllImport("user32.dll")]
    static extern IntPtr CreatePopupMenu();

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern bool AppendMenuW(IntPtr hMenu, uint uFlags, UIntPtr uIDNewItem, string lpNewItem);

    [DllImport("user32.dll")]
    static extern uint TrackPopupMenu(IntPtr hMenu, uint uFlags, int x, int y, int nReserved, IntPtr hWnd, IntPtr prcRect);

    [DllImport("user32.dll")]
    static extern bool DestroyMenu(IntPtr hMenu);

    [DllImport("user32.dll")]
    static extern bool GetCursorPos(out POINT lpPoint);

    [DllImport("user32.dll")]
    static extern bool ScreenToClient(IntPtr hWnd, ref POINT lpPoint);

    [DllImport("user32.dll")]
    static extern uint GetMessagePos();

    [DllImport("user32.dll")]
    static extern IntPtr SendMessage(IntPtr hWnd, int msg, IntPtr wParam, ref TVHITTESTINFO lParam);

    [DllImport("user32.dll")]
    static extern IntPtr SendMessage(IntPtr hWnd, int msg, IntPtr wParam, IntPtr lParam);

    public TreeView Tree;
    private string Mode;

    public ContextTreeForm(string title, string mode) {
        Text = title;
        Mode = mode;
        StartPosition = FormStartPosition.Manual;
        Bounds = new Rectangle(180, 180, 420, 340);

        Tree = new TreeView();
        Tree.Dock = DockStyle.Fill;
        Tree.HideSelection = false;
        TreeNode root = Tree.Nodes.Add("Folder A");
        root.Nodes.Add("Item Alpha");
        root.Nodes.Add("Item Beta");
        root.Expand();
        Tree.SelectedNode = root;
        Controls.Add(Tree);
    }

    private string NodeName(IntPtr hItem) {
        if (hItem == IntPtr.Zero) return "(none)";
        TreeNode node = TreeNode.FromHandle(Tree, hItem);
        return node != null ? node.Text : "(unknown)";
    }

    private void ShowMenuAt(int screenX, int screenY, string source) {
        POINT client = new POINT { X = screenX, Y = screenY };
        ScreenToClient(Tree.Handle, ref client);
        TVHITTESTINFO ht = new TVHITTESTINFO { pt = client };
        IntPtr hItem = SendMessage(Tree.Handle, TVM_HITTEST, IntPtr.Zero, ref ht);
        if (hItem != IntPtr.Zero) {
            SendMessage(Tree.Handle, TVM_SELECTITEM, (IntPtr)TVGN_CARET, hItem);
        }
        TreeNode hit = Tree.GetNodeAt(client.X, client.Y);
        string label = hit != null ? hit.Text : "(none)";
        Console.Out.WriteLine("menu " + source + " " + label);
        Console.Out.Flush();

        IntPtr menu = CreatePopupMenu();
        AppendMenuW(menu, 0, (UIntPtr)1, "Rename item");
        AppendMenuW(menu, 0, (UIntPtr)2, "Delete item");
        uint chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, screenX, screenY, 0, Handle, IntPtr.Zero);
        DestroyMenu(menu);
        if (chosen != 0) {
            Console.Out.WriteLine("chosen " + chosen + " " + label);
            Console.Out.Flush();
        }
    }

    protected override void WndProc(ref Message m) {
        if (m.Msg == WM_NOTIFY && Mode == "nm_rclick") {
            NMHDR hdr = (NMHDR)Marshal.PtrToStructure(m.LParam, typeof(NMHDR));
            if (hdr.hwndFrom == Tree.Handle && hdr.code == NM_RCLICK) {
                uint pos = GetMessagePos();
                int x = unchecked((short)(pos & 0xFFFF));
                int y = unchecked((short)((pos >> 16) & 0xFFFF));
                IntPtr dropItem = SendMessage(Tree.Handle, TVM_GETNEXTITEM, (IntPtr)TVGN_DROPHILITE, IntPtr.Zero);
                IntPtr caretItem = SendMessage(Tree.Handle, TVM_GETNEXTITEM, (IntPtr)TVGN_CARET, IntPtr.Zero);
                POINT pt = new POINT { X = x, Y = y };
                ScreenToClient(Tree.Handle, ref pt);
                TVHITTESTINFO ht = new TVHITTESTINFO { pt = pt };
                IntPtr hitItem = SendMessage(Tree.Handle, TVM_HITTEST, IntPtr.Zero, ref ht);
                string label = hitItem != IntPtr.Zero ? NodeName(hitItem)
                    : (dropItem != IntPtr.Zero ? NodeName(dropItem) : NodeName(caretItem));
                Console.Out.WriteLine("menu nm_rclick " + label);
                Console.Out.Flush();

                IntPtr menu = CreatePopupMenu();
                AppendMenuW(menu, 0, (UIntPtr)1, "Rename item");
                AppendMenuW(menu, 0, (UIntPtr)2, "Delete item");
                uint chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, x, y, 0, Handle, IntPtr.Zero);
                DestroyMenu(menu);
                if (chosen != 0) {
                    Console.Out.WriteLine("chosen " + chosen + " " + label);
                    Console.Out.Flush();
                }
                m.Result = (IntPtr)1;
                return;
            }
        }
        if (m.Msg == WM_CONTEXTMENU && Mode == "wm_contextmenu") {
            int lp = m.LParam.ToInt32();
            int x = unchecked((short)(lp & 0xFFFF));
            int y = unchecked((short)((lp >> 16) & 0xFFFF));
            if (x == -1 && y == -1) {
                POINT pt;
                GetCursorPos(out pt);
                x = pt.X;
                y = pt.Y;
            }
            ShowMenuAt(x, y, "wm_contextmenu");
            return;
        }
        base.WndProc(ref m);
    }
}
'@

$form = New-Object ContextTreeForm($Title, $Mode)
$form.Add_Shown({ [Console]::Out.WriteLine('shown'); [Console]::Out.Flush() })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { [Environment]::Exit(0) } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
