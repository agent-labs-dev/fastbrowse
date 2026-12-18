package dev.agentlabs.fastbrowse;

import java.nio.file.Path;
import java.util.Map;

/** Where the fastbrowse executable comes from. */
final class Binaries {
    private Binaries() {}

    /** The executable to start: the caller's own path first, then the one {@code FASTBROWSE_BINARY} names. */
    static Path resolve(Path path, Map<String, String> environment) {
        if (path != null) {
            return path;
        }
        String named = environment.get("FASTBROWSE_BINARY");
        if (named != null && !named.isEmpty()) {
            return Path.of(named);
        }
        throw new FastbrowseException("no fastbrowse binary: set StartOptions.binaryPath or FASTBROWSE_BINARY");
    }
}
