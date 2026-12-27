//! What the parameters of the C# compiler task mean for a cache.

/// Every parameter that `CoreCompile` passes to `Csc` in SDK 9.0.3xx, 10.0.4xx and 11.0.1xx. Another one turns the cache off: it may be an input that the key
/// does not have, or an output that a hit would not restore.
const KNOWN: [&str; 84] = [
    "AddModules",
    "AdditionalFiles",
    "AdditionalLibPaths",
    "AllowUnsafeBlocks",
    "AnalyzerConfigFiles",
    "Analyzers",
    "ApplicationConfiguration",
    "BaseAddress",
    "CheckForOverflowUnderflow",
    "ChecksumAlgorithm",
    "CodeAnalysisRuleSet",
    "CodePage",
    "DebugType",
    "DefineConstants",
    "DelaySign",
    "Deterministic",
    "DisableSdkPath",
    "DisabledWarnings",
    "DocumentationFile",
    "EmbedAllSources",
    "EmbeddedFiles",
    "EmitDebugInformation",
    "EnvironmentVariables",
    "ErrorEndLocation",
    "ErrorLog",
    "ErrorReport",
    "Features",
    "FileAlignment",
    "GenerateFullPaths",
    "GeneratedFilesOutputPath",
    "HighEntropyVA",
    "Instrument",
    "InterceptorsNamespaces",
    "InterceptorsPreviewNamespaces",
    "KeyContainer",
    "KeyFile",
    "LangVersion",
    "LinkResources",
    "MainEntryPoint",
    "ModuleAssemblyName",
    "NoConfig",
    "NoLogo",
    "NoStandardLib",
    "NoWin32Manifest",
    "Nullable",
    "Optimize",
    "OutputAssembly",
    "OutputRefAssembly",
    "PathMap",
    "PdbFile",
    "Platform",
    "Prefer32Bit",
    "PreferredUILang",
    "ProjectName",
    "ProvideCommandLineArgs",
    "PublicSign",
    "RefOnly",
    "References",
    "ReportAnalyzer",
    "ReportIVTs",
    "Resources",
    "ResponseFiles",
    "RuntimeMetadataVersion",
    "SharedCompilationId",
    "SkipAnalyzers",
    "SkipCompilerExecution",
    "SourceLink",
    "Sources",
    "SubsystemVersion",
    "TargetFramework",
    "TargetType",
    "ToolExe",
    "ToolPath",
    "TreatWarningsAsErrors",
    "UseHostCompilerIfAvailable",
    "UseSharedCompilation",
    "Utf8Output",
    "VsSessionGuid",
    "WarningLevel",
    "WarningsAsErrors",
    "WarningsNotAsErrors",
    "Win32Icon",
    "Win32Manifest",
    "Win32Resource",
];

/// A hit restores these.
const OUTPUTS: [&str; 4] = ["OutputAssembly", "OutputRefAssembly", "PdbFile", "DocumentationFile"];

/// The other files that the compiler writes. Their content is never part of a key either.
const WRITTEN: [&str; 2] = ["ErrorLog", "GeneratedFilesOutputPath"];

/// They differ in every build, and change nothing in the outputs.
const VOLATILE: [&str; 2] = ["SharedCompilationId", "VsSessionGuid"];

pub fn is_known(name: &str) -> bool {
    KNOWN.contains(&name)
}

pub fn is_output(name: &str) -> bool {
    OUTPUTS.contains(&name)
}

pub fn is_written(name: &str) -> bool {
    is_output(name) || WRITTEN.contains(&name)
}

pub fn is_volatile(name: &str) -> bool {
    VOLATILE.contains(&name)
}
