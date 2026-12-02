// Windows PowerShell 5.1 compatible; capture both native output streams
// without redirecting the interactive console's input.
using System;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text;

public static class ReceiverConsoleLog {
    private static readonly Encoding Utf8 = new UTF8Encoding(false);

    // ProcessStartInfo.Arguments is a Windows command line, not argv.
    private static string Quote(string arg) {
        var s = new StringBuilder("\"");
        int slashes = 0;
        foreach (char c in arg) {
            if (c == '\\') { slashes++; continue; }
            s.Append('\\', c == '"' ? slashes * 2 + 1 : slashes);
            slashes = 0;
            s.Append(c);
        }
        s.Append('\\', slashes * 2);
        return s.Append('"').ToString();
    }

    private sealed class Log : IDisposable {
        private readonly string directory, secret;
        private readonly long maxBytes;
        private readonly int keepFiles;
        private StreamWriter writer;
        private string path;
        private long bytes;
        private bool failed;

        public Log(string directory, string secret, long maxBytes, int keepFiles) {
            this.directory = directory;
            this.secret = secret;
            this.maxBytes = maxBytes;
            this.keepFiles = keepFiles;
            Directory.CreateDirectory(directory);
            if ((File.GetAttributes(directory) & FileAttributes.ReparsePoint) != 0)
                throw new IOException("Diagnostic log directory must not be a reparse point");
            Rotate();
        }

        private void Rotate() {
            if (writer != null) { writer.Dispose(); writer = null; }
            path = Path.Combine(directory, "catplay-receiver-" +
                DateTime.UtcNow.ToString("yyyyMMddTHHmmss.fffffffZ", CultureInfo.InvariantCulture)
                + "-" + Guid.NewGuid().ToString("N") + ".log");
            writer = new StreamWriter(new FileStream(path, FileMode.CreateNew,
                FileAccess.Write, FileShare.Read), Utf8);
            writer.AutoFlush = true;
            bytes = 0;
            // Retain only our own logs; never remove the open log or a reparse point.
            var previous = new DirectoryInfo(directory).GetFiles("catplay-receiver-*.log")
                .Where(f => f.FullName != path && (f.Attributes & FileAttributes.ReparsePoint) == 0)
                .OrderByDescending(f => f.LastWriteTimeUtc).ThenByDescending(f => f.Name);
            foreach (var old in previous.Skip(keepFiles - 1)) {
                try { old.Delete(); } catch (IOException) {} catch (UnauthorizedAccessException) {}
            }
        }

        public void Line(string stream, string value) {
            if (value == null) return;
            lock (this) {
                if (!String.IsNullOrEmpty(secret)) value = value.Replace(secret, "[REDACTED]");
                // Native stderr is ordinary diagnostic output, not a PowerShell
                // error record. Keep the visible console readable.
                try { Console.WriteLine(value); } catch (IOException) {}
                if (failed) return;
                try {
                    string line = DateTimeOffset.Now.ToString("o", CultureInfo.InvariantCulture)
                        + " [" + stream + "] " + value + Environment.NewLine;
                    // Cap an exceptionally large single line too.
                    if (Utf8.GetByteCount(line) > maxBytes) {
                        int limit = (int)Math.Min(line.Length, Math.Max(0, (maxBytes - 64) / 4));
                        line = line.Substring(0, limit) + " [oversize line truncated]" + Environment.NewLine;
                    }
                    int size = Utf8.GetByteCount(line);
                    if (bytes > 0 && bytes + size > maxBytes) Rotate();
                    writer.Write(line);
                    bytes += size;
                } catch (IOException) {
                    Fail();
                } catch (UnauthorizedAccessException) {
                    Fail();
                }
            }
        }

        private void Fail() {
            failed = true;
            try { Console.Error.WriteLine("Receiver disk logging failed; continuing with console only."); }
            catch (IOException) {}
        }

        public void Dispose() {
            lock (this) { if (writer != null) writer.Dispose(); }
        }
    }

    public static int Run(string executable, string[] args, string directory,
                          string secret, long maxBytes, int keepFiles) {
        if (maxBytes < 256 || maxBytes > Int32.MaxValue || keepFiles < 2)
            throw new ArgumentOutOfRangeException("Invalid log retention limits");
        using (var log = new Log(directory, secret, maxBytes, keepFiles))
        using (var process = new Process()) {
            process.StartInfo = new ProcessStartInfo {
                FileName = executable,
                Arguments = String.Join(" ", args.Select(Quote)),
                UseShellExecute = false,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                StandardOutputEncoding = Utf8,
                StandardErrorEncoding = Utf8,
                RedirectStandardInput = false,
                CreateNoWindow = false
            };
            process.OutputDataReceived += (sender, e) => log.Line("stdout", e.Data);
            process.ErrorDataReceived += (sender, e) => log.Line("stderr", e.Data);
            log.Line("launcher", "Receiver starting (local diagnostic log enabled)");
            process.Start();
            process.BeginOutputReadLine();
            process.BeginErrorReadLine();
            process.WaitForExit(); // also drains asynchronous output events
            int code = process.ExitCode;
            log.Line("launcher", "Receiver exit: " + code);
            return code;
        }
    }
}
