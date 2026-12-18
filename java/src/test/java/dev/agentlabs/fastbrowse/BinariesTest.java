package dev.agentlabs.fastbrowse;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.file.Path;
import java.util.Map;
import org.junit.jupiter.api.Test;

class BinariesTest {
    @Test
    void theCallersPathComesFirstAndThenTheEnvironments() {
        assertEquals(Path.of("/mine"), Binaries.resolve(Path.of("/mine"), Map.of("FASTBROWSE_BINARY", "/env")));
        assertEquals(Path.of("/env"), Binaries.resolve(null, Map.of("FASTBROWSE_BINARY", "/env")));
    }

    @Test
    void withoutABinaryTheErrorNamesTheTwoWaysToGiveOne() {
        FastbrowseException missing = assertThrows(FastbrowseException.class, () -> Binaries.resolve(null, Map.of()));
        assertTrue(missing.getMessage().contains("StartOptions.binaryPath"), missing.getMessage());
        assertTrue(missing.getMessage().contains("FASTBROWSE_BINARY"), missing.getMessage());
    }
}
