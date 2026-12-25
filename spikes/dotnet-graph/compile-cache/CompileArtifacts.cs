using System.Collections.Concurrent;
using System.IO.Compression;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using Microsoft.Build.Framework;
using BuildTask = Microsoft.Build.Utilities.Task;

namespace SpikeCache;

public sealed class RestoreCompile : BuildTask
{
    private static readonly HttpClient Http = new() { Timeout = TimeSpan.FromSeconds(5) };
    private static readonly ConcurrentDictionary<(string Path, long Size, long Stamp), byte[]> Digests = new();

    [Required] public string Location { get; set; } = "";
    [Required] public string Root { get; set; } = "";
    [Required] public string ProjectDirectory { get; set; } = "";
    [Required] public string Flavor { get; set; } = "";
    public string NuGetRoot { get; set; } = "";
    public string SdkRoot { get; set; } = "";
    public string CompilerOptions { get; set; } = "";
    public ITaskItem[] Inputs { get; set; } = [];
    public ITaskItem[] Imports { get; set; } = [];
    public ITaskItem[] EditorConfigs { get; set; } = [];
    [Required] public ITaskItem[] Outputs { get; set; } = [];
    [Output] public string Key { get; private set; } = "";
    [Output] public bool Hit { get; private set; }

    public override bool Execute()
    {
        try
        {
            Key = ComputeKey();
            bool remote = Uri.TryCreate(Location, UriKind.Absolute, out var uri)
                && uri.Scheme is "http" or "https";
            using var stream = remote
                ? Http.GetStreamAsync($"{Location.TrimEnd('/')}/{Key}.zip").GetAwaiter().GetResult()
                : File.OpenRead(Path.Combine(Location, $"{Key}.zip"));
            var outputPaths = Outputs.Select(FullPath).ToArray();
            byte[][] artifacts = CompileArchive.Read(stream, outputPaths);
            // Materialize only after the entire entry has verified. Fresh timestamps let
            // CoreCompile skip against the inputs resolved by this build.
            for (int i = 0; i < outputPaths.Length; i++)
            {
                Directory.CreateDirectory(Path.GetDirectoryName(outputPaths[i])!);
                File.WriteAllBytes(outputPaths[i], artifacts[i]);
            }
            Hit = true;
            Log.LogMessage(MessageImportance.High, $"SpikeCache hit {Key}");
        }
        catch (Exception e) when (e is IOException or InvalidDataException or HttpRequestException or OperationCanceledException)
        {
            Log.LogMessage(MessageImportance.High, $"SpikeCache miss {Key} ({e.GetType().Name})");
        }
        return true;
    }

    private string FullPath(ITaskItem item) => Path.GetFullPath(item.ItemSpec, ProjectDirectory);

    private string Normalize(string value)
    {
        foreach (var (prefix, token) in new[] { (Root, "/repo/"), (NuGetRoot, "/packages/"), (SdkRoot, "/sdk/") })
        {
            if (string.IsNullOrEmpty(prefix))
                continue;
            var directory = Path.TrimEndingDirectorySeparator(prefix);
            value = value.Replace(directory + Path.DirectorySeparatorChar, token, StringComparison.OrdinalIgnoreCase);
        }
        return value;
    }

    private string ComputeKey()
    {
        using var hash = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        void Add(string value)
        {
            var bytes = Encoding.UTF8.GetBytes(value);
            hash.AppendData(BitConverter.GetBytes(bytes.Length));
            hash.AppendData(bytes);
        }

        Add(typeof(RestoreCompile).Module.ModuleVersionId.ToString());
        Add(RuntimeInformation.RuntimeIdentifier);
        Add(Normalize(Flavor));
        Add(Normalize(CompilerOptions));
        Add("imports");
        foreach (var path in Imports.Select(FullPath).Distinct().OrderBy(Normalize, StringComparer.Ordinal))
            AddFile(path, normalizeContent: path.EndsWith(".nuget.g.props") || path.EndsWith(".nuget.g.targets"));
        Add("compiler inputs");
        foreach (var item in Inputs)
        {
            AddFile(FullPath(item), normalizeContent: false);
            Add(item.GetMetadata("Aliases"));
            Add(item.GetMetadata("LogicalName"));
            Add(item.GetMetadata("ManifestResourceName"));
            Add(item.GetMetadata("WithCulture"));
            Add(item.GetMetadata("EmbedInteropTypes"));
        }
        Add("editor configs");
        foreach (var path in EditorConfigs.Select(FullPath))
            AddFile(path, normalizeContent: path.EndsWith(".GeneratedMSBuildEditorConfig.editorconfig"));
        Add("outputs");
        foreach (var item in Outputs)
            Add(Path.GetRelativePath(ProjectDirectory, FullPath(item)));
        return Convert.ToHexStringLower(hash.GetHashAndReset());

        void AddFile(string path, bool normalizeContent)
        {
            Add(Normalize(path));
            if (normalizeContent)
            {
                Add(Normalize(File.ReadAllText(path)));
                return;
            }
            var info = new FileInfo(path);
            hash.AppendData(Digests.GetOrAdd((path, info.Length, info.LastWriteTimeUtc.Ticks), static key =>
            {
                using var file = File.OpenRead(key.Path);
                return SHA256.HashData(file);
            }));
        }
    }
}

public sealed class SaveCompile : BuildTask
{
    [Required] public string Location { get; set; } = "";
    [Required] public string Key { get; set; } = "";
    [Required] public ITaskItem[] Outputs { get; set; } = [];

    public override bool Execute()
    {
        Directory.CreateDirectory(Location);
        string temporary = Path.Combine(Location, $"{Guid.NewGuid():N}.tmp");
        try
        {
            using (var stream = File.Create(temporary))
                CompileArchive.Write(stream, Outputs.Select(item => item.GetMetadata("FullPath")).ToArray());
            File.Move(temporary, Path.Combine(Location, $"{Key}.zip"), overwrite: true);
        }
        finally
        {
            File.Delete(temporary);
        }
        return true;
    }
}

internal static class CompileArchive
{
    public static void Write(Stream stream, string[] paths)
    {
        using var archive = new ZipArchive(stream, ZipArchiveMode.Create);
        for (int i = 0; i < paths.Length; i++)
        {
            var bytes = File.ReadAllBytes(paths[i]);
            string name = EntryName(i, paths[i]);
            using (var entry = archive.CreateEntry(name, CompressionLevel.Fastest).Open())
                entry.Write(bytes);
            using (var digest = archive.CreateEntry(name + ".sha256").Open())
                digest.Write(SHA256.HashData(bytes));
        }
    }

    public static byte[][] Read(Stream stream, string[] paths)
    {
        using var archive = new ZipArchive(stream, ZipArchiveMode.Read);
        var artifacts = new byte[paths.Length][];
        for (int i = 0; i < paths.Length; i++)
        {
            string name = EntryName(i, paths[i]);
            var artifact = ReadEntry(name);
            if (!ReadEntry(name + ".sha256").AsSpan().SequenceEqual(SHA256.HashData(artifact)))
                throw new InvalidDataException($"Invalid digest for {name}");
            artifacts[i] = artifact;
        }
        return artifacts;

        byte[] ReadEntry(string name)
        {
            var item = archive.GetEntry(name) ?? throw new InvalidDataException($"Missing {name}");
            using var contents = item.Open();
            using var buffer = new MemoryStream();
            contents.CopyTo(buffer);
            return buffer.ToArray();
        }
    }

    private static string EntryName(int index, string path) => $"{index}-{Path.GetFileName(path)}";
}
