// tt-cache per-project CoreCompile cache: the MSBuild tasks, loaded by the .targets files that `tt-gen/dncache.py prepare` writes for the
// SDK in use (it lists every parameter the SDK's CoreCompile passes to Csc).  Compiled by dncache.py, with Native.cs, with the SDK's
// own csc against the SDK's reference pack + MSBuild's assemblies: no packages, no restore.
//
// Here: MSBuild's items and state, and every decision.  Reading and hashing files for keys and fingerprints (HashProgram), reading
// and searching the files that PathPlan decides on (FileScan), verifying and writing a hit's outputs, and copying and packing a
// compile's outputs are done by the library in native/ when `prepare` has one, else in managed code
//
//   Restore (inside tt-cache's copy of the SDK's CoreCompile, right before Csc, with exactly the values Csc gets)
//            key = sha256 over EVERY Csc parameter (strings), the content and metadata of every item parameter (sources, references incl. referenced projects' ref assemblies, analyzers/generators + every dll next to them,
//            additional files, resources, editorconfigs ...), the content of any other parameter that names a file, the imports
//            (incl. both NuGet-generated .props and .targets), the SDK / MSBuild / runtime identity and this assembly's MVID.
//            Paths are absolute, unless PathPlan finds that this project's outputs cannot depend on where the checkout is: then Csc gets
//            a PathMap and the key has placeholders, so a checkout at another path gets the same key.  A hit writes the compiler's
//            outputs (dll, ref dll, pdb, xml doc) with fresh timestamps and Csc is not run; every later step and target (copy-local,
//            weavers, ...) runs exactly as after a compile.
//   Save     (in the same CoreCompile right after Csc SUCCEEDED, before any other step or AfterTargets) snapshots the
//            compiler's outputs (a copy of each in <State>/pending/<key>/) for later publication;
//            `dncache.py flush` turns the snapshots into local entries after the build, in parallel, off MSBuild's critical path.
//   Protect  (local runs only, before anything above) fails the build when Csc would write a git-tracked file.
//   Digests of files outside the repo (SDK packs, packages, analyzers) are memoised across processes in this build (DigestDir).
//   Nothing is remembered from one build to the next: developer mode runs in MSBuild processes that outlive the build (node reuse, the
//   MSBuild server) and that serve plain builds and other checkouts too.  Everything a task remembers is in BuildState; no mutable statics.
//
// Fail-soft: any problem -> a normal compile.  The remote is read with a read-only SAS or S3 key from a file (never from the environment), with
// short timeouts and the job's circuit breaker (lib.sh's remote-down marker).  Events (hits, misses, compiles, reasons) are appended
// to <State>/events/<pid>.log for the tt-cache summary.
using System;
using System.Collections;
using System.Collections.Generic;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Reflection;
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using Microsoft.Build.Framework;
using BuildTask = Microsoft.Build.Utilities.Task;

namespace TtCompileCache;

internal static class Shared
{
    public const long MaxEntryBytes = 512L * 1024 * 1024;
    private static readonly object EventLock = new();

    public static void Event(string state, string node, string status, string detail = "")
    {
        if (string.IsNullOrEmpty(state))
            return;
        try
        {
            string dir = Path.Combine(state, "events");
            Directory.CreateDirectory(dir);
            string line = $"{node}\t{status}\t{detail.Replace('\t', ' ').Replace('\n', ' ')}\n";
            lock (EventLock)
                File.AppendAllText(Path.Combine(dir, $"{Environment.ProcessId}.log"), line);
        }
        catch (Exception)
        {
        }
    }

    // one entry per output path (the pdb can be named twice: PdbFile and _DebugSymbolsIntermediatePath)
    public static List<(string Param, string Path)> OutputList(ITaskItem[] outputs, string projectDirectory)
    {
        var seen = new HashSet<string>(StringComparer.Ordinal);
        var list = new List<(string, string)>();
        foreach (var o in outputs)
        {
            if (string.IsNullOrWhiteSpace(o.ItemSpec))
                continue;
            string p = Path.GetFullPath(o.ItemSpec, projectDirectory);
            if (seen.Add(p))
                list.Add((o.GetMetadata("TtParam"), p));
        }
        return list;
    }

    public static string EntryPath(string local, string key) => Path.Combine(local, key[..2], key + ".zip");

    public static void AtomicWrite(string path, Action<Stream> write)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        string tmp = $"{path}.{Environment.ProcessId}.{Guid.NewGuid():N}.tmp";
        try
        {
            using (var s = new FileStream(tmp, FileMode.CreateNew, FileAccess.Write))
                write(s);
            File.Move(tmp, path, overwrite: true);
        }
        finally
        {
            try { File.Delete(tmp); } catch (Exception) { }
        }
    }
}

// what the tasks remember during ONE build in one MSBuild process.  MSBuild owns its lifetime: registered for the build, disposed at its
// end (also after a failed one), so the next build in a reused process starts with nothing: no digest of a file that changed without
// changing size or time, no list of tracked files, SAS or tripped breaker of another run or checkout
internal sealed class BuildState : IDisposable
{
    private static readonly object Gate = new();

    public readonly BuildDigests Digests = new();
    public HttpClient? Http;
    public string? Sas;
    public bool RemoteDown;
    public readonly Dictionary<string, Dictionary<string, (long, long, byte[])>> Late = new();     // per node: path -> length, time, digest
    public readonly Dictionary<string, Native?> Libraries = new(StringComparer.Ordinal);      // null = did not load
    public readonly Dictionary<string, HashSet<string>> UserFiles = new();
    public readonly Dictionary<string, HashSet<string>> Tracked = new();
    public readonly Dictionary<string, Dictionary<string, (long, DateTime)>> Earlier = new();
    public readonly Dictionary<(string, long, long), PathPlan.About> Assemblies = new();
    public readonly Dictionary<string, PathPlan> Plans = new();     // per node, from the lookup to Save

    public static BuildState Of(IBuildEngine engine)
    {
        var e = (IBuildEngine4)engine;
        lock (Gate)                                         // a build can run several tasks at once in one process
        {
            if (e.GetRegisteredTaskObject(typeof(BuildState), RegisteredTaskObjectLifetime.Build) is BuildState known)
                return known;
            var s = new BuildState();
            e.RegisterTaskObject(typeof(BuildState), s, RegisteredTaskObjectLifetime.Build, allowEarlyCollection: false);
            return s;
        }
    }

    // the native library `prepare` verified, or null: then the managed code does the work
    public Native? Library(string path, string state, Microsoft.Build.Utilities.TaskLoggingHelper log)
    {
        if (string.IsNullOrEmpty(path))
            return null;
        lock (Libraries)
        {
            if (!Libraries.TryGetValue(path, out var native))
            {
                try
                {
                    native = Native.Load(path);
                    log.LogMessage(MessageImportance.Normal, "tt-cache compile cache: native code loaded");
                }
                catch (Exception e)
                {
                    Shared.Event(state, "native", "native-error", $"cannot load: {e.GetType().Name}");
                    log.LogMessage(MessageImportance.Normal, $"tt-cache compile cache: native code not loaded ({e.GetType().Name}: {e.Message})");
                }
                Libraries[path] = native;
            }
            return native;
        }
    }

    public void Dispose()
    {
        Http?.Dispose();
        lock (Libraries)
            foreach (var native in Libraries.Values)
                native?.Dispose();                      // unloaded here, or when the last call still in it returns
    }
}

// entry = zip: manifest.json {key, files: {member: sha256|null}, names: {member: file name}} + one member per present output, named
// `<i>-<Csc parameter>`; `names` holds each output's real file name, which the upload's secret scan judges it by
internal static class Entry
{
    // the members of the entry of these outputs, each with the file that holds it now (null: the compiler did not write it)
    public static List<(string Member, string? Source)> Members(IReadOnlyList<(string Param, string Path)> outputs, HashSet<string> stale) =>
        outputs.Select((o, i) => ($"{i}-{o.Param}", File.Exists(o.Path) && !stale.Contains(o.Path) ? o.Path : null)).ToList();

    // <dir>: one file per present member, named like it, and manifest.json ({key, node, spool, files: {member: true|null}, names}) last,
    // by rename of the whole directory: a pending dir without it is incomplete and ignored
    public static void Snapshot(string dir, string key, string node, bool spool, IReadOnlyList<(string Member, string? Source)> members)
    {
        string tmp = $"{dir}.{Environment.ProcessId}.{Guid.NewGuid():N}.tmp";
        Directory.CreateDirectory(tmp);
        try
        {
            var files = new SortedDictionary<string, bool?>(StringComparer.Ordinal);
            var names = new SortedDictionary<string, string>(StringComparer.Ordinal);
            foreach (var (member, source) in members)
            {
                if (source is null)
                {
                    files[member] = null;
                    continue;
                }
                File.Copy(source, Path.Combine(tmp, member));
                files[member] = true;
                names[member] = Path.GetFileName(source);
            }
            File.WriteAllText(Path.Combine(tmp, "manifest.json"),
                JsonSerializer.Serialize(new Dictionary<string, object> { ["key"] = key, ["node"] = node, ["spool"] = spool, ["files"] = files, ["names"] = names }));
            try { Directory.Move(tmp, dir); tmp = ""; } catch (IOException) when (Directory.Exists(dir)) { }
        }
        finally
        {
            if (tmp != "")
                try { Directory.Delete(tmp, true); } catch (Exception) { }
        }
    }

    public static void Write(Stream stream, string key, IReadOnlyList<(string Param, string Path)> outputs, HashSet<string> stale)
    {
        var files = new SortedDictionary<string, string?>(StringComparer.Ordinal);
        var names = new SortedDictionary<string, string>(StringComparer.Ordinal);
        using var zip = new ZipArchive(stream, ZipArchiveMode.Create);
        for (int i = 0; i < outputs.Count; i++)
        {
            var (param, path) = outputs[i];
            param = $"{i}-{param}";
            if (!File.Exists(path) || stale.Contains(path))
            {
                files[param] = null;
                continue;
            }
            byte[] bytes = File.ReadAllBytes(path);
            files[param] = Convert.ToHexString(SHA256.HashData(bytes)).ToLowerInvariant();
            names[param] = Path.GetFileName(path);
            using var e = zip.CreateEntry(param, CompressionLevel.Fastest).Open();
            e.Write(bytes);
        }
        using var m = zip.CreateEntry("manifest.json").Open();
        JsonSerializer.Serialize(m, new Dictionary<string, object> { ["key"] = key, ["files"] = files, ["names"] = names });
    }

    // every member verified before anything is written; null = invalid
    public static List<byte[]?>? Read(Stream stream, string key, IReadOnlyList<(string Param, string Path)> outputs)
    {
        using var zip = new ZipArchive(stream, ZipArchiveMode.Read);
        var me = zip.GetEntry("manifest.json");
        if (me is null)
            return null;
        using var doc = JsonDocument.Parse(ReadAll(me));
        if (doc.RootElement.GetProperty("key").GetString() != key)
            return null;
        var files = doc.RootElement.GetProperty("files");
        var result = new List<byte[]?>();
        int count = 0;
        foreach (var _ in files.EnumerateObject())
            count++;
        if (count != outputs.Count)
            return null;
        for (int i = 0; i < outputs.Count; i++)
        {
            string param = $"{i}-{outputs[i].Param}";
            if (!files.TryGetProperty(param, out var want))
                return null;
            if (want.ValueKind == JsonValueKind.Null)
            {
                result.Add(null);
                continue;
            }
            var ze = zip.GetEntry(param);
            if (ze is null)
                return null;
            byte[] bytes = ReadAll(ze);
            if (Convert.ToHexString(SHA256.HashData(bytes)).ToLowerInvariant() != want.GetString())
                return null;
            result.Add(bytes);
        }
        return result;
    }

    private static byte[] ReadAll(ZipArchiveEntry e)
    {
        if (e.Length > Shared.MaxEntryBytes)
            throw new InvalidDataException("entry too large");
        using var s = e.Open();
        using var b = new MemoryStream();
        s.CopyTo(b);
        return b.ToArray();
    }
}

// a belt-and-braces check that Csc ran with the values the key was computed from.  Restore runs inside tt-cache's CoreCompile right before
// Csc (after every BeforeTargets="CoreCompile" target and CoreCompile's own property/item steps), so nothing can change them in
// between; the fingerprint is one short digest per Csc parameter over its value, the files it names and, for item parameters, every
// item with its metadata and content.  Restore records it; Save (right after Csc) stores nothing if it differs.
internal sealed class Late
{
    private readonly SortedDictionary<string, int> streams = new(StringComparer.Ordinal);       // per parameter
    private readonly HashSet<int> files = new();
    private Dictionary<string, (long, long, byte[])> memo = new();

    // adds the fingerprint to a program.  BuildState.Late: file digests of the current lookup, per node: the check right after
    // reads a file again only if its length or time changed (dropped by Save).  `outside`: the digest that the lookup's key uses for a
    // file outside the repo, if this build has it (Restore.Known), so that a project does not hash every reference pack again
    public static Late Add(HashProgram program, BuildState state, string node, string projectDirectory, ITaskItem[] args, ITaskItem[] items,
                           Func<string, (long, long, byte[])?>? outside = null)
    {
        var late = new Late();
        lock (state.Late)
        {
            if (!state.Late.TryGetValue(node, out var memo))
                state.Late[node] = memo = new(StringComparer.Ordinal);
            late.memo = memo;
        }
        int H(string param)
        {
            if (!late.streams.TryGetValue(param, out int h))
                late.streams[param] = h = program.Stream();
            return h;
        }
        void AddFile(int h, string path)
        {
            (long, long, byte[])? known = null;
            lock (late.memo)
                if (late.memo.TryGetValue(path, out var k))
                    known = k;
            known ??= outside?.Invoke(path);
            int file = program.File(path, known);
            late.files.Add(file);
            program.Field(h, path);
            program.Hex(h, file);
        }
        foreach (var a in args)
        {
            int h = H(a.ItemSpec);
            string value = a.GetMetadata("Value");
            program.Field(h, value);
            if (a.GetMetadata("TtOutput") == "true")
                continue;
            foreach (var piece in value.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
            {
                string p;
                try { p = Path.GetFullPath(piece, projectDirectory); } catch (Exception) { continue; }
                if (program.Exists(p))
                    AddFile(h, p);
            }
        }
        foreach (var it in items)
        {
            string param = it.GetMetadata("TtParam");
            int h = H("@" + param);
            program.Field(h, it.ItemSpec);
            var md = it.CloneCustomMetadata();
            foreach (var k in md.Keys.Cast<object>().Select(k => (string)k).Where(k => k is not "TtParam")
                                .OrderBy(k => k, StringComparer.Ordinal))
            {
                program.Field(h, k);
                program.Field(h, (string?)md[k] ?? "");
            }
            string p = Path.GetFullPath(it.ItemSpec, projectDirectory);
            if (program.Exists(p))
                AddFile(h, p);
            else
                program.Field(h, "absent");
        }
        return late;
    }

    // the fingerprint from the program's result; its digests are remembered for Save
    public string Finish(HashProgram program, HashProgram.Result result)
    {
        lock (memo)
            foreach (int file in files)
                memo[program.PathOf(file)] = result.Files[file];
        var sb = new StringBuilder();
        foreach (var (param, h) in streams)
            sb.Append(param).Append('=').Append(Convert.ToHexString(result.Streams[h])[..16]).Append(';');
        return sb.ToString();
    }

    public static void Forget(BuildState state, string node)
    {
        lock (state.Late)
            state.Late.Remove(node);
    }

    // the parameters whose fingerprint differs ("" = none)
    public static string Changed(string before, string after)
    {
        Dictionary<string, string> Parse(string s) => s.Split(';', StringSplitOptions.RemoveEmptyEntries)
            .Select(x => x.Split('=', 2)).Where(x => x.Length == 2).GroupBy(x => x[0]).ToDictionary(g => g.Key, g => g.First()[1]);
        var a = Parse(before);
        var b = Parse(after);
        return string.Join(", ", a.Keys.Union(b.Keys).Where(k => !a.TryGetValue(k, out var x) || !b.TryGetValue(k, out var y) || x != y)
                                       .Select(k => k.TrimStart('@')).Distinct().OrderBy(k => k, StringComparer.Ordinal));
    }
}

// developer mode replaces an earlier build's compiler outputs.  Never the user's own files: git-tracked, or untracked and not ignored
// (`dncache.py prepare` lists them before the build: NUL-separated, relative to the repo root), and nothing behind a symlink
internal static class UserFiles
{
    // the first of `paths` (absolute, below root) that tt-cache must not replace, or null
    public static string? First(BuildState state, string listFile, string root, IEnumerable<string> paths)
    {
        HashSet<string>? mine;
        lock (state.UserFiles)
        {
            // an unreadable list throws: the project compiles uncached
            if (!state.UserFiles.TryGetValue(listFile, out mine))
                state.UserFiles[listFile] = mine = File.ReadAllText(listFile).Split('\0', StringSplitOptions.RemoveEmptyEntries)
                                             .Select(x => x.TrimEnd('/')).ToHashSet(StringComparer.Ordinal);
        }
        foreach (string path in paths)
        {
            // every parent too: git lists a submodule or a nested repository as one entry
            for (string? p = path; p is not null && p.Length > root.Length; p = Path.GetDirectoryName(p))
                if (mine.Contains(p[root.Length..]) || new FileInfo(p).LinkTarget is not null)
                    return path;
        }
        return null;
    }
}

// a local `tt-cache run` never lets the compiler write a git-tracked file: not on a hit, not on a miss, not with the cache off.  Runs right
// before Csc inside tt-cache's CoreCompile (so never for a project that is up to date), and before any other CoreCompile.  `Tracked` is the
// list `dncache.py prepare` took before the build: NUL-separated absolute paths, submodules included
public sealed class Protect : BuildTask
{
    [Required] public string ProjectDirectory { get; set; } = "";
    [Required] public string Tracked { get; set; } = "";
    [Required] public string Top { get; set; } = "";    // the git checkout the list is from, symlinks resolved
    public string Own { get; set; } = "";               // tt-cache's CoreCompile file: a project that uses it is checked in there, not here
    public ITaskItem[] Outputs { get; set; } = Array.Empty<ITaskItem>();

    public override bool Execute()
    {
        if (Own != "" && CompilerTask.CoreCompileFile(BuildEngine) == Own)
            return true;
        HashSet<string>? tracked;
        var lists = BuildState.Of(BuildEngine).Tracked;
        lock (lists)
        {
            if (!lists.TryGetValue(Tracked, out tracked))
                lists[Tracked] = tracked = File.ReadAllText(Tracked).Split('\0', StringSplitOptions.RemoveEmptyEntries).ToHashSet(StringComparer.Ordinal);
        }
        const string tell = "tt-cache cannot tell whether the compiler would overwrite a file git tracks";
        var writes = new List<(string What, bool Generated, string Path)>();
        var responses = new List<string>();
        string? assembly = null;
        foreach (var o in Outputs)
        {
            string param = o.GetMetadata("TtParam"), value = o.ItemSpec;
            if (param == "ErrorLog")                    // <file>[,version=...]
                value = value.Split(',', ';')[0];
            if (string.IsNullOrWhiteSpace(value))
                continue;
            if (param == "ResponseFiles")
            {
                responses.Add(value);
                continue;
            }
            string path = Path.GetFullPath(value.Trim(), ProjectDirectory);
            if (param == "OutputAssembly")
                assembly = path;
            writes.Add(($"Csc {param}", param == "GeneratedFilesOutputPath", path));
        }
        try
        {
            writes.AddRange(new ResponseFiles(ProjectDirectory, assembly).Writes(responses));
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or ArgumentException)
        {
            return Refuse($"{tell}: {e.Message} tt-cache did not compile this project.");
        }
        foreach (var (what, generated, path) in writes)
        {
            string? hit;
            try
            {
                string real = Real(path);
                hit = generated ? Generated(tracked, path, real) : tracked.Contains(path) ? path : tracked.Contains(real) ? real : null;
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException)
            {
                return Refuse($"{tell} ({what}, {path}): {e.Message} tt-cache did not compile this project.");
            }
            if (hit is not null)
                return Refuse($"tt-cache: the compiler would overwrite {hit}, which git tracks ({what}). tt-cache did not compile this project and left the file unchanged. "
                    + "Either write it to an ignored path, such as $(IntermediateOutputPath), or stop tracking it (git rm --cached, and ignore it). "
                    + "To update the committed file on purpose, run a plain `dotnet build` with the same configuration.");
        }
        return true;
    }

    private bool Refuse(string why)
    {
        // no format arguments: the text is logged as it is, braces in a path included
        Log.LogError(null, "TT1001", null, BuildEngine.ProjectFileOfTaskNode, 0, 0, 0, 0, why);
        return false;
    }

    private const int OutsideMax = 20_000;              // directory entries outside the checkout per generated-output path

    [DllImport("libc", EntryPoint = "access")]
    private static extern int Access([MarshalAs(UnmanagedType.LPUTF8Str)] string path, int mode);

    // Csc writes generated sources to <dir>/<generator assembly>/<generator type>/<file>: nothing higher up is its output.  Every one of
    // those parts can be a symlink left there earlier, so the links below <dir> are followed as well, also out of the checkout and back:
    // each real directory once per depth, which ends cycles, and outside the checkout at most OutsideMax entries.  `dncache.py guard`
    // does the same
    private string? Generated(HashSet<string> tracked, string path, string real)
    {
        string top = Path.TrimEndingDirectorySeparator(Top);
        if (Below(tracked, top, path, 0) is { } direct)
            return direct;
        var depths = new Dictionary<string, int>(StringComparer.Ordinal);
        var todo = new Stack<(string Dir, int Depth, bool Link)>();
        todo.Push((real, 0, true));
        int read = 0;
        while (todo.TryPop(out var t))
        {
            if (depths.TryGetValue(t.Dir, out int seen) && seen >= t.Depth)
                continue;
            depths[t.Dir] = t.Depth;
            if (t.Link && Below(tracked, top, t.Dir, t.Depth) is { } hit)
                return hit;
            bool outside = t.Dir != top && !t.Dir.StartsWith(top + "/", StringComparison.Ordinal);
            try
            {
                foreach (var e in new DirectoryInfo(t.Dir).EnumerateFileSystemInfos())
                {
                    if (outside && ++read > OutsideMax)
                        throw new IOException($"it leads to {t.Dir}, outside the checkout, and there are more than {OutsideMax} entries to check. "
                            + "Write the generated files to an ignored directory in the checkout, such as obj/.");
                    int depth = Math.Min(t.Depth + 1, 2);
                    if (e.LinkTarget is not null)
                    {
                        string to = Real(e.FullName);
                        if (t.Depth >= 2 && tracked.Contains(to))
                            return to;
                        todo.Push((to, depth, true));
                    }
                    else if (e is DirectoryInfo && e.Name != ".git")
                        todo.Push((e.FullName, depth, false));
                }
            }
            catch (DirectoryNotFoundException) { }                      // not there yet
            catch (IOException) when (!Directory.Exists(t.Dir)) { }     // a link to a file, or to itself
            catch (UnauthorizedAccessException) when (Access(t.Dir, 1) != 0) { }    // this user cannot enter it: nor can the compiler
        }
        return null;
    }

    // the first tracked file that is <assembly>/<type>/<file> or deeper, for a directory that is itself `depth` of those parts down
    private static string? Below(HashSet<string> tracked, string top, string dir, int depth)
    {
        string root = Path.TrimEndingDirectorySeparator(dir).TrimEnd('/') + "/";
        if (!root.StartsWith(top + "/", StringComparison.Ordinal) && !top.StartsWith(root, StringComparison.Ordinal))
            return null;                                                // every tracked file is in the checkout
        return tracked.Where(t => t.StartsWith(root, StringComparison.Ordinal) && t.AsSpan(root.Length).Count('/') + depth >= 2)
                      .OrderBy(t => t, StringComparer.Ordinal).FirstOrDefault();
    }

    // the path with every symlink on the way resolved; parts that do not exist stay as they are.  At most 40 links, as in the kernel:
    // a cycle cannot be opened, so it does not matter where it ends
    private static string Real(string path)
    {
        int links = 40;
        return Resolve(path, ref links);
    }

    private static string Resolve(string path, ref int links)
    {
        string cur = "/";
        foreach (string part in path.Split('/', StringSplitOptions.RemoveEmptyEntries))
        {
            cur = Path.Combine(cur, part);
            if (links > 0 && new FileInfo(cur).LinkTarget is { } target)          // null when it is no link or does not exist
            {
                links--;
                // not GetFullPath: `..` in a link's target is relative to where the links before it really lead
                string from = Path.GetDirectoryName(cur)!;
                cur = target.StartsWith('/') ? "/" : from;
                foreach (string p in target.Split('/', StringSplitOptions.RemoveEmptyEntries))
                    cur = p == "." ? cur : p == ".." ? Path.GetDirectoryName(cur) ?? "/" : Resolve(Path.Combine(cur, p), ref links);
            }
        }
        return cur;
    }
}

// the files that the options in response files, and in the ones nested in them (@file), make the C# or VB compiler write.  Options are
// applied after MSBuild's own and the last one wins; every one counts here, so an overridden one can refuse too.  All paths, nested
// response files too, are relative to the project directory.  A file that is not there is the compiler's to report (CS2011: it writes
// nothing).  `dncache.py guard` (response_writes) does the same
internal sealed class ResponseFiles
{
    private readonly string baseDir;
    private readonly List<string> assemblies = new();
    private readonly List<(string, bool, string)> writes = new();
    private readonly HashSet<string> done = new(StringComparer.Ordinal);
    private string? debug, docs;

    public ResponseFiles(string projectDirectory, string? assembly)
    {
        baseDir = projectDirectory;
        if (assembly is not null)
            assemblies.Add(assembly);
    }

    public List<(string What, bool Generated, string Path)> Writes(List<string> responses)
    {
        foreach (string r in responses)
            Read(r, new List<string>());
        foreach (var (what, ext) in new[] { (debug, ".pdb"), (docs, ".xml") })      // named after the assembly
            if (what is not null)
                writes.AddRange(assemblies.Select(p => (what, false, Path.ChangeExtension(p, ext))));
        return writes;
    }

    private void Read(string name, List<string> inside)
    {
        string path = Path.GetFullPath(name.TrimEnd(), baseDir);
        if (inside.Contains(path))
            throw new IOException($"the compiler response file {path} includes itself, through {inside[^1]}. Remove that @ line.");
        if (!done.Add(path))
            return;
        string text;
        try
        {
            using var r = new StreamReader(path, Encoding.UTF8, detectEncodingFromByteOrderMarks: true);
            text = r.ReadToEnd();
        }
        catch (Exception e) when (e is FileNotFoundException or DirectoryNotFoundException)
        {
            return;
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            throw new IOException($"the compiler response file {path} cannot be read ({e.Message.TrimEnd('.')}).");
        }
        inside.Add(path);
        using var lines = new StringReader(text);
        while (lines.ReadLine() is { } line)
            foreach (string arg in Args(line))
                if (arg[0] == '@')
                    Read(Unquote(arg[1..], $"an @file in {path}"), inside);
                else if (arg[0] is '/' or '-')
                    Option(arg, path);
        inside.RemoveAt(inside.Count - 1);
    }

    private void Option(string arg, string rsp)
    {
        int colon = arg.IndexOf(':');
        string name = (colon < 0 ? arg[1..] : arg[1..colon]).ToLowerInvariant(), value = colon < 0 ? "" : arg[(colon + 1)..];
        string what = $"/{name} in {rsp}";
        if (name.StartsWith("debug", StringComparison.Ordinal))
            debug = what;
        if (name is not ("out" or "pdb" or "doc" or "doc+" or "refout" or "errorlog" or "generatedfilesout" or "touchedfiles"))
            return;
        value = Unquote(value, what);
        if (name == "errorlog")                         // <file>[,version=...], quoted as a whole or not
            value = value.Split(',', ';').FirstOrDefault(v => v != "") ?? "";
        bool empty = string.IsNullOrWhiteSpace(value);
        if (name is "doc" or "doc+" && empty)
            docs = what;                                // VB: next to the assembly
        if (empty)
            return;
        string path = Path.TrimEndingDirectorySeparator(Path.GetFullPath(value, baseDir));
        // the compiler drops blanks at the end of a path, and dots at the end of some
        IEnumerable<string> paths = new[] { path, path.TrimEnd(), path.TrimEnd(' ', '.') }.Distinct().ToList();
        switch (name)
        {
            case "out":
                // VB adds the extension of the target
                paths = paths.Concat(paths.SelectMany(p => new[] { ".dll", ".exe", ".netmodule", ".winmdobj" }.Select(e => p + e))).ToList();
                assemblies.AddRange(paths);
                debug ??= what;
                break;
            case "pdb":
                paths = paths.Select(p => Path.ChangeExtension(p, ".pdb")).ToList();      // whatever extension it names
                break;
            case "touchedfiles":
                paths = paths.SelectMany(p => new[] { ".read", ".write", "/.read", "/.write" }.Select(e => p + e)).ToList();
                break;
        }
        writes.AddRange(paths.Select(p => (what, name == "generatedfilesout", p)));
    }

    // one line of a response file as the compiler splits it (Roslyn's SplitCommandLineIntoArguments): quotes group and stay in the
    // argument unless they surround all of it, \" is a literal quote, # starts a comment only where an argument could start
    private static IEnumerable<string> Args(string line)
    {
        int i = 0;
        while (true)
        {
            while (i < line.Length && char.IsWhiteSpace(line[i]))
                i++;
            if (i == line.Length || line[i] == '#')
                yield break;
            var arg = new StringBuilder();
            int quotes = 0;
            while (i < line.Length && (quotes % 2 != 0 || !char.IsWhiteSpace(line[i])))
            {
                char c = line[i];
                if (c == '\\')
                {
                    int from = i;
                    while (i < line.Length && line[i] == '\\')
                        i++;
                    arg.Append('\\', i - from);
                    if (i < line.Length && line[i] == '"')
                    {
                        if ((i - from) % 2 == 0)
                            quotes++;
                        arg.Append('"');
                        i++;
                    }
                    continue;
                }
                if (c == '"')
                    quotes++;
                if (c is not ((>= '\x01' and <= '\x1f') or '|'))        // the compiler drops these
                    arg.Append(c);
                i++;
            }
            string a = arg.ToString();
            if (quotes == 2 && a.Length > 1 && a[0] == '"' && a[^1] == '"')
                a = a[1..^1];
            if (a.Length > 0)
                yield return a;
        }
    }

    // a path in a response file without its quotes
    private static string Unquote(string s, string where) =>
        s.Contains("\\\"", StringComparison.Ordinal)     // the compiler's rules for these differ per option
            ? throw new IOException($"{where} has a backslash in front of a quote. Write that path without one.")
            : s.Replace("\"", "");
}

// the compiler outputs that were already there when the lookup missed.  One that Csc leaves untouched (a pdb from before DebugType
// changed to embedded, say) belongs to another compile and must not enter this one's cache entry
internal static class Earlier
{
    private static (long, DateTime) Identity(string path)
    {
        var i = new FileInfo(path);
        return i.Exists ? (i.Length, i.LastWriteTimeUtc) : default;
    }

    public static void Note(BuildState state, string node, List<string> present)
    {
        lock (state.Earlier)
            state.Earlier[node] = present.ToDictionary(p => p, Identity, StringComparer.Ordinal);
    }

    public static HashSet<string> Untouched(BuildState state, string node)
    {
        Dictionary<string, (long, DateTime)>? seen;
        lock (state.Earlier)
            state.Earlier.Remove(node, out seen);
        return (seen ?? new()).Where(e => Identity(e.Key) == e.Value).Select(e => e.Key).ToHashSet(StringComparer.Ordinal);
    }
}

// which implementation MSBuild runs for <Csc>.  A UsingTask anywhere in the project's imports can replace the SDK's task, under its
// short or qualified name, with or without Override; such a task can read or change anything, and nothing in the key would show it.
// Only MSBuild's task registry (after evaluation: conditions, properties and every import applied) knows, and it has no public API:
// it is read by reflection, and whatever cannot be read is "not verified", so the project compiles uncached with that reason.
internal static class CompilerTask
{
    private const BindingFlags Any = BindingFlags.Instance | BindingFlags.Public | BindingFlags.NonPublic;

    // null = every registration that can serve <Csc> is the SDK's own task; otherwise why the project is uncached
    public static string? Problem(object engine, string sdkTask)
    {
        try
        {
            if (string.IsNullOrEmpty(sdkTask))
                return "cannot verify the compiler task (no SDK task given)";
            object project = Get(Get(Get(engine, "_requestEntry"), "RequestConfiguration"), "Project");
            object registry = Get(project, "TaskRegistry");
            string want = Normal(sdkTask);
            bool own = false;
            // deliberately stricter than MSBuild's own choice (first registration, exact before partial name, Override last one wins):
            // any other registration that could be picked is enough
            foreach (string table in new[] { "_taskRegistrations", "_overriddenTasks" })
            {
                if (GetOrNull(registry, table) is not { } found)
                    continue;                       // created on the first registration
                foreach (DictionaryEntry e in (IDictionary)found)
                    foreach (object record in (IEnumerable)e.Value!)
                    {
                        string name = (string)Get(record, "RegisteredName");
                        if (!IsCsc(name))
                            continue;
                        string from = (string)Get(Get(record, "TaskFactoryAssemblyLoadInfo"), "AssemblyLocation");
                        string factory = GetOrNull(record, "TaskFactoryAttributeName") as string ?? "";
                        if (factory is not ("" or "AssemblyTaskFactory" or "TaskHostFactory") || Normal(from) != want)
                            return $"custom compiler task (UsingTask {name} from {from}): it can have inputs tt-cache does not track";
                        own = true;
                    }
            }
            return own ? null : "cannot verify the compiler task (the SDK's Csc is not registered)";
        }
        catch (Exception e)
        {
            return $"cannot verify the compiler task ({e.GetType().Name}: {e.Message})";
        }
    }

    // the file that declares the CoreCompile this project runs; "" when MSBuild does not tell
    public static string CoreCompileFile(object engine)
    {
        try
        {
            object project = Get(Get(Get(engine, "_requestEntry"), "RequestConfiguration"), "Project");
            foreach (object e in (IEnumerable)Get(project, "Targets"))
            {
                object target = e.GetType().Name.StartsWith("KeyValuePair") ? Get(e, "Value") : e;
                if (((string)Get(target, "Name")).Equals("CoreCompile", StringComparison.OrdinalIgnoreCase))
                    return (string)Get(target, "FullPath");
            }
        }
        catch (Exception)
        {
        }
        return "";
    }

    // MSBuild matches a task name against the end of a registered one, at a namespace or nested-type boundary, ignoring case
    private static bool IsCsc(string name) =>
        name.Split('.', '+', ',', ' ').Any(x => x.Equals("Csc", StringComparison.OrdinalIgnoreCase));

    private static string Normal(string path) => Path.GetFullPath(path.Replace('\\', '/'));

    private static object Get(object o, string member) =>
        GetOrNull(o, member) ?? throw new InvalidOperationException($"{o.GetType().Name}.{member} is null");

    private static object? GetOrNull(object o, string member)
    {
        for (Type? t = o.GetType(); t is not null; t = t.BaseType)
        {
            if (t.GetField(member, Any | BindingFlags.DeclaredOnly) is { } f)
                return f.GetValue(o);
            if (t.GetProperty(member, Any | BindingFlags.DeclaredOnly) is { } p)
                return p.GetValue(o);
        }
        throw new MissingMemberException(o.GetType().Name, member);
    }
}

// Where the checkout, the NuGet folder and the .NET installation are is no input of a compile whose outputs do not name them.  This
// decides, from the final Csc inputs, whether that holds for one project: if so it is compiled with a PathMap (the checkout is /_/, the
// package folder /_1/, as the SDK's own DeterministicSourcePaths names them) and its key has placeholders for the three folders.  In every
// other case Why says what ties the project to its path: it compiles exactly as without tt-cache and its key keeps the real paths.
// Save checks the result too: an output that still names one of the folders is stored only under the key with the real paths.
// That check sees one checkout only, so it cannot answer for a `#line` path: "../../writer/x.y" is inside a checkout called writer and outside
// its sibling.  Directives decides about those from the sources, before the lookup.
// An analyzer or generator that tt-cache does not know sees every real path (sources, additional files, references) whatever the PathMap says, and
// can fail the build, warn or generate because of one without a trace in the outputs: its project keeps every real path, also the packages'.
internal sealed class PathPlan
{
    public string Why = "";                                     // "" = the key does not depend on the folders
    public string Blind = "";                                   // why the compiler can read files that are in neither key: never cached
    public string Map = "";                                     // the PathMap that Csc gets
    public bool RealPackages = true;                            // the key with the real paths names the NuGet folder too (see Make)
    private readonly List<(string Dir, string Name)> folders = new();
    private string packages = "";
    private string layout = "";                                 // how the folders are nested, where a compile can tell
    private List<string>? targets;                              // what the PathMap makes of the folders
    private readonly HashSet<string> outside = new(StringComparer.Ordinal);     // sources in none of them: their real path is in the key
    private readonly List<string> named = new();                // what the directives of the sources name, resolved as the compiler does
    private string directive = "";                              // why one of them ties the project to its path
    public readonly SortedSet<string> Embedded = new(StringComparer.Ordinal);   // those whose content the compiler puts into the pdb
    private readonly Dictionary<string, byte[]> texts = new(StringComparer.Ordinal);
    private Encoding? page;                                     // what CodePage says, for sources without a byte order mark.  null = UTF-8
    private readonly HashSet<string> unclear = new(StringComparer.Ordinal);     // sources that are no valid UTF-8, without a CodePage
    private bool docs, checkedIncludes, generates = true;                        // a documentation file is written; generators can add doc comments of their own
    private const string Generated = ".GeneratedMSBuildEditorConfig.editorconfig";
    private readonly Dictionary<string, FileScan> scans = new(StringComparer.Ordinal);     // what the library found (Prefetch)
    private readonly Dictionary<string, int> words = new(StringComparer.Ordinal);          // the words it looked for in the sources
    public string NativeFailed = "";                            // why it did not do it: the managed code then does

    // the values in which a folder may become a placeholder: they name files, and those are hashed.  Any other parameter that names the
    // checkout (a define, a feature flag) can end up in the output
    private static readonly HashSet<string> PathArgs = new(StringComparer.Ordinal)
    {
        "AdditionalFiles", "AdditionalLibPaths", "AddModules", "AnalyzerConfigFiles", "Analyzers", "ApplicationConfiguration",
        "CodeAnalysisRuleSet", "DocumentationFile", "EmbeddedFiles", "GeneratedFilesOutputPath", "KeyFile", "LinkResources",
        "OutputAssembly", "OutputRefAssembly", "PathMap", "PdbFile", "References", "Resources", "SourceLink", "Sources", "Win32Icon",
        "Win32Manifest", "Win32Resource",
    };

    // the analyzers and generators that come with .NET, from the SDK or from Microsoft's packages of the same code.  They write what they are
    // given into the generated source, which Save can check, and report nothing because of where a folder is
    private static readonly HashSet<string> KnownGenerators = new(StringComparer.OrdinalIgnoreCase)
    {
        "Microsoft.AspNetCore.App.SourceGenerators", "Microsoft.AspNetCore.Http.RequestDelegateGenerator", "Microsoft.CodeAnalysis.NetAnalyzers",
        "Microsoft.CodeAnalysis.CSharp.NetAnalyzers", "Microsoft.CodeAnalysis.CodeStyle", "Microsoft.CodeAnalysis.CSharp.CodeStyle", "ILLink.RoslynAnalyzer",
        "Microsoft.CodeAnalysis.Razor.Compiler", "Microsoft.Extensions.Configuration.Binder.SourceGeneration", "Microsoft.Extensions.Logging.Generators",
        "Microsoft.Extensions.Options.SourceGeneration", "Microsoft.Extensions.Validation.ValidationsGenerator",
        "Microsoft.Interop.ComInterfaceGenerator", "Microsoft.Interop.JavaScript.JSImportGenerator", "Microsoft.Interop.LibraryImportGenerator",
        "Microsoft.Interop.SourceGeneration", "System.Text.Json.SourceGeneration", "System.Text.RegularExpressions.Generator",
    };

    public static PathPlan Make(BuildState state, string projectDirectory, string repo, string nuget, string dotnet, bool off, ITaskItem[] args, ITaskItem[] items,
                                Native? native = null)
    {
        bool embeds = false, named = false;
        var p = new PathPlan { Map = args.FirstOrDefault(a => a.ItemSpec == "PathMap")?.GetMetadata("Value") ?? "" };
        try
        {
            p.SetFolders(repo, nuget, dotnet);
            p.docs = !string.IsNullOrWhiteSpace(args.FirstOrDefault(a => a.ItemSpec == "DocumentationFile")?.GetMetadata("Value"));
            embeds = p.EmbeddedSources(projectDirectory, args, items).Count > 0;
            if ((p.docs || embeds) && !p.SetPage(args))
                p.Blind = "a CodePage that tt-cache cannot read: the sources can name files that tt-cache does not track";
            else
            {
                if (native is not null)
                    p.Prefetch(native, state, projectDirectory, args, items, off);
                if (p.docs && p.Includes(projectDirectory, items) is { } includes)
                    p.Blind = includes;
            }
            if (p.Blind != "")
            {
                p.Forget();
                return p;                                       // compiled exactly as without tt-cache
            }
            p.checkedIncludes = true;
            p.generates = p.docs && p.Generates(state, projectDirectory, items);
            string? unknown = p.Unknown(state, projectDirectory, items);
            // what the compiler itself makes of the package folder: nothing, unless it compiles files from there or an option names it
            bool Package(ITaskItem i) => p.In(Path.GetFullPath(i.ItemSpec, projectDirectory)) == "<nuget>";
            bool real = unknown is not null || p.packages == "" || p.packages == p.root
                || items.Any(i => i.GetMetadata("TtParam") is "Sources" or "AdditionalFiles" or "EmbeddedFiles" && Package(i))
                || args.Any(a => !PathArgs.Contains(a.ItemSpec) && a.GetMetadata("Value").Contains(p.packages, StringComparison.Ordinal));
            p.Directives(projectDirectory, args, items, embeddedOnly: real && (off || unknown is not null));
            named = true;
            // only the sources that Includes read the compiler's way: an embedded file or one that #line names is never read for includes, and a
            // generator can copy it, so equal bytes alone do not make it harmless
            if (p.generates && embeds && p.Blind == "")
                foreach (string path in Files(projectDirectory, items, "Sources").Where(File.Exists))
                    p.own.Add(Convert.ToHexString(p.Scanned(path, FileScan.WithDigest)?.Digest ?? SHA256.HashData(File.ReadAllBytes(path))));
            if (p.Blind != "")
            {
                p.Forget();
                return p;
            }
            // a directive can name a file in the package folder, which a PathMap of the project's own can map
            p.RealPackages = real || p.named.Count > 0 || p.directive != "";
            p.Why = off ? "TtPathMap=false" : unknown is not null ? $"{unknown} is an analyzer or source generator that can use real paths (also tied to the NuGet folder)"
                : p.Decide(state, projectDirectory, args, items);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or BadImageFormatException or ArgumentException or InvalidOperationException)
        {
            p.Why = $"cannot tell ({e.GetType().Name})";
            if (p.docs && !p.checkedIncludes)
                p.Blind = $"cannot tell whether a source has an <include> documentation comment ({e.GetType().Name})";
            else if (embeds && !named)
                p.Blind = $"cannot tell which files #line puts into the pdb ({e.GetType().Name})";
        }
        p.Forget();
        return p;
    }

    // what only the decision needs is not kept until Save
    private void Forget()
    {
        texts.Clear();
        scans.Clear();
        words.Clear();
    }

    // ---- what the library reads ahead.  It decides nothing: whatever it did not read, for any reason, the code below reads itself when it
    // gets there, and fails as it would without the library.  Two kinds of batches: the assemblies (a text search says which have
    // to be parsed at all, and their members give the words), then every source and options file once

    private void Prefetch(Native native, BuildState state, string projectDirectory, ITaskItem[] args, ITaskItem[] items, bool off)
    {
        // a lone surrogate or U+FFFD has no bytes that stand for it
        if (folders.Any(f => f.Dir.Any(c => char.IsSurrogate(c) || c == '\ufffd')))
            return;
        try
        {
            var files = items.Select(i => (Item: i, Param: i.GetMetadata("TtParam"), Path: Path.GetFullPath(i.ItemSpec, projectDirectory))).ToList();
            Mark(native, state, files.Where(f => f.Param == "Analyzers" && !KnownFrom(f.Path)).Select(f => f.Path));
            bool decide = !off && Unknown(state, projectDirectory, items) is null;
            if (decide && string.IsNullOrWhiteSpace(Map))
            {
                var references = files.Where(f => f.Param == "References" && !(sdk != "" && f.Path.StartsWith(sdk + "/", StringComparison.Ordinal)))
                                      .Select(f => Made(f.Item, f.Path)).ToList();
                Mark(native, state, references);
                var callers = references.Select(r => Assembly(state, r)).SelectMany(a => a.Callers.Concat(a.FriendCallers));
                foreach (string word in new[] { "CallerFilePath", "StackFrame", "GetFrame", "GetFileName" }.Concat(callers))
                    if (word != "")
                        words.TryAdd(word, words.Count);
            }
            if (page is not null)
                return;                                         // the sources are decoded here
            var embedded = EmbeddedSources(projectDirectory, args, items);
            var asked = new Dictionary<string, byte>(StringComparer.Ordinal);
            foreach (var f in files)
            {
                int what = f.Param switch
                {
                    "Sources" when docs || decide || embedded.Contains(f.Path) => FileScan.Source | (docs && embedded.Count > 0 ? FileScan.WithDigest : 0),
                    "AdditionalFiles" or "EmbeddedFiles" when decide => 0,
                    "AnalyzerConfigFiles" when decide && !f.Path.EndsWith(Generated, StringComparison.Ordinal) => FileScan.Config,
                    _ => -1,
                };
                if (what >= 0 && File.Exists(f.Path))
                    asked[f.Path] = (byte)(what | asked.GetValueOrDefault(f.Path));
            }
            Read(native, asked.Select(a => (a.Key, a.Value)).ToList(), (path, scan) => scans[path] = scan);
        }
        catch (Exception)                                       // the decision gets there, or returns before it would
        {
        }
    }

    private void Read(Native native, List<(string Path, byte Asked)> files, Action<string, FileScan> take)
    {
        if (files.Count == 0)
            return;
        int status = native.Scan(folders.Select(f => f.Dir).ToList(), words.OrderBy(w => w.Value).Select(w => w.Key).ToList(), files, out var found);
        if (status != Native.Ok)
            NativeFailed = $"scan status {status}";
        for (int i = 0; i < found.Length; i++)
            if (found[i] is { } scan)
                take(files[i].Path, scan);
    }

    // the assemblies that have none of the markers that Read looks for need not be read into this process
    private void Mark(Native native, BuildState state, IEnumerable<string> paths)
    {
        var unread = new List<(string Path, byte Asked)>();
        lock (state.Assemblies)
            foreach (string path in paths.Distinct())
                if (new FileInfo(path) is { Exists: true } info && !state.Assemblies.ContainsKey((path, info.Length, info.LastWriteTimeUtc.Ticks)))
                    unread.Add((path, FileScan.Assembly));
        Read(native, unread, (path, scan) =>
        {
            if (!scan.Marked)
                lock (state.Assemblies)
                    state.Assemblies[(path, scan.Length, scan.Ticks)] = new About();
        });
    }

    private FileScan? Scanned(string path, byte asked) => scans.TryGetValue(path, out var s) && (s.Asked & asked) == asked ? s : null;

    // ---- <include file="..." path="..."/> in a documentation comment.  The compiler looks for the file next to the source, then in the project
    // directory, and expands the includes in what it finds the same way: which files it reads, or would read if they were there, is only known
    // to it.  It does so only when it writes a documentation file.  Nothing about those files is in a key, so such a project is never cached

    private string? Includes(string projectDirectory, ITaskItem[] items)
    {
        foreach (var i in items.Where(i => i.GetMetadata("TtParam") == "Sources"))
        {
            string path = Path.GetFullPath(i.ItemSpec, projectDirectory);
            if (File.Exists(path) && (Scanned(path, FileScan.Source)?.Include ?? Include(Source(path))))
                return $"{Path.GetFileName(path)} has an <include> documentation comment: tt-cache does not track the XML files it reads";
        }
        return null;
    }

    // whether the text can have one.  The name in any case, as the compiler takes it, and only where a /// or /** stands before it: also inside a
    // string or code that is conditionally off, which only costs hits
    internal static bool Include(ReadOnlySpan<byte> text)
    {
        for (int at = 0, next; (next = text[at..].IndexOf((byte)'<')) >= 0; )
        {
            int open = at + next;
            at = open + 1;
            var name = text[at..];
            if (name.Length < 7 || !Ascii.EqualsIgnoreCase(name[..7], "include"u8)
                || name.Length > 7 && (char.IsAsciiLetterOrDigit((char)name[7]) || name[7] is (byte)'_' or (byte)'-' or (byte)'.' or (byte)':'))
                continue;
            var before = text[..open];
            if (before[(before.LastIndexOfAny((byte)'\n', (byte)'\r') + 1)..].IndexOf("///"u8) >= 0 || before.IndexOf("/**"u8) >= 0)
                return true;
        }
        return false;
    }

    // whether the compiler can get doc comments that are in no source: from a generator that tt-cache does not know, or from the C# in a Razor file
    private bool Generates(BuildState state, string projectDirectory, ITaskItem[] items) => items.Any(i =>
    {
        string path = Path.GetFullPath(i.ItemSpec, projectDirectory);
        return i.GetMetadata("TtParam") switch
        {
            "AdditionalFiles" => Path.GetExtension(path).ToLowerInvariant() is ".razor" or ".cshtml",
            "Analyzers" => !KnownFrom(path) && Assembly(state, path).Generator,
            _ => false,
        };
    });

    // the same question for the generated sources, after the compile: they are in the pdb.  null = no include
    private readonly HashSet<string> own = new(StringComparer.Ordinal);          // the project's own sources that the pdb can have, which Includes has read
    private const string GeneratedInclude = "a generated source has an <include> documentation comment: tt-cache does not track the XML files it reads";

    public string? GeneratedIncludes(IEnumerable<string> outputs)
    {
        if (!docs || !generates)
            return null;
        bool seen = false;
        foreach (string path in outputs)
        {
            byte[] b = File.ReadAllBytes(path);
            if (path.EndsWith(".pdb", StringComparison.OrdinalIgnoreCase) && b.AsSpan().StartsWith("BSJB"u8))
            {
                seen = true;
                using var pdb = MetadataReaderProvider.FromPortablePdbStream(new MemoryStream(b));
                if (Find(pdb.GetMetadataReader()) is { } why)
                    return why;
            }
            else if (path.EndsWith(".dll", StringComparison.OrdinalIgnoreCase) || path.EndsWith(".exe", StringComparison.OrdinalIgnoreCase))
            {
                using var pe = new PEReader(System.Collections.Immutable.ImmutableArray.Create(b));
                foreach (var e in pe.ReadDebugDirectory().Where(e => e.Type == DebugDirectoryEntryType.EmbeddedPortablePdb))
                {
                    seen = true;
                    using var pdb = pe.ReadEmbeddedPortablePdbDebugDirectoryData(e);
                    if (Find(pdb.GetMetadataReader()) is { } why)
                        return why;
                }
            }
        }
        return seen ? null : "without a portable pdb tt-cache cannot tell whether a generated source has an <include> documentation comment";

        string? Find(MetadataReader r)
        {
            foreach (var c in r.CustomDebugInformation.Select(r.GetCustomDebugInformation).Where(c => r.GetGuid(c.Kind) == EmbeddedSource))
            {
                byte[] text = Embedding(r.GetBlobBytes(c.Value));
                if (own.Contains(Convert.ToHexString(SHA256.HashData(text))))
                    continue;
                if (Readable(text) is not { } read)
                    return "a generated source is in an encoding that tt-cache cannot establish: it can have an <include> documentation comment";
                if (Include(read))
                    return GeneratedInclude;
            }
            return null;
        }
    }

    // a generated source in UTF-8.  A generator picks the encoding and the pdb does not say which, so only what can be nothing else counts: a byte
    // order mark, or strict UTF-8 without control characters (UTF-16 and UTF-32 have NULs, EBCDIC is not valid UTF-8) that does not look like
    // UTF-7, where the `<` before a name is `+ADw-`.  null = cannot tell
    private static byte[]? Readable(byte[] b)
    {
        Encoding mark = b.AsSpan().StartsWith(new byte[] { 0xFF, 0xFE, 0, 0 }) ? new UTF32Encoding(false, true, true)
            : b.AsSpan().StartsWith(new byte[] { 0, 0, 0xFE, 0xFF }) ? new UTF32Encoding(true, true, true)
            : b.AsSpan().StartsWith(new byte[] { 0xFF, 0xFE }) ? new UnicodeEncoding(false, true, true)
            : b.AsSpan().StartsWith(new byte[] { 0xFE, 0xFF }) ? new UnicodeEncoding(true, true, true) : new UTF8Encoding(true, true);
        int skip = b.AsSpan().StartsWith(mark.Preamble) ? mark.Preamble.Length : 0;
        string text;
        try { text = mark.GetString(b, skip, b.Length - skip); }
        catch (ArgumentException) { return null; }
        if (text.Any(c => c < ' ' && c is not (>= '\t' and <= '\r')))
            return null;
        for (int at = 0; (at = text.IndexOf("-include", at, StringComparison.OrdinalIgnoreCase)) >= 0; at++)
            for (int i = at - 1; i >= 0 && (char.IsAsciiLetterOrDigit(text[i]) || text[i] is '+' or '/'); i--)
                if (text[i] == '+' && i < at - 1)
                    return null;
        return Encoding.UTF8.GetBytes(text);
    }

    // the text of an embedded source: 4 bytes with its length if it is compressed (0 = it is not), then the text
    private static byte[] Embedding(byte[] v)
    {
        if (v.Length <= 4 || BitConverter.ToInt32(v) <= 0)
            return v.Length <= 4 ? v : v[4..];
        using var text = new MemoryStream();
        using (var z = new DeflateStream(new MemoryStream(v, 4, v.Length - 4), CompressionMode.Decompress))
            z.CopyTo(text);
        return text.ToArray();
    }

    // a source as the compiler decodes it, in UTF-8: a byte order mark comes first, then CodePage, then UTF-8.  Bytes that are no UTF-8 become
    // U+FFFD in the compiler on Linux; tt-cache does not rely on that (see Directives)
    private byte[] Source(string path)
    {
        if (texts.TryGetValue(path, out var known))
            return known;
        byte[] b = File.ReadAllBytes(path);
        bool mark = b.AsSpan().StartsWith(new byte[] { 0xEF, 0xBB, 0xBF }) || b.Length > 1 && (b[0], b[1]) is (0xFF, 0xFE) or (0xFE, 0xFF);
        if (page is not null && !mark)
            return texts[path] = Encoding.UTF8.GetBytes(page.GetString(b));
        b = Utf8(b);
        if (!System.Text.Unicode.Utf8.IsValid(b))
            unclear.Add(path);
        return texts[path] = b;
    }

    // false = no such encoding here
    private bool SetPage(ITaskItem[] args)
    {
        string value = args.FirstOrDefault(a => a.ItemSpec == "CodePage")?.GetMetadata("Value").Trim() ?? "";
        if (value is "" or "0" or "65001")
            return true;
        if (!int.TryParse(value, System.Globalization.NumberStyles.None, System.Globalization.CultureInfo.InvariantCulture, out int number))
            return false;
        try { page = CodePagesEncodingProvider.Instance.GetEncoding(number) ?? Encoding.GetEncoding(number); }
        catch (Exception e) when (e is ArgumentException or NotSupportedException) { return false; }
        return true;
    }

    private static HashSet<string> Files(string projectDirectory, ITaskItem[] items, string param) =>
        items.Where(i => i.GetMetadata("TtParam") == param).Select(i => Path.GetFullPath(i.ItemSpec, projectDirectory)).ToHashSet(StringComparer.Ordinal);

    // the sources that the compiler puts into the pdb, with the files that their #line directives name
    private HashSet<string> EmbeddedSources(string projectDirectory, ITaskItem[] args, ITaskItem[] items)
    {
        var sources = Files(projectDirectory, items, "Sources");
        if (!args.Any(a => a.ItemSpec == "EmbedAllSources" && a.GetMetadata("Value").Trim() is not ("" or "false" or "False")))
            sources.IntersectWith(Files(projectDirectory, items, "EmbeddedFiles"));
        return sources;
    }

    // the paths in `#line 1 "path"`, `#line (1, 1) - (2, 2) 3 "path"` and `#pragma checksum "path" ...`.  The compiler resolves them against the
    // folder of the source, without looking at the disk, and writes the mapped result into the pdb (and its hash into the assembly).  The result is
    // the same in every checkout only if the path never leaves the source's own folder on the way.  Comments, strings and code that is
    // conditionally off count too: that only ties more projects to their path
    private void Directives(string projectDirectory, ITaskItem[] args, ITaskItem[] items, bool embeddedOnly)
    {
        var sources = Files(projectDirectory, items, "Sources");
        var embedded = EmbeddedSources(projectDirectory, args, items);
        foreach (string path in sources.Where(s => (!embeddedOnly || embedded.Contains(s)) && File.Exists(s)))
        {
            string home = folders.FirstOrDefault(f => path.StartsWith(f.Dir + "/", StringComparison.Ordinal)).Dir ?? "", dir = Path.GetDirectoryName(path)!;
            var scan = Scanned(path, FileScan.Source);
            foreach (string? name in scan?.Named ?? Named(Source(path)))
            {
                string? why = string.IsNullOrWhiteSpace(name) || name.AsSpan().IndexOfAny('\\', '\0', '\ufffd') >= 0 ? "a path tt-cache does not understand"
                    : name[0] == '/' ? "an absolute path" : home == "" || Leaves(dir[home.Length..], name) ? "a path that can leave the checkout" : null;
                if (why is not null && directive == "")
                    directive = $"{Path.GetFileName(path)} has a #line or #pragma checksum with {why}";
                string full = string.IsNullOrWhiteSpace(name) || name.Contains('\0') ? "" : Path.GetFullPath(name, dir);
                if (full != "")
                    named.Add(full);
                if (name is null || !embedded.Contains(path))
                    continue;
                // the compiler opens each of these files and fails without one.  If tt-cache finds none, tt-cache read the name wrong, or it is in a comment
                // or in code that is conditionally off: there is no telling which
                if ((scan is null ? unclear.Contains(path) : !scan.Utf8) && name.Contains('\ufffd'))
                    Blind = $"{Path.GetFileName(path)} is not UTF-8 and has a #line path that tt-cache cannot read: that file goes into the pdb";
                else if (full == "" || !File.Exists(full))
                    Blind = $"{Path.GetFileName(path)} has a #line or #pragma checksum with a file that tt-cache cannot find: the compiler puts such files into the pdb";
                else
                    Embedded.Add(full);
            }
        }
    }

    // null = a directive without a readable path
    internal static List<string?> Named(byte[] text)
    {
        var found = new List<string?>();
        for (int i = 0; i < text.Length; i++)
        {
            int next = text.AsSpan(i).IndexOf((byte)'#');
            if (next < 0)
                break;
            i += next;
            int word = i + 1;                                   // only white space can be in between, of which C# has many kinds
            while (word < text.Length && text[word] is not ((byte)'\n' or (byte)'\r' or (byte)'"' or (byte)'#') && !char.IsAsciiLetterOrDigit((char)text[word]))
                word++;
            var line = text.AsSpan(word);
            bool checksum = line.StartsWith("pragma"u8);
            if (!checksum && !line.StartsWith("line"u8))
                continue;
            if (line.IndexOfAny((byte)'\n', (byte)'\r') is >= 0 and var end)
                line = line[..end];
            int open = line.IndexOf((byte)'"');
            if (open < 0 || checksum && line[..open].IndexOf("checksum"u8) < 0)
                continue;                                       // #line 5, #line default, #line hidden, #pragma warning
            line = line[(open + 1)..];
            int close = line.IndexOf((byte)'"');
            found.Add(close < 0 ? null : Encoding.UTF8.GetString(line[..close]));
        }
        return found;
    }

    // whether a path is above the folder at any point on the way: ../../writer/x.y comes back in only where the checkout has that name
    private static bool Leaves(string from, string path)
    {
        int depth = from.Split('/', StringSplitOptions.RemoveEmptyEntries).Length;
        foreach (string part in path.Split('/'))
            if (part is not ("" or ".") && (depth += part == ".." ? -1 : 1) < 0)
                return true;
        return false;
    }

    private string root = "", sdk = "";

    private void SetFolders(string repo, string nuget, string dotnet)
    {
        static string Dir(string d) => string.IsNullOrWhiteSpace(d) ? "" : Path.TrimEndingDirectorySeparator(Path.GetFullPath(d));
        (root, packages, sdk) = (Dir(repo), Dir(nuget), Dir(dotnet));
        foreach (var (dir, name) in new[] { (root, "<root>"), (packages, "<nuget>"), (sdk, "<dotnet>") })
            if (dir.Length > 1 && folders.All(f => f.Dir != dir))
                folders.Add((dir, name));
        folders.Sort((a, b) => b.Dir.Length.CompareTo(a.Dir.Length));               // one inside another: the inner one first
    }

    // the folder a file is in ("" = none)
    private string In(string path) => folders.FirstOrDefault(f => path.StartsWith(f.Dir + "/", StringComparison.Ordinal)).Name ?? "";

    // .NET's own, by name and folder: not looked into
    private bool KnownFrom(string path) => In(path) is "<nuget>" or "<dotnet>" && KnownGenerators.Contains(Path.GetFileNameWithoutExtension(path));

    // a referenced project's reference assembly has no method bodies: look at what it was made from
    private static string Made(ITaskItem reference, string path) =>
        reference.GetMetadata("OriginalPath") is var original && original != "" && File.Exists(original) ? original : path;

    // the first analyzer or generator that is not .NET's own.  From its metadata: helper assemblies next to an analyzer are no analyzers
    private string? Unknown(BuildState state, string projectDirectory, ITaskItem[] items)
    {
        foreach (var i in items.Where(i => i.GetMetadata("TtParam") == "Analyzers"))
        {
            string path = Path.GetFullPath(i.ItemSpec, projectDirectory), from = In(path);
            if (KnownFrom(path))
                continue;
            var about = Assembly(state, path);
            if (about.Generator || about.Analyzer && from != "<dotnet>")
                return Path.GetFileName(path);
        }
        return null;
    }

    private string Decide(BuildState state, string projectDirectory, ITaskItem[] args, ITaskItem[] items)
    {
        if (root.Length < 2 || folders.Any(f => f.Dir.AsSpan().IndexOfAny(",=;%\"'") >= 0))
            return "a character in the path of a folder that PathMap cannot express";

        string own = Map;
        bool ours = string.IsNullOrWhiteSpace(own);             // the project's own PathMap changes nothing for its running code
        if (ours)
            own = (packages.Length > 1 && packages != root ? $"{packages}/=/_1/," : "") + $"{root}/=/_/";
        else if (Mapped(own, root + "/x") is not { } to || Names(to) is not null)
            return "the project's own PathMap does not cover the checkout";
        string Full(ITaskItem i) => Path.GetFullPath(i.ItemSpec, projectDirectory);
        if (args.FirstOrDefault(a => a.ItemSpec == "CodePage")?.GetMetadata("Value").Trim() is { } page && page is not ("" or "0" or "65001"))
            return $"CodePage {page}: tt-cache reads sources as Unicode";

        foreach (var a in args)
            if (!PathArgs.Contains(a.ItemSpec) && Names(a.GetMetadata("Value")) is not null)
                return $"Csc {a.ItemSpec} names the path of the checkout, the packages or the SDK";
        foreach (var i in items)
        {
            string param = i.GetMetadata("TtParam");
            string path = Full(i);
            // the sections of an options file match paths relative to its own folder: /home/me/.editorconfig can single out one checkout
            if (param == "AnalyzerConfigFiles" && In(path) == "" && File.Exists(path))
                return $"{Path.GetFileName(path)} outside the checkout: its sections can match the path of the checkout";
            if (param is not ("Sources" or "AdditionalFiles" or "EmbeddedFiles"))
                continue;
            if (Mapped(own, path) is null)
                outside.Add(path);
            // the debug info names these files (a generator can do it with #line)
            if (Names(Mapped(own, path) ?? path) is not null)
                return $"a source outside the mapped folders ({Path.GetFileName(path)})";
            if (param == "AdditionalFiles" && Path.GetExtension(path) is ".razor" or ".cshtml")
                return "Razor files (the Razor generator writes their full paths into the debug information)";
        }

        // what can read a source's path while the program runs
        var callers = new HashSet<string>(StringComparer.Ordinal);
        string self = Path.GetFileNameWithoutExtension(args.FirstOrDefault(a => a.ItemSpec == "OutputAssembly")?.GetMetadata("Value") ?? "");
        foreach (var i in items.Where(i => i.GetMetadata("TtParam") == "References"))
        {
            string path = Full(i);
            if (!ours || sdk != "" && path.StartsWith(sdk + "/", StringComparison.Ordinal))
                continue;                                       // the framework itself has no such member (a unit test looks)
            var about = Assembly(state, Made(i, path));
            if (about.Frames)
                return $"{Path.GetFileName(path)} reads source paths from stack frames (StackFrame.GetFileName)";
            callers.UnionWith(about.Callers);
            if (about.Friends.Contains(self))
                callers.UnionWith(about.FriendCallers);
        }
        if (callers.Contains(""))
            return "a reference has a constructor or operator-like member that takes [CallerFilePath]";

        // the text of the files that can name a folder, or ask for a path
        bool frames = false, fileName = false;
        foreach (var i in items)
        {
            string param = i.GetMetadata("TtParam"), path = Full(i);
            if (param is not ("Sources" or "AdditionalFiles" or "EmbeddedFiles" or "AnalyzerConfigFiles")
                || param == "AnalyzerConfigFiles" && path.EndsWith(Generated, StringComparison.Ordinal) || !File.Exists(path))
                continue;
            bool config = param == "AnalyzerConfigFiles";
            var scan = Scanned(path, config ? FileScan.Config : param == "Sources" ? FileScan.Source : (byte)0);
            // (an options file can escape any character of a path)
            if (scan is not null ? scan.NamesFolder || config && scan.NamesFolderUnescaped
                : Names(Source(path)) is not null || config && Names(Encoding.UTF8.GetString(Source(path)).Replace("\\", "")) is not null)
                return $"{Path.GetFileName(path)} names the path of the checkout, the packages or the SDK";
            if (param != "Sources" || !ours)
                continue;
            // read here unless the library has: it looked for these words, and the identifiers are the text
            byte[]? text = scan is null || scan.Rewrite ? Source(path) : null;
            bool unicode = true;
            string? plain = text is null ? null : Identifiers(text, out unicode);
            bool Uses(string word) => text is null && words.TryGetValue(word, out int w) ? scan!.Has(w)
                : Has(text ?? Source(path), word) || plain is not null && plain.Contains(word, StringComparison.Ordinal);
            if (Uses("CallerFilePath"))
                return $"[CallerFilePath] in {Path.GetFileName(path)}";
            if (!unicode && callers.Any(c => c.Any(x => x > 0x7f)))
                return $"{Path.GetFileName(path)} is not UTF-8: tt-cache cannot tell whether it uses a member that takes [CallerFilePath]";
            if (callers.FirstOrDefault(Uses) is { } called)
                return $"{Path.GetFileName(path)} uses {called}, which takes [CallerFilePath]";
            frames |= Uses("StackFrame") || Uses("GetFrame");
            fileName |= Uses("GetFileName");
        }
        if (frames && fileName)
            return "a source reads paths from stack frames (StackFrame.GetFileName)";
        foreach (var link in args.Where(a => a.ItemSpec == "SourceLink").Select(a => a.GetMetadata("Value")).Where(v => v != ""))
        {
            string path = Path.GetFullPath(link, projectDirectory);
            if (File.Exists(path) && Names(Text(path)) is not null)
                return "the SourceLink file maps the path of the checkout";
        }
        if (directive != "")
            return directive;
        var documents = named.Select(n => Mapped(own, n)).ToList();
        if (documents.Contains(null))
            return "a #line path outside the mapped folders";
        Map = own;
        targets = own.Split(',', StringSplitOptions.RemoveEmptyEntries).Select(m => m[(m.IndexOf('=') + 1)..].TrimEnd('/') + "/").ToList();
        // .editorconfig files and the PathMap of an outer folder apply to the files of an inner one: with those, where it is inside counts
        var used = items.Where(i => i.GetMetadata("TtParam") is "Sources" or "AdditionalFiles" or "EmbeddedFiles").Select(i => In(Full(i))).ToHashSet();
        layout = string.Join("|", from inner in folders from outer in folders
                                  where inner.Dir.StartsWith(outer.Dir + "/", StringComparison.Ordinal) && used.Contains(inner.Name)
                                  select $"{inner.Name} in {outer.Name}: {inner.Dir[outer.Dir.Length..]}")
            // what the compiler calls the files that the directives name: one can be in a package folder that only this checkout has inside
            + string.Concat(documents.Select(n => "|#line " + n));
        return "";
    }

    // what the compiler's PathMap makes of a path: the longest matching folder wins; null = not mapped
    private static string? Mapped(string map, string path)
    {
        string? best = null, to = null;
        foreach (string pair in map.Split(',', StringSplitOptions.RemoveEmptyEntries))
        {
            int eq = pair.IndexOf('=');
            if (eq <= 0)
                continue;                                       // also an escaped comma: not understood, so not covered
            string from = pair[..eq].TrimEnd('/') + "/";
            if (path.StartsWith(from, StringComparison.Ordinal) && (best is null || from.Length > best.Length))
                (best, to) = (from, pair[(eq + 1)..].TrimEnd('/') + "/" + path[from.Length..]);
        }
        return to;
    }

    // ---- text with placeholders.  A folder counts only as a whole: not /a/repo in /a/repo-2 or in /x/a/repo
    private static bool NameChar(int c) => c is >= 'a' and <= 'z' or >= 'A' and <= 'Z' or >= '0' and <= '9' or '_' or '-' or '.' or '~' or '+' or '@' or ' ' or >= 0x80;

    public string N(string s)
    {
        foreach (var (dir, name) in folders)
        {
            int at = 0, i;
            StringBuilder? b = null;
            while ((i = s.IndexOf(dir, at, StringComparison.Ordinal)) >= 0)
            {
                int end = i + dir.Length;
                bool whole = (i == 0 || s[i - 1] == ' ' || s[i - 1] != '/' && !NameChar(s[i - 1])) && (end == s.Length || !NameChar(s[end]));
                b ??= new StringBuilder();
                b.Append(s, at, i - at).Append(whole ? name : dir);
                at = end;
            }
            if (b is not null)
                s = b.Append(s, at, s.Length - at).ToString();
        }
        return s;
    }

    // a folder that the text names, also as part of a longer path: the careful side for "may the output depend on it"
    private string? Names(string s) => folders.Where(f => s.Contains(f.Dir, StringComparison.Ordinal)).Select(f => f.Dir).FirstOrDefault();

    private string? Names(ReadOnlySpan<byte> b)
    {
        foreach (var (dir, _) in folders)
            if (b.IndexOf(Encoding.UTF8.GetBytes(dir)) >= 0 || b.IndexOf(Encoding.Unicode.GetBytes(dir)) >= 0)
                return dir;
        return null;
    }

    private static bool Has(byte[] text, string word) => text.AsSpan().IndexOf(Encoding.UTF8.GetBytes(word)) >= 0;

    // C# source with its identifiers as the compiler compares them: \u0046 and \U00000046 are letters, invisible formatting characters do not
    // count.  Also inside strings and comments, where it can only find too much.  null = nothing to rewrite
    internal static string? Identifiers(byte[] text, out bool unicode)
    {
        unicode = true;
        if (!text.Any(b => b >= 0x80) && !Has(text, "\\u") && !Has(text, "\\U"))
            return null;
        string s;
        try { s = new UTF8Encoding(false, throwOnInvalidBytes: true).GetString(text); }
        catch (DecoderFallbackException) { (s, unicode) = (Encoding.Latin1.GetString(text), false); }       // the compiler falls back too
        var to = new StringBuilder(s.Length);
        for (int i = 0; i < s.Length;)
        {
            int digits = s[i] != '\\' || i + 1 == s.Length ? 0 : s[i + 1] == 'u' ? 4 : s[i + 1] == 'U' ? 8 : 0;
            if (digits > 0 && i + 2 + digits <= s.Length && uint.TryParse(s.AsSpan(i + 2, digits), System.Globalization.NumberStyles.AllowHexSpecifier,
                                                                          System.Globalization.CultureInfo.InvariantCulture, out uint code) && code <= 0x10ffff)
            {
                if (code is >= 0xd800 and <= 0xdfff)
                    to.Append((char)code);
                else if (Rune.GetUnicodeCategory(new Rune(code)) != System.Globalization.UnicodeCategory.Format)
                    to.Append(new Rune(code).ToString());
                i += 2 + digits;
                continue;
            }
            int n = char.IsSurrogatePair(s, i) ? 2 : 1;
            if (System.Globalization.CharUnicodeInfo.GetUnicodeCategory(s, i) != System.Globalization.UnicodeCategory.Format)
                to.Append(s, i, n);
            i += n;
        }
        return to.ToString();
    }

    // as UTF-8, whatever the byte order mark says
    private static byte[] Text(string path) => Utf8(File.ReadAllBytes(path));

    private static byte[] Utf8(byte[] b)
    {
        if (b.Length < 2 || (b[0], b[1]) is not ((0xFF, 0xFE) or (0xFE, 0xFF)) && !b.AsSpan().StartsWith(new byte[] { 0, 0, 0xFE, 0xFF }))
            return b;
        using var r = new StreamReader(new MemoryStream(b), Encoding.UTF8, detectEncodingFromByteOrderMarks: true);
        return Encoding.UTF8.GetBytes(r.ReadToEnd());
    }

    // the files that name the folders without the compiler ever reading that: NuGet's, and the options file the SDK writes for the analyzers
    // (what it says about paths is for generators, which Decide and Check deal with).  null = hash the bytes
    public string? Content(string path)
    {
        string name = Path.GetFileName(path);
        if (name.EndsWith(Generated, StringComparison.Ordinal))
            return N(File.ReadAllText(path));
        if (name.EndsWith(".nuget.g.props", StringComparison.Ordinal) || name.EndsWith(".nuget.g.targets", StringComparison.Ordinal))
            // NuGet writes the default package folder relative to the home directory
            return N(File.ReadAllText(path).Replace("$(HOME)", Environment.GetEnvironmentVariable("HOME") ?? "$(HOME)", StringComparison.Ordinal));
        return name == "project.assets.json" ? WithoutFeeds(N(File.ReadAllText(path))) : null;
    }

    // project.assets.json without the NuGet.Config files (one is in the user's home directory) and feeds this user has.  What was resolved
    // stays: versions, hashes, files, options
    public static string WithoutFeeds(string text)
    {
        var json = System.Text.Json.Nodes.JsonNode.Parse(text)!;
        if (json["project"]?["restore"] is System.Text.Json.Nodes.JsonObject restore)
            foreach (string k in new[] { "configFilePaths", "sources" })
                restore.Remove(k);
        return json.ToJsonString();
    }

    // ---- assemblies
    internal sealed class About
    {
        public bool Generator, Analyzer, Frames;
        public HashSet<string> Callers = new(StringComparer.Ordinal), FriendCallers = new(StringComparer.Ordinal), Friends = new(StringComparer.OrdinalIgnoreCase);
    }

    private static About Assembly(BuildState state, string path)
    {
        var info = new FileInfo(path);
        var key = (path, info.Length, info.LastWriteTimeUtc.Ticks);
        lock (state.Assemblies)
            if (state.Assemblies.TryGetValue(key, out var known))
                return known;
        var about = Read(File.ReadAllBytes(path));
        lock (state.Assemblies)
            state.Assemblies[key] = about;
        return about;
    }

    // members the language can call without their name in the source
    private static readonly HashSet<string> Implicit = new(StringComparer.Ordinal)
    {
        "Add", "Deconstruct", "GetEnumerator", "GetAsyncEnumerator", "MoveNext", "MoveNextAsync", "GetAwaiter", "GetResult", "Dispose", "DisposeAsync",
        "GetPinnableReference", "Slice", "Select", "SelectMany", "Where", "Join", "GroupJoin", "GroupBy", "OrderBy", "OrderByDescending", "ThenBy",
        "ThenByDescending", "Cast", "Invoke", "AppendLiteral", "AppendFormatted", "Create",
    };

    internal static About Read(byte[] image)
    {
        var about = new About();
        bool caller = Has(image, "CallerFilePathAttribute"), frame = Has(image, "StackFrame") && Has(image, "GetFileName"), plugin = Has(image, "GeneratorAttribute") || Has(image, "DiagnosticAnalyzerAttribute");
        if (!caller && !frame && !plugin)
            return about;
        using var pe = new PEReader(System.Collections.Immutable.ImmutableArray.Create(image));
        if (!pe.HasMetadata)
            return about;
        var r = pe.GetMetadataReader();
        (string Space, string Name) TypeOf(EntityHandle h)
        {
            if (h.Kind == HandleKind.TypeReference)
            {
                var t = r.GetTypeReference((TypeReferenceHandle)h);
                return (r.GetString(t.Namespace), r.GetString(t.Name));
            }
            if (h.Kind == HandleKind.TypeDefinition)
            {
                var t = r.GetTypeDefinition((TypeDefinitionHandle)h);
                return (r.GetString(t.Namespace), r.GetString(t.Name));
            }
            return ("", "");
        }
        string Attribute(CustomAttributeHandle h)
        {
            var c = r.GetCustomAttribute(h).Constructor;
            return c.Kind switch
            {
                HandleKind.MemberReference => TypeOf(r.GetMemberReference((MemberReferenceHandle)c).Parent).Name,
                HandleKind.MethodDefinition => TypeOf(r.GetMethodDefinition((MethodDefinitionHandle)c).GetDeclaringType()).Name,
                _ => "",
            };
        }
        if (frame)
            foreach (var h in r.MemberReferences)
            {
                var m = r.GetMemberReference(h);
                about.Frames |= r.StringComparer.Equals(m.Name, "GetFileName") && TypeOf(m.Parent) == ("System.Diagnostics", "StackFrame");
            }
        if (plugin)
            foreach (var name in r.TypeDefinitions.SelectMany(h => r.GetTypeDefinition(h).GetCustomAttributes()).Select(Attribute))
            {
                about.Generator |= name == "GeneratorAttribute";
                about.Analyzer |= name == "DiagnosticAnalyzerAttribute";
            }
        if (!caller)
            return about;
        foreach (var h in r.GetAssemblyDefinition().GetCustomAttributes())
            if (Attribute(h) == "InternalsVisibleToAttribute")
            {
                var blob = r.GetBlobReader(r.GetCustomAttribute(h).Value);
                blob.ReadUInt16();
                about.Friends.Add((blob.ReadSerializedString() ?? "").Split(',')[0].Trim());
            }
        foreach (var h in r.MethodDefinitions)
        {
            var m = r.GetMethodDefinition(h);
            if (!m.GetParameters().Any(p => r.GetParameter(p).GetCustomAttributes().Any(a => Attribute(a) == "CallerFilePathAttribute")))
                continue;
            var access = m.Attributes & MethodAttributes.MemberAccessMask;
            bool outside = access is MethodAttributes.Public or MethodAttributes.Family or MethodAttributes.FamORAssem, hidden = access == MethodAttributes.Private;
            var type = r.GetTypeDefinition(m.GetDeclaringType());
            string owner = r.GetString(type.Name).Split('`')[0];
            for (var t = type; ; t = r.GetTypeDefinition(t.GetDeclaringType()))
            {
                var v = t.Attributes & TypeAttributes.VisibilityMask;
                outside &= v is TypeAttributes.Public or TypeAttributes.NestedPublic or TypeAttributes.NestedFamily or TypeAttributes.NestedFamORAssem;
                hidden |= v == TypeAttributes.NestedPrivate;
                if (t.GetDeclaringType().IsNil)
                    break;
            }
            if (hidden)
                continue;
            // an attribute is applied by its name; `new()` and a base call need none, and neither do the implicit members ("" = always)
            string name = r.GetString(m.Name);
            name = name == ".ctor" ? owner.EndsWith("Attribute", StringComparison.Ordinal) && owner.Length > 9 ? owner[..^9] : ""
                : (m.Attributes & MethodAttributes.SpecialName) != 0 || Implicit.Contains(name) ? "" : name;
            (outside ? about.Callers : about.FriendCallers).Add(name);
        }
        return about;
    }

    // ---- the outputs: why they are not the same from another folder, or null.  The debug information too: names of documents, embedded
    // sources (compressed) and a pdb inside the assembly
    public string? Check(IEnumerable<string> outputs)
    {
        foreach (string path in outputs)
        {
            byte[] b = File.ReadAllBytes(path);
            string file = Path.GetFileName(path);
            if (Names(b) is not null)
                return $"{file} names the path of the checkout, the packages or the SDK";
            if (path.EndsWith(".pdb", StringComparison.OrdinalIgnoreCase))
            {
                if (!b.AsSpan().StartsWith("BSJB"u8))
                    return $"{file} is not a portable pdb";
                using var pdb = MetadataReaderProvider.FromPortablePdbStream(new MemoryStream(b));
                if (Debug(pdb.GetMetadataReader()) is { } what)
                    return what;
            }
            else if (path.EndsWith(".dll", StringComparison.OrdinalIgnoreCase) || path.EndsWith(".exe", StringComparison.OrdinalIgnoreCase))
            {
                using var pe = new PEReader(System.Collections.Immutable.ImmutableArray.Create(b));
                foreach (var e in pe.ReadDebugDirectory().Where(e => e.Type == DebugDirectoryEntryType.EmbeddedPortablePdb))
                {
                    using var pdb = pe.ReadEmbeddedPortablePdbDebugDirectoryData(e);
                    if (Debug(pdb.GetMetadataReader()) is { } what)
                        return what;
                }
            }
        }
        return null;
    }

    // the same question for the package folder only: the key with the real paths has a placeholder for it unless RealPackages
    public string? CheckPackages(IEnumerable<string> outputs)
    {
        if (RealPackages)
            return null;
        var only = new PathPlan();
        only.folders.Add((packages, "<nuget>"));
        return only.Check(outputs);
    }

    // what the key has besides the inputs themselves
    public string Layout => layout;

    private static readonly Guid EmbeddedSource = new("0E8A571B-6926-466E-B4AD-8AB04611F5FE");

    private string? Debug(MetadataReader r)
    {
        foreach (var h in r.Documents)
        {
            string name = r.GetString(r.GetDocument(h).Name);
            if (Names(name) is not null)
                return "a document has an unmapped path";
            // Directives has dealt with the sources; this is for a #line that a generator wrote
            if (targets is not null && name.StartsWith('/') && !outside.Contains(name) && !targets.Any(t => name.StartsWith(t, StringComparison.Ordinal)))
                return "a document outside the mapped folders (#line)";
        }
        foreach (var h in r.CustomDebugInformation)
        {
            var c = r.GetCustomDebugInformation(h);
            byte[] v = r.GetBlobBytes(c.Value);
            if (r.GetGuid(c.Kind) == EmbeddedSource)
                v = Embedding(v);
            if (Names(v) is not null)
                return "an embedded (generated) source names the path of the checkout, the packages or the SDK";
        }
        return null;
    }
}

public sealed class Restore : BuildTask
{
    private BuildState? build;
    private BuildState Build => build ??= BuildState.Of(BuildEngine);

    [Required] public string Node { get; set; } = "";
    [Required] public string ProjectDirectory { get; set; } = "";
    [Required] public string RepoRoot { get; set; } = "";
    [Required] public string Local { get; set; } = "";
    public string State { get; set; } = "";
    public string Remote { get; set; } = "";
    public string SasFile { get; set; } = "";
    public string JobDir { get; set; } = "";
    public string Uncached { get; set; } = "";
    public string Replace { get; set; } = "";           // developer mode: the list of the user's own files (see UserFiles); "" = replace nothing
    public bool UpToDate { get; set; }                  // MSBuild skipped CoreCompile: only counted
    public string SdkTask { get; set; } = "";           // the SDK's Microsoft.Build.Tasks.CodeAnalysis.dll
    public string Flavor { get; set; } = "";
    public string Hook { get; set; } = "";
    public string NuGetRoot { get; set; } = "";
    public string DotnetRoot { get; set; } = "";
    public string NoStore { get; set; } = "";           // why this project is uncached although its compile can have the PathMap
    public bool KeepPaths { get; set; }                 // TtPathMap=false
    public bool MapOnly { get; set; }                   // no cache in this run (TT_CACHE_OFF=1), but the PathMap of a cached one: tt-cache verify compares them
    public string NativeLibrary { get; set; } = "";     // the verified native library of this run; "" = managed code only
    public ITaskItem[] Args { get; set; } = Array.Empty<ITaskItem>();
    public ITaskItem[] Items { get; set; } = Array.Empty<ITaskItem>();
    public ITaskItem[] Imports { get; set; } = Array.Empty<ITaskItem>();
    public ITaskItem[] Outputs { get; set; } = Array.Empty<ITaskItem>();
    [Output] public string Key { get; private set; } = "";          // with the real paths
    [Output] public string PortableKey { get; private set; } = "";  // the same for every checkout path; "" = this project is tied to its path
    [Output] public string PathMap { get; private set; } = "";      // what Csc gets
    [Output] public bool Hit { get; private set; }
    [Output] public bool Ran { get; private set; } = true;
    [Output] public string Fingerprint { get; private set; } = "";

    public override bool Execute()
    {
        if (UpToDate)
        {
            Shared.Event(State, Node, "uptodate");
            return true;
        }
        string ownMap = PathMap = Args.FirstOrDefault(a => a.ItemSpec == "PathMap")?.GetMetadata("Value") ?? "";
        if (!string.IsNullOrEmpty(Uncached))
        {
            Shared.Event(State, Node, "uncached", Uncached);
            Log.LogMessage(MessageImportance.Normal, $"tt-cache compile cache: {Node} uncached: {Uncached}");
            return true;
        }
        try
        {
            var outputs = OutputList();
            string root = Path.TrimEndingDirectorySeparator(Path.GetFullPath(RepoRoot)) + Path.DirectorySeparatorChar;
            var outside = outputs.Where(o => !o.Path.StartsWith(root, StringComparison.Ordinal)).Select(o => o.Path).ToList();
            if (outputs.Count == 0 || outputs.All(o => o.Param != "OutputAssembly"))
                return Skip("no compiler output");
            if (outside.Count > 0)
                return Skip($"compiler output outside the repo ({outside[0]})");
            // a response file can name any input (sources, references, analyzers, nested @files) that tt-cache does not see
            if (Args.Any(a => a.ItemSpec == "ResponseFiles" && !string.IsNullOrWhiteSpace(a.GetMetadata("Value"))))
                return Skip("compiler response file (CompilerResponseFile): it can name inputs tt-cache does not track");
            // a compiler other than the SDK's own (a wrapper script, another csc) can read anything; only its name would be in the key.
            // These are the values Csc gets, so a target that sets them late is covered too
            var tool = Args.Where(a => a.ItemSpec is ("ToolPath" or "ToolExe") && !string.IsNullOrWhiteSpace(a.GetMetadata("Value")))
                           .Select(a => "Csc" + a.ItemSpec).OrderBy(x => x, StringComparer.Ordinal).ToList();
            if (tool.Count > 0)
                return Skip($"custom compiler tool ({string.Join(", ", tool)}): it can have inputs tt-cache does not track");
            if (CompilerTask.Problem(BuildEngine, SdkTask) is { } problem)
                return Skip(problem);
            // from here on the PathMap depends on the compiler's inputs only: the same with a hit, a miss, or no lookup at all
            var native = Build.Library(NativeLibrary, State, Log);
            var plan = PathPlan.Make(Build, ProjectDirectory, RepoRoot, NuGetRoot, DotnetRoot, KeepPaths, Args, Items, native);
            if (plan.NativeFailed != "")
                Shared.Event(State, "native", "native-error", plan.NativeFailed);
            PathMap = plan.Map;
            if (MapOnly)
                return true;
            if (!string.IsNullOrEmpty(NoStore))
                return Skip(NoStore);
            if (plan.Blind != "")
                return Skip(plan.Blind);
            var present = outputs.Where(o => File.Exists(o.Path)).Select(o => o.Path).ToList();
            if (string.IsNullOrEmpty(Replace))
            {
                if (present.Count > 0)              // never overwrite a file the build did not just produce (a tracked or earlier output)
                    return Skip($"compiler output already present ({present[0]}): MSBuild's own up-to-date check decides");
            }
            else if (UserFiles.First(Build, Replace, root, outputs.Select(o => o.Path)) is { } mine)
                return Skip($"a compiler output is yours or behind a symlink ({mine}): left to the build");
            Hash(native, outputs, plan);                   // Fingerprint, Key, PortableKey: every file read once
            if (plan.Why != "")
                Shared.Event(State, Node, "path-bound", plan.Why);
            lock (Build.Plans)
                Build.Plans[Node] = plan;
            Earlier.Note(Build, Node, present);            // a compile that leaves one of these alone did not produce it
            // the entry any checkout can use, then one that names this checkout's path (see Save)
            string[] keys = PortableKey == "" ? new[] { Key } : new[] { PortableKey, Key };
            string source = "", used = "";
            foreach (var (key, remote) in keys.Select(k => (k, false)).Concat(string.IsNullOrEmpty(Remote) ? [] : keys.Select(k => (k, true))))
            {
                byte[]? data = null;                    // the download; a local entry is read by whichever reader restores it
                if (remote)
                {
                    data = ReadRemote(key, out string why);
                    if (why != "")
                        Shared.Event(State, Node, "remote-error", why);
                    if (data is null)
                        continue;
                }
                string from = remote ? "remote" : "local";
                if (native is not null)
                {
                    int status = native.Restore(key, outputs, Shared.EntryPath(Local, key), data);
                    if (status == Native.Absent)
                        continue;
                    if (status == Native.Ok)
                    {
                        (source, used) = (from, key);
                        break;
                    }
                }
                // no library, or it did not restore this entry: the managed reader judges it
                data ??= ReadLocal(key);
                if (data is null)
                    continue;
                if (RestoreManaged(key, outputs, data, remote, native is not null))
                {
                    (source, used) = (from, key);
                    break;
                }
                Shared.Event(State, Node, "invalid", $"{from} {key}");         // a corrupt entry is a miss: the compile replaces it
            }
            if (used == "")
            {
                Shared.Event(State, Node, "miss", keys[0]);
                Log.LogMessage(MessageImportance.Normal, $"tt-cache compile cache: {Node} miss {keys[0]}");
                return true;
            }
            Hit = true;
            if (PortableKey != "" && used == Key)
                Shared.Event(State, Node, "path-bound", "the outputs of an earlier compile named a folder of this machine");
            Shared.Event(State, Node, "hit", source);
            Log.LogMessage(MessageImportance.High, $"tt-cache compile cache: {Node} hit ({source})");
        }
        catch (Exception e)
        {
            Hit = false;
            Key = PortableKey = "";
            PathMap = ownMap;
            Fingerprint = "";
            Late.Forget(Build, Node);
            Shared.Event(State, Node, "uncached", $"cache error: {e.GetType().Name}: {e.Message}");
            Log.LogMessage(MessageImportance.High, $"tt-cache compile cache: {Node} error ({e.GetType().Name}: {e.Message}): compiling");
        }
        return true;
    }

    private bool Skip(string why)
    {
        Shared.Event(State, Node, "uncached", why);
        Log.LogMessage(MessageImportance.Normal, $"tt-cache compile cache: {Node} uncached: {why}");
        return true;
    }

    private List<(string Param, string Path)> OutputList() => Shared.OutputList(Outputs, ProjectDirectory);

    private string FullPath(string p) => Path.GetFullPath(p, ProjectDirectory);

    // ------------------------------------------------------------------------------- without the library (Native.Restore does this)
    // false: not a valid entry, and nothing was written
    private bool RestoreManaged(string key, List<(string Param, string Path)> outputs, byte[] data, bool downloaded, bool leftByNative)
    {
        List<byte[]?>? files;
        try { files = Entry.Read(new MemoryStream(data), key, outputs); }
        catch (Exception e) when (e is InvalidDataException or IOException or JsonException or KeyNotFoundException or InvalidOperationException)
        { files = null; }
        if (files is null)
            return false;
        if (leftByNative)
            Shared.Event(State, "native", "native-error", "entry left to managed code");
        for (int i = 0; i < outputs.Count; i++)
        {
            byte[]? bytes = files[i];
            if (bytes is null)                  // the compiler did not write it: an earlier build's file stays, as it does with Csc
                continue;
            Shared.AtomicWrite(outputs[i].Path, s => s.Write(bytes));     // fresh mtime: CoreCompile's up-to-date check skips Csc
        }
        if (downloaded)
            TryStoreLocal(key, data);
        return true;
    }

    private byte[]? ReadLocal(string key)
    {
        string p = Shared.EntryPath(Local, key);
        if (!File.Exists(p))
            return null;
        try
        {
            var data = File.ReadAllBytes(p);
            File.SetLastWriteTimeUtc(p, DateTime.UtcNow);      // the local dir is pruned by age
            return data;
        }
        catch (IOException)
        {
            return null;
        }
    }

    private void TryStoreLocal(string key, byte[] data)
    {
        try { Shared.AtomicWrite(Shared.EntryPath(Local, key), s => s.Write(data)); } catch (Exception) { }
    }

    private string MarkerPath() => string.IsNullOrEmpty(JobDir) ? "" : Path.Combine(JobDir, "remote-down");

    private bool BreakerOpen()
    {
        if (Build.RemoteDown)
            return true;
        string m = MarkerPath();
        try
        {
            if (m != "" && File.Exists(m) && long.TryParse(File.ReadAllText(m).Trim(), out long ts)
                && DateTimeOffset.UtcNow.ToUnixTimeSeconds() - ts < 600)
                return Build.RemoteDown = true;
        }
        catch (Exception)
        {
        }
        return false;
    }

    private void Trip()
    {
        Build.RemoteDown = true;
        string m = MarkerPath();
        try { if (m != "") File.WriteAllText(m, DateTimeOffset.UtcNow.ToUnixTimeSeconds().ToString()); } catch (Exception) { }
    }

    // The URL that reads one entry.  Azure: the SAS as it is.  S3 (tt-cache/lib.sh wrote key id, secret, token and region as ak, sk, st, rg):
    // a presigned GET (Signature Version 4), the same as tt-cache/s3sign.py makes
    internal static Uri RemoteUrl(string url, string credential, DateTime? now = null)
    {
        var f = credential.Split('&').Select(p => p.Split('=', 2)).Where(p => p.Length == 2).GroupBy(p => p[0]).ToDictionary(g => g.Key, g => g.First()[1]);
        if (!f.TryGetValue("ak", out var id) || !f.TryGetValue("sk", out var secret) || !f.TryGetValue("rg", out var region))
            return new Uri($"{url}?{credential}");
        var uri = new Uri(url);
        string stamp = (now ?? DateTime.UtcNow).ToString("yyyyMMdd'T'HHmmss'Z'", System.Globalization.CultureInfo.InvariantCulture);
        string scope = $"{stamp[..8]}/{region}/s3/aws4_request";
        string query = $"X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={Uri.EscapeDataString($"{id}/{scope}")}&X-Amz-Date={stamp}&X-Amz-Expires=900"
                       + (f.TryGetValue("st", out var token) ? $"&X-Amz-Security-Token={Uri.EscapeDataString(token)}" : "") + "&X-Amz-SignedHeaders=host";
        string canonical = $"GET\n{uri.AbsolutePath}\n{query}\nhost:{uri.Authority}\n\nhost\nUNSIGNED-PAYLOAD";
        string toSign = $"AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(canonical))).ToLowerInvariant()}";
        byte[] key = Encoding.UTF8.GetBytes("AWS4" + secret);
        foreach (string part in scope.Split('/').Append(toSign))
            key = HMACSHA256.HashData(key, Encoding.UTF8.GetBytes(part));
        return new Uri($"{url}?{query}&X-Amz-Signature={Convert.ToHexString(key).ToLowerInvariant()}");
    }

    private byte[]? ReadRemote(string key, out string why)
    {
        why = "";
        lock (Build.Digests)
        {
            if (BreakerOpen())
                return null;
            if (Build.Sas is null)
            {
                try { Build.Sas = File.ReadAllText(SasFile).Trim().TrimStart('?'); } catch (Exception) { Build.Sas = ""; }
            }
            Build.Http ??= new HttpClient(new SocketsHttpHandler { ConnectTimeout = TimeSpan.FromSeconds(3) })
            { Timeout = System.Threading.Timeout.InfiniteTimeSpan };   // the per-download deadline below bounds everything
        }
        if (Build.Sas == "")
        {
            why = "no SAS";
            return null;
        }
        // ONE deadline for the whole download: connect, headers AND body.  HttpClient.Timeout stops at the headers with
        // ResponseHeadersRead, so a remote that stalled halfway through an entry used to hang the build
        using var cts = new System.Threading.CancellationTokenSource(DownloadDeadline());
        try
        {
            using var resp = Build.Http.GetAsync(RemoteUrl($"{Remote.TrimEnd('/')}/{key}.zip", Build.Sas), HttpCompletionOption.ResponseHeadersRead, cts.Token)
                                 .GetAwaiter().GetResult();
            if (resp.StatusCode == HttpStatusCode.NotFound)
                return null;
            if (!resp.IsSuccessStatusCode)
            {
                int c = (int)resp.StatusCode;
                if (c >= 500 || c is 401 or 403 or 429)
                    Trip();
                why = $"http {c}";
                return null;
            }
            if (resp.Content.Headers.ContentLength > Shared.MaxEntryBytes)
            {
                why = "entry too large";
                return null;
            }
            using var body = resp.Content.ReadAsStreamAsync(cts.Token).GetAwaiter().GetResult();
            using var buf = new MemoryStream();
            var chunk = new byte[81920];
            int n;
            while ((n = body.ReadAsync(chunk, cts.Token).AsTask().GetAwaiter().GetResult()) > 0)
            {
                if (buf.Length + n > Shared.MaxEntryBytes)
                {
                    why = "entry too large";
                    return null;
                }
                buf.Write(chunk, 0, n);
            }
            return buf.ToArray();
        }
        catch (Exception e) when (e is HttpRequestException or OperationCanceledException or IOException or ObjectDisposedException)
        {
            Trip();
            why = e is OperationCanceledException ? "timeout" : e.GetType().Name;   // never the message: it may carry the request URL
            return null;
        }
    }

    // TT_CACHE_DNCACHE_TIMEOUT (seconds, default 5): the most one remote lookup may take, body included; then the project compiles and
    // the job's breaker skips the remote for every later lookup
    private static TimeSpan DownloadDeadline() =>
        TimeSpan.FromSeconds(double.TryParse(Environment.GetEnvironmentVariable("TT_CACHE_DNCACHE_TIMEOUT"), System.Globalization.NumberStyles.Float,
                                             System.Globalization.CultureInfo.InvariantCulture, out double t) && t > 0 ? Math.Min(t, 60) : 5);

    // ------------------------------------------------------------------------------------------------------------------- key
    // Fingerprint, the key with the real paths, and the key every checkout path shares or "": one program, so a file that several
    // of them have is read once.  Both keys frame the same inputs; the second has placeholders for the folders (PathPlan) and is
    // written only if the plan says that the outputs cannot tell the difference
    private void Hash(Native? native, List<(string Param, string Path)> outputs, PathPlan plan)
    {
        var program = new HashProgram();
        var late = Late.Add(program, Build, Node, ProjectDirectory, Args, Items, path => InRepo(path) ? null : Known(path));
        var unknown = new HashSet<int>();                  // files outside the repo that no digest was known for
        // the NuGet package folder is a fresh per-job dir when tt-cache restores the package store: where the compile cannot tell, package paths are
        // keyed relative to it.  It can with a source from there (the output names it) or an unknown analyzer (see PathPlan)
        string nuget = plan.RealPackages ? "" : Path.TrimEndingDirectorySeparator(Path.GetFullPath(NuGetRoot)) + "/";
        int real = AddKey(program, unknown, outputs, plan.Map, v => nuget == "" ? v
            : v.Replace(nuget[..^1], "<nuget>", StringComparison.Ordinal).Replace("<nuget>/", "<nuget>", StringComparison.Ordinal), null, plan.Embedded);
        int portable = plan.Why != "" ? -1 : AddKey(program, unknown, outputs, plan.Map, plan.N, plan, plan.Embedded);

        var result = program.Run(native, out string? failed);
        if (failed is not null)
            Shared.Event(State, "native", "native-error", failed);
        Fingerprint = late.Finish(program, result);
        Build.Digests.Publish(DigestDir, program, result, unknown);
        string Made(int stream)
        {
            string key = Convert.ToHexString(result.Streams[stream]).ToLowerInvariant();
            // TT_CACHE_DNCACHE_DEBUG=<dir>: every key's framed inputs, to diff two keys that should be equal
            string? debugDir = Environment.GetEnvironmentVariable("TT_CACHE_DNCACHE_DEBUG");
            if (!string.IsNullOrEmpty(debugDir))
            {
                Directory.CreateDirectory(debugDir);
                File.WriteAllText(Path.Combine(debugDir, $"{Path.GetFileName(ProjectDirectory)}.{key}.txt"), program.Text(stream, result));
            }
            return key;
        }
        Key = Made(real);
        PortableKey = portable < 0 ? "" : Made(portable);
    }

    private int AddKey(HashProgram program, HashSet<int> unknown, List<(string Param, string Path)> outputs, string pathMap, Func<string, string> N,
                       PathPlan? plan, IEnumerable<string> embedded)
    {
        int h = program.Stream();
        void Add(string s) => program.Field(h, s);
        void AddFile(string path, bool import = false)
        {
            Add("file:" + N(path));
            string name = Path.GetFileName(path);
            // as an import, no compiler and no analyzer is given this file: whose NuGet.Config it names does not matter with the real paths either
            string? text = plan is not null ? plan.Content(path) : import && name == "project.assets.json" ? N(PathPlan.WithoutFeeds(File.ReadAllText(path)))
                : name.EndsWith(".nuget.g.props") || name.EndsWith(".nuget.g.targets") || name == "project.assets.json" ? N(File.ReadAllText(path)) : null;
            if (text is not null)
            {
                Add(text);                                      // these name the package folder
                return;
            }
            program.Digest(h, KeyFile(program, unknown, path));
        }

        Add(plan is null ? "tt-dncache-v5" : "tt-dncache-v5 any path");
        if (plan is not null)
            Add(plan.Layout);
        Add(typeof(Restore).Module.ModuleVersionId.ToString());
        Add(RuntimeInformation.RuntimeIdentifier);
        Add(RuntimeInformation.FrameworkDescription);
        Add(N(Flavor));
        Add(N(Path.GetFullPath(ProjectDirectory)));
        var outPaths = new HashSet<string>(outputs.Select(o => o.Path), StringComparer.Ordinal);
        Add("args");
        foreach (var a in Args)
        {
            string name = a.ItemSpec, value = name == "PathMap" ? pathMap : a.GetMetadata("Value");
            Add(name);
            Add(N(value));
            if (a.GetMetadata("TtOutput") == "true")
                continue;
            foreach (var piece in value.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
            {
                string p;
                try { p = FullPath(piece); } catch (Exception) { continue; }
                if (!outPaths.Contains(p) && program.Exists(p))
                    AddFile(p);
            }
        }
        Add("items");
        foreach (var it in Items)
        {
            Add(it.GetMetadata("TtParam"));
            Add(N(it.ItemSpec));
            var md = it.CloneCustomMetadata();
            foreach (var k in md.Keys.Cast<object>().Select(k => (string)k).Where(k => k != "TtParam").OrderBy(k => k, StringComparer.Ordinal))
            {
                Add(k);
                Add(N((string?)md[k] ?? ""));
            }
            string p = FullPath(it.ItemSpec);
            if (program.Exists(p))
                AddFile(p);
            else
                Add("absent");
            if (it.GetMetadata("TtParam") == "Analyzers")
            {
                // an analyzer / generator loads the assemblies next to it
                string? dir = Path.GetDirectoryName(p);
                if (dir is not null && Directory.Exists(dir))
                    foreach (var dll in Directory.GetFiles(dir, "*.dll").OrderBy(x => x, StringComparer.Ordinal))
                        AddFile(dll);
            }
        }
        // with EmbedAllSources the compiler also reads the files that #line names
        Add("embedded by #line");
        foreach (string p in embedded)
            if (program.Exists(p))
                AddFile(p);
            else
                Add("absent:" + N(p));
        Add("imports");
        // tt-cache's own hook files name this agent's cache dirs: never part of the key (what it does is the task's MVID + the Csc parameters;
        // tt-cache's CoreCompile, which names no agent-specific path, is hashed like any import)
        var hook = new HashSet<string>(Hook.Split(';', StringSplitOptions.RemoveEmptyEntries).Select(Path.GetFullPath), StringComparer.Ordinal);
        // the first MSBuildAllProjects entry is whichever import was touched last (the checkout's order on a clean tree, the last edit on a
        // developer's): a switch back to the same content must give the same key.  What an import sets reaches the key through Csc's values
        var newest = Imports.FirstOrDefault(i => i.GetMetadata("TtAllProjects") == "true");
        foreach (var p in Imports.Where(i => !ReferenceEquals(i, newest)).Select(i => FullPath(i.ItemSpec)).Where(p => !hook.Contains(p) && program.Exists(p)).Distinct()
                                 .OrderBy(N, StringComparer.Ordinal))
            AddFile(p, import: true);
        Add("outputs");
        foreach (var (param, path) in outputs)
        {
            Add(param);
            Add(N(path));
        }
        return h;
    }

    // digests are memoised only for files outside the repo (packages, SDK packs, analyzers: immutable in practice), per build
    // process and, with DigestDir, across processes in this build: every MSBuild node used to hash the same ~100 MB of reference packs
    // again in every build.  Identity = (path, size, mtime), as in the per-process memo; a line that does not parse is ignored
    public string DigestDir { get; set; } = "";

    private bool refreshedDigests;

    private string? repo;
    private bool InRepo(string path) =>
        path.StartsWith(repo ??= Path.TrimEndingDirectorySeparator(Path.GetFullPath(RepoRoot)) + Path.DirectorySeparatorChar, StringComparison.Ordinal);

    private (long Length, long Ticks, byte[] Digest)? Known(string path) =>
        Build.Digests.Find(DigestDir, path, ref refreshedDigests);

    // Publish newly hashed external inputs after the batch completes.
    private int KeyFile(HashProgram program, HashSet<int> unknown, string path)
    {
        if (InRepo(path))
            return program.File(path);
        if (Known(path) is { } known)
            return program.File(path, known);
        int file = program.File(path);
        unknown.Add(file);
        return file;
    }
}

public sealed class Save : BuildTask
{
    [Required] public string Node { get; set; } = "";
    [Required] public string ProjectDirectory { get; set; } = "";
    [Required] public string Local { get; set; } = "";
    public string State { get; set; } = "";
    public string Spool { get; set; } = "";
    public string Key { get; set; } = "";
    public string PortableKey { get; set; } = "";
    public bool Hit { get; set; }
    public ITaskItem[] Outputs { get; set; } = Array.Empty<ITaskItem>();
    public string Fingerprint { get; set; } = "";
    public ITaskItem[] Args { get; set; } = Array.Empty<ITaskItem>();
    public ITaskItem[] Items { get; set; } = Array.Empty<ITaskItem>();
    public string NativeLibrary { get; set; } = "";

    public override bool Execute()
    {
        var build = BuildState.Of(BuildEngine);
        Shared.Event(State, Node, Hit ? "compiled-after-hit" : "compiled");
        PathPlan? plan;
        lock (build.Plans)
            build.Plans.Remove(Node, out plan);
        if (string.IsNullOrEmpty(Key) || Hit)
        {
            Late.Forget(build, Node);
            return true;
        }
        try
        {
            // Csc ran with the values CoreCompile started with: if they are not those the key was computed from, the output
            // belongs to other inputs than the key says - never stored
            string changed;
            try
            {
                changed = string.IsNullOrEmpty(Fingerprint) ? "no fingerprint" : Late.Changed(Fingerprint, Recheck(build));
            }
            finally
            {
                Late.Forget(build, Node);
            }
            if (changed != "")
            {
                Shared.Event(State, Node, "uncached", $"compiler inputs changed after the cache lookup ({changed}): not stored");
                Log.LogMessage(MessageImportance.Normal, $"tt-cache compile cache: {Node}: compiler inputs changed after the cache lookup ({changed}): not stored");
                return true;
            }
            var outputs = Shared.OutputList(Outputs, ProjectDirectory);
            var stale = Earlier.Untouched(build, Node);
            if (outputs.Any(o => o.Param == "OutputAssembly" && stale.Contains(o.Path)))
            {
                Shared.Event(State, Node, "uncached", "Csc did not write its output assembly: not stored");
                return true;
            }
            var made = outputs.Select(o => o.Path).Where(p => File.Exists(p) && !stale.Contains(p)).ToList();
            if (plan?.GeneratedIncludes(made) is { } includes)
            {
                Shared.Event(State, Node, "uncached", $"{includes}: not stored");
                return true;
            }
            string? bound = PortableKey == "" ? "" : plan?.Check(made);
            if (plan is not null && bound is null)
                Key = PortableKey;
            else
            {
                if (bound is { Length: > 0 })
                    Shared.Event(State, Node, "path-bound", bound);         // stored for this checkout path only
                if ((plan is null ? "the lookup's decision is gone" : plan.CheckPackages(made)) is { } why)
                {
                    Shared.Event(State, Node, "uncached", $"not even for this checkout path: {why}: not stored");
                    return true;
                }
            }
            if (string.IsNullOrEmpty(State))
            {
                string entry = Shared.EntryPath(Local, Key);
                if (!InNative(build, "entry", n => n.WriteEntry(entry, Key, Entry.Members(outputs, stale))))
                    Shared.AtomicWrite(entry, s => Entry.Write(s, Key, outputs, stale));
            }
            else
            {
                Pending(build, outputs, stale);
                return true; // only flush may report or spool a completed entry
            }
            if (!string.IsNullOrEmpty(Spool))
            {
                Directory.CreateDirectory(Spool);
                File.WriteAllText(Path.Combine(Spool, Key), Node + "\n");
            }
            Shared.Event(State, Node, "saved", Key);
        }
        catch (Exception e)
        {
            Shared.Event(State, Node, "save-error", e.GetType().Name);
        }
        return true;
    }

    // the lookup's fingerprint again, of the inputs as they are now
    private string Recheck(BuildState build)
    {
        var program = new HashProgram();
        var late = Late.Add(program, build, Node, ProjectDirectory, Args, Items);
        var result = program.Run(build.Library(NativeLibrary, State, Log), out string? failed);
        if (failed is not null)
            Shared.Event(State, "native", "native-error", failed);
        return late.Finish(program, result);
    }

    // true: native code did it.  false: there is none, or it did not: the managed code then does it and throws what there is to throw
    private bool InNative(BuildState build, string what, Func<Native, int> work)
    {
        if (build.Library(NativeLibrary, State, Log) is not { } native)
            return false;
        int status = work(native);
        if (status == Native.Ok)
            return true;
        Shared.Event(State, "native", "native-error", $"{what} status {status}: left to managed code");
        return false;
    }

    // a SNAPSHOT of the compiler's outputs (later targets may rewrite obj/ files in place), taken now (a reflink or an in-kernel
    // copy): hashing, compressing and writing the entry happen after the build, in parallel (dncache.py flush), not here on the
    // build's critical path.  <State>/pending/<key>/ (Entry.Snapshot)
    private void Pending(BuildState build, List<(string Param, string Path)> outputs, HashSet<string> stale)
    {
        string dir = Path.Combine(State, "pending", Key);
        if (File.Exists(Path.Combine(dir, "manifest.json")))
            return;                                   // the same key compiled twice in one build (identical inputs)
        var members = Entry.Members(outputs, stale);
        bool spool = !string.IsNullOrEmpty(Spool);
        if (!InNative(build, "snapshot", n => n.Snapshot(dir, Key, Node, spool, members)))
            Entry.Snapshot(dir, Key, Node, spool, members);
    }
}
