// Native and managed code against each other, on the task's own sources (tt-gen/test/test_gen.py P5_NativeCompileCache compiles
// this with TtCompileCache.cs and Native.cs).  TT_CACHE_HARNESS_ASSEMBLIES: "callers;analyzer;frames" libraries that the test compiled,
// and TT_CACHE_HARNESS_REFS: a folder of real assemblies.
//
//   NativeHarness <library> <empty work dir> [<entry.zip>...]
//
// An entry is one that `tt-cache dotnet save-local` wrote: its key is its file name, its outputs the members of its manifest.  Prints one
// line per group of checks, `ok` at the end; any difference throws.
using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Threading.Tasks;
using Microsoft.Build.Framework;
using Microsoft.Build.Utilities;
using TtCompileCache;
using Task = System.Threading.Tasks.Task;

internal static class NativeHarness
{
    private static int Main(string[] args)
    {
        var native = Native.Load(args[0]);
        string work = args[1];
        Programs(native, Path.Combine(work, "files"));
        SharedDigests(native, Path.Combine(work, "digests"));
        Failures(native, Path.Combine(work, "failures"));
        Lifetime(args[0], Path.Combine(work, "lifetime"));
        Saving(native, Path.Combine(work, "saving"));
        Entries(native, Path.Combine(work, "entries"), args.Skip(2).ToList());
        var libraries = Environment.GetEnvironmentVariable("TT_CACHE_HARNESS_ASSEMBLIES")!.Split(';');
        Facts(native, Path.Combine(work, "facts é"));
        Assemblies(native, libraries.Concat(Directory.GetFiles(Environment.GetEnvironmentVariable("TT_CACHE_HARNESS_REFS")!, "*.dll")).ToList());
        Plans(native, Path.Combine(work, "plans"), libraries);
        Console.WriteLine("ok");
        return 0;
    }

    private static void SharedDigests(Native native, string dir)
    {
        Directory.CreateDirectory(dir);
        string file = Path.Combine(dir, "lib é.dll");
        string store = Path.Combine(dir, "store");
        File.WriteAllText(file, "first");
        var graph = new BuildDigests();
        var worker = new BuildDigests();
        bool refreshed = false;
        Require(worker.Find(store, file, ref refreshed) == null, "empty store");
        var program = new HashProgram();
        int id = program.File(file);
        var result = program.Run(native, out var failed);
        Require(failed == null, "native digest batch");
        graph.Publish(store, program, result, new[] { id });
        refreshed = false;
        var found = worker.Find(store, file, ref refreshed);
        Require(found.HasValue && found.Value.Digest.SequenceEqual(SHA256.HashData(File.ReadAllBytes(file))), "later batch");
        var time = File.GetLastWriteTimeUtc(file);
        File.SetLastWriteTimeUtc(file, time.AddSeconds(5));
        refreshed = false;
        Require(worker.Find(store, file, ref refreshed) == null, "changed timestamp");
        File.WriteAllText(file, "longer");
        File.SetLastWriteTimeUtc(file, time);
        refreshed = false;
        Require(worker.Find(store, file, ref refreshed) == null, "changed length");
        // A regular file in place of the store must leave hashing available.
        refreshed = false;
        Require(worker.Find(file, file, ref refreshed) == null, "unavailable store");
        worker.Publish(file, program, program.Run(null, out _), new[] { id });
        File.WriteAllText(Path.Combine(store, "incomplete.tsv.tmp"), "ignored");
        File.WriteAllText(Path.Combine(store, "bad.tsv"), "broken\n");
        refreshed = false;
        Require(new BuildDigests().Find(store, file, ref refreshed) == null, "invalid batches");
    }

    private static void Require(bool condition, string what)
    {
        if (!condition)
            throw new InvalidOperationException(what);
    }

    private static bool Same(HashProgram.Result a, HashProgram.Result b) =>
        a.Files.Length == b.Files.Length && a.Streams.Length == b.Streams.Length
        && a.Files.Zip(b.Files).All(p => p.First.Length == p.Second.Length && p.First.Ticks == p.Second.Ticks && p.First.Digest.SequenceEqual(p.Second.Digest))
        && a.Streams.Zip(b.Streams).All(p => p.First.SequenceEqual(p.Second));

    private static void Programs(Native native, string dir)
    {
        Directory.CreateDirectory(dir);
        var random = new Random(20261221);
        var files = new List<string>();
        foreach (int size in new[] { 0, 1, 55, 56, 63, 64, 65, 4095, 65535, 65536, 65537, 1 << 20 })
        {
            string path = Path.Combine(dir, $"file {size} é€.cs");
            var bytes = new byte[size];
            random.NextBytes(bytes);
            File.WriteAllBytes(path, bytes);
            files.Add(path);
        }
        string link = Path.Combine(dir, "link.dll");
        File.CreateSymbolicLink(link, files[^1]);
        files.Add(link);
        string[] texts = { "", "a", "tt-dncache-v4", "path=/x/y;z", "é€😀", "\ud800 lone", new string('x', 100_000), "a\0b\n\t" };

        for (int round = 0; round < 200; round++)
        {
            var program = new HashProgram();
            var streams = Enumerable.Range(0, 1 + random.Next(6)).Select(_ => program.Stream()).ToList();
            for (int op = random.Next(60); op > 0; op--)
            {
                int stream = streams[random.Next(streams.Count)];
                if (random.Next(2) == 0)
                {
                    program.Field(stream, texts[random.Next(texts.Length)]);
                    continue;
                }
                string path = files[random.Next(files.Count)];
                var info = new FileInfo(path);
                (long, long, byte[])? known = random.Next(4) switch
                {
                    0 => (info.Length, info.LastWriteTimeUtc.Ticks, SHA256.HashData(Encoding.UTF8.GetBytes("memo " + path))),     // used as it is
                    1 => (info.Length + 1, info.LastWriteTimeUtc.Ticks, new byte[32]),                                            // stale: read
                    2 => (info.Length, info.LastWriteTimeUtc.Ticks - 1, new byte[32]),
                    _ => null,
                };
                int file = program.File(path, known);
                if (random.Next(2) == 0)
                    program.Digest(stream, file);
                else
                    program.Hex(stream, file);
            }
            var managed = program.Run(null, out string? none);
            var made = program.Run(native, out string? failed);
            Require(none is null && failed is null, $"round {round}: native {failed}");
            Require(Same(managed, made), $"round {round}: native and managed differ");
            foreach (int s in streams)
                Require(program.Text(s, managed) == program.Text(s, made), $"round {round}: debug text differs");
        }
        Console.WriteLine("programs: 200 equal");

        // the framing itself, against its definition: length (i32) and bytes per field, the 32 digest bytes raw
        var one = new HashProgram();
        int only = one.Stream(), f = one.File(files[4]);
        one.Field(only, "é");
        one.Digest(only, f);
        one.Hex(only, f);
        byte[] digest = SHA256.HashData(File.ReadAllBytes(files[4]));
        var want = new MemoryStream();
        want.Write(new byte[] { 2, 0, 0, 0, 0xc3, 0xa9 });
        want.Write(digest);
        want.Write(new byte[] { 64, 0, 0, 0 });
        want.Write(Encoding.ASCII.GetBytes(Convert.ToHexString(digest)));
        Require(one.Run(native, out _).Streams[0].SequenceEqual(SHA256.HashData(want.ToArray())), "framing");
        Console.WriteLine("framing: ok");
    }

    // what native code cannot read ends exactly as without it: the managed code runs and throws (or does not)
    private static void Failures(Native native, string dir)
    {
        Directory.CreateDirectory(dir);
        string missing = Path.Combine(dir, "missing"), broken = Path.Combine(dir, "broken"), held = Path.Combine(dir, "held");
        File.CreateSymbolicLink(broken, "nowhere");
        File.WriteAllText(held, "held for writing");
        using var writer = new FileStream(held, FileMode.Open, FileAccess.Write, FileShare.None);
        foreach (string path in new[] { missing, broken, held, dir })
        {
            var program = new HashProgram();
            program.Digest(program.Stream(), program.File(path));
            string Outcome(Native? n, out string? failed)
            {
                failed = null;
                try { program.Run(n, out failed); return "read"; }
                catch (Exception e) { return e.GetType().Name; }
            }
            string managed = Outcome(null, out _);
            Require(managed != "read", $"{path}: the managed code read it");
            Require(Outcome(native, out string? why) == managed, $"{path}: not the managed outcome");
        }
        Require(File.Exists(broken), "File.Exists of a broken link: the tasks reach the read");
        Console.WriteLine("failures: as managed");
    }

    // every file below <dir> with its bytes (manifest.json: the JSON they say, writers differ in escapes and order)
    private static string Tree(string dir) => !Directory.Exists(dir) ? "absent" : string.Join("\n",
        Directory.EnumerateFileSystemEntries(dir).OrderBy(p => p, StringComparer.Ordinal).Select(p => Path.GetFileName(p) + " " +
            (Path.GetFileName(p) == "manifest.json" ? Canonical(File.ReadAllBytes(p)) : Convert.ToHexString(SHA256.HashData(File.ReadAllBytes(p))))));

    private static string Canonical(byte[] json)
    {
        using var doc = JsonDocument.Parse(json);
        string Value(JsonElement e) => e.ValueKind switch
        {
            JsonValueKind.Object => "{" + string.Join(",", e.EnumerateObject().OrderBy(p => p.Name, StringComparer.Ordinal).Select(p => p.Name + ":" + Value(p.Value))) + "}",
            JsonValueKind.String => "'" + e.GetString() + "'",
            _ => e.GetRawText(),
        };
        return Value(doc.RootElement);
    }

    private static byte[] Zipped(string zip, string member)
    {
        using var z = ZipFile.OpenRead(zip);
        using var bytes = new MemoryStream();
        using (var s = z.GetEntry(member)!.Open())
            s.CopyTo(bytes);
        return bytes.ToArray();
    }

    // Save's two writers: the snapshot for flush, and the entry written at once
    private static void Saving(Native native, string dir)
    {
        string made = Path.Combine(dir, "obj é"), pending = Path.Combine(dir, "pending");
        Directory.CreateDirectory(made);
        var noise = new byte[3_000_000];
        new Random(2).NextBytes(noise);
        string dll = Path.Combine(made, "a é.dll"), xml = Path.Combine(made, "a.xml"), pdb = Path.Combine(made, "a.pdb"), old = Path.Combine(made, "old.dll");
        string link = Path.Combine(made, "link.dll");
        void Compile()
        {
            File.WriteAllBytes(dll, noise);
            File.WriteAllText(xml, new string('a', 100_000));
            File.WriteAllText(pdb, "");
            File.WriteAllText(old, "of an earlier build");
        }
        Compile();
        File.CreateSymbolicLink(link, dll);
        var outputs = new List<(string Param, string Path)>
        {
            ("OutputAssembly", dll), ("DocumentationFile", xml), ("PdbFile", pdb), ("OutputRefAssembly", Path.Combine(made, "absent.dll")),
            ("Stale", old), ("Link", link),
        };
        var members = Entry.Members(outputs, new HashSet<string> { old });
        Require(members.Count(m => m.Source is null) == 2, "absent and stale members");

        // the snapshot: the same pending directory from both, and as taken whatever happens to the outputs afterwards
        string key = new('d', 64), one = Path.Combine(pending, "native"), two = Path.Combine(pending, "managed");
        Require(native.Snapshot(one, key, "node é \"x\"", true, members) == Native.Ok, "native snapshot");
        Entry.Snapshot(two, key, "node é \"x\"", true, members);
        string taken = Tree(two);
        Require(Tree(one) == taken, $"snapshots differ:\n{Tree(one)}\n{taken}");
        File.WriteAllText(dll, "rewritten by a later target");
        File.Delete(xml);
        Require(Tree(one) == taken && Tree(two) == taken, "a snapshot followed its source");
        // the same key again: the first stays
        Require(native.Snapshot(one, key, "node é \"x\"", true, members.Take(3).ToList()) is var again && Tree(one) == taken, $"again: {again}");
        // a source that is gone: no directory at all, also not a partial one, and the managed code says why
        string three = Path.Combine(pending, "gone");
        Require(native.Snapshot(three, key, "n", false, members) != Native.Ok, "native snapshot without a source");
        try
        {
            Entry.Snapshot(three, key, "n", false, members);
            throw new InvalidOperationException("managed snapshot without a source");
        }
        catch (FileNotFoundException) { }
        Require(Directory.GetFileSystemEntries(pending).Length == 2, $"left behind: {string.Join(", ", Directory.GetFileSystemEntries(pending))}");

        // the entry, written at once: each writer's is read by the other's reader (Entries checks native reading Entry.Write)
        Compile();
        var stale = new HashSet<string> { old };
        string local = Path.Combine(dir, "local"), managed = Path.Combine(local, "managed.zip"), written = Path.Combine(local, "ab", key + ".zip");
        Require(native.WriteEntry(written, key, members) == Native.Ok, "native entry");
        Shared.AtomicWrite(managed, s => Entry.Write(s, key, outputs, stale));
        byte[] data = File.ReadAllBytes(written);
        var read = Managed(data, key, outputs);
        Require(read is not null, "Entry.Read refuses the native entry");
        for (int i = 0; i < outputs.Count; i++)
            Require(members[i].Source is null ? read![i] is null : read![i]!.SequenceEqual(File.ReadAllBytes(outputs[i].Path)), $"member {i}");
        Require(Canonical(Zipped(written, "manifest.json")) == Canonical(Zipped(managed, "manifest.json")), "manifests differ");
        using (var z = ZipFile.OpenRead(written))
        using (var m = ZipFile.OpenRead(managed))
            Require(z.Entries.Select(e => e.FullName).SequenceEqual(m.Entries.Select(e => e.FullName)), "another member order");
        Require(Judge(native, data, key, Path.Combine(dir, "restored"), outputs.Select((o, i) => (o.Param, Path.Combine(dir, "restored", $"{i}"))).ToList(),
                      "the native entry"), "native refuses its own entry");
        Require(File.GetUnixFileMode(written) == File.GetUnixFileMode(managed), "another mode");
        System.Threading.Thread.Sleep(2100);                    // past a zip time stamp's resolution
        Require(native.WriteEntry(written, key, members) == Native.Ok && File.ReadAllBytes(written).SequenceEqual(data), "not the same bytes twice");
        // the outputs change, or one is gone: the entry holds what was there when it was written, and stays
        File.WriteAllText(dll, "rewritten");
        Require(Managed(File.ReadAllBytes(written), key, outputs)![0]!.SequenceEqual(noise), "the entry followed its source");
        File.Delete(pdb);
        Require(native.WriteEntry(written, key, members) != Native.Ok && File.ReadAllBytes(written).SequenceEqual(data), "a source gone: the old entry");
        Require(Directory.GetFiles(local, "*", SearchOption.AllDirectories).Length == 2, "temporary files left");
        Console.WriteLine("saving: as managed");
    }

    private static bool Mapped(string path) => File.ReadLines("/proc/self/maps").Any(l => l.EndsWith(path, StringComparison.Ordinal));

    // a reused MSBuild process: every build loads its own copy, at its own path, and Dispose takes it out of the process again
    private static void Lifetime(string library, string dir)
    {
        Directory.CreateDirectory(dir);
        string source = Path.Combine(dir, "source.cs");
        File.WriteAllBytes(source, new byte[4 << 20]);
        HashProgram Program()
        {
            var program = new HashProgram();
            program.Digest(program.Stream(), program.File(source));
            return program;
        }
        byte[] want = Program().Run(null, out _).Streams[0];
        string Copy(string name)
        {
            string path = Path.Combine(dir, name + ".so");
            File.Copy(library, path);
            return path;
        }
        for (int build = 0; build < 5; build++)
        {
            string path = Copy($"build{build}");
            var native = Native.Load(path);
            Require(Mapped(path), "loaded");
            Require(Program().Run(native, out string? failed).Streams[0].SequenceEqual(want) && failed is null, $"build {build}: {failed}");
            native.Dispose();
            native.Dispose();                                   // twice does nothing
            Require(!Mapped(path), $"build {build}: still loaded after Dispose");
            // a late caller: not a crash, the managed code does the work
            Require(Program().Run(native, out string? gone).Streams[0].SequenceEqual(want) && gone == $"hash status {Native.Gone}", $"after Dispose: {gone}");
        }

        // two builds at once in one process, on one file: the library stays until both are done with it
        string shared = Copy("shared");
        Native first = Native.Load(shared), second = Native.Load(shared);
        first.Dispose();
        Require(Mapped(shared), "unloaded under another build");
        Require(Program().Run(second, out string? still).Streams[0].SequenceEqual(want) && still is null, $"the other build: {still}");
        second.Dispose();
        Require(!Mapped(shared), "still loaded after both");

        // Dispose while calls are in the library
        for (int round = 0; round < 20; round++)
        {
            string path = Copy($"busy{round}");
            var native = Native.Load(path);
            using var started = new System.Threading.ManualResetEventSlim();
            var calls = Enumerable.Range(0, 4).Select(_ => Task.Factory.StartNew(() =>
            {
                for (int i = 0; i < 3; i++)
                {
                    started.Set();
                    Require(Program().Run(native, out string? why).Streams[0].SequenceEqual(want), "a call during Dispose");
                    Require(why is null || why == $"hash status {Native.Gone}", $"a call during Dispose: {why}");
                }
            }, TaskCreationOptions.LongRunning)).ToArray();
            started.Wait();
            native.Dispose();
            Task.WaitAll(calls);
            Require(!Mapped(path), "still loaded after the last call");
        }

        // what does not load leaves nothing behind (TT_CACHE_HARNESS_REFUSED: libraries of another ABI, or without the functions)
        foreach (string refused in (Environment.GetEnvironmentVariable("TT_CACHE_HARNESS_REFUSED") ?? "").Split(';', StringSplitOptions.RemoveEmptyEntries))
        {
            try
            {
                Native.Load(refused);
                throw new InvalidOperationException($"{refused}: loaded");
            }
            catch (Exception e) when (e is NotSupportedException or EntryPointNotFoundException)
            {
                Require(!Mapped(refused), $"{refused}: refused, but still loaded");
                Console.WriteLine($"refused and unloaded: {e.GetType().Name}");
            }
        }
        Console.WriteLine("lifetime: unloaded with its build");
    }

    private static readonly string[] Words = { "CallerFilePath", "StackFrame", "GetFrame", "GetFileName", "Tracé", "Log" };

    private static bool Contains(byte[] data, string text, Encoding encoding) => data.AsSpan().IndexOf(encoding.GetBytes(text)) >= 0;

    // one source file's facts from the library against the functions of PathPlan.  false: the library left it to them
    private static bool SameFacts(FileScan? scan, byte[] data, string folder, string what)
    {
        bool decoded = data.AsSpan().StartsWith(new byte[] { 0xff, 0xfe }) || data.AsSpan().StartsWith(new byte[] { 0xfe, 0xff })
            || data.AsSpan().StartsWith(new byte[] { 0, 0, 0xfe, 0xff });
        Require((scan is null) == decoded, $"{what}: scanned {scan is not null}, to be decoded {decoded}");
        if (scan is null)
            return false;
        Require(scan.Utf8 == System.Text.Unicode.Utf8.IsValid(data), $"{what}: utf8");
        Require(scan.Include == PathPlan.Include(data), $"{what}: include");
        Require(scan.Named.SequenceEqual(PathPlan.Named(data)), $"{what}: names {string.Join("|", scan.Named)} / {string.Join("|", PathPlan.Named(data))}");
        Require(scan.NamesFolder == (Contains(data, folder, Encoding.UTF8) || Contains(data, folder, Encoding.Unicode)), $"{what}: folder");
        Require(scan.Digest.SequenceEqual(SHA256.HashData(data)), $"{what}: digest");
        string? plain = PathPlan.Identifiers(data, out bool unicode);
        for (int w = 0; w < Words.Length; w++)
        {
            bool raw = Contains(data, Words[w], Encoding.UTF8);
            Require(scan.Has(w) == raw, $"{what}: {Words[w]}");
            // the decision's `Uses`, as the library's answer stands for it
            Require(scan.Rewrite || unicode && raw == (raw || plain is not null && plain.Contains(Words[w], StringComparison.Ordinal)),
                    $"{what}: {Words[w]} needs the identifiers");
        }
        return true;
    }

    private static readonly string[] Pieces =
    {
        "a", " ", "\n", "\r", "#", "\"", "<", "/", "*", "//", "///", "/**", "*/", "include", "INCLUDE", "Include=", "includes", "line", "pragma",
        "checksum", " 1 ", "..", "x.cs", "\\", "\\u", "\\U", "0041", "é", "©", "\ufeff", "\u00ad", "\u200b", "😀", "\ud800", "\0", "\t", "\u00a0",
        "Caller", "FilePath", "CallerFilePath", "Stack", "Frame", "StackFrame", "GetFrame", "GetFileName", "Tracé", "Log", "#line 1 \"", "#pragma checksum \"",
    };

    private static byte[] Content(Random random, string folder)
    {
        var text = new StringBuilder();
        for (int n = random.Next(40); n > 0; n--)
            text.Append(random.Next(20) == 0 ? folder : Pieces[random.Next(Pieces.Length)]);
        byte[] bytes = random.Next(10) switch
        {
            0 => new UTF8Encoding(true).GetPreamble().Concat(Encoding.UTF8.GetBytes(text.ToString())).ToArray(),
            1 => Encoding.Unicode.GetPreamble().Concat(Encoding.Unicode.GetBytes(text.ToString())).ToArray(),
            2 => Encoding.BigEndianUnicode.GetPreamble().Concat(Encoding.BigEndianUnicode.GetBytes(text.ToString())).ToArray(),
            3 => Encoding.UTF32.GetPreamble().Concat(Encoding.UTF32.GetBytes(text.ToString())).ToArray(),
            4 => new UTF32Encoding(true, true).GetPreamble().Concat(new UTF32Encoding(true, true).GetBytes(text.ToString())).ToArray(),
            5 => Encoding.Unicode.GetBytes(text.ToString()),                            // UTF-16 without a mark
            6 => Encoding.Latin1.GetBytes(text.ToString()),                             // bytes that are no UTF-8
            _ => Encoding.UTF8.GetBytes(text.ToString()),
        };
        if (bytes.Length > 0 && random.Next(8) == 0)
            bytes[random.Next(bytes.Length)] = (byte)random.Next(256);
        return bytes;
    }

    private static void Facts(Native native, string dir)
    {
        Directory.CreateDirectory(dir);
        var random = new Random(3);
        string folder = dir + "/repo é";
        var contents = Enumerable.Range(0, 3000).Select(_ => Content(random, folder)).ToList();
        contents.Add(Array.Empty<byte>());
        contents.Add(Encoding.UTF8.GetBytes(new string(' ', 3 << 20) + "/// <include/>\n" + folder));
        var files = contents.Select((c, i) =>
        {
            string path = Path.Combine(dir, $"{i}.cs");
            File.WriteAllBytes(path, c);
            return (Path: path, Asked: (byte)(FileScan.Source | FileScan.WithDigest));
        }).ToList();
        Require(native.Scan(new[] { folder }, Words, files, out var found) == Native.Ok, "scan");
        int read = files.Select((f, i) => SameFacts(found[i], contents[i], folder, f.Path)).Count(x => x);
        int direct = found.Count(s => s is { Rewrite: false });             // the pieces are dense in escapes and format characters
        Require(read > 1500 && direct > 300, $"too little is left to the library: {read} scanned, {direct} without a rewrite");

        // options files: the folder also with every character escaped
        var options = new[] { "a = " + folder.Replace("/", "\\/"), "a = " + folder, "a = \\" + string.Join("\\", folder.ToCharArray()), "a = b", "é\\" };
        var configs = options.Select((t, i) => (Path: Path.Combine(dir, $"{i}.editorconfig"), Asked: FileScan.Config)).ToList();
        foreach (var (c, i) in configs.Select((c, i) => (c, i)))
            File.WriteAllText(c.Path, options[i]);
        Require(native.Scan(new[] { folder }, Array.Empty<string>(), configs, out var said) == Native.Ok, "scan options");
        for (int i = 0; i < options.Length; i++)
            Require(said[i]!.NamesFolderUnescaped == options[i].Replace("\\", "").Contains(folder, StringComparison.Ordinal)
                    && said[i]!.NamesFolder == options[i].Contains(folder, StringComparison.Ordinal), $"options {i}");

        // every character that this runtime does not count in an identifier: none is left to the library's text search
        var format = Enumerable.Range(0, 0x110000).Where(c => Rune.IsValid(c) && Rune.GetUnicodeCategory(new Rune(c)) == System.Globalization.UnicodeCategory.Format).ToList();
        var marked = format.Select(c => (Path: Path.Combine(dir, $"format {c:x}.cs"), Asked: FileScan.Source)).ToList();
        foreach (var (f, i) in marked.Select((f, i) => (f, i)))
            File.WriteAllText(f.Path, "Call" + new Rune(format[i]) + "er");
        Require(native.Scan(Array.Empty<string>(), Words, marked, out var all) == Native.Ok, "scan format characters");
        Require(format.Count > 100 && all.All(s => s is { Rewrite: true }), $"format characters that are not rewritten: {string.Join(",", format.Where((c, i) => all[i] is not { Rewrite: true }).Select(c => c.ToString("x")))}");

        // more names than the answer holds: that file only is left out
        string much = Path.Combine(dir, "much.cs");
        File.WriteAllText(much, string.Concat(Enumerable.Range(0, 20_000).Select(i => $"#line 1 \"generated{i}.cs\"\n")));
        Require(native.Scan(Array.Empty<string>(), Words, new[] { (much, FileScan.Source), (marked[0].Path, FileScan.Source) }, out var two) == Native.Ok
                && two[0] is null && two[1] is not null, "names that do not fit");
        Console.WriteLine($"facts: {read} files equal, {format.Count} format characters rewritten");
    }

    private static string Says(PathPlan.About a) =>
        $"{a.Generator} {a.Analyzer} {a.Frames} [{string.Join(",", a.Callers.Order())}] [{string.Join(",", a.FriendCallers.Order())}] [{string.Join(",", a.Friends.Order())}]";

    // an assembly that the library finds no marker in is not parsed: PathPlan.Read must find nothing in it either
    private static void Assemblies(Native native, List<string> paths)
    {
        Require(native.Scan(Array.Empty<string>(), Array.Empty<string>(), paths.Select(p => (p, FileScan.Assembly)).ToList(), out var found) == Native.Ok, "scan");
        for (int i = 0; i < paths.Count; i++)
        {
            byte[] image = File.ReadAllBytes(paths[i]);
            bool Has(string word) => Contains(image, word, Encoding.UTF8);
            bool want = Has("CallerFilePathAttribute") || Has("StackFrame") && Has("GetFileName") || Has("GeneratorAttribute") || Has("DiagnosticAnalyzerAttribute");
            var info = new FileInfo(paths[i]);
            Require(found[i] is { } s && s.Marked == want && s.Length == info.Length && s.Ticks == info.LastWriteTimeUtc.Ticks, $"{paths[i]}: markers");
            Require(want || Says(PathPlan.Read(image)) == Says(new PathPlan.About()), $"{paths[i]}: parsed, it says something");
        }
        int parsed = found.Count(s => s!.Marked);
        Require(parsed >= 3 && parsed < paths.Count, $"{parsed} of {paths.Count} to parse");
        Console.WriteLine($"assemblies: {paths.Count} equal, {paths.Count - parsed} need no parsing");
    }

    private const BindingFlags Hidden = BindingFlags.Instance | BindingFlags.NonPublic | BindingFlags.Public;

    // everything PathPlan.Make decided, private fields too
    private static string Says(PathPlan p)
    {
        string Value(string name) => typeof(PathPlan).GetField(name, Hidden)!.GetValue(p) switch
        {
            null => "",
            string s => s,
            System.Collections.IEnumerable e => string.Join(",", e.Cast<object>().Select(x => x.ToString()).Order(StringComparer.Ordinal)),
            var o => o.ToString()!,
        };
        return string.Join("\n", new[] { "Why", "Blind", "Map", "RealPackages", "layout", "targets", "Embedded", "outside", "named", "directive", "own", "generates", "checkedIncludes" }
            .Select(n => $"{n}={Value(n)}"));
    }

    private static ITaskItem Item(string spec, params string[] metadata) =>
        new TaskItem(spec, Enumerable.Range(0, metadata.Length / 2).ToDictionary(i => metadata[2 * i], i => metadata[2 * i + 1]));

    private static readonly string[] Source =
    {
        "class A {}", "", "\ufeffclass A { string s = \"é ©\"; }", "/// <include file=\"d.xml\" path=\"x\"/>\nclass A {}", "/// <summary>é</summary>",
        "var p = \"{repo}/src\";", "// {nuget}", "string a = \"\\u0041\";", "class B { [System.Runtime.CompilerServices.CallerFilePath] string p; }",
        "class B { [Caller\\u0046ilePath] string p; }", "class B { [Caller\u00adFilePath] string p; }", "Trace(); Log();", "é Tracé();",
        "new System.Diagnostics.StackFrame(true).GetFileName();", "new StackFrame(1);", "x.GetFrame(0); x.GetFileName();", "Here();",
        "#line 1 \"other.cs\"\n#line default", "#line 1 \"/abs/x.cs\"", "#line 1 \"../../../../x.cs\"", "#line 1 \"missing.cs\"", "#line 1 \"open",
        "#pragma checksum \"other.cs\" \"{guid}\" \"ab\"", "#pragma warning disable \"x\"", "#line 2 \"é.cs\"",
    };

    private static void Plans(Native native, string dir, string[] libraries)
    {
        string repo = dir + "/repo", project = repo + "/src/App", nuget = dir + "/nuget", dotnet = dir + "/dotnet", outside = dir + "/outside";
        foreach (string d in new[] { project, nuget, dotnet, outside })
            Directory.CreateDirectory(d);
        File.WriteAllText(project + "/other.cs", "class Other {}");
        File.WriteAllText(project + "/é.cs", "class E {}");
        string config = project + "/.editorconfig", escaped = project + "/escaped.editorconfig", far = outside + "/.editorconfig";
        File.WriteAllText(config, "root = true");
        File.WriteAllText(escaped, "a = " + repo.Replace("/", "\\/"));
        File.WriteAllText(far, "root = true");
        var references = libraries.Select(l => (Name: Path.GetFileName(l), Path: nuget + "/" + Path.GetFileName(l), From: l)).ToArray();
        foreach (var r in references)
            File.Copy(r.From, r.Path);
        string callers = references[0].Path, analyzer = references[1].Path, frames = references[2].Path;

        var random = new Random(11);
        var reasons = new HashSet<string>(StringComparer.Ordinal);
        int prefetched = 0;
        for (int round = 0; round < 600; round++)
        {
            bool Pick(int of) => random.Next(of) == 0;
            var items = new List<ITaskItem>();
            var held = new List<IDisposable>();
            for (int n = 1 + random.Next(4), i = 0; i < n; i++)
            {
                string path = $"{(Pick(20) ? outside : project)}/{round}-{i}.cs";
                string text = Source[random.Next(Pick(3) ? Source.Length : 6)].Replace("{repo}", repo).Replace("{nuget}", nuget);
                byte[] bytes = Encoding.UTF8.GetBytes(text);
                if (Pick(12))
                    bytes = Encoding.Unicode.GetPreamble().Concat(Encoding.Unicode.GetBytes(text)).ToArray();
                else if (Pick(20))
                    bytes = new UTF32Encoding(true, true).GetPreamble().Concat(new UTF32Encoding(true, true).GetBytes(text)).ToArray();
                else if (Pick(20))
                    bytes = Encoding.Latin1.GetBytes(text);
                if (!Pick(30))                                      // else: listed, but not there
                    File.WriteAllBytes(path, bytes);
                if (File.Exists(path) && Pick(40))
                    held.Add(new FileStream(path, FileMode.Open, FileAccess.Write, FileShare.None));
                items.Add(Item(path, "TtParam", "Sources"));
                if (Pick(8))
                    items.Add(Item(path, "TtParam", "EmbeddedFiles"));
            }
            if (Pick(6))
                items.Add(Item(Pick(2) ? project + "/other.cs" : nuget + "/shared.cs", "TtParam", Pick(2) ? "AdditionalFiles" : "EmbeddedFiles"));
            if (Pick(3))
                items.Add(Item(new[] { config, escaped, far }[random.Next(3)], "TtParam", "AnalyzerConfigFiles"));
            if (Pick(2))
                items.Add(Item(callers, "TtParam", "References"));
            if (Pick(12))
                items.Add(Item(frames, "TtParam", "References"));
            if (Pick(12))
                items.Add(Item(analyzer, "TtParam", "Analyzers"));
            var args = new List<ITaskItem> { Item("OutputAssembly", "Value", "obj/App.dll") };
            if (Pick(2))
                args.Add(Item("DocumentationFile", "Value", "obj/App.xml"));
            if (Pick(6))
                args.Add(Item("EmbedAllSources", "Value", "true"));
            if (Pick(12))
                args.Add(Item("CodePage", "Value", Pick(2) ? "28591" : "65001"));
            if (Pick(15))
                args.Add(Item("PathMap", "Value", $"{repo}/=/src/"));
            bool off = Pick(15);

            var managed = PathPlan.Make(new BuildState(), project, repo, nuget, dotnet, off, args.ToArray(), items.ToArray());
            var state = new BuildState();
            var made = PathPlan.Make(state, project, repo, nuget, dotnet, off, args.ToArray(), items.ToArray(), native);
            string want = Says(managed), got = Says(made);
            Require(want == got, $"plan {round}:\n--- managed\n{want}\n--- native\n{got}");
            Require(made.NativeFailed == "", $"plan {round}: {made.NativeFailed}");
            foreach (var (key, about) in state.Assemblies)
                Require(Says(about) == Says(PathPlan.Read(File.ReadAllBytes(key.Item1))), $"plan {round}: {key.Item1}");
            reasons.Add((managed.Blind != "" ? "blind " + managed.Blind : managed.Why).Replace($"{round}-", ""));

            // the library did read ahead (Make forgets it): the same call by itself
            var again = (PathPlan)Activator.CreateInstance(typeof(PathPlan), true)!;
            typeof(PathPlan).GetMethod("SetFolders", Hidden)!.Invoke(again, new object[] { repo, nuget, dotnet });
            typeof(PathPlan).GetMethod("Prefetch", Hidden)!.Invoke(again, new object[] { native, new BuildState(), project, args.ToArray(), items.ToArray(), off });
            prefetched += ((System.Collections.ICollection)typeof(PathPlan).GetField("scans", Hidden)!.GetValue(again)!).Count;
            held.ForEach(h => h.Dispose());
        }
        var seen = string.Join("\n", reasons.Order());
        foreach (string part in new[] { "<include>", "names the path", "[CallerFilePath]", "takes [CallerFilePath]", "stack frames", "#line", "analyzer or source generator",
                                        "outside the checkout", "cannot tell", "CodePage", "TtPathMap=false", "outside the mapped" })
            Require(seen.Contains(part, StringComparison.Ordinal), $"no plan says '{part}':\n{seen}");
        Require(prefetched > 300, $"read ahead: {prefetched}");
        Console.WriteLine($"plans: 600 equal, {reasons.Count} different decisions, {prefetched} files read ahead");
    }

    private static List<(string Param, string Path)> Outputs(string dir, string zip)
    {
        using var z = ZipFile.OpenRead(zip);
        using var manifest = JsonDocument.Parse(z.GetEntry("manifest.json")!.Open());
        return manifest.RootElement.GetProperty("files").EnumerateObject()
                       .Select(m => m.Name.Split('-', 2))
                       .OrderBy(m => int.Parse(m[0], System.Globalization.CultureInfo.InvariantCulture))
                       .Select(m => (m[1], Path.Combine(dir, m[0], m[1] + ".out")))
                       .ToList();
    }

    private static List<byte[]?>? Managed(byte[] data, string key, IReadOnlyList<(string, string)> outputs)
    {
        try { return Entry.Read(new MemoryStream(data), key, outputs); }
        catch (Exception e) when (e is InvalidDataException or IOException or JsonException or KeyNotFoundException or InvalidOperationException)
        {
            return null;
        }
    }

    // native accepts => managed accepts, with the same bytes.  true: native accepted it
    private static bool Judge(Native native, byte[] data, string key, string dir, List<(string Param, string Path)> outputs, string what)
    {
        if (Directory.Exists(dir))
            Directory.Delete(dir, true);
        string kept = dir + ".kept.zip";
        File.Delete(kept);
        int status = native.Restore(key, outputs, kept, data);
        if (status != Native.Ok)
        {
            Require(!File.Exists(kept), $"{what}: refused, but kept");
            Require(!Directory.Exists(dir), $"{what}: refused, but something was written");
            return false;
        }
        var files = Managed(data, key, outputs);
        Require(files is not null, $"{what}: native accepts what Entry.Read does not");
        for (int i = 0; i < outputs.Count; i++)
        {
            string path = outputs[i].Path;
            Require(files![i] is null ? !File.Exists(path) : File.ReadAllBytes(path).SequenceEqual(files[i]!), $"{what}: output {i}");
        }
        Require(File.ReadAllBytes(kept).SequenceEqual(data), $"{what}: another copy kept");
        return true;
    }

    // the local hit: the library reads the file itself, with the verdicts it gives for the same bytes, and no copy of them here
    private static void Local(Native native, string dir, string key, List<(string Param, string Path)> outputs, string entry, byte[] data)
    {
        if (Directory.Exists(dir))
            Directory.Delete(dir, true);
        File.Delete(entry);
        Require(native.Restore(key, outputs, entry) == Native.Absent, "no entry");
        Require(native.Restore(key, outputs, Path.Combine(entry, "below")) == Native.Absent, "no folder");
        var old = new DateTime(2001, 1, 1, 0, 0, 0, DateTimeKind.Utc);
        void Put(byte[] bytes)
        {
            File.WriteAllBytes(entry, bytes);
            File.SetLastWriteTimeUtc(entry, old);
        }
        Put(data[..(data.Length / 2)]);
        int cut = native.Restore(key, outputs, entry);
        Require(cut != Native.Ok && cut != Native.Absent && !Directory.Exists(dir), $"a cut entry: {cut}");
        Require(File.GetLastWriteTimeUtc(entry) > old, "a refused entry that was read counts as used");
        Require(native.Restore(key, outputs, entry, Array.Empty<byte>()) is not (Native.Ok or Native.Absent), "an empty download is not the local entry");

        Put(data);
        using (new FileStream(entry, FileMode.Open, FileAccess.Write, FileShare.None))
            Require(native.Restore(key, outputs, entry) is not (Native.Ok or Native.Absent) && !Directory.Exists(dir), "an entry held for writing");
        Put(data);
        long before = GC.GetAllocatedBytesForCurrentThread();
        int status = native.Restore(key, outputs, entry);
        long allocated = GC.GetAllocatedBytesForCurrentThread() - before;
        Require(status == Native.Ok, $"a good local entry: {status}");
        Require(allocated < 16 * 1024, $"managed allocation of a local hit: {allocated} of an entry of {data.Length}");
        Require(File.GetLastWriteTimeUtc(entry) > old, "a hit counts as used");
        var files = Managed(data, key, outputs)!;
        for (int i = 0; i < outputs.Count; i++)
        {
            string path = outputs[i].Path;
            Require(files[i] is null ? !File.Exists(path) : File.ReadAllBytes(path).SequenceEqual(files[i]!), $"local: output {i}");
        }
        Console.WriteLine($"local: absent, refused and restored as managed, {allocated} bytes allocated for an entry of {data.Length}");
    }

    private static void Entries(Native native, string work, List<string> flushed)
    {
        Directory.CreateDirectory(work);
        // the other writer: Entry.Write, with a compressible, an incompressible, an empty and an absent output
        string made = Path.Combine(work, "made");
        Directory.CreateDirectory(made);
        var noise = new byte[200_000];
        new Random(1).NextBytes(noise);
        File.WriteAllBytes(Path.Combine(made, "a.dll"), noise);
        File.WriteAllText(Path.Combine(made, "a.xml"), new string('a', 100_000));
        File.WriteAllText(Path.Combine(made, "a.pdb"), "");
        var written = new List<(string, string)>
        {
            ("OutputAssembly", Path.Combine(made, "a.dll")), ("DocumentationFile", Path.Combine(made, "a.xml")),
            ("PdbFile", Path.Combine(made, "a.pdb")), ("OutputRefAssembly", Path.Combine(made, "absent.dll")),
        };
        string key = new('c', 64), zip = Path.Combine(work, key + ".zip");
        using (var s = File.Create(zip))
            Entry.Write(s, key, written, new HashSet<string>());

        foreach (string entry in flushed.Append(zip))
        {
            string name = Path.GetFileNameWithoutExtension(entry), dir = Path.Combine(work, "out");
            byte[] data = File.ReadAllBytes(entry);
            var outputs = Outputs(dir, entry);
            Require(Judge(native, data, name, dir, outputs, $"{name[..8]} as written"), $"{name[..8]}: native refuses a good entry");
            Require(!Judge(native, data, new string('0', 64), dir, outputs, "another key"), "another key accepted");
            Require(!Judge(native, data, name, dir, outputs.Take(outputs.Count - 1).ToList(), "fewer outputs"), "fewer outputs accepted");
            Local(native, dir, name, outputs, Path.Combine(work, "local.zip"), data);

            var random = new Random(7);
            int accepted = 0;
            for (int round = 0; round < 600; round++)
            {
                byte[] damaged = data.ToArray();
                if (round % 3 == 0)
                    damaged = damaged[..random.Next(damaged.Length)];
                else if (round % 3 == 1)
                    damaged[random.Next(damaged.Length)] ^= (byte)(1 + random.Next(255));
                else
                    damaged[damaged.Length - 1 - random.Next(Math.Min(400, damaged.Length))] ^= (byte)(1 + random.Next(255));   // the directory
                if (Judge(native, damaged, name, dir, outputs, $"damage {round}"))
                    accepted++;
            }
            Console.WriteLine($"entry {name[..8]}: good accepted, 600 damaged ({accepted} harmless and accepted by both)");
        }
    }
}
