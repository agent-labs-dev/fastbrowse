#nullable enable

using System.Collections.Generic;

namespace Fastbrowse;

/// <summary>Where the fastbrowse executable comes from.</summary>
internal static class Binaries
{
    /// <summary>The executable to start: the caller's own path first, then the one <c>FASTBROWSE_BINARY</c> names.</summary>
    public static string Resolve(string? path, IReadOnlyDictionary<string, string> environment)
    {
        if (!string.IsNullOrEmpty(path))
        {
            return path;
        }
        if (environment.TryGetValue("FASTBROWSE_BINARY", out string? named) && !string.IsNullOrEmpty(named))
        {
            return named;
        }
        throw new FastbrowseException("no fastbrowse binary: set StartOptions.BinaryPath or FASTBROWSE_BINARY");
    }
}
