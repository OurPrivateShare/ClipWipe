param(
    [Parameter(Mandatory)][string] $ClipWipeExe,
    [Parameter(Mandatory)][string] $TestExe,
    [switch] $BadOfflineProfile
)

$ErrorActionPreference = 'Stop'
$clipRelease = (Resolve-Path -LiteralPath $ClipWipeExe).Path
$clipTester = (Resolve-Path -LiteralPath $TestExe).Path
$clipFixtureParent = Join-Path (Split-Path -Parent $PSScriptRoot) 'target'
$clipFixture = Join-Path $clipFixtureParent ('lifecycle-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $clipFixture
$clipTarget = Join-Path $clipFixture 'clipwipe.exe'
$clipPreviousBadProfile = [Environment]::GetEnvironmentVariable('CLIPWIPE_LIFECYCLE_BAD_PROFILE', 'Process')

$clipHarness = @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;

public static class ClipWipeLifecycleProbe {
    public static bool CheckLockedStartup { get; set; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateWindowStation(string name, uint flags, uint access, IntPtr security);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool SetProcessWindowStation(IntPtr station);
    [DllImport("user32.dll")]
    static extern IntPtr GetProcessWindowStation();
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, uint flags, uint access, IntPtr security);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool SetThreadDesktop(IntPtr desktop);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool GetUserObjectInformation(IntPtr handle, int index, StringBuilder info, uint capacity, out uint size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateWindowEx(uint extended, string cls, string name, uint style, int x, int y, int w, int h, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr parameter);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool OpenClipboard(IntPtr window);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool CloseClipboard();
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool EmptyClipboard();
    [DllImport("user32.dll")]
    static extern int CountClipboardFormats();
    [DllImport("user32.dll", SetLastError = true)]
    static extern IntPtr SetClipboardData(uint format, IntPtr data);
    [DllImport("user32.dll", SetLastError = true)]
    static extern IntPtr GetClipboardData(uint format);
    [DllImport("user32.dll")]
    static extern uint GetClipboardSequenceNumber();
    [DllImport("user32.dll")]
    static extern bool PeekMessageW(out Message message, IntPtr window, uint min, uint max, uint flags);
    [DllImport("user32.dll")]
    static extern IntPtr DispatchMessageW(ref Message message);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr GlobalAlloc(uint flags, UIntPtr length);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr GlobalLock(IntPtr data);
    [DllImport("kernel32.dll")]
    static extern bool GlobalUnlock(IntPtr data);
    [DllImport("kernel32.dll")]
    static extern IntPtr GlobalFree(IntPtr data);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetHandleInformation(IntPtr handle, uint mask, uint flags);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateProcess(string app, StringBuilder command, IntPtr processSecurity, IntPtr threadSecurity, bool inherit, uint flags, IntPtr env, string dir, ref StartupInfo start, out ProcessInfo process);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct StartupInfo {
        public int size;
        public string reserved, desktop, title;
        public int x, y, xSize, ySize, xChars, yChars, fill, flags;
        public short show, reservedSize;
        public IntPtr reserved2, standardIn, standardOut, standardErr;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInfo { public IntPtr process, thread; public int pid, tid; }
    [StructLayout(LayoutKind.Sequential)]
    struct Message {
        public IntPtr window;
        public uint message;
        public UIntPtr wparam;
        public IntPtr lparam;
        public uint time;
        public int x, y;
        public uint reserved;
    }

    static IntPtr window;
    static string targetDesktop;
    static void Check(bool ok, string context) {
        if (!ok) {
            int code = Marshal.GetLastWin32Error();
            throw new Win32Exception(code, context + " failed (" + code + ")");
        }
    }
    static void Assert(bool condition, string message) {
        if (!condition) throw new Exception(message);
    }
    static void Open() {
        for (int attempt = 0; attempt < 100; attempt++) {
            if (OpenClipboard(window)) return;
            Pump();
            Thread.Sleep(10);
        }
        Check(false, "OpenClipboard");
    }
    static void WriteClipboard(uint format, byte[] bytes, bool alreadyOpen = false) {
        IntPtr memory = GlobalAlloc(0x42, (UIntPtr)bytes.Length);
        Check(memory != IntPtr.Zero, "GlobalAlloc");
        try {
            IntPtr pointer = GlobalLock(memory);
            Check(pointer != IntPtr.Zero, "GlobalLock");
            Marshal.Copy(bytes, 0, pointer, bytes.Length);
            GlobalUnlock(memory);
            if (!alreadyOpen) Open();
            try {
                Check(EmptyClipboard(), "EmptyClipboard");
                Check(SetClipboardData(format, memory) != IntPtr.Zero, "SetClipboardData");
                memory = IntPtr.Zero;
            } finally { if (!alreadyOpen) CloseClipboard(); }
        } finally { if (memory != IntPtr.Zero) GlobalFree(memory); }
    }
    static void WriteText(string value) { WriteClipboard(13, Encoding.Unicode.GetBytes(value + "\0")); }
    static int CountFormats() {
        Open();
        try { return CountClipboardFormats(); }
        finally { CloseClipboard(); }
    }
    static string ReadText() {
        Open();
        try {
            IntPtr data = GetClipboardData(13);
            if (data == IntPtr.Zero) return null;
            IntPtr pointer = GlobalLock(data);
            Check(pointer != IntPtr.Zero, "GlobalLock");
            try { return Marshal.PtrToStringUni(pointer); }
            finally { GlobalUnlock(data); }
        } finally { CloseClipboard(); }
    }
    static Process Launch(string exe, string args, bool background) {
        StartupInfo startup = new StartupInfo();
        startup.size = Marshal.SizeOf(startup);
        startup.desktop = targetDesktop;
        ProcessInfo info;
        string directory = Environment.GetEnvironmentVariable("CLIPWIPE_LIFECYCLE_FIXTURE");
        using (var log = new System.IO.FileStream(System.IO.Path.Combine(directory, "children.log"), System.IO.FileMode.Append, System.IO.FileAccess.Write, System.IO.FileShare.ReadWrite)) {
            IntPtr handle = log.SafeFileHandle.DangerousGetHandle();
            Check(SetHandleInformation(handle, 1, 1), "SetHandleInformation");
            startup.flags = 0x100;
            startup.standardOut = handle;
            startup.standardErr = handle;
            Check(CreateProcess(exe, new StringBuilder("\"" + exe + "\" " + args),
                IntPtr.Zero, IntPtr.Zero, true, 0x08000004, IntPtr.Zero, null, ref startup, out info),
                "CreateProcess");
        }
        try {
            using (var thread = new ResumeHandle(info.thread)) {
                Process process = Process.GetProcessById(info.pid);
                IntPtr handle = process.Handle;
                thread.Start();
                return process;
            }
        } finally { CloseHandle(info.process); }
    }
    sealed class ResumeHandle : IDisposable {
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern uint ResumeThread(IntPtr thread);
        readonly IntPtr handle;
        public ResumeHandle(IntPtr handle) { this.handle = handle; }
        public void Start() { Check(ResumeThread(handle) != uint.MaxValue, "ResumeThread"); }
        public void Dispose() { CloseHandle(handle); }
    }
    static string ReadLog(string path) {
        using (var file = new System.IO.FileStream(path, System.IO.FileMode.Open,
            System.IO.FileAccess.Read, System.IO.FileShare.ReadWrite | System.IO.FileShare.Delete))
        using (var reader = new System.IO.StreamReader(file)) return reader.ReadToEnd();
    }
    static void ExitCode(string exe, string args, int expect) {
        using (var process = Launch(exe, args, false)) {
            var timer = Stopwatch.StartNew();
            while (!process.WaitForExit(10)) {
                Pump();
                if (timer.ElapsedMilliseconds > 30000) {
                    process.Kill();
                    throw new Exception("Command timed out: " + args);
                }
            }
            if (process.ExitCode != expect) {
                string directory = Environment.GetEnvironmentVariable("CLIPWIPE_LIFECYCLE_FIXTURE");
                throw new Exception(args + " returned " + process.ExitCode + "\n" + ReadLog(System.IO.Path.Combine(directory, "children.log")));
            }
        }
    }
    static void Pump() {
        Message message;
        while (PeekMessageW(out message, IntPtr.Zero, 0, 0, 1)) DispatchMessageW(ref message);
    }
    static void WaitWithPump(int milliseconds) {
        var timer = Stopwatch.StartNew();
        while (timer.ElapsedMilliseconds < milliseconds) {
            Pump();
            Thread.Sleep(Math.Min(10, milliseconds));
        }
    }
    static void Stop(Process process) {
        if (!process.HasExited) { process.Kill(); process.WaitForExit(); }
        process.Dispose();
    }
    static void WaitUntil(Func<bool> ready, string message) {
        var timer = Stopwatch.StartNew();
        while (!ready()) {
            Assert(timer.ElapsedMilliseconds < 4000, message);
            WaitWithPump(25);
        }
    }
    static void SampleIdle(Process process, int seconds) {
        process.Refresh();
        var cpu = process.TotalProcessorTime;
        var workingSet = process.WorkingSet64;
        Thread.Sleep(seconds * 1000);
        process.Refresh();
        Console.WriteLine("Idle {0}s: CPU {1:F3} ms, working set {2} -> {3} bytes, threads {4}",
            seconds, (process.TotalProcessorTime - cpu).TotalMilliseconds, workingSet,
            process.WorkingSet64, process.Threads.Count);
    }
    static Process FindWatcher(string executable) {
        foreach (var candidate in Process.GetProcessesByName("clipwipe")) {
            try {
                if (String.Equals(candidate.MainModule.FileName, executable, StringComparison.OrdinalIgnoreCase)) return candidate;
            } catch (InvalidOperationException) { }
              catch (Win32Exception) { }
            candidate.Dispose();
        }
        return null;
    }
    static void Phase(string tester, string action) {
        Environment.SetEnvironmentVariable("CLIPWIPE_LIFECYCLE_ACTION", action);
        ExitCode(tester, "--ignored --exact install::platform::tests::install_lifecycle_in_private_station --nocapture", 0);
    }
    static Process Watcher(string executable) {
        Process process = null;
        WaitUntil(() => (process = FindWatcher(executable)) != null, "installed watcher is missing");
        return process;
    }
    static void StopFixtureProcesses(string executable) {
        string directory = System.IO.Path.GetDirectoryName(executable);
        foreach (var process in Process.GetProcesses()) {
            try {
                string path = process.MainModule.FileName;
                if (String.Equals(System.IO.Path.GetDirectoryName(path), directory, StringComparison.OrdinalIgnoreCase) &&
                    (String.Equals(path, executable, StringComparison.OrdinalIgnoreCase) || System.IO.Path.GetFileName(path).StartsWith(".clipwipe-retired-", StringComparison.Ordinal))) {
                    if (!process.HasExited) { process.Kill(); process.WaitForExit(); }
                }
            } catch (InvalidOperationException) { }
              catch (Win32Exception) { }
            process.Dispose();
        }
    }

    public static void Run(string exe, string tester) {
        Exception error = null;
        var thread = new Thread(() => {
            try { RunInsideNewThread(exe, tester); }
            catch (Exception exception) { error = exception; }
        });
        thread.Start();
        thread.Join();
        if (error != null) throw error;
    }
    static void RunInsideNewThread(string exe, string tester) {
        IntPtr original = GetProcessWindowStation();
        var station = CreateWindowStation(null, 1, 0x37f, IntPtr.Zero);
        Check(station != IntPtr.Zero && station != original, "CreateWindowStation");
        Check(SetProcessWindowStation(station), "SetProcessWindowStation");
        var actual = new StringBuilder(256);
        uint size;
        Check(GetUserObjectInformation(GetProcessWindowStation(), 2, actual, 512, out size), "GetUserObjectInformation");
        var name = actual.ToString();
        Assert(name.Length > 0 && !name.Equals("WinSta0", StringComparison.OrdinalIgnoreCase),
            "wrong window station; abort before writing clipboard");
        var desktopName = "ClipWipeLifecycle" + Guid.NewGuid().ToString("N");
        var desktop = CreateDesktop(desktopName, IntPtr.Zero, IntPtr.Zero, 0, 0x1ff, IntPtr.Zero);
        Check(desktop != IntPtr.Zero, "CreateDesktop");
        Check(SetThreadDesktop(desktop), "SetThreadDesktop");
        targetDesktop = name + "\\" + desktopName;
        window = CreateWindowEx(0, "STATIC", null, 0x40000000, 0, 0, 0, 0, new IntPtr(-3), IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        Check(window != IntPtr.Zero, "CreateWindowEx");

        try {
            WriteText("pending before install");
            Phase(tester, "install");
            Assert(CountFormats() == 0, "installation did not immediately clear the clipboard");
            using (var first = Watcher(exe)) {
                WriteText("new copy with the default 30 second timeout");
                WaitWithPump(1000);
                Assert(ReadText() == "new copy with the default 30 second timeout", "default timeout cleared too early");
                WaitWithPump(30000);
                Assert(CountFormats() == 0, "a new copy was not cleared after the default timeout");
                Console.WriteLine("Installation cleared immediately and the default 30 second watcher cleared a new copy.");
                WriteText("pending before repeat install");
                Phase(tester, "repeat");
                Assert(first.WaitForExit(1000), "repeat installation left the old watcher running");
            }
            Assert(CountFormats() == 0, "repeat installation did not immediately clear");
            using (var repeated = Watcher(exe)) {
                Phase(tester, "enable");
                Assert(repeated.WaitForExit(1000), "new parameters did not replace the old watcher");
            }
            using (var updated = Watcher(exe)) {
                WriteText("new copy with the updated one second timeout");
                WaitUntil(() => CountFormats() == 0, "enable did not apply the one second timeout immediately");
                Phase(tester, "disable");
                Assert(updated.WaitForExit(1000), "disable left the watcher running");
            }
            Assert(FindWatcher(exe) == null, "disable left an installed watcher");
            WriteText("must remain after disable");
            WaitWithPump(1500);
            Assert(ReadText() == "must remain after disable", "clipboard changed after disable");
            ExitCode(exe, "__autostart-watch", 1);
            Assert(FindWatcher(exe) == null, "disabled autostart spawned another watcher");
            Phase(tester, "enable");
            using (var last = Watcher(exe)) {
                Phase(tester, "uninstall");
                Assert(last.WaitForExit(1000), "uninstall left the watcher running");
            }
            Assert(!System.IO.File.Exists(exe), "uninstall left the public executable");
            WriteText("must remain after uninstall");
            WaitWithPump(1500);
            Assert(ReadText() == "must remain after uninstall", "clipboard changed after uninstall");
            Console.WriteLine("Repeat installation, immediate parameter updates, disable, disabled launch gate, and uninstall passed.");
        } finally { StopFixtureProcesses(exe); }
    }
}
'@

try {
    [Environment]::SetEnvironmentVariable('CLIPWIPE_LIFECYCLE_BAD_PROFILE', $(if ($BadOfflineProfile) { '1' } else { $null }), 'Process')
    Copy-Item -LiteralPath $clipRelease -Destination (Join-Path $clipFixture 'release-source.exe')
    $env:CLIPWIPE_LIFECYCLE_FIXTURE = $clipFixture
    $env:CLIPWIPE_HIVE_TEST = $clipFixture
    Add-Type -TypeDefinition $clipHarness
    [ClipWipeLifecycleProbe]::Run($clipTarget, $clipTester)
    if ($BadOfflineProfile) { Write-Output 'Personal startup and offline user configuration were not accessed or changed.' }
} finally {
    [Environment]::SetEnvironmentVariable('CLIPWIPE_LIFECYCLE_BAD_PROFILE', $clipPreviousBadProfile, 'Process')
    $clipResolved = (Resolve-Path -LiteralPath $clipFixture).Path
    if ((Split-Path -Parent $clipResolved) -ne (Resolve-Path -LiteralPath $clipFixtureParent).Path -or (Split-Path -Leaf $clipResolved) -notmatch '^lifecycle-[0-9a-f]{32}$') {
        throw 'Unrecognized lifecycle fixture directory'
    }
    Remove-Item -LiteralPath $clipResolved -Recurse -Force
}
