using Microsoft.Build.Framework;

namespace SpikeCache;

// Record compiler calls from the same MSBuild events collected by the binary logger.
public sealed class CompileLog : ILogger
{
    private readonly Dictionary<(int Node, int Project), string> projects = new();
    private StreamWriter? log;

    public LoggerVerbosity Verbosity { get; set; }
    public string? Parameters { get; set; }

    public void Initialize(IEventSource events)
    {
        log = new StreamWriter(Parameters!) { AutoFlush = true };
        events.MessageRaised += (_, e) =>
        {
            if (e.BuildEventContext is not { } context)
                return;

            lock (projects)
            {
                if (e.Message is { } message && message.StartsWith("SpikeCompileNode ", StringComparison.Ordinal))
                    projects[(context.NodeId, context.ProjectContextId)] = message["SpikeCompileNode ".Length..];
                if (e.Message is { } result && result.StartsWith("SpikeCache ", StringComparison.Ordinal))
                    log.WriteLine($"{projects[(context.NodeId, context.ProjectContextId)]} {result}");
            }
        };
        events.TaskStarted += (_, e) =>
        {
            if (e.TaskName != "Csc")
                return;

            var context = e.BuildEventContext!;
            lock (projects)
                log.WriteLine($"{projects[(context.NodeId, context.ProjectContextId)]} Csc");
        };
    }

    public void Shutdown() => log?.Dispose();
}
