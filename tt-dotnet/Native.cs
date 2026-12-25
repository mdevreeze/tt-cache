// The heavy work of the compile cache: in native code (native/) when its library is there and does it, else in the managed code
// here and in TtCompileCache.cs.  Both give the same keys and entries of one format, so runners with and without the library share them.
using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;

namespace TtCompileCache;

// The framed inputs of one or more SHA-256 digests as one program over one list of files, in the request format of ttdn_hash_batch
// (native/src/hash.rs).  Each file is read once, however many digests have it.  C# decides what is in it; Run only reads, frames
// and hashes
internal sealed class HashProgram
{
    private const byte FieldOp = 1, DigestOp = 2, HexOp = 3;
    private const int FileBytes = 8 + 8 + 32;

    private readonly List<(string Path, (long Length, long Ticks, byte[] Digest)? Known)> files = new();
    private readonly Dictionary<(string, byte[]?), int> ids = new();
    private readonly Dictionary<string, bool> exist = new(StringComparer.Ordinal);
    private readonly MemoryStream ops = new();
    private int streams;

    internal sealed class Result
    {
        public (long Length, long Ticks, byte[] Digest)[] Files = Array.Empty<(long, long, byte[])>();
        public byte[][] Streams = Array.Empty<byte[]>();
    }

    public int Stream() => streams++;

    // File.Exists, once per program: every digest sees the same files
    public bool Exists(string path)
    {
        if (!exist.TryGetValue(path, out bool there))
            exist[path] = there = System.IO.File.Exists(path);
        return there;
    }

    // `known` is a digest taken earlier in this build: used instead of reading if length and time are still the same
    public int File(string path, (long Length, long Ticks, byte[] Digest)? known = null)
    {
        if (!ids.TryGetValue((path, known?.Digest), out int id))
        {
            ids[(path, known?.Digest)] = id = files.Count;
            files.Add((path, known));
        }
        return id;
    }

    public string PathOf(int file) => files[file].Path;

    public void Field(int stream, string text)
    {
        byte[] bytes = Encoding.UTF8.GetBytes(text);
        Op(FieldOp, stream, bytes.Length);
        ops.Write(bytes);
    }

    // the 32 bytes of the file's digest
    public void Digest(int stream, int file) => Op(DigestOp, stream, file);

    // the digest as a field of upper-case hex digits
    public void Hex(int stream, int file) => Op(HexOp, stream, file);

    private void Op(byte kind, int stream, int value)
    {
        ops.WriteByte(kind);
        Int(ops, stream);
        Int(ops, value);
    }

    private static void Int(Stream to, int value) => to.Write(BitConverter.GetBytes(value));

    private static void Long(Stream to, long value) => to.Write(BitConverter.GetBytes(value));

    // `failed`: why native code did not do it (null = it did, or there is none).  The managed code then does the same work and
    // throws what there is to throw
    public Result Run(Native? native, out string? failed)
    {
        failed = null;
        if (native is not null)
        {
            var response = new byte[files.Count * FileBytes + streams * 32];
            int status = native.Hash(Request(), response);
            if (status == Native.Ok)
                return Parse(response);
            failed = $"hash status {status}";
        }
        return Managed();
    }

    internal byte[] Request()
    {
        var q = new MemoryStream();
        Int(q, Native.Abi);
        Int(q, files.Count);
        Int(q, streams);
        foreach (var (path, known) in files)
        {
            byte[] bytes = Encoding.UTF8.GetBytes(path);
            Int(q, bytes.Length);
            q.Write(bytes);
            q.WriteByte(known is null ? (byte)0 : (byte)1);
            if (known is { } k)
            {
                Long(q, k.Length);
                Long(q, k.Ticks);
                q.Write(k.Digest);
            }
        }
        ops.WriteTo(q);
        return q.ToArray();
    }

    private Result Parse(byte[] response)
    {
        var r = new Result { Files = new (long, long, byte[])[files.Count], Streams = new byte[streams][] };
        int at = 0;
        for (int i = 0; i < files.Count; i++, at += FileBytes)
            r.Files[i] = (BitConverter.ToInt64(response, at), BitConverter.ToInt64(response, at + 8), response[(at + 16)..(at + FileBytes)]);
        for (int i = 0; i < streams; i++, at += 32)
            r.Streams[i] = response[at..(at + 32)];
        return r;
    }

    // the ops in order, as (kind, stream, the field's bytes or null, the file)
    private IEnumerable<(byte Kind, int Stream, ArraySegment<byte> Field, int File)> Ops()
    {
        byte[] b = ops.GetBuffer();
        for (int at = 0; at < ops.Length;)
        {
            byte kind = b[at];
            int stream = BitConverter.ToInt32(b, at + 1), value = BitConverter.ToInt32(b, at + 5);
            at += 9;
            if (kind == FieldOp)
            {
                yield return (kind, stream, new ArraySegment<byte>(b, at, value), 0);
                at += value;
            }
            else
                yield return (kind, stream, default, value);
        }
    }

    private Result Managed()
    {
        var r = new Result { Files = new (long, long, byte[])[files.Count], Streams = new byte[streams][] };
        for (int i = 0; i < files.Count; i++)
        {
            var (path, known) = files[i];
            var info = new FileInfo(path);
            long length = info.Length, ticks = info.LastWriteTimeUtc.Ticks;
            byte[] digest;
            if (known is { } k && k.Length == length && k.Ticks == ticks)
                digest = k.Digest;
            else
                using (var f = System.IO.File.OpenRead(path))
                    digest = SHA256.HashData(f);
            r.Files[i] = (length, ticks, digest);
        }
        var hashes = Enumerable.Range(0, streams).Select(_ => IncrementalHash.CreateHash(HashAlgorithmName.SHA256)).ToArray();
        void Framed(IncrementalHash h, ReadOnlySpan<byte> bytes)
        {
            h.AppendData(BitConverter.GetBytes(bytes.Length));
            h.AppendData(bytes);
        }
        foreach (var op in Ops())
        {
            var h = hashes[op.Stream];
            if (op.Kind == FieldOp)
                Framed(h, op.Field);
            else if (op.Kind == DigestOp)
                h.AppendData(r.Files[op.File].Digest);
            else
                Framed(h, Encoding.UTF8.GetBytes(Convert.ToHexString(r.Files[op.File].Digest)));
        }
        for (int i = 0; i < streams; i++)
            using (hashes[i])
                r.Streams[i] = hashes[i].GetHashAndReset();
        return r;
    }

    // one stream for TT_CACHE_DNCACHE_DEBUG: a line per field, a `sha256` line per file digest
    public string Text(int stream, Result r)
    {
        var text = new StringBuilder();
        foreach (var op in Ops().Where(o => o.Stream == stream))
            if (op.Kind == FieldOp)
                text.Append(Encoding.UTF8.GetString(op.Field)).Append('\n');
            else
                text.Append(CultureInfo.InvariantCulture, $"  sha256 {Convert.ToHexString(r.Files[op.File].Digest)}\n");
        return text.ToString();
    }
}

// what the library found in a file that PathPlan asked about (native/src/scan.rs).  Only for a file it did read: PathPlan has
// the managed code for each of these answers and uses it for every other file
internal sealed class FileScan
{
    // asked
    public const byte Source = 1, Config = 2, Assembly = 4, WithDigest = 8;
    // found
    private const int Scanned = 1, IncludeFlag = 2, Utf8Flag = 4, FolderFlag = 8, UnescapedFlag = 16, RewriteFlag = 32, MarkerFlags = 64 | 128 | 256;
    private const int Record = 4 + 8 + 8 + 32 + 4;
    private const int NameBytes = 1 << 16;                     // for directive names: a file whose names do not fit is not read here

    private readonly int flags;
    private readonly byte[] words;
    public byte Asked { get; private set; }
    public long Length { get; private set; }
    public long Ticks { get; private set; }
    public byte[] Digest { get; private set; } = Array.Empty<byte>();
    public List<string?> Named { get; } = new();                // PathPlan.Named
    public bool Include => (flags & IncludeFlag) != 0;          // PathPlan.Include
    public bool Utf8 => (flags & Utf8Flag) != 0;
    public bool NamesFolder => (flags & FolderFlag) != 0;
    public bool NamesFolderUnescaped => (flags & UnescapedFlag) != 0;       // with every backslash removed
    public bool Rewrite => (flags & RewriteFlag) != 0;          // PathPlan.Identifiers may find what the text does not have
    public bool Marked => (flags & MarkerFlags) != 0;           // an assembly that PathPlan.Read has to parse
    public bool Has(int word) => (words[word / 8] & (1 << (word % 8))) != 0;

    private FileScan(int flags, byte[] words) => (this.flags, this.words) = (flags, words);

    internal static int ResponseBytes(int files, int wordCount) => files * (Record + (wordCount + 7) / 8 + 32) + NameBytes;

    // null for a file that the library left alone
    internal static FileScan?[] Parse(byte[] response, IReadOnlyList<(string Path, byte Asked)> files, int wordCount)
    {
        var found = new FileScan?[files.Count];
        int size = Record + (wordCount + 7) / 8, names = files.Count * size;
        for (int i = 0, at = 0; i < files.Count; i++, at += size)
        {
            int flags = BitConverter.ToInt32(response, at), length = BitConverter.ToInt32(response, at + 52);
            if ((flags & Scanned) == 0)
                continue;
            var f = found[i] = new FileScan(flags, response[(at + Record)..(at + size)])
            {
                Asked = files[i].Asked,
                Length = BitConverter.ToInt64(response, at + 4),
                Ticks = BitConverter.ToInt64(response, at + 12),
                Digest = response[(at + 20)..(at + 52)],
            };
            for (int end = names + length; names < end;)
            {
                int n = BitConverter.ToInt32(response, names);
                names += 4;
                f.Named.Add(n < 0 ? null : Encoding.UTF8.GetString(response, names, n));
                names += Math.Max(n, 0);
            }
        }
        return found;
    }
}

// the native library (native/src/lib.rs), ABI version 4.  It keeps nothing between calls.  Loaded once per path and build and
// unloaded with it (BuildState): an MSBuild process that is reused does not keep the libraries of earlier runs
internal sealed class Native : IDisposable
{
    public const int Abi = 4;
    public const int Ok = 0;
    public const int Gone = -1;                          // disposed: not a status of the library
    public const int Absent = 6;                         // Restore: there is no local entry

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate uint AbiVersion();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int HashBatch(byte[] request, nuint requestLength, byte[] response, nuint responseLength);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int RestoreEntry(byte[] request, nuint requestLength, byte[] entry, nuint entryLength);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int ScanBatch(byte[] request, nuint requestLength, byte[] response, nuint responseLength);

    // the loaded library.  Every call holds a reference, so a Dispose during one unloads only after it has returned
    private sealed class Handle : SafeHandle
    {
        public Handle(IntPtr library) : base(IntPtr.Zero, ownsHandle: true) => SetHandle(library);
        public override bool IsInvalid => handle == IntPtr.Zero;

        protected override bool ReleaseHandle()
        {
            NativeLibrary.Free(handle);
            return true;
        }
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int Request(byte[] request, nuint requestLength);       // ttdn_restore_file, ttdn_snapshot, ttdn_write_entry

    private readonly Handle library;
    private readonly HashBatch hash;
    private readonly RestoreEntry restore;
    private readonly Request restoreFile, snapshot, writeEntry;
    private readonly ScanBatch scan;

    private Native(Handle library, HashBatch hash, RestoreEntry restore, Request restoreFile, Request snapshot, Request writeEntry, ScanBatch scan) =>
        (this.library, this.hash, this.restore, this.restoreFile, this.snapshot, this.writeEntry, this.scan) =
            (library, hash, restore, restoreFile, snapshot, writeEntry, scan);

    // throws if this is not a library of this ABI, and then nothing stays loaded
    public static Native Load(string path)
    {
        var library = new Handle(NativeLibrary.Load(path));
        try
        {
            T Function<T>(string name) where T : Delegate =>
                Marshal.GetDelegateForFunctionPointer<T>(NativeLibrary.GetExport(library.DangerousGetHandle(), name));
            uint abi = Function<AbiVersion>("ttdn_abi_version")();
            if (abi != Abi)
                throw new NotSupportedException($"ABI {abi}, not {Abi}");
            return new Native(library, Function<HashBatch>("ttdn_hash_batch"), Function<RestoreEntry>("ttdn_restore_entry"),
                              Function<Request>("ttdn_restore_file"), Function<Request>("ttdn_snapshot"), Function<Request>("ttdn_write_entry"),
                              Function<ScanBatch>("ttdn_scan"));
        }
        catch
        {
            library.Dispose();
            throw;
        }
    }

    public void Dispose() => library.Dispose();

    private int Held(Func<int> call)
    {
        bool held = false;
        try
        {
            library.DangerousAddRef(ref held);
            return call();
        }
        catch (ObjectDisposedException)
        {
            return Gone;
        }
        finally
        {
            if (held)
                library.DangerousRelease();
        }
    }

    public int Hash(byte[] request, byte[] response) => Held(() => hash(request, (nuint)request.Length, response, (nuint)response.Length));

    // one FileScan per file, in order.  Ok, or nothing was found
    public int Scan(IReadOnlyList<string> folders, IReadOnlyList<string> words, IReadOnlyList<(string Path, byte Asked)> files, out FileScan?[] found)
    {
        var q = Start();
        foreach (var list in new[] { folders, words })
        {
            Int(q, list.Count);
            foreach (string x in list)
                Text(q, x);
        }
        Int(q, files.Count);
        foreach (var (path, asked) in files)
        {
            q.WriteByte(asked);
            Text(q, path);
        }
        byte[] request = q.ToArray(), response = new byte[FileScan.ResponseBytes(files.Count, words.Count)];
        int status = Held(() => scan(request, (nuint)request.Length, response, (nuint)response.Length));
        found = status == Ok ? FileScan.Parse(response, files, words.Count) : Array.Empty<FileScan?>();
        return status;
    }

    // Ok: every member of the entry was verified and the outputs are written.  The entry is the file <entry>, or else the
    // `downloaded` bytes, which are then also kept at <entry> if that works.  Absent: no file <entry>.  Anything else is for
    // Entry.Read to judge
    public int Restore(string key, IReadOnlyList<(string Param, string Path)> outputs, string entry, byte[]? downloaded = null)
    {
        var q = Start();
        Text(q, key);
        Text(q, Path.GetFullPath(entry));
        Int(q, outputs.Count);
        for (int i = 0; i < outputs.Count; i++)
        {
            Text(q, $"{i}-{outputs[i].Param}");
            Text(q, outputs[i].Path);
        }
        byte[] request = q.ToArray();
        return Held(() => downloaded is null ? restoreFile(request, (nuint)request.Length)
                                             : restore(request, (nuint)request.Length, downloaded, (nuint)downloaded.Length));
    }

    // Ok: <dir> holds a copy of every member that has a source, and manifest.json (Entry.Snapshot's work).  Else nothing is there
    public int Snapshot(string dir, string key, string node, bool spool, IReadOnlyList<(string Member, string? Source)> members)
    {
        var q = Start();
        Text(q, dir);
        Text(q, key);
        Text(q, node);
        q.WriteByte(spool ? (byte)1 : (byte)0);
        return Send(snapshot, q, members);
    }

    // Ok: the entry of these members is at <destination> (Entry.Write's work).  Else what was there before still is
    public int WriteEntry(string destination, string key, IReadOnlyList<(string Member, string? Source)> members)
    {
        var q = Start();
        Int(q, 0b110_110_110);                  // the mode of a file that a FileStream creates (the umask applies)
        Text(q, destination);
        Text(q, key);
        return Send(writeEntry, q, members);
    }

    private int Send(Request function, MemoryStream q, IReadOnlyList<(string Member, string? Source)> members)
    {
        Int(q, members.Count);
        foreach (var (member, source) in members)
        {
            Text(q, member);
            Text(q, source ?? "");
            Text(q, source is null ? "" : Path.GetFileName(source));
        }
        byte[] request = q.ToArray();
        return Held(() => function(request, (nuint)request.Length));
    }

    private static MemoryStream Start()
    {
        var q = new MemoryStream();
        Int(q, Abi);
        return q;
    }

    private static void Int(Stream to, int value) => to.Write(BitConverter.GetBytes(value));

    private static void Text(Stream to, string text)
    {
        byte[] bytes = Encoding.UTF8.GetBytes(text);
        Int(to, bytes.Length);
        to.Write(bytes);
    }
}

// One instance per graph plugin or MSBuild worker. A batch becomes visible only after its
// writer closes it. Concurrent misses can hash twice, but never consume a partial record.
internal sealed class BuildDigests
{
    private readonly Dictionary<(string Path, long Length, long Ticks), byte[]> known = new();
    private readonly HashSet<string> loaded = new(StringComparer.Ordinal);

    public (long Length, long Ticks, byte[] Digest)? Find(string directory, string path, ref bool refreshed)
    {
        var info = new FileInfo(path);
        var key = (path, info.Length, info.LastWriteTimeUtc.Ticks);
        lock (known)
        {
            if (!known.ContainsKey(key) && !refreshed && directory.Length > 0)
            {
                refreshed = true;
                try
                {
                    foreach (string file in Directory.EnumerateFiles(directory, "*.tsv"))
                    {
                        if (!loaded.Add(file)) continue;
                        foreach (string line in File.ReadLines(file))
                        {
                            var fields = line.Split('\t');
                            if (fields.Length != 4 || fields[0].Length != 64 || !long.TryParse(fields[1], out long length)
                                || !long.TryParse(fields[2], out long ticks)) continue;
                            try { known.TryAdd((fields[3], length, ticks), Convert.FromHexString(fields[0])); }
                            catch (FormatException) { }
                        }
                    }
                }
                catch (Exception e) when (e is IOException or UnauthorizedAccessException) { }
            }
            return known.TryGetValue(key, out var digest) ? (key.Length, key.Ticks, digest) : null;
        }
    }

    public void Publish(string directory, HashProgram program, HashProgram.Result result, IEnumerable<int> files)
    {
        var batch = new StringBuilder();
        lock (known)
        {
            foreach (int id in files)
            {
                var (length, ticks, digest) = result.Files[id];
                string path = program.PathOf(id);
                if (!known.TryAdd((path, length, ticks), digest) || directory.Length == 0
                    || path.Contains('\t') || path.Contains('\n') || path.Contains('\r')) continue;
                batch.Append($"{Convert.ToHexString(digest)}\t{length}\t{ticks}\t{path}\n");
            }
            if (batch.Length == 0) return;
            try
            {
                Directory.CreateDirectory(directory);
                string file = Path.Combine(directory, $"{Guid.NewGuid():N}.tsv");
                File.WriteAllText(file + ".tmp", batch.ToString());
                File.Move(file + ".tmp", file);
                loaded.Add(file);
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException) { }
        }
    }
}
