// Experimental, checkout-local cache for standard SDK libraries on clean graph builds.
// Replay the original target items verbatim. Relative metadata belongs to the producing project.
#nullable enable
#pragma warning disable CS0618
using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Security.Cryptography;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;
using System.Xml.Linq;
using TtCompileCache;
using Microsoft.Build.Execution;
using Microsoft.Build.Experimental.ProjectCache;
using Microsoft.Build.Framework;
using Microsoft.Build.Utilities;
using Task = System.Threading.Tasks.Task;

public sealed class TtProjectCache : ProjectCachePluginBase
{
    private sealed record Plan(string Key, string Entry, string[] Roots, bool Single);
    private sealed record Item(string Spec, Dictionary<string, string> Metadata);
    private sealed record Snapshot(string Key, Dictionary<string, Item[]> Targets, Dictionary<string, byte[]> Files);
    private readonly ConcurrentDictionary<string, Plan> pending = new();

    // The graph schedules dependencies before their consumers. Only publish a dependency
    // fingerprint after a successful save or replay, never after a skipped project.
    private readonly ConcurrentDictionary<string, string> completed = new();
    private readonly ConcurrentDictionary<string, string> analyzers = new();

    // SDK and restored package files are immutable for the duration of this graph build.
    private readonly ConcurrentDictionary<string, byte[]> externalDigests = new();
    private BuildDigests assemblies = new();
    private readonly ConcurrentDictionary<string, Lazy<Native?>> libraries = new();

    private Native? Library(string path, PluginLoggerBase logger)
    {
        if (path.Length == 0) return null;
        return libraries.GetOrAdd(path, file => new Lazy<Native?>(() =>
        {
            try { return Native.Load(file); }
            catch (Exception error)
            {
                Report(logger, file, "using managed hashing: " + error.Message);
                return null;
            }
        })).Value;
    }

    public override Task BeginBuildAsync(CacheContext context, PluginLoggerBase logger, CancellationToken token)
    {
        pending.Clear();
        completed.Clear();
        analyzers.Clear();
        externalDigests.Clear();
        assemblies = new();
        return Task.CompletedTask;
    }

    public override Task EndBuildAsync(PluginLoggerBase logger, CancellationToken token)
    {
        pending.Clear();
        completed.Clear();
        analyzers.Clear();
        externalDigests.Clear();
        foreach (var library in libraries.Values)
            if (library.IsValueCreated) library.Value?.Dispose();
        libraries.Clear();
        return Task.CompletedTask;
    }

    private static void Report(PluginLoggerBase logger, string path, string message) =>
        logger.LogMessage($"tt-cache project cache: {message} ({path})", MessageImportance.High);

    private Plan Inspect(BuildRequestData request, PluginLoggerBase logger)
    {
        var p = request.ProjectInstance ?? throw new InvalidDataException("missing evaluation");
        string Value(string name) => p.GetPropertyValue(name);
        string directory = p.Directory;
        string root = Value("_TtDncRoot");
        string tfm = Value("TargetFramework");
        if (Value("IsRoslynComponent") == "true" && tfm != "" && !Value("TargetFrameworks").Contains(';'))
            analyzers[p.FullPath] = Value("TargetPath");
        if (root.Length == 0 || !p.FullPath.StartsWith(root, StringComparison.Ordinal)
            || !p.FullPath.EndsWith(".csproj", StringComparison.Ordinal) || Value("_TtDncLocal") == ""
            || tfm is not ("net10.0" or "netstandard2.1" or "netstandard2.0")
            || Value("RuntimeIdentifier") != "" || Value("OutputType") != "Library"
            || Value("Deterministic") != "true" || Value("TtCompileCache") == "false")
            throw new InvalidDataException("unsupported framework, runtime or library settings");

        var project = XDocument.Load(p.FullPath).Root!;
        if ((string?)project.Attribute("Sdk") != "Microsoft.NET.Sdk"
            || p.GetItems("Content").Any() || p.GetItems("EmbeddedResource").Any()
            || p.GetItems("None").Any(item => item.GetMetadataValue("CopyToOutputDirectory") != "")
            || p.GetItems("Reference").Any(item => item.GetMetadataValue("HintPath") != ""))
            throw new InvalidDataException("custom SDK, content, resources or file references");

        foreach (string name in new[] { "CompilerResponseFile", "CscToolPath", "CscToolExe", "AssemblyOriginatorKeyFile",
            "ApplicationIcon", "Win32Resource", "ErrorLog", "CodeAnalysisRuleSet", "SourceLink", "ApplicationManifest" })
            if (Value(name) != "")
                throw new InvalidDataException("custom compiler input or output " + name);
        if (Value("PreBuildEvent") != "" || Value("PostBuildEvent") != "" || Value("GeneratePackageOnBuild") == "true")
            throw new InvalidDataException("build events or packaging");
        if (Value("EmitCompilerGeneratedFiles") == "true")
            throw new InvalidDataException("generated sources");

        string sdk = Path.GetFullPath(Value("MSBuildToolsPath")) + "/";
        string state = Value("_TtDncState") + "/";
        string obj = Path.Combine(directory, "obj");
        string userManifests = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile),
            ".dotnet", "sdk-manifests") + "/";
        string packages = Path.TrimEndingDirectorySeparator(Path.GetFullPath(Value("NuGetPackageRoot"))) + "/";
        foreach (string import in p.ImportPaths.Append(p.FullPath))
            if (!import.StartsWith(sdk, StringComparison.Ordinal) && !import.StartsWith(state, StringComparison.Ordinal)
                && !import.StartsWith(userManifests, StringComparison.Ordinal)
                && !import.StartsWith(Path.GetFullPath("../../sdk-manifests/", sdk), StringComparison.Ordinal)
                && import != Path.Combine(obj, Path.GetFileName(p.FullPath) + ".nuget.g.props")
                && import != Path.Combine(obj, Path.GetFileName(p.FullPath) + ".nuget.g.targets"))
            {
                if (import.StartsWith(packages, StringComparison.Ordinal))
                {
                    string package = import.Substring(packages.Length).Split('/')[0];
                    if (package.StartsWith("microsoft.sourcelink.", StringComparison.Ordinal)
                        || package is "microsoft.codeanalysis.csharp.codestyle" or "microsoft.build.tasks.git")
                        continue;
                }
                if ((!import.StartsWith(root, StringComparison.Ordinal) && !import.StartsWith(packages, StringComparison.Ordinal))
                    || XDocument.Load(import).Descendants().Any(e => e.Name.LocalName is "Target" or "UsingTask" or "Sdk"))
                    throw new InvalidDataException("custom build logic " + Path.GetFileName(import));
            }

        string config = Value("Configuration");
        if (config != "Release" && config != "Debug")
            throw new InvalidDataException("custom configuration");
        string[] roots = { Path.Combine(directory, "bin", config, tfm), Path.Combine(obj, config, tfm) };
        foreach (var (property, expected) in new[] { ("OutDir", roots[0]), ("IntermediateOutputPath", roots[1]) })
            if (Path.TrimEndingDirectorySeparator(Path.GetFullPath(Value(property).Replace('\\', '/'), directory)) != expected)
                throw new InvalidDataException($"custom output path {property}={Value(property)} expected {expected}");
        foreach (string dest in roots)
        {
            for (string? part = dest; part != null; part = Path.GetDirectoryName(part))
                if (new FileInfo(part).LinkTarget != null)
                    throw new InvalidDataException("linked output");
            if (File.Exists(dest) || (Directory.Exists(dest) && Directory.EnumerateFileSystemEntries(dest).Any()))
                throw new InvalidDataException("existing outputs");
        }

        var hashes = new HashProgram();
        string digestDir = Value("_TtDncDigests");
        bool refreshed = false;
        var publish = new HashSet<int>();
        int reused = 0;
        var slots = new List<(int Offset, int File, bool External)>();
        using var buffer = new MemoryStream();
        using var writer = new BinaryWriter(buffer);
        writer.Write(typeof(TtProjectCache).Module.ModuleVersionId.ToString());
        writer.Write(sdk);
        writer.Write(tfm);
        foreach (var property in p.GlobalProperties.OrderBy(pair => pair.Key, StringComparer.Ordinal))
        {
            writer.Write(property.Key);
            writer.Write(property.Value);
        }
        foreach (string kind in new[] { "Compile", "Using", "AssemblyAttribute", "InternalsVisibleTo", "FrameworkReference",
            "ProjectReference", "PackageReference", "Analyzer", "AdditionalFiles", "EditorConfigFiles", "GlobalAnalyzerConfigFiles" })
        {
            writer.Write(kind);
            foreach (var item in p.GetItems(kind))
            {
                writer.Write(item.EvaluatedInclude);
                foreach (var metadata in item.Metadata.OrderBy(m => m.Name, StringComparer.Ordinal))
                {
                    writer.Write(metadata.Name);
                    writer.Write(metadata.EvaluatedValue);
                }
            }
        }
        foreach (var reference in p.GetItems("ProjectReference"))
        {
            string path = reference.GetMetadataValue("FullPath");
            writer.Write(path);
            if (reference.GetMetadataValue("OutputItemType") == "Analyzer"
                && reference.GetMetadataValue("ReferenceOutputAssembly") == "false"
                && analyzers.TryGetValue(path, out string? analyzer))
            {
                Input(analyzer);
                continue;
            }
            if (!completed.TryGetValue(path, out string? dependency))
                throw new InvalidDataException("unverified dependency " + Path.GetFileName(path));
            writer.Write(dependency);
        }
        foreach (string name in new[] { "_TtDncCode", "NETCoreSdkVersion", "MSBuildVersion", "Configuration",
            "Platform", "PlatformTarget", "Nullable", "ImplicitUsings", "LangVersion", "AllowUnsafeBlocks",
            "CheckForOverflowUnderflow", "WarningLevel", "DebugSymbols", "GenerateAssemblyInfo", "ProduceReferenceAssembly",
            "EnableDefaultItems", "EnableNETAnalyzers", "Features", "DefineConstants", "Optimize", "DebugType", "PathMap", "TreatWarningsAsErrors",
            "NoWarn", "WarningsAsErrors", "AnalysisLevel", "RunAnalyzers", "Version", "AssemblyVersion",
            "FileVersion", "InformationalVersion", "RootNamespace", "AssemblyName", "ContinuousIntegrationBuild",
            "GenerateDocumentationFile", "DocumentationFile", "AssemblyTitle", "Product", "Company", "Copyright",
            "Description", "Authors", "VersionPrefix", "VersionSuffix", "RepositoryUrl", "SourceRevisionId",
            "IncludeSourceRevisionInInformationalVersion", "EnableSourceControlManagerQueries", "EmbedUntrackedSources" })
            writer.Write(Value(name));
        foreach (string target in request.TargetNames)
            writer.Write(target);
        void Input(string path)
        {
            writer.Write(path);
            bool external = path.StartsWith(packages, StringComparison.Ordinal) || path.StartsWith(sdk, StringComparison.Ordinal);
            if (external && externalDigests.TryGetValue(path, out var digest))
                writer.Write(digest);
            else
            {
                // Reserve the digest in its original position. Batch reads only after eligibility checks pass.
                bool share = external && !path.StartsWith(root, StringComparison.Ordinal)
                    && path.EndsWith(".dll", StringComparison.OrdinalIgnoreCase);
                var known = share ? assemblies.Find(digestDir, path, ref refreshed) : null;
                int id = hashes.File(path, known);
                if (share && known == null) publish.Add(id);
                if (known != null) reused++;
                slots.Add((checked((int)buffer.Position), id, external));
                buffer.Position += 32;
            }
        }
        Input(p.FullPath);
        string assets = Value("ProjectAssetsFile");
        Input(assets);
        using var manifest = JsonDocument.Parse(File.ReadAllBytes(assets));
        var folders = manifest.RootElement.GetProperty("packageFolders").EnumerateObject().Select(f => f.Name).ToArray();
        foreach (var library in manifest.RootElement.GetProperty("libraries").EnumerateObject())
        {
            var info = library.Value;
            if (info.GetProperty("type").GetString() != "package") continue;
            string relative = info.GetProperty("path").GetString()!;
            string folder = folders.Select(f => Path.Combine(f, relative)).First(Directory.Exists);
            foreach (var asset in info.GetProperty("files").EnumerateArray())
            {
                string file = asset.GetString()!;
                if (file.StartsWith("contentFiles/", StringComparison.Ordinal))
                    throw new InvalidDataException("package content");
                if (file.EndsWith(".dll", StringComparison.OrdinalIgnoreCase)
                    && (file.StartsWith("analyzers/") || file.StartsWith("lib/") || file.StartsWith("ref/")))
                    Input(Path.Combine(folder, file));
            }
        }
        foreach (string file in p.ImportPaths.Where(x => !x.StartsWith(state, StringComparison.Ordinal)))
            Input(file);
        foreach (var item in p.GetItems("Compile"))
        {
            string source = item.GetMetadataValue("FullPath");
            string text = File.ReadAllText(source);
            if (text.Contains("#line") || text.Contains("<include"))
                throw new InvalidDataException("possible external documentation or line input");
            Input(source);
        }
        foreach (string kind in new[] { "Analyzer", "AdditionalFiles", "EditorConfigFiles", "GlobalAnalyzerConfigFiles" })
            foreach (var item in p.GetItems(kind))
            {
                string file = item.GetMetadataValue("FullPath");
                if (File.Exists(file)) Input(file);
            }
        for (string? parent = directory; parent != null; parent = Path.GetDirectoryName(parent))
        {
            string file = Path.Combine(parent, ".editorconfig");
            if (File.Exists(file)) Input(file);
        }
        buffer.SetLength(buffer.Position);
        var native = Library(Value("_TtDncNative"), logger);
        var result = hashes.Run(native, out string? failed);
        assemblies.Publish(digestDir, hashes, result, publish);
        if (reused > 0)
            logger.LogMessage($"tt-cache project cache: reused {reused} assembly digests ({p.FullPath})", MessageImportance.Normal);
        if (failed != null) Report(logger, p.FullPath, "using managed hashing: " + failed);
        else if (native != null)
            logger.LogMessage($"tt-cache project cache: native hashed {result.Files.Length} files ({p.FullPath})", MessageImportance.Normal);
        foreach (var slot in slots)
        {
            byte[] digest = result.Files[slot.File].Digest;
            digest.CopyTo(buffer.GetBuffer(), slot.Offset);
            if (slot.External) externalDigests.TryAdd(hashes.PathOf(slot.File), digest);
        }
        string key = Convert.ToHexString(SHA256.HashData(buffer.GetBuffer().AsSpan(0, (int)buffer.Length)));
        return new Plan(key, Path.Combine(Value("_TtDncLocal"), "projects", key + ".gz"), roots, !Value("TargetFrameworks").Contains(';'));
    }

    private static void CheckDestination(Plan plan, string file)
    {
        string? parent = Path.GetDirectoryName(file);
        if (Path.GetFullPath(file) != file || !plan.Roots.Any(root => parent == root
            || parent == Path.Combine(root, "ref") || parent == Path.Combine(root, "refint")))
            throw new InvalidDataException("unexpected output path");
    }

    public override Task<CacheResult> GetCacheResultAsync(BuildRequestData request, PluginLoggerBase logger, CancellationToken token)
    {
        string path = request.ProjectFullPath;
        try
        {
            var plan = Inspect(request, logger);
            request.ProjectInstance!.GlobalProperties.TryGetValue("TargetFramework", out var framework);
            string instance = path + "|" + framework;
            pending[instance] = plan;
            if (File.Exists(plan.Entry))
            {
                using var file = File.OpenRead(plan.Entry);
                using var zip = new GZipStream(file, CompressionMode.Decompress);
                using var data = new MemoryStream();
                zip.CopyTo(data);
                var bytesRead = data.ToArray();
                if (bytesRead.Length < 32 || !SHA256.HashData(bytesRead.AsSpan(32)).AsSpan().SequenceEqual(bytesRead.AsSpan(0, 32)))
                    throw new InvalidDataException("damaged entry");
                var snapshot = JsonSerializer.Deserialize<Snapshot>(bytesRead.AsSpan(32))!;
                if (snapshot.Key != plan.Key || !request.TargetNames.All(snapshot.Targets.ContainsKey))
                    throw new InvalidDataException("wrong key or targets");
                var results = snapshot.Targets.Select(pair => new PluginTargetResult(pair.Key,
                    pair.Value.Select(item => (ITaskItem2)new TaskItem(item.Spec, item.Metadata)).ToList(),
                    BuildResultCode.Success)).ToList();
                foreach (string dest in snapshot.Files.Keys)
                    CheckDestination(plan, dest);
                var hit = CacheResult.IndicateCacheHit(results);
                // MSBuild's conversion copies ItemSpec into OriginalItemSpec. On a normal build
                // the consumer supplies its own relative project path here, never the DLL path.
                foreach (var (name, result) in hit.BuildResult!.ResultsByTarget)
                {
                    var items = result.Items;
                    for (int i = 0; i < items.Length; i++)
                        if (!snapshot.Targets[name][i].Metadata.ContainsKey("OriginalItemSpec"))
                            items[i].RemoveMetadata("OriginalItemSpec");
                }
                var written = new List<string>();
                try
                {
                    foreach (var (dest, bytes) in snapshot.Files)
                    {
                        Directory.CreateDirectory(Path.GetDirectoryName(dest)!);
                        using var output = File.Open(dest, FileMode.CreateNew, FileAccess.Write);
                        written.Add(dest);
                        output.Write(bytes);
                    }
                }
                catch
                {
                    foreach (string dest in written) File.Delete(dest);
                    throw;
                }
                pending.TryRemove(instance, out _);
                if (plan.Single)
                    completed[path] = Convert.ToHexString(bytesRead.AsSpan(0, 32));
                Report(logger, path, "hit");
                return Task.FromResult(hit);
            }
            Report(logger, path, "miss");
        }
        catch (Exception e) { Report(logger, path, "skipped: " + e.Message); }
        return Task.FromResult(CacheResult.IndicateNonCacheHit(CacheResultType.CacheMiss));
    }

    public override Task HandleProjectFinishedAsync(FileAccessContext context, BuildResult result,
        PluginLoggerBase logger, CancellationToken token)
    {
        string path = context.ProjectFullPath;
        string instance = path + "|" + context.GlobalProperties.GetValueOrDefault("TargetFramework");
        if (!pending.TryRemove(instance, out var plan) || result.OverallResult != BuildResultCode.Success)
            return Task.CompletedTask;
        try
        {
            var targets = new Dictionary<string, Item[]>();
            foreach (var (name, target) in result.ResultsByTarget)
            {
                if (target.ResultCode != TargetResultCode.Success)
                    throw new InvalidDataException("incomplete target " + name);
                targets[name] = target.Items.Select(item =>
                {
                    var metadata = item.CloneCustomMetadata();
                    return new Item(item.ItemSpec, metadata.Keys.Cast<string>()
                        .ToDictionary(key => key, key => (string)metadata[key]!));
                }).ToArray();
            }
            var files = new Dictionary<string, byte[]>();
            foreach (string root in plan.Roots)
            {
                foreach (string file in Directory.EnumerateFileSystemEntries(root, "*", SearchOption.AllDirectories))
                {
                    if (new FileInfo(file).LinkTarget != null)
                        throw new InvalidDataException("linked output");
                    if (Directory.Exists(file)) continue;
                    CheckDestination(plan, file);
                    files.Add(file, File.ReadAllBytes(file));
                }
            }
            Directory.CreateDirectory(Path.GetDirectoryName(plan.Entry)!);
            string temp = plan.Entry + "." + Guid.NewGuid() + ".tmp";
            try
            {
                var bytes = JsonSerializer.SerializeToUtf8Bytes(new Snapshot(plan.Key, targets, files));
                var digest = SHA256.HashData(bytes);
                using (var stream = File.Create(temp))
                using (var zip = new GZipStream(stream, CompressionLevel.Fastest))
                {
                    zip.Write(digest);
                    zip.Write(bytes);
                }
                File.Move(temp, plan.Entry, true);
                if (plan.Single) completed[path] = Convert.ToHexString(digest);
            }
            finally { File.Delete(temp); }
            Report(logger, path, "saved");
        }
        catch (Exception e) { Report(logger, path, "save skipped: " + e.Message); }
        return Task.CompletedTask;
    }
}
